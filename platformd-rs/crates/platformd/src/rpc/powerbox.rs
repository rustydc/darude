// Powerbox — user-mediated cap introduction.
//
// State model
//
//   PowerboxState           (Send + Sync, shared between HTTP and
//                           capnp layers via Arc<Mutex<...>>)
//     pending: HashMap<id → PendingRequest>
//
//   PowerboxImpl            (per-grain capnp server; lives on the
//                           LocalSet, holds Rc state from rpc)
//     subject_id
//     state                 (the shared PowerboxState)
//     broker
//     providers             (LocalSet-only ProvidersRegistry)
//
//   PendingRequest          (one row in the pending map)
//     id              UUID assigned when requestCap is called
//     subject_id      grain that called requestCap
//     interface       dotted iface name (e.g. "wave.v1")
//     reason          human-readable string for the UI
//     created_at      ms since epoch
//     resolver        oneshot::Sender<ResolveOutcome>: filled by
//                     HTTP on resolve/cancel, consumed by the
//                     capnp Promise waiting on the LocalSet
//
// Flow
//
//   1. Grain calls `Powerbox.requestCap(iface, reason)`. PowerboxImpl
//      inserts a PendingRequest, returns a Promise that awaits the
//      paired oneshot::Receiver. The capnp call hangs.
//   2. The chat-app UI (or a CLI client) polls
//      `GET /api/powerbox/pending` to discover pending requests it
//      can see (subject grain owned by the requesting user).
//   3. The UI POSTs `/api/powerbox/resolve/:id { grainId }` with
//      the user's choice. The HTTP handler takes the resolver out
//      of the pending row, fires the oneshot.
//   4. The Promise's future wakes on the LocalSet, looks up the
//      chosen grain's cap from the providers registry, records a
//      broker grant for audit, packages the cap as an OpaqueCap
//      (with inline schema bytes so the receiver can introspect),
//      and resolves the capnp call.

use anyhow::Result;
use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, GrantParams};
use darude_wire::powerbox_capnp::powerbox;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::providers::ProvidersRegistry;

/// What the HTTP layer sends back to the waiting Promise.
#[derive(Debug)]
pub enum ResolveOutcome {
    Resolved { grain_id: String },
    Cancelled { reason: String },
}

pub struct PendingRequest {
    pub id: String,
    pub subject_id: String,
    pub interface: String,
    pub reason: String,
    pub created_at: i64,
    // None once the resolver has been taken (request resolved or
    // cancelled). We keep the row around momentarily so a racing
    // duplicate POST gets a clean "already resolved" response.
    resolver: Option<oneshot::Sender<ResolveOutcome>>,
}

/// Public snapshot shape the HTTP layer returns to clients. Drops
/// the resolver field (not serializable) and exposes the rest.
#[derive(Debug, serde::Serialize)]
pub struct PendingView {
    pub id: String,
    pub subject_id: String,
    pub interface: String,
    pub reason: String,
    pub created_at: i64,
}

#[derive(Clone, Default)]
pub struct PowerboxState {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    pending: HashMap<String, PendingRequest>,
}

impl PowerboxState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a new pending request; returns the receiver the
    /// requestCap Promise should await on. Called from the capnp
    /// layer.
    pub fn add_pending(
        &self,
        subject_id: String,
        interface: String,
        reason: String,
    ) -> (String, oneshot::Receiver<ResolveOutcome>) {
        let id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let req = PendingRequest {
            id: id.clone(),
            subject_id,
            interface,
            reason,
            created_at: now_ms(),
            resolver: Some(tx),
        };
        self.inner.lock().unwrap().pending.insert(id.clone(), req);
        (id, rx)
    }

    /// List pending requests visible to `subject_filter`. None means
    /// "show all" (admin). Some(id) means "only requests from this
    /// grain". The list is sorted oldest-first.
    pub fn list(&self, subject_filter: Option<&str>) -> Vec<PendingView> {
        let g = self.inner.lock().unwrap();
        let mut out: Vec<PendingView> = g
            .pending
            .values()
            .filter(|p| {
                subject_filter
                    .map(|s| p.subject_id == s)
                    .unwrap_or(true)
            })
            .map(|p| PendingView {
                id: p.id.clone(),
                subject_id: p.subject_id.clone(),
                interface: p.interface.clone(),
                reason: p.reason.clone(),
                created_at: p.created_at,
            })
            .collect();
        out.sort_by_key(|p| p.created_at);
        out
    }

    /// Resolve a pending request. Returns Err with a short string
    /// when no such id exists or the resolver was already taken.
    pub fn resolve(&self, id: &str, grain_id: String) -> Result<(), &'static str> {
        let mut g = self.inner.lock().unwrap();
        let entry = g.pending.get_mut(id).ok_or("not found")?;
        let tx = entry.resolver.take().ok_or("already resolved")?;
        let _ = tx.send(ResolveOutcome::Resolved { grain_id });
        // We leave the row in place; the Promise future removes it
        // after handling the outcome (so a duplicate POST gets the
        // "already resolved" branch, not "not found").
        Ok(())
    }

    pub fn cancel(&self, id: &str, reason: String) -> Result<(), &'static str> {
        let mut g = self.inner.lock().unwrap();
        let entry = g.pending.get_mut(id).ok_or("not found")?;
        let tx = entry.resolver.take().ok_or("already resolved")?;
        let _ = tx.send(ResolveOutcome::Cancelled { reason });
        Ok(())
    }

    fn remove(&self, id: &str) {
        self.inner.lock().unwrap().pending.remove(id);
    }
}

