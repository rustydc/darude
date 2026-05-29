// Rustpad bridge — capnp <-> rustpad-server HTTP/WebSocket.
//
// Runs as a sidecar inside the rustpad grain's sandbox (the
// rustpad grain's start.sh launches rustpad-server + this binary
// + socat). Connects to platformd's cap.sock and registers
// rustpad.v1 in the bootstrap handshake. Translates each capnp
// method into a call against rustpad-server on localhost:3030.
//
// getText is one HTTP GET. appendText opens a short-lived
// WebSocket, walks the initial History broadcast to compute the
// document's current length + revision, sends an Edit op
// (retain + insert), waits for the server's echo, and closes.

use anyhow::{anyhow, Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::connect_to_platform;
use darude_wire::change_listener_capnp::{change_listener, subscription};
use darude_wire::personable_capnp::personable;
use darude_wire::rustpad_v1_capnp::rustpad_v1;
use darude_wire::text_writer_capnp::text_writer;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use operational_transform::OperationSeq;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::rc::Rc;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type WsStream = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

const RUSTPAD_HOST: &str = "127.0.0.1:3030";
/// The grain holds exactly one pad. The patched rustpad frontend
/// hardcodes the document id to "default" (see
/// apps/rustpad/patches/01-darude-single-pad.patch), so the bridge
/// addresses the same id when talking to rustpad-server. The key
/// is grain-internal — never crosses the cap boundary.
const PAD_ID: &str = "default";

#[derive(Debug, Serialize, Deserialize)]
struct UserOperation {
    id: u64,
    operation: OperationSeq,
}

#[derive(Debug, Serialize, Deserialize)]
enum ServerMsg {
    Identity(u64),
    History {
        start: usize,
        operations: Vec<UserOperation>,
    },
    Language(String),
    UserInfo {
        id: u64,
        info: Option<serde_json::Value>,
    },
    UserCursor {
        id: u64,
        data: serde_json::Value,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum ClientMsg {
    Edit {
        revision: usize,
        operation: OperationSeq,
    },
    SetLanguage(String),
    ClientInfo(serde_json::Value),
    CursorData(serde_json::Value),
}

struct RustpadBridge {
    http: reqwest::Client,
}

// RustpadV1 extends Personable; empty default impl is enough until
// withIdentity gets wired to per-cap identity attribution in
// rustpad-server's UserInfo.
impl personable::Server for RustpadBridge {}

impl rustpad_v1::Server for RustpadBridge {
    fn get_text(
        &mut self,
        _params: rustpad_v1::GetTextParams,
        mut results: rustpad_v1::GetTextResults,
    ) -> Promise<(), capnp::Error> {
        let http = self.http.clone();
        Promise::from_future(async move {
            let url = format!("http://{RUSTPAD_HOST}/api/text/{PAD_ID}");
            let started = std::time::Instant::now();
            tracing::info!(url = %url, "rustpad get_text: start");
            let resp = http.get(&url).send().await.map_err(|e| {
                tracing::warn!(url = %url, "rustpad get_text: send failed: {e}");
                capnp::Error::failed(format!("rustpad GET: {e}"))
            })?;
            let status = resp.status();
            let text = resp.text().await.map_err(|e| {
                tracing::warn!(url = %url, "rustpad get_text: body read failed: {e}");
                capnp::Error::failed(format!("rustpad GET body: {e}"))
            })?;
            tracing::info!(
                url = %url, status = %status.as_u16(), len = text.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "rustpad get_text: done"
            );
            results.get().set_text(&text);
            Ok(())
        })
    }

    fn append_text(
        &mut self,
        params: rustpad_v1::AppendTextParams,
        _results: rustpad_v1::AppendTextResults,
    ) -> Promise<(), capnp::Error> {
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        Promise::from_future(async move {
            let started = std::time::Instant::now();
            tracing::info!(len = text.len(), "rustpad append_text: start");
            let r = append_text_via_ws(PAD_ID, &text).await;
            match &r {
                Ok(()) => tracing::info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "rustpad append_text: done"
                ),
                Err(e) => tracing::warn!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "rustpad append_text: failed: {e}"
                ),
            }
            r.map_err(|e| capnp::Error::failed(e.to_string()))
        })
    }

    fn open_writer(
        &mut self,
        _params: rustpad_v1::OpenWriterParams,
        mut results: rustpad_v1::OpenWriterResults,
    ) -> Promise<(), capnp::Error> {
        Promise::from_future(async move {
            tracing::info!("rustpad open_writer: start");
            let writer = WriterImpl::open(PAD_ID).await.map_err(|e| {
                tracing::warn!("rustpad open_writer: failed: {e}");
                capnp::Error::failed(format!("open writer: {e}"))
            })?;
            tracing::info!("rustpad open_writer: ready");
            let cap: text_writer::Client = capnp_rpc::new_client(writer);
            results.get().set_writer(cap);
            Ok(())
        })
    }

    fn listen(
        &mut self,
        params: rustpad_v1::ListenParams,
        mut results: rustpad_v1::ListenResults,
    ) -> Promise<(), capnp::Error> {
        let listener = pry!(pry!(params.get()).get_listener());
        Promise::from_future(async move {
            tracing::info!("rustpad listen: start");
            let sub = ListenSubscription::open(PAD_ID, listener).await.map_err(|e| {
                tracing::warn!("rustpad listen: failed: {e}");
                capnp::Error::failed(format!("listen: {e}"))
            })?;
            tracing::info!("rustpad listen: subscribed");
            let cap: subscription::Client = capnp_rpc::new_client(sub);
            results.get().set_subscription(cap);
            Ok(())
        })
    }
}

/// Upper bound on each WS-read phase. Without a timeout a stalled
/// server silently hangs the bridge, which silently hangs the
/// agent. rustpad-server normally answers within microseconds on
/// localhost loopback; 10s is well over real latencies and trips
/// loudly when something is wrong (wrong pad id, server stuck, etc).
const WS_PHASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Open a one-shot WS to rustpad-server, walk the initial History,
/// send a single Edit op (retain(len) + insert(text)), wait for the
/// broadcast echo, and close.
async fn append_text_via_ws(pad_id: &str, text: &str) -> Result<()> {
    let url = format!("ws://{RUSTPAD_HOST}/api/socket/{pad_id}");
    tracing::debug!(url = %url, "append_text_via_ws: connecting");
    let (ws, _) = tokio::time::timeout(WS_PHASE_TIMEOUT, tokio_tungstenite::connect_async(&url))
        .await
        .map_err(|_| anyhow!("connect ws {url}: timed out after {:?}", WS_PHASE_TIMEOUT))?
        .with_context(|| format!("connect ws {url}"))?;
    let (mut tx, mut rx) = ws.split();
    tracing::debug!("append_text_via_ws: connected, awaiting History");

    // Walk inbound messages until we've seen the initial History.
    // rustpad-server sends Identity first, then History containing
    // every op the doc has. (For a doc with no ops on disk, the
    // server does NOT send History, and this phase times out — which
    // for our "one pad per grain" model probably means the bridge
    // and the browser are on different pad ids.)
    let history_phase = async {
        let mut msgs_seen = 0u32;
        while let Some(msg) = rx.next().await {
            msgs_seen += 1;
            let msg = msg.with_context(|| "ws read")?;
            let Message::Text(s) = msg else {
                tracing::trace!("history phase: skipping non-text frame");
                continue;
            };
            let parsed = match serde_json::from_str::<ServerMsg>(&s) {
                Ok(p) => p,
                Err(e) => {
                    tracing::trace!("history phase: unrecognized frame ({e}): {s}");
                    continue;
                }
            };
            tracing::trace!("history phase: {:?}", &parsed);
            if let ServerMsg::History { start, operations } = parsed {
                let mut composed = OperationSeq::default();
                for u in &operations {
                    composed = composed
                        .compose(&u.operation)
                        .map_err(|e| anyhow!("compose history op: {e}"))?;
                }
                let current_len = composed.target_len() as u64;
                let revision = start + operations.len();
                tracing::debug!(
                    msgs_seen, current_len, revision,
                    "history phase: got History"
                );
                return Ok::<(u64, usize), anyhow::Error>((current_len, revision));
            }
        }
        Err(anyhow!("ws closed after {msgs_seen} frames before sending History"))
    };
    let (current_len, revision) = match tokio::time::timeout(WS_PHASE_TIMEOUT, history_phase).await
    {
        Ok(r) => r?,
        Err(_) => {
            return Err(anyhow!(
                "append_text: timed out after {:?} waiting for History on pad `{pad_id}` \
                 (rustpad-server has no ops for that id — wrong pad id?)",
                WS_PHASE_TIMEOUT
            ));
        }
    };

    // retain(current_len) + insert(text) puts the text at end.
    let mut op = OperationSeq::default();
    op.retain(current_len);
    op.insert(text);
    let edit = ClientMsg::Edit {
        revision,
        operation: op,
    };
    let payload = serde_json::to_string(&edit)?;
    tracing::debug!(revision, "append_text_via_ws: sending Edit");
    tx.send(Message::Text(payload.into()))
        .await
        .with_context(|| "ws send edit")?;

    // Wait for our op to come back in a History broadcast.
    let target_rev = revision + 1;
    let echo_phase = async {
        while let Some(msg) = rx.next().await {
            let msg = msg.with_context(|| "ws read echo")?;
            let Message::Text(s) = msg else { continue };
            let Ok(ServerMsg::History { start, operations }) =
                serde_json::from_str::<ServerMsg>(&s)
            else {
                continue;
            };
            if start + operations.len() >= target_rev {
                tracing::debug!(target_rev, "append_text_via_ws: echo received");
                return Ok::<(), anyhow::Error>(());
            }
        }
        Err(anyhow!("ws closed before echo of revision {target_rev}"))
    };
    match tokio::time::timeout(WS_PHASE_TIMEOUT, echo_phase).await {
        Ok(r) => r?,
        Err(_) => {
            return Err(anyhow!(
                "append_text: timed out after {:?} waiting for echo of rev {target_rev}",
                WS_PHASE_TIMEOUT
            ));
        }
    }
    // Drop the tx/rx half; tungstenite sends a close frame.
    Ok(())
}

// ---------------------------------------------------------------
// Streaming writer: one cap = one persistent WS to rustpad-server.
// Drop the cap (cap-table reference count → 0) and Drop on
// WriterImpl runs, aborting the read task; tungstenite then closes
// the WS on its way out.

struct WriterState {
    /// Current revision applied to our local view (always matches the
    /// server up to the latest broadcast we've received).
    revision: usize,
    /// Current document length in unicode-scalar units, also from
    /// composing the broadcasts we've seen.
    doc_len: u64,
}

struct WriterImpl {
    state: Rc<RefCell<WriterState>>,
    /// Notified every time the read task applies a History broadcast.
    notify: Rc<Notify>,
    /// Sink half of the WS, serialised so concurrent .append() calls
    /// can't interleave Edit messages on the wire.
    tx: Rc<Mutex<WsSink>>,
    /// Handle to the read-loop task; aborted in Drop so a released
    /// writer cap tears down its WS promptly.
    read_task: tokio::task::JoinHandle<()>,
}

impl Drop for WriterImpl {
    fn drop(&mut self) {
        self.read_task.abort();
    }
}

impl WriterImpl {
    /// Connect to rustpad-server's /api/socket/<padId>, walk the
    /// initial Identity + History messages to learn (revision,
    /// doc_len), spawn the read loop that keeps applying incoming
    /// History broadcasts, and return the wrapped cap.
    async fn open(pad_id: &str) -> Result<Self> {
        let url = format!("ws://{RUSTPAD_HOST}/api/socket/{pad_id}");
        let (ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .with_context(|| format!("connect ws {url}"))?;
        let (tx, mut rx) = ws.split();

        // Drain inbound until we've seen the initial History
        // (rustpad-server sends Identity first, then History
        // immediately after). Compose the ops to learn doc_len.
        let mut revision = 0usize;
        let mut doc_len = 0u64;
        let mut composed = OperationSeq::default();
        let mut got_history = false;
        while !got_history {
            let Some(msg) = rx.next().await else {
                return Err(anyhow!("ws closed before History"));
            };
            let msg = msg.with_context(|| "ws initial read")?;
            let Message::Text(s) = msg else { continue };
            let Ok(parsed) = serde_json::from_str::<ServerMsg>(&s) else {
                continue;
            };
            if let ServerMsg::History { start, operations } = parsed {
                for u in &operations {
                    composed = composed
                        .compose(&u.operation)
                        .map_err(|e| anyhow!("compose initial history: {e}"))?;
                }
                revision = start + operations.len();
                doc_len = composed.target_len() as u64;
                got_history = true;
            }
        }

        let state = Rc::new(RefCell::new(WriterState { revision, doc_len }));
        let notify = Rc::new(Notify::new());

        // Spawn the read loop on the LocalSet. Each History
        // broadcast updates `state` and notifies waiters.
        let read_state = state.clone();
        let read_notify = notify.clone();
        let read_task = tokio::task::spawn_local(async move {
            read_loop(rx, read_state, read_notify, composed).await;
        });

        Ok(Self {
            state,
            notify,
            tx: Rc::new(Mutex::new(tx)),
            read_task,
        })
    }
}

async fn read_loop(
    mut rx: WsStream,
    state: Rc<RefCell<WriterState>>,
    notify: Rc<Notify>,
    mut composed: OperationSeq,
) {
    while let Some(msg) = rx.next().await {
        let Ok(msg) = msg else { break };
        let Message::Text(s) = msg else { continue };
        let Ok(parsed) = serde_json::from_str::<ServerMsg>(&s) else {
            continue;
        };
        let ServerMsg::History { start, operations } = parsed else {
            continue;
        };
        let mut st = state.borrow_mut();
        // rustpad-server broadcasts incrementally: `start` matches
        // its current revision before applying these ops. We may
        // see ops we've already applied if we issued a write that
        // gets echoed; skip those.
        let skip = st.revision.saturating_sub(start);
        for u in operations.iter().skip(skip) {
            if let Ok(c) = composed.compose(&u.operation) {
                composed = c;
            }
        }
        st.revision = (start + operations.len()).max(st.revision);
        st.doc_len = composed.target_len() as u64;
        drop(st);
        notify.notify_waiters();
    }
}

impl text_writer::Server for WriterImpl {
    fn append(
        &mut self,
        params: text_writer::AppendParams,
        _results: text_writer::AppendResults,
    ) -> Promise<(), capnp::Error> {
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        let state = self.state.clone();
        let notify = self.notify.clone();
        let tx = self.tx.clone();
        Promise::from_future(async move {
            append_via_writer(state, notify, tx, &text)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))
        })
    }
}

