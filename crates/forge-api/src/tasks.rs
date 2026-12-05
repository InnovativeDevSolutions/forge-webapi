//! Task completion log: one record each time a task ends on a game server.
//!
//! Live task state stays on the game server (a running contract is mostly
//! Arma world state — spawned units, objectives — that only exists there).
//! What the API keeps is the history: when a task ends, the server posts the
//! outcome, who took part, what was paid out, and which server/mission it
//! ran on. Records are append-only.
//!
//! Table `task_completion`, looked up by the business key `completionId`.
//!
//! Routes:
//! - `POST /tasks/completions` — record a completion (201, the stored record).
//! - `GET /tasks/completions` — newest first; optional `?orgId=`, `?taskId=`,
//!   `?outcome=` filters and `?limit=` (default 50, max 500).
//! - `GET /tasks/completions/{id}` — one record by `completionId`.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::common::{db_or_503, err, now_unix, select_all, select_by_field, ApiResult};
use crate::players::create_record;
use crate::AppState;

/// SurrealDB table for task completion records.
pub const COMPLETION_TABLE: &str = "task_completion";

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;

/// How a task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
    Succeeded,
    Failed,
    Aborted,
}

impl TaskOutcome {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "aborted" => Some(Self::Aborted),
            _ => None,
        }
    }

    pub fn all() -> [&'static str; 3] {
        ["succeeded", "failed", "aborted"]
    }
}

/// A player who took part in the task.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskParticipant {
    pub uid: String,
    #[serde(default)]
    pub name: String,
}

/// What the task paid out (or, on failure, the reputation it cost).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskPayout {
    /// Org funds awarded. 0 unless the task succeeded.
    pub funds: f64,
    /// Reputation change: the success rating on success, the (negative)
    /// failure rating on failure, 0 when aborted.
    pub reputation: f64,
    pub equipment: Vec<String>,
    pub supplies: Vec<String>,
    pub weapons: Vec<String>,
    pub vehicles: Vec<String>,
    pub special: Vec<String>,
}

/// One task completion, as stored and returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCompletion {
    /// SurrealDB record id — internal only, never part of the API shape.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub id: Option<Value>,
    /// Business key, assigned by the API.
    pub completion_id: String,
    pub task_id: String,
    #[serde(default)]
    pub task_type: String,
    #[serde(default)]
    pub title: String,
    pub outcome: TaskOutcome,
    /// Why the task failed or was aborted; empty on success.
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester_uid: Option<String>,
    #[serde(default)]
    pub participants: Vec<TaskParticipant>,
    #[serde(default)]
    pub payout: TaskPayout,
    /// Whether the org rewards were applied without errors. `None` when the
    /// task did not succeed (no rewards were attempted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward_applied: Option<bool>,
    /// Reward areas that failed to apply, e.g. `"fleet update"`.
    #[serde(default)]
    pub reward_failures: Vec<String>,
    /// Seconds from task start to end; `None` if the task never started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub server_id: String,
    #[serde(default)]
    pub mission_name: String,
    #[serde(default)]
    pub world_name: String,
    /// Unix seconds, set by the API when the record is stored.
    pub completed_at: i64,
}

/// Body for `POST /tasks/completions`: everything except the API-assigned
/// `completionId` and `completedAt`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionBody {
    pub task_id: String,
    #[serde(default)]
    pub task_type: String,
    #[serde(default)]
    pub title: String,
    pub outcome: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub requester_uid: Option<String>,
    #[serde(default)]
    pub participants: Vec<TaskParticipant>,
    #[serde(default)]
    pub payout: TaskPayout,
    #[serde(default)]
    pub reward_applied: Option<bool>,
    #[serde(default)]
    pub reward_failures: Vec<String>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub server_id: String,
    #[serde(default)]
    pub mission_name: String,
    #[serde(default)]
    pub world_name: String,
}

