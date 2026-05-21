// Shared state held across all request handlers.
//
// Cheap to clone (Arc inside). Carries the database handle, the broker,
// and platform-wide configuration. As the rewrite progresses this also
// gets the supervisor, the routing table, and the cap-socket server.

use anyhow::Result;
use darude_broker::{Broker, Db};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState(pub Arc<AppStateInner>);

pub struct AppStateInner {
    pub db: Db,
    pub broker: Arc<Broker>,
    /// Snapshot of supervisor state — axum reads this, the supervisor
    /// writes it. Bridges the Send / LocalSet boundary.
    pub snapshot: crate::snapshot::SupervisorSnapshot,
    pub data_dir: PathBuf,
    pub workspace_root: PathBuf,
    /// Server-side random salt used to derive per-instance opaque user
    /// IDs (see users::compute_app_user_id). Persisted in the data dir
    /// so per-instance IDs are stable across restarts.
    pub server_salt: String,
    /// Host:port the shell answers on (e.g. "localhost:7777"). For
    /// dev that's the literal listener; for production it's the
    /// public hostname behind whatever reverse proxy.
    pub public_host: String,
    pub public_scheme: String,
    pub trust_proxy: bool,
}

impl AppState {
    pub fn new(inner: AppStateInner) -> Self {
        Self(Arc::new(inner))
    }
}

impl std::ops::Deref for AppState {
    type Target = AppStateInner;
    fn deref(&self) -> &AppStateInner {
        &self.0
    }
}

/// Read or create the server salt file under the data dir. Mirrors the
/// TS behavior which keeps a `salt.txt` for the same reason.
pub fn load_or_create_salt(data_dir: &std::path::Path) -> Result<String> {
    use rand::RngCore;
    let p = data_dir.join("salt.txt");
    if p.exists() {
        let s = std::fs::read_to_string(&p)?;
        return Ok(s.trim().to_string());
    }
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    let s = hex::encode(buf);
    std::fs::write(&p, &s)?;
    Ok(s)
}
