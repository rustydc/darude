// Live-update spine for the shell: a broadcast bus that every
// state-mutating subsystem pokes, and the SSE endpoint that fans it
// out to browsers.
//
// Events are LEVEL-triggered names, not payload deltas — a subscriber
// that hears "instances changed" recomputes the same JSON the REST
// endpoint serves (per-user filtering included), so a lossy or lagged
// channel can never desynchronize a client; the worst case is one
// redundant recompute. That's also why bursts are safe to coalesce.
//
// SSE over websockets, deliberately: the shell only needs
// server→client push, EventSource reconnects itself, the session
// cookie authenticates the stream like any other request, and the log
// events reuse the exact offset/reset contract of the polled endpoint
// (grain_log.rs) — either transport can drive the same UI, and the
// REST endpoints stay as the curl-able/fallback surface.
//
// Producers wired into the bus:
//   - SupervisorSnapshot mutations (status transitions, renames,
//     create/delete)                          → Instances
//   - GrainLog writes (stdout/stderr + markers) → Log(instance_id)
//   - app install/upload                        → Apps
//   - broker Mint/Sever/Audit (main.rs hook)    → Membrane

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tokio::sync::broadcast;

use crate::reqctx::{err, instances_payload, require_instance_manager, session_user};
use crate::state::AppState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusEvent {
    /// Grain runtime state moved (status transition, rename, create,
    /// delete) — the /api/instances view is stale.
    Instances,
    /// The installed-package catalog changed.
    Apps,
    /// A grain appended to its log file.
    Log(String),
    /// The membrane moved: a capability was minted or severed, or an
    /// audit row landed.
    Membrane,
    /// Shelf presentation state changed (pin/label/hide/reorder, or a
    /// factory spawn added an entry) — the /api/shelf view is stale.
    Shelf,
    /// The powerbox consent queue moved (a grain filed a request, or a
    /// decision landed) — the /api/powerbox/requests view is stale.
    Powerbox,
    /// The egress domain ledger moved (new domain, pending prompt,
    /// approve/block, mode flip) — the egress views are stale.
    Egress,
    /// A volume was created/renamed/deleted or its shares moved — the
    /// /api/volumes view is stale.
    Volume,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<BusEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        // Capacity absorbs bursts (start_all's transitions, a chatty
        // grain's log); a receiver that still lags sees Lagged and
        // resyncs everything — see the level-triggered note above.
        Self { tx: broadcast::channel(256).0 }
    }
    /// Fire-and-forget; no subscribers (headless boots, tests) is fine.
    pub fn send(&self, ev: BusEvent) {
        let _ = self.tx.send(ev);
    }
    pub fn subscribe(&self) -> broadcast::Receiver<BusEvent> {
        self.tx.subscribe()
    }
}

/// How long to sit on the first bus event before emitting, so bursts
/// (a boot's log lines, start_all, an agent's audit chatter) coalesce
/// into one recompute per event kind.
const COALESCE: Duration = Duration::from_millis(100);

#[derive(Deserialize)]
pub struct EventsQuery {
    /// Also follow this grain's log on the stream (owner-or-admin,
    /// same gate as the REST log endpoint).
    log: Option<String>,
}

/// GET /api/events — the shell's live stream.
///
/// Emits named SSE events:
///   instances — full per-user /api/instances payload (initial + on change)
///   log       — { data, next, size, reset } chunks for ?log=<id>
///               (initial tail has reset:true, as does every
///                EventSource reconnect — the client replaces its buffer)
///   apps      — catalog changed; client refetches /api/apps
///   membrane  — caps/audit moved; client refreshes the open tab
pub async fn route_api_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<EventsQuery>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Some(id) = &query.log {
        if let Err(resp) = require_instance_manager(&state, &headers, id) {
            return resp;
        }
        let exists = state.db.with(|c| {
            c.query_row(
                "SELECT 1 FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                rusqlite::params![id],
                |_| Ok(()),
            )
            .is_ok()
        });
        if !exists {
            return err(StatusCode::NOT_FOUND, "no such instance");
        }
    }

    let conn = SseConn {
        rx: state.events.subscribe(),
        state,
        user,
        log: query.log,
        log_next: None,
        queue: VecDeque::new(),
        init: true,
    };
    Sse::new(futures::stream::unfold(conn, drive))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

struct SseConn {
    state: AppState,
    user: crate::users::UserRow,
    rx: broadcast::Receiver<BusEvent>,
    /// Grain whose log this stream follows, if any.
    log: Option<String>,
    /// Log read cursor; None = first read (send the tail, reset:true).
    log_next: Option<u64>,
    /// Events built but not yet yielded (one coalesce round can
    /// produce several kinds).
    queue: VecDeque<Event>,
    init: bool,
}