async fn append_via_writer(
    state: Rc<RefCell<WriterState>>,
    notify: Rc<Notify>,
    tx: Rc<Mutex<WsSink>>,
    text: &str,
) -> Result<()> {
    // Snapshot the revision we're sending against; the server will
    // OT-transform our op forward if anyone else has written since.
    let (revision, doc_len) = {
        let st = state.borrow();
        (st.revision, st.doc_len)
    };
    let mut op = OperationSeq::default();
    op.retain(doc_len);
    op.insert(text);
    let payload = serde_json::to_string(&ClientMsg::Edit {
        revision,
        operation: op,
    })?;
    // Hold the sink lock across send; ensures concurrent .append()
    // calls don't interleave Edit JSON on the wire.
    {
        let mut sink = tx.lock().await;
        sink.send(Message::Text(payload.into()))
            .await
            .with_context(|| "ws send edit")?;
    }
    // Wait until the read loop has advanced past our pre-send
    // revision. The server might bump revision once for our own
    // op or multiple times if others raced; either way, when
    // `state.revision > revision` our op has been applied.
    loop {
        let cur = state.borrow().revision;
        if cur > revision {
            return Ok(());
        }
        notify.notified().await;
    }
}

// ---------------------------------------------------------------
// listen(): hold a long-lived WS, format each History broadcast as
// a text description and deliver via ChangeListener.changed.

