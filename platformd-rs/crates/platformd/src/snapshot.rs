// Read-only snapshot of the supervisor's instance state. The
// supervisor lives on a LocalSet (Rc<InstanceState> is !Send) and
// can't be directly held by axum handlers — they need Send+Sync.
// This module bridges the two worlds: the supervisor pushes a
// SnapshotEntry into a shared Arc<RwLock<HashMap>> whenever an
// instance transitions, and axum reads the same Arc.
//
// Cheap and obvious. Pay for it with a tiny lag between supervisor
// state changes and what /api/instances returns.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::supervisor::InstanceStatus;

#[derive(Debug, Clone)]
pub struct SnapshotEntry {
    pub instance_id: String,
    pub app_id: String,
    pub name: String,
    pub status: InstanceStatus,
    pub route_host: Option<String>,
    pub http_socket: Option<PathBuf>,
    pub owner_id: Option<String>,
    /// Union of the grain's http routes' `require:` rights (manifest).
    /// Empty = no gate. The proxy refuses to forward for a grant carrying
    /// none of these (and no `owner` marker) — see HttpRoute::require.
    pub http_require: Vec<String>,
    /// The grain's declared PWA service-worker script path (manifest
    /// `service_worker:`), served as an anonymous GET by the grain-host
    /// dispatch — browsers send no cookies on SW script fetches, so the
    /// cookie gate would 302 them and registration dies.
    pub service_worker: Option<String>,
}

#[derive(Clone, Default)]
pub struct SupervisorSnapshot {
    inner: Arc<RwLock<HashMap<String, SnapshotEntry>>>,
    /// Live-update bus (events.rs): every mutation below pokes it so
    /// SSE subscribers re-read this mirror the moment it changes.
    /// None in tests and configurations without the event stream.
    bus: Option<crate::events::EventBus>,
}

impl SupervisorSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_bus(bus: crate::events::EventBus) -> Self {
        Self { bus: Some(bus), ..Self::default() }
    }

    pub fn bus(&self) -> Option<&crate::events::EventBus> {
        self.bus.as_ref()
    }

    fn poke(&self) {
        if let Some(b) = &self.bus {
            b.send(crate::events::BusEvent::Instances);
        }
    }

    pub fn upsert(&self, entry: SnapshotEntry) {
        let mut g = self.inner.write().unwrap();
        g.insert(entry.instance_id.clone(), entry);
        drop(g);
        self.poke();
    }

    pub fn remove(&self, instance_id: &str) {
        self.inner.write().unwrap().remove(instance_id);
        self.poke();
    }

    /// Update an entry's display name in place so a rename shows in
    /// /api/instances before the next supervisor push. The DB is the
    /// durable record; this just keeps the read mirror fresh.
    pub fn rename(&self, instance_id: &str, name: &str) {
        if let Some(e) = self.inner.write().unwrap().get_mut(instance_id) {
            e.name = name.to_string();
        }
        self.poke();
    }

    pub fn list(&self) -> Vec<SnapshotEntry> {
        self.inner.read().unwrap().values().cloned().collect()
    }

    pub fn get(&self, instance_id: &str) -> Option<SnapshotEntry> {
        self.inner.read().unwrap().get(instance_id).cloned()
    }

    /// Find the instance whose `route_host` matches; used by the
    /// subdomain HTTP dispatcher.
    pub fn lookup_route_host(&self, host: &str) -> Option<SnapshotEntry> {
        self.inner
            .read()
            .unwrap()
            .values()
            .find(|e| e.route_host.as_deref() == Some(host))
            .cloned()
    }
}

impl InstanceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            InstanceStatus::Stopped => "stopped",
            InstanceStatus::Starting => "starting",
            InstanceStatus::Ready => "ready",
            InstanceStatus::Stopping => "stopping",
        }
    }
}
