//! HTTP routes.

use std::time::Duration;

use axum::{extract::State, Json};
use serde_json::{json, Value};

use crate::{db, AppState};

/// How long `/health` waits for SurrealDB to answer its probe query.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// GET /health — liveness probe.
///
/// Always returns 200 while the server is up, so container healthchecks
/// track the API process itself. The `database` field comes from a real
/// query (`RETURN 1`, capped at 2 s):
/// - `connected`: SurrealDB answered;
/// - `unavailable`: there is no client yet (startup could not connect and
///   the supervisor is still retrying), or the probe failed; `error` then
///   says why.
///
/// Persistence routes answer 503 while there is no client.
pub async fn health(State(state): State<AppState>) -> Json<Value> {
    let probe = match state.db.current() {
        None => Err("not connected".to_string()),
        Some(db) => db::ping(&db, HEALTH_PROBE_TIMEOUT).await,
    };
    Json(match probe {
        Ok(()) => json!({ "status": "ok", "database": "connected" }),
        Err(error) => json!({ "status": "ok", "database": "unavailable", "error": error }),
    })
}
