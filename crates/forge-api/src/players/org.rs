//! Organizations: registration, membership, assets and fleet.
//!
//! Grounded in `lib/services/src/org.rs` (`OrgService` +
//! `OrgHotStateService`) and `lib/models/src/org.rs` (`Org`,
//! `HotOrgRecord`, `CreditLineSummary`, `OrgAssetEntry`,
//! `OrgFleetEntry`, `MemberSummary`, `OrgInviteRecord`, and the
//! `Org*Context` / `Org*Result` types), with the extension commands in
//! `arma/server/extension/src/org.rs`.
//!
//! The API loads and saves org records; the game server owns the rules for
//! invites, treasury and credit, and sends the result. What the API checks:
//!
//! - The org **owner is separate from members**: the owner is its own
//!   role and never a row in the members map. Registering an org does not
//!   add the owner as a member, and ensure-member skips the owner.
//! - Every player starts in the **`default`** organization. Registering
//!   a new org moves the requester out of `default`. The API creates
//!   `default` on first use (owner `"server"`, name `"Default"`).
//! - An org id must be alphanumeric plus underscores, the name at most
//!   100 characters (`Org::validate`). The original also requires the
//!   owner to be a 17-digit Steam ID or `"server"`; the API does **not**
//!   enforce that, so non-Steam callers (tests, bridges) can register
//!   orgs — noted as a deliberate relaxation.
//! - Credit line amounts are rounded to cents (`round_currency`), with a
//!   10% default interest rate (`DEFAULT_CREDIT_LINE_INTEREST_RATE`).
//! - `headquarters` is the org's office and its rooms, left out without one.
//! - `standings` holds the org's standing with each faction (`WEST`,
//!   `EAST`, `GUER`, `CIV`), clamped to -100..=100 on save.
//!
//! JSON uses camelCase (`creditLines`, `pendingInvites`, …), matching
//! the rest of this API; the original's `orgID` serializes here as
//! `orgId`.

use std::collections::HashMap;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    create_record, db_err, db_or_503, delete_by_field, err, load_by_field, round_currency,
    select_by_field, to_content, update_record_content, ApiResult,
};
use crate::AppState;

/// SurrealDB table for organizations (the original's hot org record).
pub const ORG_TABLE: &str = "org";

/// The default organization every player starts in.
pub const DEFAULT_ORG_ID: &str = "default";

/// Default credit-line interest rate — the original's
/// `DEFAULT_CREDIT_LINE_INTEREST_RATE`.
pub const DEFAULT_CREDIT_LINE_INTEREST_RATE: f64 = 0.10;

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// One member's credit line — the original's `CreditLineSummary`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditLineSummary {
    pub uid: String,
    pub name: String,
    #[serde(default)]
    pub approved_amount: f64,
    #[serde(default)]
    pub available_amount: f64,
    #[serde(default)]
    pub outstanding_principal: f64,
    #[serde(default = "default_credit_line_interest_rate")]
    pub interest_rate: f64,
    #[serde(default)]
    pub amount_due: f64,
}

fn default_credit_line_interest_rate() -> f64 {
    DEFAULT_CREDIT_LINE_INTEREST_RATE
}

impl CreditLineSummary {
    /// The original's `CreditLineSummary::normalize`: round to cents and
    /// default the interest rate.
    fn normalize(&mut self) {
        self.approved_amount = round_currency(self.approved_amount);
        self.available_amount = round_currency(self.available_amount);
        self.outstanding_principal = round_currency(self.outstanding_principal);
        self.amount_due = round_currency(self.amount_due);

        if self.interest_rate <= 0.0 {
            self.interest_rate = DEFAULT_CREDIT_LINE_INTEREST_RATE;
        }
    }
}

/// One org asset entry — the original's `OrgAssetEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrgAssetEntry {
    pub classname: String,
    #[serde(rename = "type")]
    pub asset_type: String,
    pub quantity: i64,
}