#[derive(Default)]
struct Dirty {
    instances: bool,
    apps: bool,
    membrane: bool,
    shelf: bool,
    powerbox: bool,
    egress: bool,
    volume: bool,
    log: bool,
}

impl Dirty {
    fn mark(&mut self, ev: BusEvent, log_target: Option<&str>) {
        match ev {
            BusEvent::Instances => self.instances = true,
            BusEvent::Apps => self.apps = true,
            BusEvent::Membrane => self.membrane = true,
            BusEvent::Shelf => self.shelf = true,
            BusEvent::Powerbox => self.powerbox = true,
            BusEvent::Egress => self.egress = true,
            BusEvent::Volume => self.volume = true,
            BusEvent::Log(id) => {
                if log_target == Some(id.as_str()) {
                    self.log = true;
                }
            }
        }
    }
    fn all(&mut self) {
        self.instances = true;
        self.apps = true;
        self.membrane = true;
        self.shelf = true;
        self.powerbox = true;
        self.egress = true;
        self.volume = true;
        self.log = true;
    }
}

impl SseConn {
    fn push_instances(&mut self) {
        let rows = instances_payload(&self.state, &self.user);
        if let Ok(ev) = Event::default().event("instances").json_data(&rows) {
            self.queue.push_back(ev);
        }
    }

    async fn push_log(&mut self) {
        let Some(id) = self.log.clone() else { return };
        let chunk = crate::grain_log::read_log_chunk(&self.state, &id, self.log_next).await;
        // First send — and every reconnect, which restarts the stream
        // from init — replaces the client's buffer rather than
        // appending to whatever it had.
        let reset = chunk.reset || self.log_next.is_none();
        if reset || !chunk.data.is_empty() {
            if let Ok(ev) = Event::default().event("log").json_data(serde_json::json!({
                "data": chunk.data,
                "next": chunk.next,
                "size": chunk.size,
                "reset": reset,
            })) {
                self.queue.push_back(ev);
            }
        }
        self.log_next = Some(chunk.next);
    }
}

/// The stream state machine: drain the queue, else wait for bus
/// activity, coalesce the burst, rebuild whatever went dirty.
async fn drive(mut c: SseConn) -> Option<(Result<Event, Infallible>, SseConn)> {
    loop {
        if let Some(ev) = c.queue.pop_front() {
            return Some((Ok(ev), c));
        }
        if c.init {
            c.init = false;
            c.push_instances();
            c.push_log().await;
            continue;
        }
        let mut dirty = Dirty::default();
        match c.rx.recv().await {
            Ok(ev) => dirty.mark(ev, c.log.as_deref()),
            Err(broadcast::error::RecvError::Lagged(_)) => dirty.all(),
            Err(broadcast::error::RecvError::Closed) => return None,
        }
        tokio::time::sleep(COALESCE).await;
        loop {
            match c.rx.try_recv() {
                Ok(ev) => dirty.mark(ev, c.log.as_deref()),
                Err(broadcast::error::TryRecvError::Lagged(_)) => dirty.all(),
                Err(_) => break,
            }
        }
        if dirty.instances {
            c.push_instances();
        }
        if dirty.apps {
            c.queue.push_back(Event::default().event("apps").data("{}"));
        }
        if dirty.membrane {
            c.queue.push_back(Event::default().event("membrane").data("{}"));
        }
        if dirty.shelf {
            c.queue.push_back(Event::default().event("shelf").data("{}"));
        }
        if dirty.powerbox {
            c.queue.push_back(Event::default().event("powerbox").data("{}"));
        }
        if dirty.egress {
            c.queue.push_back(Event::default().event("egress").data("{}"));
        }
        if dirty.volume {
            c.queue.push_back(Event::default().event("volume").data("{}"));
        }
        if dirty.log {
            c.push_log().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bus_fans_out_and_dirty_scopes_log_events() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.send(BusEvent::Instances);
        bus.send(BusEvent::Log("a".into()));
        assert_eq!(rx.recv().await.unwrap(), BusEvent::Instances);
        assert_eq!(rx.recv().await.unwrap(), BusEvent::Log("a".into()));

        let mut d = Dirty::default();
        d.mark(BusEvent::Log("other".into()), Some("mine"));
        assert!(!d.log, "foreign grain's log event must not mark this stream");
        d.mark(BusEvent::Log("mine".into()), Some("mine"));
        assert!(d.log);
        d.mark(BusEvent::Membrane, None);
        assert!(d.membrane && !d.instances && !d.apps);
    }
}
