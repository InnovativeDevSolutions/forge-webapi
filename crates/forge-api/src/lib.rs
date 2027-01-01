//! forge-api — standalone HTTP API for the Forge Arma 3 framework.
//!
//! Serves the Forge game servers outside the Arma process, so session data no
//! longer lives and dies with the game server's Rust extension. All durable
//! state lives in SurrealDB; the API itself is stateless.
//!
//! The `forge-api` program (Docker, or on its own) and Forge Host, which runs
//! the API inside its own process, both use [`Server`].

mod common;
mod config;
mod cors;
mod db;
mod players;
mod routes;
mod tasks;

use std::future::{Future, IntoFuture};
use std::time::Duration;

use axum::{
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use tower_http::trace::TraceLayer;

pub use config::Config;
use db::SharedDb;

/// Shared state handed to every route handler.
#[derive(Clone)]
struct AppState {
    /// SurrealDB client, swapped by the supervisor when the session breaks.
    /// Empty while the database has not been reached yet — the API still
    /// serves /health so the container stays observable, the persistence
    /// routes answer 503, and the supervisor keeps trying to connect.
    pub db: SharedDb,
}

/// Longest a request may take, all of its SurrealDB queries included. Kept
/// under the Arma extension's default HTTP timeout (10 s) so the extension
/// gets a clear 504 instead of timing out itself.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Answer 504 when a handler runs past `REQUEST_TIMEOUT` (for example a
/// SurrealDB query that never returns). A write that was already sent may
/// still land after the 504; the extension's writes replace whole records,
/// so retrying them is safe.
async fn request_timeout(request: Request, next: Next) -> Response {
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(request)).await {
        Ok(response) => response,
        Err(_) => common::err(
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "request timed out after {}s waiting for SurrealDB",
                REQUEST_TIMEOUT.as_secs()
            ),
        )
        .into_response(),
    }
}

/// How long requests that are being handled get to finish on shutdown. Longer
/// than `REQUEST_TIMEOUT`, so a save that already started is never cut off.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The API with its address reserved, ready to [`run`](Server::run).
pub struct Server {
    config: Config,
    listener: tokio::net::TcpListener,
}

impl Server {
    /// Reserves the address, so one that is already in use is reported before
    /// anything else starts.
    pub async fn bind(config: Config) -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind(&config.bind_addr)
            .await
            .map_err(|err| format!("failed to bind {}: {err}", config.bind_addr))?;
        Ok(Self { config, listener })
    }

    /// Connects to SurrealDB and serves requests until `shutdown` completes.
    /// Requests that are being handled then get to finish.
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), String> {
        let Self { config, listener } = self;
        tokio::pin!(shutdown);

        let db = tokio::select! {
            db = connect(&config) => db,
            () = &mut shutdown => return Ok(()),
        };
        let supervisor = db::spawn_supervisor(db.clone(), config.clone());

        tracing::info!("forge-api listening on {}", config.bind_addr);
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let mut serve = axum::serve(listener, router(AppState { db }))
            .with_graceful_shutdown(async {
                let _ = stopping.await;
            })
            .into_future();

        let result = tokio::select! {
            result = &mut serve => result,
            () = &mut shutdown => {
                let _ = stop.send(());
                tokio::time::timeout(SHUTDOWN_TIMEOUT, serve)
                    .await
                    .unwrap_or(Ok(()))
            }
        };
        supervisor.abort();
        result.map_err(|err| format!("server error: {err}"))
    }
}

