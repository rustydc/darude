// Row types — one per typed table the broker reads from. Direct mirror
// of packages/platformd/src/db.ts.

use rusqlite::Row;

#[derive(Debug, Clone)]
pub struct CapabilityRow {
    pub id: String,
    pub subject_id: String,
    pub object_id: String,
    pub rights_json: String,
    pub parent_id: Option<String>,
    pub logical: Option<String>,
    pub display_tag: Option<String>,
    pub offerer_username: Option<String>,
    /// Powerbox offer label (override / source grain display name).
    /// Read back by the replay-on-Ready path so re-delivery carries the
    /// same label the original offer did. NULL for non-offer grants.
    pub offer_label: Option<String>,
    /// The exported interface this grant vends (the OpaqueCap's type) —
    /// delivery metadata written at offer time, read by the replay so
    /// re-delivery matches the grant even for pinned non-default
    /// offers. NULL = pre-0035 row or non-offer grant; readers fall
    /// back to the source grain's declared `api`.
    pub offer_interface: Option<String>,
    /// Eagerly-fetched recreate key (docs/membrane-completion.md, stage
    /// 3): the bytes the host grain's `restorable.restore()` rebuilds
    /// this cap from, recorded at membrane crossing. Rebuild metadata,
    /// never authorization. NULL = ephemeral (no eager save answered).
    pub restore_key: Option<Vec<u8>>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl CapabilityRow {
    pub fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            subject_id: r.get("subject_id")?,
            object_id: r.get("object_id")?,
            rights_json: r.get("rights_json")?,
            parent_id: r.get("parent_id")?,
            logical: r.get("logical")?,
            display_tag: r.get("display_tag")?,
            offerer_username: r.get("offerer_username")?,
            offer_label: r.get("offer_label")?,
            offer_interface: r.get("offer_interface")?,
            restore_key: r.get("restore_key")?,
            created_at: r.get("created_at")?,
            expires_at: r.get("expires_at")?,
            revoked_at: r.get("revoked_at")?,
        })
    }
}

/// One row of `scheduled_triggers` — a clock-driven trigger fire. See
/// migration 0013 and `Broker`'s schedule methods.
#[derive(Debug, Clone)]
pub struct ScheduledTriggerRow {
    pub id: String,
    pub token: String,
    pub payload: Option<Vec<u8>>,
    pub fire_at: i64,
    pub repeat_ms: Option<i64>,
    pub owner_subject: String,
    pub parent_cap_id: Option<String>,
    pub created_at: i64,
    pub last_fired_at: Option<i64>,
    /// Method to invoke on the token's interface. None = legacy
    /// trigger.v1 `trigger(payload)` fire-and-forget behavior.
    pub method: Option<String>,
}

impl ScheduledTriggerRow {
    pub fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            token: r.get("token")?,
            payload: r.get("payload")?,
            fire_at: r.get("fire_at")?,
            repeat_ms: r.get("repeat_ms")?,
            owner_subject: r.get("owner_subject")?,
            parent_cap_id: r.get("parent_cap_id")?,
            created_at: r.get("created_at")?,
            last_fired_at: r.get("last_fired_at")?,
            method: r.get("method")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditStatus {
    /// The call was recorded *before* being forwarded — the write-ahead
    /// half of a two-phase record (docs/audit.md). An `invoked` with no
    /// matching `ok`/`error` for the same key is a call that is still in
    /// flight, or one lost to a crash mid-forward — the exact case the
    /// old completion-only record could not show.
    Invoked,
    Ok,
    Error,
    Revoked,
}

impl AuditStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditStatus::Invoked => "invoked",
            AuditStatus::Ok => "ok",
            AuditStatus::Error => "error",
            AuditStatus::Revoked => "revoked",
        }
    }
}