/// Per-grain Powerbox capnp impl. Bound to the calling grain's
/// instance_id (so requestCap knows who's asking and HTTP can route
/// pending requests to the right user).
pub struct PowerboxImpl {
    pub subject_id: String,
    pub state: PowerboxState,
    pub broker: Arc<Broker>,
    pub providers: ProvidersRegistry,
}

impl powerbox::Server for PowerboxImpl {
    fn request_cap(
        &mut self,
        params: powerbox::RequestCapParams,
        mut results: powerbox::RequestCapResults,
    ) -> Promise<(), capnp::Error> {
        let iface = pry!(pry!(pry!(params.get()).get_interface_name()).to_str()).to_string();
        let reason = pry!(pry!(pry!(params.get()).get_reason()).to_str()).to_string();

        let (id, rx) = self.state.add_pending(
            self.subject_id.clone(),
            iface.clone(),
            reason,
        );
        tracing::info!(
            subject = %self.subject_id, iface = %iface, request = %id,
            "powerbox: pending request created"
        );

        let providers = self.providers.clone();
        let broker = self.broker.clone();
        let subject = self.subject_id.clone();
        let state = self.state.clone();

        Promise::from_future(async move {
            let outcome = match rx.await {
                Ok(o) => o,
                Err(_) => ResolveOutcome::Cancelled {
                    reason: "powerbox state dropped".into(),
                },
            };
            state.remove(&id);
            match outcome {
                ResolveOutcome::Cancelled { reason } => {
                    Err(capnp::Error::failed(format!("powerbox cancelled: {reason}")))
                }
                ResolveOutcome::Resolved { grain_id } => {
                    let cap_hook = providers.get(&grain_id, &iface).ok_or_else(|| {
                        capnp::Error::failed(format!(
                            "grain {grain_id} doesn't provide {iface}"
                        ))
                    })?;
                    // Record a broker grant so the call shows up in
                    // audit + can be revoked by the user later.
                    broker
                        .grant_capability(&GrantParams {
                            subject_id: subject.clone(),
                            object_id: grain_id.clone(),
                            interface: iface.clone(),
                            rights: vec![],
                            parent_id: None,
                            logical: None,
                            display_tag: Some(format!("powerbox:{grain_id}")),
                        })
                        .map_err(|e| capnp::Error::failed(e.to_string()))?;

                    // Build the OpaqueCap response.
                    let (type_id, schema_bytes) =
                        darude_wire::schema_for_interface(&iface).ok_or_else(|| {
                            capnp::Error::failed(format!(
                                "powerbox: no schema known for interface {iface}"
                            ))
                        })?;
                    let mut oc = results.get().init_cap();
                    oc.set_interface_id(type_id);
                    oc.set_label(&grain_id);
                    oc.set_schema(schema_bytes);
                    oc.reborrow().init_cap().set_as_capability(cap_hook);
                    Ok(())
                }
            }
        })
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn add_pending_then_resolve_fires_oneshot() {
        let state = PowerboxState::new();
        let (id, rx) = state.add_pending(
            "subj".into(),
            "wave.v1".into(),
            "draft a reply".into(),
        );
        // Visible in the list, scoped by subject.
        let listed = state.list(Some("subj"));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].interface, "wave.v1");
        // Other subjects don't see it.
        assert_eq!(state.list(Some("other")).len(), 0);
        // Resolve fires the oneshot.
        state.resolve(&id, "grain-xyz".into()).unwrap();
        let outcome = rx.await.unwrap();
        match outcome {
            ResolveOutcome::Resolved { grain_id } => assert_eq!(grain_id, "grain-xyz"),
            _ => panic!("expected Resolved"),
        }
    }

    #[tokio::test]
    async fn cancel_fires_oneshot_with_reason() {
        let state = PowerboxState::new();
        let (id, rx) = state.add_pending(
            "subj".into(),
            "wave.v1".into(),
            "draft a reply".into(),
        );
        state.cancel(&id, "user dismissed".into()).unwrap();
        match rx.await.unwrap() {
            ResolveOutcome::Cancelled { reason } => assert_eq!(reason, "user dismissed"),
            _ => panic!("expected Cancelled"),
        }
    }

    #[tokio::test]
    async fn double_resolve_returns_already_resolved() {
        let state = PowerboxState::new();
        let (id, _rx) = state.add_pending("s".into(), "i".into(), "r".into());
        state.resolve(&id, "g".into()).unwrap();
        let second = state.resolve(&id, "g2".into());
        assert_eq!(second.err(), Some("already resolved"));
    }

    #[test]
    fn unknown_id_returns_not_found() {
        let state = PowerboxState::new();
        assert_eq!(state.resolve("nope", "g".into()).err(), Some("not found"));
        assert_eq!(state.cancel("nope", "x".into()).err(), Some("not found"));
    }

    /// End-to-end: a fake grain calls Powerbox.requestCap, the
    /// pending request appears in the state, we resolve it with a
    /// chosen grain id, and the original capnp call completes with
    /// an OpaqueCap pointing at the provider.
    #[test]
    fn request_cap_round_trips_via_resolve() {
        use capnp::capability::FromClientHook;
        use capnp_rpc::new_client;
        use darude_broker::{Db, GrantParams};
        use darude_wire::powerbox_capnp::powerbox as powerbox_iface;
        use tokio::task::LocalSet;

        // We need a stand-in provider cap that the providers registry
        // can vend. Any capnp Server works — we use a Powerbox impl
        // as a "wave provider" stub. The test never calls methods
        // on it, just checks that it round-trips inside OpaqueCap.
        struct StubProvider;
        impl powerbox_iface::Server for StubProvider {
            fn request_cap(
                &mut self,
                _: powerbox_iface::RequestCapParams,
                _: powerbox_iface::RequestCapResults,
            ) -> Promise<(), capnp::Error> {
                Promise::err(capnp::Error::failed("stub provider".into()))
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            // Broker + DB with object rows so grant_capability's FK
            // bookkeeping doesn't complain.
            let db = Db::memory().unwrap();
            db.with(|c| {
                for id in ["chat-app", "wave-prov"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            // Providers registry with our stub registered as wave.v1
            // under "wave-prov" — exactly what the bootstrap layer
            // does when a real wave grain handshakes.
            let providers = ProvidersRegistry::new();
            let stub: powerbox_iface::Client = new_client(StubProvider);
            providers.register("wave-prov", "wave.v1", stub.into_client_hook());

            // PowerboxImpl bound to the chat app subject.
            let state = PowerboxState::new();
            let impl_obj = PowerboxImpl {
                subject_id: "chat-app".into(),
                state: state.clone(),
                broker: broker.clone(),
                providers: providers.clone(),
            };
            let pb_client: powerbox_iface::Client = new_client(impl_obj);

            // Issue the requestCap call. The server method only runs
            // when the Promise is polled, so we spawn it on the
            // LocalSet — that way the pending entry materializes
            // while we wait to resolve it.
            let mut req = pb_client.request_cap_request();
            req.get().set_interface_name("wave.v1");
            req.get().set_reason("for the test");
            let resp_handle = tokio::task::spawn_local(req.send().promise);

            for _ in 0..50 {
                tokio::task::yield_now().await;
                if !state.list(Some("chat-app")).is_empty() {
                    break;
                }
            }
            let pending = state.list(Some("chat-app"));
            assert_eq!(pending.len(), 1);
            let req_id = pending[0].id.clone();
            assert_eq!(pending[0].interface, "wave.v1");
            assert_eq!(pending[0].reason, "for the test");

            // Simulate the HTTP layer: user picks "wave-prov".
            state.resolve(&req_id, "wave-prov".into()).unwrap();

            // The capnp call should now complete with an OpaqueCap.
            let resp = resp_handle
                .await
                .expect("task")
                .expect("requestCap should succeed");
            let resp_reader = resp.get().unwrap().get_cap().unwrap();
            let iface_id = resp_reader.get_interface_id();
            let label = resp_reader.get_label().unwrap().to_string().unwrap();
            let schema = resp_reader.get_schema().unwrap();
            assert_eq!(label, "wave-prov");
            // Interface id matches wave.v1's compile-time TYPE_ID.
            use capnp::traits::HasTypeId;
            assert_eq!(
                iface_id,
                <darude_wire::wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID
            );
            // Schema bytes are non-empty (it's WAVE_V1_SCHEMA).
            assert!(!schema.is_empty(), "schema bytes should be inlined");
            assert_eq!(schema.as_ref(), darude_wire::WAVE_V1_SCHEMA);

            // And the broker recorded an audit-grant row for the
            // introduction (subject=chat-app, object=wave-prov).
            let caps = broker.list_capabilities_for_subject("chat-app").unwrap();
            let powerbox_grants: Vec<_> = caps
                .iter()
                .filter(|c| c.interface == "wave.v1" && c.object_id == "wave-prov")
                .collect();
            assert_eq!(powerbox_grants.len(), 1);
            assert_eq!(
                powerbox_grants[0].display_tag.as_deref(),
                Some("powerbox:wave-prov")
            );
        });
    }
}