/// One org fleet entry — the original's `OrgFleetEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrgFleetEntry {
    pub classname: String,
    pub name: String,
    #[serde(rename = "type")]
    pub fleet_type: String,
    pub status: String,
    pub damage: String,
}

/// One org member — the original's `MemberSummary`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberSummary {
    pub uid: String,
    pub name: String,
}

/// One pending invite — the original's `OrgInviteRecord`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgInviteRecord {
    pub org_id: String,
    pub org_name: String,
    pub inviter_uid: String,
    pub inviter_name: String,
    pub target_uid: String,
    pub target_name: String,
}

/// An organization's office: which building and floor it has, and the rooms
/// bought for it. The game server owns the rules for buying; the API only
/// stores the result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgHeadquarters {
    /// Location id from the game server's `CfgForgeHeadquarters`.
    pub site: String,
    pub floor: i64,
    /// Room id to level.
    #[serde(default)]
    pub upgrades: HashMap<String, i64>,
    /// Fields a newer game server added. Kept as they are, so a new one does
    /// not need an API update first.
    #[serde(flatten)]
    pub other: HashMap<String, Value>,
}

/// An organization — the original's `HotOrgRecord`: the durable core
/// (`Org`: id, owner, name, funds, reputation, credit lines) plus the
/// hot-only collections (assets, fleet, members, pending invites). The
/// API persists the whole record, so the hot/cold split disappears.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgRecord {
    /// SurrealDB record id — internal only, never part of the API shape.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub id: Option<Value>,
    pub org_id: String,
    pub owner: String,
    pub name: String,
    #[serde(default)]
    pub funds: f64,
    #[serde(default)]
    pub reputation: i64,
    /// Standing with each faction (`WEST`, `EAST`, `GUER`, `CIV`), kept
    /// between `-STANDING_LIMIT` and `STANDING_LIMIT`. Missing factions
    /// are neutral (0).
    #[serde(default)]
    pub standings: HashMap<String, i64>,
    #[serde(default)]
    pub credit_lines: HashMap<String, CreditLineSummary>,
    /// Missing for an organization without an office.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headquarters: Option<OrgHeadquarters>,
    #[serde(default)]
    pub assets: HashMap<String, HashMap<String, OrgAssetEntry>>,
    #[serde(default)]
    pub fleet: HashMap<String, OrgFleetEntry>,
    #[serde(default)]
    pub members: HashMap<String, MemberSummary>,
    #[serde(default)]
    pub pending_invites: HashMap<String, OrgInviteRecord>,
}

