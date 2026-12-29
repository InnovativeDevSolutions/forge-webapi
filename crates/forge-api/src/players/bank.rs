//! Bank accounts: load, save and remove whole accounts.
//!
//! Grounded in `lib/services/src/bank.rs` (`BankService`) and
//! `lib/models/src/bank.rs` (`Bank`). Deposits, transfers, PIN checks and
//! charges happen on the game server, which saves the result here.
//!
//! The record is the original's `Bank`: `uid`, `name`, `bank`, `cash`,
//! `earnings`, `pin` (a four-digit number, 1000–9999), `transactions`.
//! Money is `f64`, exactly as the original stores it; the bank service
//! does not round balances.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    create_record, db_or_503, delete_by_field, err, load_by_field, to_content,
    update_record_content, ApiResult,
};
use crate::AppState;

/// SurrealDB table for player bank accounts.
pub const BANK_TABLE: &str = "player_bank";

/// A bank account — the original's `Bank` (`lib/models/src/bank.rs`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bank {
    /// SurrealDB record id — internal only, never part of the API shape.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub id: Option<Value>,
    pub uid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bank: f64,
    #[serde(default)]
    pub cash: f64,
    #[serde(default)]
    pub earnings: f64,
    #[serde(default)]
    pub pin: u64,
    #[serde(default)]
    pub transactions: Vec<String>,
}

impl Bank {
    /// Validation from `Bank::validate` (`lib/models/src/bank.rs`) with
    /// the original's `BankValidationError` wording
    /// (`lib/shared/src/validation.rs`).
    pub fn validate(&self) -> Result<(), String> {
        if self.uid.trim().is_empty() {
            return Err("UID cannot be empty".to_string());
        }
        if self.name.trim().is_empty() {
            return Err("Name cannot be empty".to_string());
        }
        if self.bank < 0.0 {
            return Err("Bank balance cannot be negative".to_string());
        }
        if self.cash < 0.0 {
            return Err("Cash cannot be negative".to_string());
        }
        if !(1000..=9999).contains(&self.pin) {
            return Err(format!(
                "Invalid PIN format '{}' - must be a 4-digit number",
                self.pin
            ));
        }
        Ok(())
    }
}

/// Body for `POST /players/{uid}/bank` — create an account. The original's
/// `Bank::new` starts every balance at zero.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBankBody {
    pub name: String,
    pub pin: u64,
}

async fn load_bank(db: &super::Db, uid: &str) -> Result<Bank, (StatusCode, Json<Value>)> {
    load_by_field(db, BANK_TABLE, "uid", uid, "Bank account").await
}

async fn save_bank(db: &super::Db, bank: &Bank) -> Result<Bank, (StatusCode, Json<Value>)> {
    let content = to_content(bank)?;
    update_record_content(db, BANK_TABLE, "uid", &bank.uid, content).await
}

/// POST /players/{uid}/bank — create a bank account (original
/// `BankService::create`). 409 when the account already exists.
pub async fn create_bank(
    State(state): State<AppState>,
    Path(uid): Path<String>,
    Json(body): Json<CreateBankBody>,
) -> ApiResult {
    let uid = uid.trim().to_string();
    if uid.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "UID cannot be empty"));
    }
    let bank = Bank {
        id: None,
        uid: uid.clone(),
        name: body.name,
        bank: 0.0,
        cash: 0.0,
        earnings: 0.0,
        pin: body.pin,
        transactions: Vec::new(),
    };
    bank.validate().map_err(|error| {
        err(
            StatusCode::BAD_REQUEST,
            format!("Validation failed: {error}"),
        )
    })?;

    let db = db_or_503(&state).await?;
    let existing: Vec<Bank> = super::select_by_field(&db, BANK_TABLE, "uid", &uid).await?;
    if !existing.is_empty() {
        return Err(err(
            StatusCode::CONFLICT,
            format!("Bank with uid '{uid}' already exists"),
        ));
    }
    let created = create_record(&db, BANK_TABLE, &bank).await?;
    Ok((StatusCode::CREATED, Json(json!(created))))
}

/// GET /players/{uid}/bank — one account (original `BankService::get_bank`).
/// 404 when the player has no account; the bridge creates accounts on
/// player join (there is no auto-create on read in the original).
pub async fn get_bank(State(state): State<AppState>, Path(uid): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let bank = load_bank(&db, &uid).await?;
    Ok((StatusCode::OK, Json(json!(bank))))
}

/// PUT /players/{uid}/bank — replace the whole account (original
/// `BankHotStateService` save: the hot state persists a whole `Bank`
/// record, balances and transaction log included). Creates the account
/// when it does not exist yet, so the hot-state save path never 404s.
/// The `uid` in the body must match the path.
pub async fn replace_bank(
    State(state): State<AppState>,
    Path(uid): Path<String>,
    Json(body): Json<Bank>,
) -> ApiResult {
    let uid = uid.trim().to_string();
    if uid.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "UID cannot be empty"));
    }
    if body.uid.trim() != uid {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "Bank UID '{}' does not match the path UID '{uid}'.",
                body.uid
            ),
        ));
    }
    body.validate().map_err(|error| {
        err(
            StatusCode::BAD_REQUEST,
            format!("Validation failed: {error}"),
        )
    })?;

    let db = db_or_503(&state).await?;
    let existing: Vec<Bank> = super::select_by_field(&db, BANK_TABLE, "uid", &uid).await?;
    if existing.is_empty() {
        let created = create_record(&db, BANK_TABLE, &body).await?;
        return Ok((StatusCode::OK, Json(json!(created))));
    }
    let saved = save_bank(&db, &body).await?;
    Ok((StatusCode::OK, Json(json!(saved))))
}

/// DELETE /players/{uid}/bank — remove an account (original
/// `BankService::delete`). 404 when the player has no account.
pub async fn delete_bank(State(state): State<AppState>, Path(uid): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    if !delete_by_field(&db, BANK_TABLE, "uid", &uid).await? {
        return Err(err(
            StatusCode::NOT_FOUND,
            format!("Bank with uid '{uid}' not found."),
        ));
    }
    Ok((StatusCode::OK, Json(json!({ "deleted": true }))))
}