struct ListenSubscription {
    /// Aborted on Drop; tungstenite closes the WS on its way out.
    read_task: tokio::task::JoinHandle<()>,
}

impl Drop for ListenSubscription {
    fn drop(&mut self) {
        self.read_task.abort();
    }
}

impl ListenSubscription {
    async fn open(pad_id: &str, listener: change_listener::Client) -> Result<Self> {
        let url = format!("ws://{RUSTPAD_HOST}/api/socket/{pad_id}");
        let (ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .with_context(|| format!("connect ws {url}"))?;
        let (_tx, mut rx) = ws.split();
        // Skip the initial History — listen() is for *changes*; the
        // pad's current state is something callers fetch separately
        // via getText. Walk inbound until we've seen any one History
        // (signals the WS has primed), then start dispatching new
        // broadcasts as descriptions.
        let pad_id = pad_id.to_string();
        let read_task = tokio::task::spawn_local(async move {
            let mut seen_initial = false;
            let mut revision: usize = 0;
            while let Some(msg) = rx.next().await {
                let Ok(msg) = msg else { break };
                let Message::Text(s) = msg else { continue };
                let Ok(parsed) = serde_json::from_str::<ServerMsg>(&s) else {
                    continue;
                };
                let ServerMsg::History { start, operations } = parsed else {
                    continue;
                };
                let new_rev = start + operations.len();
                if !seen_initial {
                    seen_initial = true;
                    revision = new_rev;
                    continue;
                }
                if new_rev <= revision {
                    continue;
                }
                // Summarise: how many new ops, what their net text
                // effect was. Don't try to reconstruct the doc —
                // that's getText's job; listen is for "something
                // changed, go look."
                let n = operations.len();
                let mut desc = format!(
                    "pad {pad}: {n} op{plural} (rev {revision} → {new_rev})",
                    pad = pad_id,
                    n = n,
                    plural = if n == 1 { "" } else { "s" },
                );
                // Surface the first inserted text if any, capped, so
                // an LLM agent gets a concrete excerpt of what was
                // added without a separate getText round-trip.
                if let Some(snippet) = first_insert_snippet(&operations, 80) {
                    desc.push_str(&format!(": \"{snippet}\""));
                }
                let mut req = listener.changed_request();
                req.get().set_description(&desc);
                if req.send().promise.await.is_err() {
                    // Listener unreachable; stop.
                    break;
                }
                revision = new_rev;
            }
        });
        Ok(Self { read_task })
    }
}

impl subscription::Server for ListenSubscription {}

/// Look at the first inserted text across all ops in the broadcast.
/// Returns None if the broadcast only contains retains/deletes.
fn first_insert_snippet(ops: &[UserOperation], max_chars: usize) -> Option<String> {
    use operational_transform::Operation;
    for u in ops {
        for op in u.operation.ops() {
            if let Operation::Insert(s) = op {
                let take: String = s.chars().take(max_chars).collect();
                return Some(take);
            }
        }
    }
    None
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        let impl_obj = RustpadBridge { http };
        let impl_client: rustpad_v1::Client = capnp_rpc::new_client(impl_obj);
        let provides = vec![(
            "rustpad.v1".to_string(),
            impl_client.into_client_hook(),
        )];
        let (_requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow!("bootstrap: {e}"))?;
        println!("rustpad-bridge: ready (rustpad.v1 provided)");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