impl OrgRecord {
    /// Validation from `Org::validate` (`lib/models/src/org.rs`),
    /// minus the 17-digit-owner rule (see the module docs).
    fn validate(&self) -> Result<(), String> {
        if self.org_id.trim().is_empty() {
            return Err("Organization ID cannot be empty".to_string());
        }
        if self.owner.trim().is_empty() {
            return Err("Organization owner cannot be empty".to_string());
        }
        if self.name.trim().is_empty() {
            return Err("Organization name cannot be empty".to_string());
        }
        if self.funds < 0.0 {
            return Err("Organization funds cannot be negative".to_string());
        }
        if self.reputation < 0 {
            return Err("Organization reputation cannot be negative".to_string());
        }
        if !self.org_id.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(format!(
                "Invalid organization ID '{}' - must contain only alphanumeric characters and underscores",
                self.org_id
            ));
        }
        if self.name.len() > 100 || self.name.chars().any(|c| c.is_control()) {
            return Err(format!(
                "Invalid organization name '{}' - cannot exceed 100 characters or contain control characters",
                self.name
            ));
        }
        if let Some(headquarters) = &self.headquarters {
            if headquarters.site.trim().is_empty() {
                return Err("Headquarters location cannot be empty".to_string());
            }
        }
        for (uid, credit_line) in &self.credit_lines {
            let resolved_uid = if credit_line.uid.trim().is_empty() {
                uid
            } else {
                &credit_line.uid
            };
            if credit_line.approved_amount < 0.0
                || credit_line.available_amount < 0.0
                || credit_line.outstanding_principal < 0.0
                || credit_line.amount_due < 0.0
            {
                return Err(format!(
                    "Credit line for '{resolved_uid}' cannot be negative"
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

/// Body for `POST /orgs` — the original's `OrgRegisterContext`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterOrgBody {
    pub org_id: String,
    pub org_name: String,
    pub requester_uid: String,
    #[serde(default)]
    pub existing_org_id: String,
}

/// Body for `POST /orgs/{id}/members` — the original's
/// `OrgEnsureMemberContext`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnsureMemberBody {
    pub member_uid: String,
    #[serde(default)]
    pub member_name: String,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Faction standings run from -100 (hated) to 100 (trusted).
pub const STANDING_LIMIT: i64 = 100;

fn clamp_standings(standings: &mut HashMap<String, i64>) {
    standings.retain(|faction, _| !faction.trim().is_empty());
    for value in standings.values_mut() {
        *value = (*value).clamp(-STANDING_LIMIT, STANDING_LIMIT);
    }
}

async fn load_org(db: &super::Db, org_id: &str) -> Result<OrgRecord, (StatusCode, Json<Value>)> {
    load_by_field(db, ORG_TABLE, "orgId", org_id, "Organization").await
}

async fn save_org(db: &super::Db, org: &OrgRecord) -> Result<OrgRecord, (StatusCode, Json<Value>)> {
    let content = to_content(org)?;
    update_record_content(db, ORG_TABLE, "orgId", &org.org_id, content).await
}

/// Load the default org, creating it when it does not exist yet — the
/// original hydrates it from its cold store; the API's cold store is
/// the same table, so creation here is the equivalent first use.
async fn load_or_create_default_org(
    db: &super::Db,
) -> Result<OrgRecord, (StatusCode, Json<Value>)> {
    let existing: Vec<OrgRecord> = select_by_field(db, ORG_TABLE, "orgId", DEFAULT_ORG_ID).await?;
    if let Some(org) = existing.into_iter().next() {
        return Ok(org);
    }
    let org = OrgRecord {
        id: None,
        org_id: DEFAULT_ORG_ID.to_string(),
        owner: "server".to_string(),
        name: "Default".to_string(),
        funds: 0.0,
        reputation: 0,
        standings: HashMap::new(),
        credit_lines: HashMap::new(),
        headquarters: None,
        assets: HashMap::new(),
        fleet: HashMap::new(),
        members: HashMap::new(),
        pending_invites: HashMap::new(),
    };
    create_record(db, ORG_TABLE, &org).await
}

fn display_name(name: &str) -> String {
    if name.trim().is_empty() {
        "Unknown".to_string()
    } else {
        name.to_string()
    }
}

// ---------------------------------------------------------------------------
// Registration / reads
// ---------------------------------------------------------------------------

/// POST /orgs — register an organization (original
/// `OrgHotStateService::register_org`). The requester becomes the owner
/// — separate from members, so they are not added to the roster; a
/// requester coming from the default org is removed
/// from it. 409 when an org with that id already exists.
pub async fn register_org(
    State(state): State<AppState>,
    Json(body): Json<RegisterOrgBody>,
) -> ApiResult {
    let org_id = body.org_id.trim().to_string();
    let requester_uid = body.requester_uid.trim().to_string();
    if requester_uid.is_empty() || org_id.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "A valid requester and organization ID are required.",
        ));
    }
    if !org_id.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "Invalid organization ID '{org_id}' - must contain only alphanumeric characters and underscores"
            ),
        ));
    }
    if body.org_name.trim().is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Organization name cannot be empty.",
        ));
    }
    if !body.existing_org_id.trim().is_empty()
        && !body.existing_org_id.eq_ignore_ascii_case(DEFAULT_ORG_ID)
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Player already belongs to an organization.",
        ));
    }

    let db = db_or_503(&state).await?;
    let existing: Vec<OrgRecord> = select_by_field(&db, ORG_TABLE, "orgId", &org_id).await?;
    if !existing.is_empty() {
        return Err(err(
            StatusCode::CONFLICT,
            "An organization already exists for this phone number.",
        ));
    }

    let org = OrgRecord {
        id: None,
        org_id: org_id.clone(),
        owner: requester_uid.clone(),
        name: body.org_name.clone(),
        funds: 0.0,
        reputation: 0,
        standings: HashMap::new(),
        credit_lines: HashMap::new(),
        headquarters: None,
        assets: HashMap::new(),
        fleet: HashMap::new(),
        members: HashMap::new(),
        pending_invites: HashMap::new(),
    };
    // The owner is separate from members (Dec 26, 2026): never added to
    // the roster, whether a player or the "server" pseudo-owner.
    org.validate().map_err(|error| {
        err(
            StatusCode::BAD_REQUEST,
            format!("Validation failed: {error}"),
        )
    })?;
    let created = create_record(&db, ORG_TABLE, &org).await?;

    if body.existing_org_id.eq_ignore_ascii_case(DEFAULT_ORG_ID) {
        let mut default_org = load_or_create_default_org(&db).await?;
        if default_org.members.remove(&requester_uid).is_some() {
            save_org(&db, &default_org).await?;
        }
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "org": created,
            "actor_organization": org_id,
            "message": "",
        })),
    ))
}

