//! SurrealDB client setup.
//!
//! Connect over HTTP, sign in, select the namespace/database, then make sure
//! the tables exist. Startup tries a few times so `docker compose up` works
//! even if SurrealDB is still booting; if every attempt fails the API starts
//! without a client and the supervisor keeps trying in the background.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use surrealdb::engine::remote::http::{Client, Http};
use surrealdb::opt::auth::Root;
use surrealdb::Surreal;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};

use crate::config::Config;

/// The SurrealDB client type used across the API.
pub type Db = Surreal<Client>;

const CONNECT_ATTEMPTS: usize = 5;
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// How often to replace the client with a freshly signed-in one. SurrealDB
/// root tokens expire after one hour by default, so this stays well inside
/// that.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// How often to check that the current client still works.
const HEALTH_INTERVAL: Duration = Duration::from_secs(30);
/// How soon to try again while there is no working client (never connected,
/// or the last reconnect failed).
const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);
/// Upper bound for one connect attempt or health check, so a hung request
/// can't stall startup or the supervisor.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// The client every handler uses, swappable at runtime. Handlers take a
/// snapshot (`current`) per request; the supervisor swaps in a new client
/// when the session breaks. Until the first successful connect it holds the
/// reason there is none.
#[derive(Clone)]
pub struct SharedDb(Arc<RwLock<Result<Arc<Db>, String>>>);

impl SharedDb {
    /// A handle with no client yet; persistence routes answer 503 until the
    /// supervisor connects one.
    pub fn empty(reason: String) -> Self {
        Self(Arc::new(RwLock::new(Err(reason))))
    }

    fn new(db: Db) -> Self {
        Self(Arc::new(RwLock::new(Ok(Arc::new(db)))))
    }

    /// The client to use for this request, if connected.
    pub fn current(&self) -> Option<Arc<Db>> {
        self.client().ok()
    }

    /// The client, or why there is none yet.
    pub fn client(&self) -> Result<Arc<Db>, String> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn replace(&self, db: Db) {
        *self.0.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Ok(Arc::new(db));
    }

    /// Records why connecting failed. A client that is already there stays.
    fn connect_failed(&self, error: &str) {
        let mut shared = self.0.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(reason) = shared.as_mut() {
            *reason = error.to_string();
        }
    }
}

/// Tables the API persists records to.
///
/// A fresh SurrealDB — exactly what a first `docker compose up` creates —
/// has none of these, and handlers SELECT before they ever CREATE, so every
/// persistence call failed with "The table '...' does not exist" until the
/// tables were defined. Startup defines them (see `ensure_tables`).
///
/// Keep in sync with the table constants: `players::bank::BANK_TABLE`,
/// `players::garage::{GARAGE_TABLE, VGARAGE_TABLE}`,
/// `players::locker::{LOCKER_TABLE, VLOCKER_TABLE}`,
/// `players::phone::PHONE_TABLE`, `players::org::ORG_TABLE`. Invites and
/// members live inside the `org` record, so they need no table of their own.
const TABLES: &[&str] = &[
    "player_bank",
    "player_garage",
    "player_vgarage",
    "player_locker",
    "player_vlocker",
    "player_phone",
    "player_actor",
    "org",
    "task_completion",
];

/// Define every table the API uses, creating any that are missing.
///
/// `DEFINE TABLE IF NOT EXISTS ... SCHEMALESS` is idempotent: on a database
/// that already has the tables (and data), it changes nothing. Runs once at
/// startup, after the namespace/database are selected, so a fresh install
/// works on first boot without a manual migration step.
async fn ensure_tables(db: &Db) -> Result<(), String> {
    let statements = TABLES
        .iter()
        .map(|table| format!("DEFINE TABLE IF NOT EXISTS {table} SCHEMALESS"))
        .collect::<Vec<_>>()
        .join("; ");
    db.query(statements)
        .await
        .map_err(|err| err.to_string())?
        .check()
        .map_err(|err| err.to_string())?;
    tracing::info!("SurrealDB tables ensured: {}", TABLES.join(", "));
    Ok(())
}

/// Connect to SurrealDB, retrying a few times. Returns the ready client.
pub async fn connect(config: &Config) -> Result<SharedDb, String> {
    let mut last_error = String::new();

    for attempt in 1..=CONNECT_ATTEMPTS {
        match try_connect_bounded(config).await {
            Ok(db) => return Ok(SharedDb::new(db)),
            Err(err) => {
                last_error = err;
                if attempt < CONNECT_ATTEMPTS {
                    tracing::warn!(
                        "SurrealDB connect attempt {attempt}/{CONNECT_ATTEMPTS} failed: {last_error}; retrying in {}s",
                        RETRY_DELAY.as_secs()
                    );
                    sleep(RETRY_DELAY).await;
                }
            }
        }
    }

    Err(format!(
        "could not connect to SurrealDB at {} after {CONNECT_ATTEMPTS} attempts: {last_error}",
        config.surreal_endpoint
    ))
}