/// Empty strings from the game mean "not set".
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Turn a POST body into a record, validating it. `completed_at` and the
/// sequence number are passed in so this stays a pure function.
fn build_completion(
    body: CompletionBody,
    completed_at: i64,
    sequence: u64,
) -> Result<TaskCompletion, String> {
    let task_id = body.task_id.trim().to_string();
    if task_id.is_empty() {
        return Err("A task id is required.".to_string());
    }
    let outcome = TaskOutcome::parse(body.outcome.trim()).ok_or_else(|| {
        format!(
            "Invalid outcome '{}'. Valid outcomes: {}.",
            body.outcome,
            TaskOutcome::all().join(", ")
        )
    })?;

    // Participants without a UID are noise; duplicates keep the first entry.
    let mut participants: Vec<TaskParticipant> = Vec::new();
    for participant in body.participants {
        let uid = participant.uid.trim().to_string();
        if uid.is_empty() || participants.iter().any(|existing| existing.uid == uid) {
            continue;
        }
        participants.push(TaskParticipant {
            uid,
            name: participant.name.trim().to_string(),
        });
    }

    Ok(TaskCompletion {
        id: None,
        completion_id: format!("{task_id}:{completed_at}:{sequence}"),
        task_id,
        task_type: body.task_type.trim().to_string(),
        title: body.title.trim().to_string(),
        outcome,
        reason: body.reason.trim().to_string(),
        org_id: non_empty(body.org_id),
        requester_uid: non_empty(body.requester_uid),
        participants,
        payout: body.payout,
        reward_applied: if outcome == TaskOutcome::Succeeded {
            body.reward_applied
        } else {
            None
        },
        reward_failures: body.reward_failures,
        duration_seconds: body.duration_seconds.filter(|seconds| *seconds >= 0.0),
        server_id: body.server_id.trim().to_string(),
        mission_name: body.mission_name.trim().to_string(),
        world_name: body.world_name.trim().to_string(),
        completed_at,
    })
}

/// Keeps completion ids unique when one task id ends twice in one second.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// POST /tasks/completions — store one completion record.
pub async fn record_completion(
    State(state): State<AppState>,
    Json(body): Json<CompletionBody>,
) -> ApiResult {
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let completion = build_completion(body, now_unix(), sequence)
        .map_err(|message| err(StatusCode::BAD_REQUEST, message))?;

    let db = db_or_503(&state).await?;
    let stored = create_record(&db, COMPLETION_TABLE, &completion).await?;

    Ok((StatusCode::CREATED, Json(json!(stored))))
}

/// Query filters for `GET /tasks/completions`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionListParams {
    pub org_id: Option<String>,
    pub task_id: Option<String>,
    pub outcome: Option<String>,
    pub limit: Option<usize>,
}

/// Apply the list filters, newest first, capped at the limit.
fn filter_completions(
    mut completions: Vec<TaskCompletion>,
    params: &CompletionListParams,
    outcome: Option<TaskOutcome>,
) -> Vec<TaskCompletion> {
    if let Some(org_id) = &params.org_id {
        completions.retain(|record| record.org_id.as_deref() == Some(org_id.as_str()));
    }
    if let Some(task_id) = &params.task_id {
        completions.retain(|record| &record.task_id == task_id);
    }
    if let Some(outcome) = outcome {
        completions.retain(|record| record.outcome == outcome);
    }
    completions.sort_by(|a, b| {
        b.completed_at
            .cmp(&a.completed_at)
            .then_with(|| b.completion_id.cmp(&a.completion_id))
    });
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    completions.truncate(limit);
    completions
}

/// GET /tasks/completions — list completions, newest first.
pub async fn list_completions(
    State(state): State<AppState>,
    Query(params): Query<CompletionListParams>,
) -> ApiResult {
    let outcome = match &params.outcome {
        Some(value) => Some(TaskOutcome::parse(value).ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                format!(
                    "Invalid outcome '{value}'. Valid outcomes: {}.",
                    TaskOutcome::all().join(", ")
                ),
            )
        })?),
        None => None,
    };

    let db = db_or_503(&state).await?;
    let completions: Vec<TaskCompletion> = match &params.task_id {
        Some(task_id) => select_by_field(&db, COMPLETION_TABLE, "taskId", task_id).await?,
        None => select_all(&db, COMPLETION_TABLE).await?,
    };
    let completions = filter_completions(completions, &params, outcome);

    Ok((StatusCode::OK, Json(json!(completions))))
}