/// GET /orgs/{id} — one organization (original `get_org`).
pub async fn get_org(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let org = load_org(&db, &id).await?;
    Ok((StatusCode::OK, Json(json!(org))))
}

/// GET /headquarters — every office in use, so the game server can tell
/// which floors are free without loading every organization. A game server
/// also uses this to see whether the API can store offices at all: one that
/// cannot answers 404.
pub async fn list_headquarters(State(state): State<AppState>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let mut response = db
        .query(format!(
            "SELECT orgId, name, headquarters.site AS site, headquarters.floor AS floor \
             FROM {ORG_TABLE} WHERE headquarters.site"
        ))
        .await
        .map_err(|error| db_err("list headquarters", error))?;
    let headquarters: Vec<Value> = response
        .take(0)
        .map_err(|error| db_err("list headquarters", error))?;
    Ok((
        StatusCode::OK,
        Json(json!({ "headquarters": headquarters })),
    ))
}

/// PUT /orgs/{id} — replace the whole organization record (original
/// `OrgHotStateService::save_org`: the hot state persists a whole
/// `HotOrgRecord` — core, credit lines, assets, fleet, members,
/// pending invites). Creates the record when it does not exist yet.
///
/// Replace semantics: the record stored is exactly the body supplied.
/// The extension's partial updates (`update`, `update_assets`,
/// `update_fleet`) read the current record first and PUT the merged
/// whole back, so a collection the caller did not intend to replace
/// survives; only a caller that sends an empty collection clears it.
/// The API's own `add_assets` / `add_fleet_vehicles` stay add-only.
pub async fn replace_org(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut body): Json<OrgRecord>,
) -> ApiResult {
    let id = id.trim().to_string();
    if id.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "Organization ID cannot be empty",
        ));
    }
    if body.org_id.trim() != id {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "Organization ID '{}' does not match the path ID '{id}'.",
                body.org_id
            ),
        ));
    }
    body.funds = round_currency(body.funds);
    clamp_standings(&mut body.standings);
    for credit_line in body.credit_lines.values_mut() {
        credit_line.normalize();
    }
    body.validate().map_err(|error| {
        err(
            StatusCode::BAD_REQUEST,
            format!("Validation failed: {error}"),
        )
    })?;

    let db = db_or_503(&state).await?;
    let existing: Vec<OrgRecord> = select_by_field(&db, ORG_TABLE, "orgId", &id).await?;
    if existing.is_empty() {
        let created = create_record(&db, ORG_TABLE, &body).await?;
        return Ok((StatusCode::OK, Json(json!(created))));
    }
    let saved = save_org(&db, &body).await?;
    Ok((StatusCode::OK, Json(json!(saved))))
}