/// The first connection. Without one the API still starts, and the supervisor
/// keeps trying.
async fn connect(config: &Config) -> SharedDb {
    match db::connect(config).await {
        Ok(db) => {
            tracing::info!(
                "Connected to SurrealDB at {} (namespace '{}', database '{}')",
                config.surreal_endpoint,
                config.surreal_namespace,
                config.surreal_database
            );
            db
        }
        Err(err) => {
            tracing::warn!(
                "Starting without a database connection: {err}. /health reports database=unavailable until a background reconnect succeeds."
            );
            SharedDb::empty(err)
        }
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(routes::health))
        .route(
            "/tasks/completions",
            get(tasks::list_completions).post(tasks::record_completion),
        )
        .route("/tasks/completions/{id}", get(tasks::get_completion))
        // Player data: bank
        .route(
            "/players/{uid}/bank",
            post(players::bank::create_bank)
                .get(players::bank::get_bank)
                .put(players::bank::replace_bank)
                .delete(players::bank::delete_bank),
        )
        // Player data: garage + virtual garage
        .route(
            "/players/{uid}/garage",
            post(players::garage::create_garage)
                .get(players::garage::get_garage)
                .put(players::garage::replace_garage)
                .delete(players::garage::delete_garage),
        )
        .route(
            "/players/{uid}/vgarage",
            post(players::garage::create_vgarage)
                .get(players::garage::get_vgarage)
                .delete(players::garage::delete_vgarage),
        )
        .route(
            "/players/{uid}/vgarage/{category}",
            get(players::garage::get_vgarage_category)
                .post(players::garage::add_vgarage_classnames),
        )
        .route(
            "/players/{uid}/vgarage/{category}/{classname}",
            axum::routing::delete(players::garage::remove_vgarage_classname),
        )
        // Player data: locker + virtual locker
        .route(
            "/players/{uid}/locker",
            post(players::locker::create_locker)
                .get(players::locker::get_locker)
                .put(players::locker::replace_locker)
                .delete(players::locker::delete_locker),
        )
        .route(
            "/players/{uid}/vlocker",
            post(players::locker::create_vlocker)
                .get(players::locker::get_vlocker)
                .delete(players::locker::delete_vlocker),
        )
        .route(
            "/players/{uid}/vlocker/{category}",
            get(players::locker::get_vlocker_category)
                .post(players::locker::add_vlocker_classnames),
        )
        .route(
            "/players/{uid}/vlocker/{category}/{classname}",
            axum::routing::delete(players::locker::remove_vlocker_classname),
        )
        // Player data: phone
        .route(
            "/players/{uid}/phone",
            post(players::phone::init_phone)
                .get(players::phone::get_phone)
                .delete(players::phone::delete_phone),
        )
        .route(
            "/players/{uid}/phone/contacts",
            post(players::phone::add_contact),
        )
        .route(
            "/players/{uid}/phone/contacts/{contactUid}",
            axum::routing::delete(players::phone::remove_contact),
        )
        .route(
            "/players/{uid}/phone/messages",
            get(players::phone::list_messages).post(players::phone::send_message),
        )
        .route(
            "/players/{uid}/phone/messages/{messageId}",
            axum::routing::delete(players::phone::delete_message),
        )
        .route(
            "/players/{uid}/phone/messages/{messageId}/read",
            post(players::phone::mark_message_read),
        )
        .route(
            "/players/{uid}/phone/emails",
            get(players::phone::list_emails).post(players::phone::send_email),
        )
        .route(
            "/players/{uid}/phone/emails/{emailId}/read",
            post(players::phone::mark_email_read),
        )
        .route(
            "/players/{uid}/phone/emails/{emailId}",
            axum::routing::delete(players::phone::delete_email),
        )
        // Player data: actor
        .route(
            "/players/{uid}/actor",
            post(players::actor::create_actor)
                .get(players::actor::get_actor)
                .put(players::actor::replace_actor)
                .delete(players::actor::delete_actor),
        )
        // Player data: orgs
        .route("/orgs", post(players::org::register_org))
        .route(
            "/orgs/{id}",
            get(players::org::get_org)
                .put(players::org::replace_org)
                .delete(players::org::delete_org),
        )
        .route(
            "/orgs/{id}/members",
            get(players::org::list_members).post(players::org::ensure_member),
        )
        .route(
            "/orgs/{id}/members/{uid}",
            axum::routing::delete(players::org::remove_member),
        )
        .route("/orgs/{id}/assets", get(players::org::get_assets))
        .route("/orgs/{id}/fleet", get(players::org::get_fleet))
        .route("/headquarters", get(players::org::list_headquarters))
        .layer(middleware::from_fn(request_timeout))
        .layer(cors::arma_cors_layer())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