/// GET /tasks/completions/{id} — one completion by `completionId`.
pub async fn get_completion(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let found: Vec<TaskCompletion> =
        select_by_field(&db, COMPLETION_TABLE, "completionId", &id).await?;
    match found.into_iter().next() {
        Some(record) => Ok((StatusCode::OK, Json(json!(record)))),
        None => Err(err(
            StatusCode::NOT_FOUND,
            format!("Task completion '{id}' not found."),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: Value) -> CompletionBody {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn builds_a_success_record() {
        let record = build_completion(
            body(json!({
                "taskId": " attack_001 ",
                "taskType": "attack",
                "outcome": "succeeded",
                "orgId": "default",
                "requesterUid": "",
                "participants": [
                    { "uid": "765", "name": "JSchmidt" },
                    { "uid": "765", "name": "Duplicate" },
                    { "uid": "", "name": "No UID" }
                ],
                "payout": { "funds": 1000, "reputation": 25, "weapons": ["arifle_MX_F"] },
                "rewardApplied": true,
                "durationSeconds": 312.5,
                "serverId": "Forge EU 1"
            })),
            1_700_000_000,
            7,
        )
        .unwrap();

        assert_eq!(record.task_id, "attack_001");
        assert_eq!(record.completion_id, "attack_001:1700000000:7");
        assert_eq!(record.outcome, TaskOutcome::Succeeded);
        assert_eq!(record.org_id.as_deref(), Some("default"));
        assert_eq!(record.requester_uid, None);
        assert_eq!(record.participants.len(), 1);
        assert_eq!(record.participants[0].name, "JSchmidt");
        assert_eq!(record.payout.funds, 1000.0);
        assert_eq!(record.payout.weapons, vec!["arifle_MX_F"]);
        assert_eq!(record.reward_applied, Some(true));
    }

    #[test]
    fn failed_tasks_carry_no_reward_flag() {
        let record = build_completion(
            body(json!({
                "taskId": "defend_1",
                "outcome": "failed",
                "reason": "Defend fail conditions met.",
                "payout": { "reputation": -10 },
                "rewardApplied": true
            })),
            1,
            0,
        )
        .unwrap();
        assert_eq!(record.outcome, TaskOutcome::Failed);
        assert_eq!(record.reward_applied, None);
        assert_eq!(record.payout.reputation, -10.0);
    }

    #[test]
    fn rejects_missing_task_id_and_bad_outcome() {
        assert!(
            build_completion(body(json!({ "taskId": " ", "outcome": "failed" })), 1, 0).is_err()
        );
        assert!(build_completion(body(json!({ "taskId": "t", "outcome": "won" })), 1, 0).is_err());
    }

    #[test]
    fn list_filters_sorts_and_limits() {
        let make = |task: &str, org: &str, outcome: &str, at: i64| {
            build_completion(
                body(json!({ "taskId": task, "orgId": org, "outcome": outcome })),
                at,
                0,
            )
            .unwrap()
        };
        let records = vec![
            make("a", "org1", "succeeded", 10),
            make("b", "org2", "failed", 30),
            make("c", "org1", "failed", 20),
            make("d", "org1", "succeeded", 40),
        ];

        let params = CompletionListParams {
            org_id: Some("org1".to_string()),
            task_id: None,
            outcome: None,
            limit: Some(2),
        };
        let listed = filter_completions(records.clone(), &params, None);
        let ids: Vec<&str> = listed
            .iter()
            .map(|record| record.task_id.as_str())
            .collect();
        assert_eq!(ids, vec!["d", "c"]);

        let params = CompletionListParams {
            org_id: None,
            task_id: None,
            outcome: None,
            limit: None,
        };
        let failed = filter_completions(records, &params, Some(TaskOutcome::Failed));
        assert_eq!(failed.len(), 2);
    }
}