/// DELETE /orgs/{id} — remove an organization record (original
/// `OrgService::delete_org` / repository `delete`). A plain record
/// delete: the caller moves members first, exactly as the disband
/// flow does — this endpoint does not migrate anyone. 404 when no
/// record exists for the id.
pub async fn delete_org(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let deleted = delete_by_field(&db, ORG_TABLE, "orgId", &id).await?;
    if !deleted {
        return Err(err(
            StatusCode::NOT_FOUND,
            format!("Organization '{id}' not found."),
        ));
    }
    Ok((StatusCode::OK, Json(json!({ "deleted": true }))))
}

// ---------------------------------------------------------------------------
// Members
// ---------------------------------------------------------------------------

/// GET /orgs/{id}/members — the member roster (original
/// `OrgService::get_members`).
pub async fn list_members(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let org = load_org(&db, &id).await?;
    let mut members: Vec<MemberSummary> = org.members.values().cloned().collect();
    members.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.uid.cmp(&b.uid)));
    Ok((StatusCode::OK, Json(json!({ "members": members }))))
}

/// POST /orgs/{id}/members — ensure a player is on the roster
/// (original `ensure_member`). Adds them when missing; refreshes the
/// stored name when it is empty or `"Unknown"` and a real name is now
/// given.
pub async fn ensure_member(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EnsureMemberBody>,
) -> ApiResult {
    let member_uid = body.member_uid.trim().to_string();
    if id.trim().is_empty() || member_uid.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "A valid organization and member UID are required.",
        ));
    }
    let member_name = display_name(&body.member_name);

    let db = db_or_503(&state).await?;
    let mut org = load_org(&db, &id).await?;
    if org.owner == member_uid {
        // The owner is separate from members: never added to the roster.
        return Ok((StatusCode::OK, Json(json!(org))));
    }
    let should_refresh = org
        .members
        .get(&member_uid)
        .map(|member| {
            let existing_name = member.name.trim();
            !member_name.eq_ignore_ascii_case("unknown")
                && (existing_name.is_empty() || existing_name.eq_ignore_ascii_case("unknown"))
        })
        .unwrap_or(false);
    if !org.members.contains_key(&member_uid) || should_refresh {
        org.members.insert(
            member_uid.clone(),
            MemberSummary {
                uid: member_uid,
                name: member_name,
            },
        );
        let saved = save_org(&db, &org).await?;
        Ok((StatusCode::OK, Json(json!(saved))))
    } else {
        Ok((StatusCode::OK, Json(json!(org))))
    }
}

/// DELETE /orgs/{id}/members/{uid} — remove a member from the roster
/// (original `OrgService::remove_member`). 404 when the org or the
/// member does not exist.
pub async fn remove_member(
    State(state): State<AppState>,
    Path((id, member_uid)): Path<(String, String)>,
) -> ApiResult {
    let db = db_or_503(&state).await?;
    let mut org = load_org(&db, &id).await?;
    if org.members.remove(&member_uid).is_none() {
        return Err(err(
            StatusCode::NOT_FOUND,
            format!("Member '{member_uid}' not found in organization."),
        ));
    }
    let saved = save_org(&db, &org).await?;
    Ok((StatusCode::OK, Json(json!(saved))))
}

// ---------------------------------------------------------------------------
// Assets / fleet
// ---------------------------------------------------------------------------

/// GET /orgs/{id}/assets — the org's assets (original
/// `OrgService::get_assets`).
pub async fn get_assets(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let org = load_org(&db, &id).await?;
    Ok((StatusCode::OK, Json(json!({ "assets": org.assets }))))
}

/// GET /orgs/{id}/fleet — the org's fleet (original
/// `OrgService::get_fleet`).
pub async fn get_fleet(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let db = db_or_503(&state).await?;
    let org = load_org(&db, &id).await?;
    Ok((StatusCode::OK, Json(json!({ "fleet": org.fleet }))))
}
