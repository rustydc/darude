// Row types — one per typed table the broker reads from. Direct mirror
// of packages/platformd/src/db.ts.

use rusqlite::Row;

#[derive(Debug, Clone)]
pub struct CapabilityRow {
    pub id: String,
    pub subject_id: String,
    pub object_id: String,
    pub interface: String,
    pub rights_json: String,
    pub parent_id: Option<String>,
    pub logical: Option<String>,
    pub display_tag: Option<String>,
    pub offerer_username: Option<String>,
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
            interface: r.get("interface")?,
            rights_json: r.get("rights_json")?,
            parent_id: r.get("parent_id")?,
            logical: r.get("logical")?,
            display_tag: r.get("display_tag")?,
            offerer_username: r.get("offerer_username")?,
            created_at: r.get("created_at")?,
            expires_at: r.get("expires_at")?,
            revoked_at: r.get("revoked_at")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditStatus {
    Ok,
    Error,
    Revoked,
}

impl AuditStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditStatus::Ok => "ok",
            AuditStatus::Error => "error",
            AuditStatus::Revoked => "revoked",
        }
    }
}