/// Keep the API's SurrealDB session working until the returned task is aborted.
///
/// Signing in again on the existing client was not enough: after SurrealDB
/// restarted (or the session otherwise broke) every request kept failing with
/// 401 Unauthorized for days, and only a fresh client recovered. So the
/// supervisor:
/// - checks the current client every `HEALTH_INTERVAL`, and on any failure
///   connects a new client and swaps it in;
/// - swaps in a new client every `REFRESH_INTERVAL` anyway, before the root
///   token can expire;
/// - if startup never connected, keeps trying every `RECONNECT_INTERVAL`
///   until SurrealDB is reachable, so a database that comes up late (or after
///   a host reboot) no longer leaves the API answering 503 until restarted.
///
/// A failed reconnect keeps the old client (if any) and is retried after
/// `RECONNECT_INTERVAL`.
pub fn spawn_supervisor(shared: SharedDb, config: Config) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_refresh = Instant::now();
        let mut failing = shared.current().is_none();
        loop {
            sleep(if failing {
                RECONNECT_INTERVAL
            } else {
                HEALTH_INTERVAL
            })
            .await;

            let reason = match shared.current() {
                None => Some("not connected yet".to_string()),
                Some(db) => match health_check(&db).await {
                    Err(err) => Some(format!("health check failed: {err}")),
                    Ok(()) if last_refresh.elapsed() >= REFRESH_INTERVAL => None,
                    Ok(()) => {
                        failing = false;
                        continue;
                    }
                },
            };

            match try_connect_bounded(&config).await {
                Ok(db) => {
                    let first = shared.current().is_none();
                    shared.replace(db);
                    last_refresh = Instant::now();
                    failing = false;
                    match reason {
                        Some(_) if first => tracing::info!(
                            "Connected to SurrealDB at {} (namespace '{}', database '{}')",
                            config.surreal_endpoint,
                            config.surreal_namespace,
                            config.surreal_database
                        ),
                        Some(reason) => tracing::warn!(
                            "SurrealDB session lost ({reason}); reconnected with a new client"
                        ),
                        None => tracing::debug!("SurrealDB client refreshed"),
                    }
                }
                Err(err) => {
                    failing = true;
                    shared.connect_failed(&err);
                    tracing::warn!(
                        "SurrealDB reconnect failed: {err}; retrying in {}s",
                        RECONNECT_INTERVAL.as_secs()
                    );
                }
            }
        }
    })
}

/// The supervisor's check: `ping` with the full attempt timeout.
async fn health_check(db: &Db) -> Result<(), String> {
    ping(db, ATTEMPT_TIMEOUT).await
}

/// A trivial authenticated query, given up after `limit`: fails once the
/// session stops working or SurrealDB stops answering.
pub async fn ping(db: &Db, limit: Duration) -> Result<(), String> {
    let response = timeout(limit, db.query("RETURN 1"))
        .await
        .map_err(|_| format!("timed out after {}ms", limit.as_millis()))?
        .map_err(|err| err.to_string())?;
    response.check().map_err(|err| err.to_string())?;
    Ok(())
}

/// Sign in as root and select the namespace/database.
async fn sign_in(db: &Db, config: &Config) -> Result<(), String> {
    db.signin(Root {
        username: config.surreal_user.clone(),
        password: config.surreal_password.clone(),
    })
    .await
    .map_err(|err| err.to_string())?;

    db.use_ns(config.surreal_namespace.as_str())
        .use_db(config.surreal_database.as_str())
        .await
        .map_err(|err| err.to_string())?;

    Ok(())
}

/// One connect attempt, given up after `ATTEMPT_TIMEOUT` so a SurrealDB that
/// accepts the TCP connection but never answers can't hang the caller.
async fn try_connect_bounded(config: &Config) -> Result<Db, String> {
    timeout(ATTEMPT_TIMEOUT, try_connect(config))
        .await
        .map_err(|_| format!("timed out after {}s", ATTEMPT_TIMEOUT.as_secs()))?
}

async fn try_connect(config: &Config) -> Result<Db, String> {
    let db = Surreal::new::<Http>(config.surreal_endpoint.as_str())
        .await
        .map_err(|err| err.to_string())?;

    sign_in(&db, config).await?;

    ensure_tables(&db).await?;

    Ok(db)
}
