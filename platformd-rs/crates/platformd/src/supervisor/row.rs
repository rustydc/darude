// The durable app_instances row and its SQLite mapping — split out of
// the supervisor module body; see mod.rs for the module map.

#[derive(Debug, Clone)]
pub struct AppInstanceRow {
    pub id: String,
    pub package_id: String,
    pub name: String,
    pub state_path: String,
    pub route_path: String,
    pub status: String,
    pub created_at: i64,
    pub route_host: Option<String>,
    /// Which grain template within the package this instance runs.
    /// Legacy rows backfill to "main" (migration 0010).
    pub grain_id: String,
    /// The release it runs (releases.rs). None only for a row that
    /// predates releases and whose package could not be read at boot.
    pub release_id: Option<String>,
}

impl AppInstanceRow {
    pub(super) fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            package_id: r.get("package_id")?,
            name: r.get("name")?,
            state_path: r.get("state_path")?,
            route_path: r.get("route_path")?,
            status: r.get("status")?,
            created_at: r.get("created_at")?,
            route_host: r.get("route_host")?,
            grain_id: r.get("grain_id")?,
            release_id: r.get("release_id")?,
        })
    }
}
