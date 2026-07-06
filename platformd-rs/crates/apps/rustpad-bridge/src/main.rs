// Rustpad bridge — capnp `rustpad.v1` ↔ rustpad-server JSON/WebSocket.
//
// Architecture
// ============
//
// Each capnp cap minted by this grain (the handshake-time root cap,
// and every per-session cap built by the SessionBootstrap factory)
// is backed by its own dedicated rustpad-server WebSocket. The
// cap's per-call state
// — cursor, selection, identity, document mirror — lives in that
// session and persists for the cap's lifetime. Dropping the cap
// (cap-ref count → 0) aborts the session's read task; tungstenite
// closes the WS on its way out; rustpad-server's user goes away.
//
//   * One persistent WS per cap → no per-call handshake cost; most
//     edit methods are ~1ms send-and-await-echo.
//   * In-memory document mirror, kept in lockstep with the server via
//     broadcasts. Reads (getText, getRange, getLength, search, line
//     ops) are answered from the mirror with no network.
//   * Cursor + selection are per-cap state. Remote ops arriving on
//     the WS adjust them via OT-cursor-transform so a setCursor(100)
//     followed (after concurrent edits) by insertAtCursor("x") lands
//     at the right *logical* position.
//   * Cursor visibility policy B: the cap doesn't announce a cursor
//     to other clients until the first cursor-or-edit call; after
//     CURSOR_IDLE_TIMEOUT of no activity the bridge sends an empty
//     CursorData to hide it; the next activity restores it.
//   * Each session.sock handshake opens a fresh PadSession with
//     identity = principal.display(). The session's ClientInfo
//     announces that name so the principal appears in rustpad-
//     server's user list — humans see the agent as a labeled
//     collaborator.
//
// The rustpad-server protocol is JSON-encoded over WS, using the
// ClientMsg / ServerMsg enums below. Lengths and positions are in
// unicode scalars to match the operational-transform crate.

use anyhow::{anyhow, bail, Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use darude_wire::change_listener_capnp::{change_listener, subscription};
pub mod rustpad_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/rustpad_v1_capnp.rs"));
}
use rustpad_v1_capnp::rustpad_v1;
const RUSTPAD_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rustpad-v1.schema.bin"));
use darude_wire::text_writer_capnp::text_writer;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use operational_transform::{Operation, OperationSeq};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type WsStream = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

const RUSTPAD_HOST: &str = "127.0.0.1:3030";
/// The patched rustpad frontend hardcodes the document id to "default"
/// (apps/rustpad/patches/01-darude-single-pad.patch); we address the
/// same one. Grain-internal; never crosses the cap boundary.
const PAD_ID: &str = "default";
/// How long to wait for Identity / History during connect.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// After Identity, how long to wait for History before concluding the
/// pad is empty (rustpad-server doesn't send History for a doc with
/// no on-disk row).
const HISTORY_AFTER_IDENTITY: Duration = Duration::from_millis(500);
/// After this much idle time with no cursor-or-edit calls, hide the
/// cap's cursor from other clients (policy B). Activity restores it.
const CURSOR_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the cursor-visibility sweep runs.
const CURSOR_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// How often the durable-watch poller re-reads the pad while awake.
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Hue (HSL color) we publish for our user info.
const DEFAULT_HUE: u32 = 200;

// =============================================================
// rustpad-server wire protocol (subset we use, mirroring the
// upstream enums in rustpad-server/src/rustpad.rs).
// =============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserOperation {
    id: u64,
    operation: OperationSeq,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserInfo {
    name: String,
    hue: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CursorData {
    cursors: Vec<u32>,
    selections: Vec<(u32, u32)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum ClientMsg {
    Edit {
        revision: usize,
        operation: OperationSeq,
    },
    SetLanguage(String),
    ClientInfo(UserInfo),
    CursorData(CursorData),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum ServerMsg {
    Identity(u64),
    History {
        start: usize,
        operations: Vec<UserOperation>,
    },
    Language(String),
    UserInfo {
        id: u64,
        info: Option<UserInfo>,
    },
    UserCursor {
        id: u64,
        data: CursorData,
    },
}

// =============================================================
// PadSession — per-cap connection + document mirror + per-cap state.
// =============================================================

struct DocState {
    text: String,
    revision: usize,
    /// Char offsets where each line starts. line_starts[0] = 0;
    /// line_starts[N] = total char count + 1 (sentinel for end).
    line_starts: Vec<u32>,
}

impl DocState {
    fn new() -> Self {
        Self { text: String::new(), revision: 0, line_starts: vec![0] }
    }
    fn char_len(&self) -> u32 {
        self.text.chars().count() as u32
    }
    fn recompute_line_starts(&mut self) {
        self.line_starts.clear();
        self.line_starts.push(0);
        let mut pos: u32 = 0;
        for c in self.text.chars() {
            pos += 1;
            if c == '\n' {
                self.line_starts.push(pos);
            }
        }
    }
    #[allow(dead_code)]
    fn line_count(&self) -> u32 {
        // Number of lines: count of \n + 1 (last line may be empty).
        self.line_starts.len() as u32
    }
    /// 1-indexed line → start char offset. Clamps to bounds.
    fn line_start_offset(&self, line: u32) -> u32 {
        if line == 0 {
            return 0;
        }
        let idx = (line - 1) as usize;
        if idx >= self.line_starts.len() {
            self.char_len()
        } else {
            self.line_starts[idx]
        }
    }
    /// 1-indexed line → range covering the line (with its trailing newline if any).
    fn line_range(&self, line: u32) -> (u32, u32) {
        let start = self.line_start_offset(line);
        let next = self.line_start_offset(line + 1);
        let end = if next > start && next <= self.char_len() { next } else { self.char_len() };
        (start, end.max(start))
    }
}

/// Per-cap session: one WS, one document mirror, one set of cursor /
/// selection / identity / activity bookkeeping. Cloned-by-Rc into
/// every cap method body that needs it; the read task holds a
/// dedicated Rc<RefCell<Inner>> too.
struct PadSession {
    inner: Rc<SessionInner>,
}

struct SessionInner {
    /// Outbound WS sink. Serialized: at most one Edit / SetInfo /
    /// CursorData / SetLanguage in flight on the wire at a time.
    tx: Mutex<WsSink>,
    /// Document mirror + per-cap editor state.
    state: RefCell<SessionState>,
    /// Notified after any state-changing event (incoming op, our
    /// echo, identity assignment). Methods that need to await a
    /// specific revision park on this.
    notify: Notify,
    /// Handles to background tasks. Aborted on Drop so a released
    /// cap tears down promptly.
    tasks: RefCell<Vec<tokio::task::JoinHandle<()>>>,
}

struct SessionState {
    doc: DocState,
    /// Our user id assigned by rustpad-server (Identity message).
    /// `None` until we receive it.
    my_user_id: Option<u64>,
    /// Our cap's editor cursor (char offset).
    cursor: u32,
    /// Our cap's selection. `selection.0 == selection.1` means
    /// cursor-only.
    selection: (u32, u32),
    /// The identity name we advertise via ClientInfo. Empty for the
    /// legacy anonymous root cap; set to principal.display() for
    /// every cap built by the SessionBootstrap factory.
    identity: String,
    /// Timestamp of the last user-driven cursor/edit call. Drives
    /// the cursor-visibility timeout.
    last_activity: Instant,
    /// Whether our cursor is currently announced to other clients
    /// (a non-empty CursorData was sent and hasn't been retracted).
    cursor_visible: bool,
    /// Document language hint reported by rustpad-server.
    language: String,
}

impl PadSession {
    /// Open a WS, await Identity, optionally await History, send
    /// ClientInfo if we have an identity, spawn read + cursor-timeout
    /// tasks. Returns once the session is ready to serve method calls.
    async fn open(identity: String) -> Result<Rc<Self>> {
        let url = format!("ws://{RUSTPAD_HOST}/api/socket/{PAD_ID}");
        tracing::debug!(%url, %identity, "PadSession::open: connecting");
        let (ws, _) =
            tokio::time::timeout(WS_CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url))
                .await
                .map_err(|_| anyhow!("rustpad-server connect timeout after {WS_CONNECT_TIMEOUT:?}"))?
                .with_context(|| format!("connect ws {url}"))?;
        let (tx, rx) = ws.split();

        let inner = Rc::new(SessionInner {
            tx: Mutex::new(tx),
            state: RefCell::new(SessionState {
                doc: DocState::new(),
                my_user_id: None,
                cursor: 0,
                selection: (0, 0),
                identity: identity.clone(),
                last_activity: Instant::now(),
                cursor_visible: false,
                language: String::new(),
            }),
            notify: Notify::new(),
            tasks: RefCell::new(Vec::new()),
        });

        // Drain the initial Identity + History frames before returning
        // so the first method call sees a populated mirror.
        let mut rx_stream = rx;
        Self::bootstrap_phase(&inner, &mut rx_stream).await?;

        // After bootstrap, spawn the long-running read loop on the
        // tail of the same stream and the cursor-visibility sweep.
        let inner_for_read = inner.clone();
        let read_task = tokio::task::spawn_local(async move {
            if let Err(e) = read_loop(&inner_for_read, rx_stream).await {
                tracing::warn!("PadSession read_loop: {e}");
            }
        });
        let inner_for_sweep = inner.clone();
        let sweep_task = tokio::task::spawn_local(async move {
            cursor_visibility_sweep(&inner_for_sweep).await;
        });
        inner.tasks.borrow_mut().push(read_task);
        inner.tasks.borrow_mut().push(sweep_task);

        let session = Rc::new(Self { inner });

        // Announce our identity if we have one. Don't await — the
        // ClientInfo frame goes out and rustpad-server picks it up;
        // failure logs but doesn't block bootstrap.
        if !identity.is_empty() {
            if let Err(e) = session.send_client_info().await {
                tracing::warn!("PadSession::open: ClientInfo send: {e}");
            }
        }
        Ok(session)
    }

    /// Read Identity (required) + History (optional within a short
    /// post-Identity window — rustpad-server doesn't send History for
    /// a brand-new pad with no on-disk row).
    async fn bootstrap_phase(inner: &Rc<SessionInner>, rx: &mut WsStream) -> Result<()> {
        // Identity: wait up to WS_CONNECT_TIMEOUT.
        let mut got_identity = false;
        let deadline = Instant::now() + WS_CONNECT_TIMEOUT;
        while !got_identity {
            let remaining = deadline.checked_duration_since(Instant::now());
            let Some(remaining) = remaining else {
                bail!("rustpad-server did not send Identity within {WS_CONNECT_TIMEOUT:?}");
            };
            let next = tokio::time::timeout(remaining, rx.next()).await;
            let frame = match next {
                Ok(Some(Ok(Message::Text(s)))) => s,
                Ok(Some(Ok(_))) => continue, // ping/pong/etc
                Ok(Some(Err(e))) => return Err(anyhow!("ws read: {e}")),
                Ok(None) => bail!("ws closed before Identity"),
                Err(_) => bail!("rustpad-server did not send Identity within {WS_CONNECT_TIMEOUT:?}"),
            };
            let Ok(msg) = serde_json::from_str::<ServerMsg>(text_as_str(&frame)) else { continue };
            match msg {
                ServerMsg::Identity(id) => {
                    inner.state.borrow_mut().my_user_id = Some(id);
                    tracing::debug!(id, "bootstrap: Identity");
                    got_identity = true;
                }
                ServerMsg::History { start, operations } => {
                    apply_history(inner, start, &operations)?;
                }
                ServerMsg::Language(lang) => {
                    inner.state.borrow_mut().language = lang;
                }
                _ => continue,
            }
        }

        // History: optional, brief wait. If nothing arrives, the pad
        // is empty (or rustpad-server is slow); proceed with an empty
        // mirror in either case.
        let history_deadline = Instant::now() + HISTORY_AFTER_IDENTITY;
        loop {
            let remaining = history_deadline.checked_duration_since(Instant::now());
            let Some(remaining) = remaining else { break };
            let next = tokio::time::timeout(remaining, rx.next()).await;
            let frame = match next {
                Ok(Some(Ok(Message::Text(s)))) => s,
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => return Err(anyhow!("ws read: {e}")),
                Ok(None) => break,
                Err(_) => break, // timeout — empty pad
            };
            let Ok(msg) = serde_json::from_str::<ServerMsg>(text_as_str(&frame)) else { continue };
            match msg {
                ServerMsg::History { start, operations } => {
                    apply_history(inner, start, &operations)?;
                    break;
                }
                ServerMsg::Language(lang) => {
                    inner.state.borrow_mut().language = lang;
                }
                _ => continue,
            }
        }
        Ok(())
    }

    // ---------- Outbound message senders ----------

    async fn send_client_info(&self) -> Result<()> {
        let info = {
            let s = self.inner.state.borrow();
            UserInfo { name: s.identity.clone(), hue: DEFAULT_HUE }
        };
        let msg = ClientMsg::ClientInfo(info);
        let payload = serde_json::to_string(&msg)?;
        self.inner.tx.lock().await.send(Message::Text(payload.into())).await?;
        Ok(())
    }

    async fn send_cursor(&self, visible: bool) -> Result<()> {
        let data = if visible {
            let s = self.inner.state.borrow();
            CursorData {
                cursors: vec![s.cursor],
                selections: if s.selection.0 == s.selection.1 {
                    Vec::new()
                } else {
                    vec![s.selection]
                },
            }
        } else {
            CursorData::default()
        };
        let msg = ClientMsg::CursorData(data);
        let payload = serde_json::to_string(&msg)?;
        self.inner.tx.lock().await.send(Message::Text(payload.into())).await?;
        self.inner.state.borrow_mut().cursor_visible = visible;
        Ok(())
    }

    /// Submit an OT op against the current revision, await our own
    /// echo so the local mirror catches up before we return the new
    /// revision. Adjusts our cursor + selection across the op (we
    /// know our own intent, so the transform is trivial).
    async fn submit_op(self: &Rc<Self>, op: OperationSeq) -> Result<usize> {
        // Snapshot the current revision; the read loop applies
        // incoming ops continuously, so by the time we lock the WS
        // mutex the revision may have advanced.
        let revision = self.inner.state.borrow().doc.revision;
        let msg = ClientMsg::Edit { revision, operation: op.clone() };
        let payload = serde_json::to_string(&msg)?;
        // Sequence number to identify our own echo amid the broadcast
        // stream: rustpad-server tags every applied op with its
        // user_id, so we just await any History broadcast that
        // advances past our submitted revision and was authored by us.
        let target_rev = revision + 1;
        self.inner.tx.lock().await.send(Message::Text(payload.into())).await?;
        // Wait for our op to be acknowledged (i.e., the mirror's
        // revision is at least target_rev). The read loop notifies
        // on every state change.
        let wait_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.inner.state.borrow().doc.revision >= target_rev {
                break;
            }
            let remaining = wait_deadline.checked_duration_since(Instant::now());
            let Some(remaining) = remaining else {
                bail!("rustpad-server didn't ack our Edit within 10s");
            };
            let _ = tokio::time::timeout(remaining, self.inner.notify.notified()).await;
        }
        Ok(self.inner.state.borrow().doc.revision)
    }

    // ---------- Cursor / selection helpers (caller-driven) ----------

    fn touch_activity(&self) {
        self.inner.state.borrow_mut().last_activity = Instant::now();
    }

    /// Mark cursor as needing to be visible (next visibility check
    /// will send the current cursor). Also touches activity.
    async fn make_cursor_visible(&self) {
        self.touch_activity();
        let visible_now = self.inner.state.borrow().cursor_visible;
        if !visible_now {
            if let Err(e) = self.send_cursor(true).await {
                tracing::debug!("send_cursor visible: {e}");
            }
        } else {
            // already visible but we still want to refresh the
            // position
            if let Err(e) = self.send_cursor(true).await {
                tracing::debug!("send_cursor refresh: {e}");
            }
        }
    }

    fn get_cursor(&self) -> u64 {
        self.inner.state.borrow().cursor as u64
    }
    fn get_selection(&self) -> (u64, u64) {
        let s = self.inner.state.borrow().selection;
        (s.0 as u64, s.1 as u64)
    }
    fn clamp_offset(&self, offset: u64) -> u32 {
        let len = self.inner.state.borrow().doc.char_len();
        (offset.min(len as u64)) as u32
    }
    async fn set_cursor(self: &Rc<Self>, offset: u64) -> u32 {
        let off = self.clamp_offset(offset);
        {
            let mut s = self.inner.state.borrow_mut();
            s.cursor = off;
            // Collapse selection to cursor.
            s.selection = (off, off);
        }
        self.make_cursor_visible().await;
        off
    }
    async fn move_cursor(self: &Rc<Self>, delta: i64) -> u32 {
        let cur = self.inner.state.borrow().cursor as i64;
        let new = (cur + delta).max(0) as u64;
        self.set_cursor(new).await
    }
    async fn set_selection(self: &Rc<Self>, start: u64, end: u64) -> (u32, u32) {
        let len = self.inner.state.borrow().doc.char_len() as u64;
        let start = start.min(len) as u32;
        let end = end.min(len) as u32;
        let (lo, hi) = if start <= end { (start, end) } else { (end, start) };
        {
            let mut s = self.inner.state.borrow_mut();
            s.selection = (lo, hi);
            s.cursor = hi;
        }
        self.make_cursor_visible().await;
        (lo, hi)
    }

    /// Insert text at the cursor; cursor advances past inserted text.
    async fn insert_at_cursor(self: &Rc<Self>, text: &str) -> Result<u32> {
        let (op, advance, new_cursor) = {
            let s = self.inner.state.borrow();
            let doc_len = s.doc.char_len() as u64;
            let cursor = s.cursor as u64;
            let after = doc_len - cursor;
            let mut op = OperationSeq::default();
            if cursor > 0 {
                op.retain(cursor);
            }
            op.insert(text);
            if after > 0 {
                op.retain(after);
            }
            let inserted = text.chars().count() as u32;
            (op, inserted, s.cursor + inserted)
        };
        self.submit_op(op).await?;
        {
            let mut s = self.inner.state.borrow_mut();
            s.cursor = new_cursor.min(s.doc.char_len());
            s.selection = (s.cursor, s.cursor);
        }
        self.make_cursor_visible().await;
        let _ = advance;
        Ok(self.inner.state.borrow().cursor)
    }

    /// Replace the selection with text. If selection empty, insert at cursor.
    async fn replace_selection(self: &Rc<Self>, text: &str) -> Result<u32> {
        let (op, new_cursor) = {
            let s = self.inner.state.borrow();
            let (a, b) = s.selection;
            let doc_len = s.doc.char_len();
            let a = a.min(doc_len);
            let b = b.min(doc_len);
            let mut op = OperationSeq::default();
            if a > 0 {
                op.retain(a as u64);
            }
            if b > a {
                op.delete((b - a) as u64);
            }
            op.insert(text);
            if doc_len > b {
                op.retain((doc_len - b) as u64);
            }
            let inserted = text.chars().count() as u32;
            (op, a + inserted)
        };
        self.submit_op(op).await?;
        {
            let mut s = self.inner.state.borrow_mut();
            s.cursor = new_cursor.min(s.doc.char_len());
            s.selection = (s.cursor, s.cursor);
        }
        self.make_cursor_visible().await;
        Ok(self.inner.state.borrow().cursor)
    }

    /// Delete the selection. No-op when cursor-only.
    async fn delete_selection(self: &Rc<Self>) -> Result<u32> {
        let (op_opt, new_cursor) = {
            let s = self.inner.state.borrow();
            let (a, b) = s.selection;
            let doc_len = s.doc.char_len();
            let a = a.min(doc_len);
            let b = b.min(doc_len);
            if a == b {
                (None, s.cursor)
            } else {
                let mut op = OperationSeq::default();
                if a > 0 {
                    op.retain(a as u64);
                }
                op.delete((b - a) as u64);
                if doc_len > b {
                    op.retain((doc_len - b) as u64);
                }
                (Some(op), a)
            }
        };
        if let Some(op) = op_opt {
            self.submit_op(op).await?;
        }
        {
            let mut s = self.inner.state.borrow_mut();
            s.cursor = new_cursor.min(s.doc.char_len());
            s.selection = (s.cursor, s.cursor);
        }
        self.make_cursor_visible().await;
        Ok(self.inner.state.borrow().cursor)
    }

    /// Append at EOF, cursor untouched.
    async fn append_text(self: &Rc<Self>, text: &str) -> Result<usize> {
        let op = {
            let s = self.inner.state.borrow();
            let len = s.doc.char_len() as u64;
            let mut op = OperationSeq::default();
            if len > 0 {
                op.retain(len);
            }
            op.insert(text);
            op
        };
        self.submit_op(op).await
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        for t in self.tasks.borrow_mut().drain(..) {
            t.abort();
        }
    }
}

// =============================================================
// Read loop + state mutators (called from the background task).
// =============================================================

/// tungstenite 0.24's Message::Text carries a Utf8Bytes; older
/// versions hand back a plain String. Either way we just want the
/// borrowed &str for serde_json.
fn text_as_str<T: AsRef<str>>(s: &T) -> &str {
    s.as_ref()
}

fn apply_history(
    inner: &Rc<SessionInner>,
    start: usize,
    operations: &[UserOperation],
) -> Result<()> {
    let mut state = inner.state.borrow_mut();
    let my_id = state.my_user_id;
    // If start > our revision, we missed some ops — shouldn't
    // happen in practice (server replays from current), but bail
    // gracefully.
    if start > state.doc.revision {
        bail!(
            "history gap: start={start} but our revision={}",
            state.doc.revision
        );
    }
    // ops at index >= state.doc.revision are new to us.
    let skip = state.doc.revision.saturating_sub(start);
    for entry in operations.iter().skip(skip) {
        let op = &entry.operation;
        let new_text = op
            .apply(&state.text_snapshot())
            .map_err(|e| anyhow!("apply op to mirror: {e}"))?;
        // Transform our cursor + selection if this is someone else's op.
        let is_ours = my_id.map(|m| m == entry.id).unwrap_or(false);
        if !is_ours {
            let cur = state.cursor;
            state.cursor = transform_position(op, cur, true);
            let (a, b) = state.selection;
            state.selection = (
                transform_position(op, a, false),
                transform_position(op, b, true),
            );
        }
        state.doc.text = new_text;
        state.doc.revision += 1;
        state.doc.recompute_line_starts();
    }
    inner.notify.notify_waiters();
    Ok(())
}

impl SessionState {
    fn text_snapshot(&self) -> &str {
        &self.doc.text
    }
}

async fn read_loop(inner: &Rc<SessionInner>, mut rx: WsStream) -> Result<()> {
    while let Some(msg) = rx.next().await {
        let msg = msg.with_context(|| "ws read")?;
        let Message::Text(s) = msg else { continue };
        let Ok(parsed) = serde_json::from_str::<ServerMsg>(text_as_str(&s)) else {
            tracing::trace!("read_loop: unrecognized frame: {s}");
            continue;
        };
        match parsed {
            ServerMsg::Identity(id) => {
                inner.state.borrow_mut().my_user_id = Some(id);
            }
            ServerMsg::History { start, operations } => {
                if let Err(e) = apply_history(inner, start, &operations) {
                    tracing::warn!("apply_history: {e}");
                }
            }
            ServerMsg::Language(lang) => {
                inner.state.borrow_mut().language = lang;
            }
            // We don't model other users — collaborator presence is
            // out of scope for this iteration of the surface.
            ServerMsg::UserInfo { .. } | ServerMsg::UserCursor { .. } => {}
        }
    }
    Ok(())
}

async fn cursor_visibility_sweep(inner: &Rc<SessionInner>) {
    loop {
        tokio::time::sleep(CURSOR_SWEEP_INTERVAL).await;
        let (should_hide, mut tx_guard);
        {
            let s = inner.state.borrow();
            let idle = s.last_activity.elapsed();
            should_hide = s.cursor_visible && idle >= CURSOR_IDLE_TIMEOUT;
        }
        if !should_hide {
            continue;
        }
        // Send hide-cursor message.
        tx_guard = inner.tx.lock().await;
        let msg = ClientMsg::CursorData(CursorData::default());
        if let Ok(payload) = serde_json::to_string(&msg) {
            let _ = tx_guard.send(Message::Text(payload.into())).await;
        }
        drop(tx_guard);
        inner.state.borrow_mut().cursor_visible = false;
        tracing::debug!("cursor_visibility_sweep: hid idle cursor");
    }
}

/// Transform a position against `op`. `bias_after=true` means an
/// insert exactly at `pos` pushes pos forward (cursor convention);
/// `bias_after=false` leaves pos before the inserted text (selection
/// start convention).
fn transform_position(op: &OperationSeq, pos: u32, bias_after: bool) -> u32 {
    let mut sp: u32 = 0;
    let mut tp: u32 = 0;
    for c in op.ops() {
        if sp > pos {
            break;
        }
        match c {
            Operation::Retain(n) => {
                let take = (*n as u32).min(pos - sp);
                sp += take;
                tp += take;
                if sp >= pos {
                    break;
                }
            }
            Operation::Insert(s) => {
                let chars = s.chars().count() as u32;
                if sp == pos && !bias_after {
                    break;
                }
                tp += chars;
            }
            Operation::Delete(n) => {
                let span_end = sp + *n as u32;
                if span_end <= pos {
                    sp += *n as u32;
                } else {
                    // Deletion straddles pos; cursor lands at sp (in target frame).
                    return tp;
                }
            }
        }
    }
    tp
}

// =============================================================
// Helpers: line/column conversion, search.
// =============================================================

fn position_to_line_col(line_starts: &[u32], offset: u32) -> (u32, u32) {
    // line_starts is sorted; binary search.
    let mut lo = 0usize;
    let mut hi = line_starts.len();
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if line_starts[mid] <= offset {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let line = (lo + 1) as u32; // 1-indexed
    let col = offset - line_starts[lo] + 1;
    (line, col)
}

fn build_regex(pattern: &str, regex: bool, case_sensitive: bool) -> Result<Regex> {
    let pat = if regex { pattern.to_string() } else { regex::escape(pattern) };
    RegexBuilder::new(&pat)
        .case_insensitive(!case_sensitive)
        .build()
        .with_context(|| format!("invalid pattern `{pattern}`"))
}

/// All matches in `text` (byte-indexed in haystack → converted to
/// char-indexed for the wire). `from_byte` lets searchNext start
/// after a given byte position.
fn find_all(
    text: &str,
    line_starts: &[u32],
    re: &Regex,
    from_byte: usize,
    limit: usize,
) -> Vec<MatchInfo> {
    let mut out = Vec::new();
    let mut byte_cursor = from_byte;
    let mut char_cursor = byte_to_char(text, from_byte);
    while byte_cursor <= text.len() {
        let Some(m) = re.find(&text[byte_cursor..]) else { break };
        let match_byte_start = byte_cursor + m.start();
        let match_byte_end = byte_cursor + m.end();
        // Advance char counter for chars between byte_cursor and match_byte_start.
        char_cursor += text[byte_cursor..match_byte_start].chars().count() as u32;
        let match_chars = text[match_byte_start..match_byte_end].chars().count() as u32;
        let (line, column) = position_to_line_col(line_starts, char_cursor);
        out.push(MatchInfo {
            offset: char_cursor,
            length: match_chars,
            line,
            column,
            text: m.as_str().to_string(),
        });
        char_cursor += match_chars;
        // Advance past the match; if it was a zero-width match, step
        // by one byte to avoid an infinite loop.
        let advance = (match_byte_end - match_byte_start).max(1);
        byte_cursor = match_byte_start + advance;
        if limit > 0 && out.len() >= limit {
            break;
        }
    }
    out
}

fn byte_to_char(text: &str, byte_offset: usize) -> u32 {
    text[..byte_offset.min(text.len())].chars().count() as u32
}

fn char_to_byte(text: &str, char_offset: u32) -> usize {
    text.char_indices()
        .nth(char_offset as usize)
        .map(|(b, _)| b)
        .unwrap_or(text.len())
}

#[derive(Debug, Clone)]
struct MatchInfo {
    offset: u32,
    length: u32,
    line: u32,
    column: u32,
    text: String,
}

// =============================================================
// Durable change notifications (docs/durable-held-caps.md).
// =============================================================

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet
/// owns persistence to run/watches.json, handshake re-arm, and the
/// poll-and-fire loop. The pad is one document with no change feed,
/// so the per-watch probe context is just the hex hash of the
/// last-seen text.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    #[serde(default)]
    text_hash: String,
}

/// FNV-1a (64-bit) over the pad text, hex-encoded. Stable across runs
/// (unlike std's DefaultHasher) and dependency-free; we only need
/// "did the pad change since the last poll", not collision resistance.
fn text_hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Read the whole pad over rustpad-server's plain-text endpoint. The
/// watch poller is process-global — it outlives any cap's PadSession —
/// so it can't lean on a session mirror and reads the server directly.
async fn fetch_pad_text(http: &reqwest::Client) -> Result<String> {
    let url = format!("http://{RUSTPAD_HOST}/api/text/{PAD_ID}");
    let text = http
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("GET {url}"))?
        .text()
        .await
        .with_context(|| format!("read body of {url}"))?;
    Ok(text)
}

// =============================================================
// RustpadCap — the per-cap capnp Server impl.
// =============================================================

struct RustpadCap {
    session: Rc<PadSession>,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
    /// Derived from the grant's rights at session-handshake time: a
    /// read-only cap can read, move its cursor, search, listen and
    /// watch, but not mutate the document (insert/replace/delete/
    /// append/searchReplace/openWriter).
    can_write: bool,
}

impl RustpadCap {
    fn new(session: Rc<PadSession>, watches: Watches, can_write: bool) -> Self {
        Self { session, watches, can_write }
    }

    /// Reject a mutating call made through a read-only cap. Returns the
    /// guard error to hand straight back as the method's Promise.
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        if self.can_write {
            None
        } else {
            Some(capnp::Error::failed(
                "rustpad: read-only cap — this method needs the `write` right".into(),
            ))
        }
    }
}

/// Whether a grant's rights allow document mutation. An owner session
/// carries `write` concretely (grain_owner_roles), so the one declared
/// write-right covers owners too.
fn rights_allow_write<S: AsRef<str>>(rights: &[S]) -> bool {
    rights.iter().any(|r| r.as_ref() == "write")
}

// Convenience: turn anyhow::Error into capnp::Error.
fn fail<E: std::fmt::Display>(e: E) -> capnp::Error {
    capnp::Error::failed(e.to_string())
}

impl rustpad_v1::Server for RustpadCap {
    // ---------- Reads ----------

    fn get_text(
        &mut self,
        _params: rustpad_v1::GetTextParams,
        mut results: rustpad_v1::GetTextResults,
    ) -> Promise<(), capnp::Error> {
        let s = self.session.inner.state.borrow();
        results.get().set_text(&s.doc.text);
        Promise::ok(())
    }

    fn get_range(
        &mut self,
        params: rustpad_v1::GetRangeParams,
        mut results: rustpad_v1::GetRangeResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let offset = p.get_offset();
        let length = p.get_length();
        let s = self.session.inner.state.borrow();
        let chars: Vec<char> = s.doc.text.chars().collect();
        let start = (offset as usize).min(chars.len());
        let end = ((offset + length) as usize).min(chars.len());
        let out: String = chars[start..end].iter().collect();
        results.get().set_text(&out);
        Promise::ok(())
    }

    fn get_length(
        &mut self,
        _params: rustpad_v1::GetLengthParams,
        mut results: rustpad_v1::GetLengthResults,
    ) -> Promise<(), capnp::Error> {
        let len = self.session.inner.state.borrow().doc.char_len() as u64;
        results.get().set_length(len);
        Promise::ok(())
    }

    // ---------- Cursor + selection ----------

    fn get_cursor(
        &mut self,
        _params: rustpad_v1::GetCursorParams,
        mut results: rustpad_v1::GetCursorResults,
    ) -> Promise<(), capnp::Error> {
        results.get().set_offset(self.session.get_cursor());
        Promise::ok(())
    }

    fn set_cursor(
        &mut self,
        params: rustpad_v1::SetCursorParams,
        mut results: rustpad_v1::SetCursorResults,
    ) -> Promise<(), capnp::Error> {
        let off = pry!(params.get()).get_offset();
        let session = self.session.clone();
        Promise::from_future(async move {
            let out = session.set_cursor(off).await;
            results.get().set_offset(out as u64);
            Ok(())
        })
    }

    fn move_cursor(
        &mut self,
        params: rustpad_v1::MoveCursorParams,
        mut results: rustpad_v1::MoveCursorResults,
    ) -> Promise<(), capnp::Error> {
        let delta = pry!(params.get()).get_delta();
        let session = self.session.clone();
        Promise::from_future(async move {
            let out = session.move_cursor(delta).await;
            results.get().set_offset(out as u64);
            Ok(())
        })
    }

    fn jump_to_line(
        &mut self,
        params: rustpad_v1::JumpToLineParams,
        mut results: rustpad_v1::JumpToLineResults,
    ) -> Promise<(), capnp::Error> {
        let line = pry!(params.get()).get_line();
        let off = self.session.inner.state.borrow().doc.line_start_offset(line);
        let session = self.session.clone();
        Promise::from_future(async move {
            let out = session.set_cursor(off as u64).await;
            results.get().set_offset(out as u64);
            Ok(())
        })
    }

    fn get_selection(
        &mut self,
        _params: rustpad_v1::GetSelectionParams,
        mut results: rustpad_v1::GetSelectionResults,
    ) -> Promise<(), capnp::Error> {
        let (a, b) = self.session.get_selection();
        let mut r = results.get();
        r.set_start(a);
        r.set_end(b);
        Promise::ok(())
    }

    fn set_selection(
        &mut self,
        params: rustpad_v1::SetSelectionParams,
        mut results: rustpad_v1::SetSelectionResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let start = p.get_start();
        let end = p.get_end();
        let session = self.session.clone();
        Promise::from_future(async move {
            let (a, b) = session.set_selection(start, end).await;
            let mut r = results.get();
            r.set_start(a as u64);
            r.set_end(b as u64);
            Ok(())
        })
    }

    fn select_line(
        &mut self,
        params: rustpad_v1::SelectLineParams,
        mut results: rustpad_v1::SelectLineResults,
    ) -> Promise<(), capnp::Error> {
        let line = pry!(params.get()).get_line();
        let (a, b) = self.session.inner.state.borrow().doc.line_range(line);
        let session = self.session.clone();
        Promise::from_future(async move {
            let (lo, hi) = session.set_selection(a as u64, b as u64).await;
            let mut r = results.get();
            r.set_start(lo as u64);
            r.set_end(hi as u64);
            Ok(())
        })
    }

    fn select_all(
        &mut self,
        _params: rustpad_v1::SelectAllParams,
        mut results: rustpad_v1::SelectAllResults,
    ) -> Promise<(), capnp::Error> {
        let len = self.session.inner.state.borrow().doc.char_len();
        let session = self.session.clone();
        Promise::from_future(async move {
            let (lo, hi) = session.set_selection(0, len as u64).await;
            let mut r = results.get();
            r.set_start(lo as u64);
            r.set_end(hi as u64);
            Ok(())
        })
    }

    // ---------- Edits ----------

    fn insert_at_cursor(
        &mut self,
        params: rustpad_v1::InsertAtCursorParams,
        mut results: rustpad_v1::InsertAtCursorResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        let session = self.session.clone();
        Promise::from_future(async move {
            let cursor = session.insert_at_cursor(&text).await.map_err(fail)?;
            results.get().set_cursor(cursor as u64);
            Ok(())
        })
    }

    fn replace_selection(
        &mut self,
        params: rustpad_v1::ReplaceSelectionParams,
        mut results: rustpad_v1::ReplaceSelectionResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        let session = self.session.clone();
        Promise::from_future(async move {
            let cursor = session.replace_selection(&text).await.map_err(fail)?;
            results.get().set_cursor(cursor as u64);
            Ok(())
        })
    }

    fn delete_selection(
        &mut self,
        _params: rustpad_v1::DeleteSelectionParams,
        mut results: rustpad_v1::DeleteSelectionResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let session = self.session.clone();
        Promise::from_future(async move {
            let cursor = session.delete_selection().await.map_err(fail)?;
            results.get().set_cursor(cursor as u64);
            Ok(())
        })
    }

    fn append_text(
        &mut self,
        params: rustpad_v1::AppendTextParams,
        _results: rustpad_v1::AppendTextResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        let session = self.session.clone();
        Promise::from_future(async move {
            session.append_text(&text).await.map_err(fail)?;
            Ok(())
        })
    }

    // ---------- Search ----------

    fn search(
        &mut self,
        params: rustpad_v1::SearchParams,
        mut results: rustpad_v1::SearchResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        let regex = p.get_regex();
        let case_sensitive = p.get_case_sensitive();
        let limit = p.get_limit() as usize;

        let re = match build_regex(&pattern, regex, case_sensitive) {
            Ok(r) => r,
            Err(e) => return Promise::err(fail(e)),
        };
        let s = self.session.inner.state.borrow();
        let matches = find_all(&s.doc.text, &s.doc.line_starts, &re, 0, limit);
        write_matches(results.get(), &matches);
        Promise::ok(())
    }

    fn find_next(
        &mut self,
        params: rustpad_v1::FindNextParams,
        mut results: rustpad_v1::FindNextResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        let regex = p.get_regex();
        let case_sensitive = p.get_case_sensitive();
        let re = match build_regex(&pattern, regex, case_sensitive) {
            Ok(r) => r,
            Err(e) => return Promise::err(fail(e)),
        };

        let (cursor, from_byte) = {
            let s = self.session.inner.state.borrow();
            let cur = s.cursor;
            let from_byte = char_to_byte(&s.doc.text, cur);
            (cur, from_byte)
        };
        let found = {
            let s = self.session.inner.state.borrow();
            find_all(&s.doc.text, &s.doc.line_starts, &re, from_byte, 1)
                .into_iter()
                .next()
        };
        let session = self.session.clone();
        let _ = cursor;
        Promise::from_future(async move {
            match found {
                Some(m) => {
                    // Select the match: cursor at match end, selection over match.
                    let _ = session.set_selection(m.offset as u64, (m.offset + m.length) as u64).await;
                    let mut r = results.get();
                    r.set_found(true);
                    let mut mb = r.init_match();
                    mb.set_offset(m.offset as u64);
                    mb.set_length(m.length as u64);
                    mb.set_line(m.line);
                    mb.set_column(m.column);
                    mb.set_text(&m.text);
                }
                None => {
                    results.get().set_found(false);
                }
            }
            Ok(())
        })
    }

    fn search_replace(
        &mut self,
        params: rustpad_v1::SearchReplaceParams,
        mut results: rustpad_v1::SearchReplaceResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        let replacement = pry!(pry!(p.get_replacement()).to_str()).to_string();
        let regex = p.get_regex();
        let case_sensitive = p.get_case_sensitive();
        let all = p.get_all();
        let re = match build_regex(&pattern, regex, case_sensitive) {
            Ok(r) => r,
            Err(e) => return Promise::err(fail(e)),
        };

        // Build a single OT op covering all replacements, in order.
        let (op, count) = {
            let s = self.session.inner.state.borrow();
            let text = &s.doc.text;
            let limit = if all { 0 } else { 1 };
            let matches = find_all(text, &s.doc.line_starts, &re, 0, limit);
            if matches.is_empty() {
                (None, 0u32)
            } else {
                let mut op = OperationSeq::default();
                let mut last_end: u32 = 0;
                let doc_len = s.doc.char_len();
                for m in &matches {
                    if m.offset > last_end {
                        op.retain((m.offset - last_end) as u64);
                    }
                    op.delete(m.length as u64);
                    // Regex replacement with capture refs ($1, $2, ...).
                    let rep = if regex {
                        re.replace(&m.text, replacement.as_str()).to_string()
                    } else {
                        replacement.clone()
                    };
                    op.insert(&rep);
                    last_end = m.offset + m.length;
                }
                if doc_len > last_end {
                    op.retain((doc_len - last_end) as u64);
                }
                (Some(op), matches.len() as u32)
            }
        };
        let session = self.session.clone();
        Promise::from_future(async move {
            if let Some(op) = op {
                session.submit_op(op).await.map_err(fail)?;
            }
            results.get().set_count(count);
            Ok(())
        })
    }

    // ---------- Streaming writer ----------

    fn open_writer(
        &mut self,
        _params: rustpad_v1::OpenWriterParams,
        mut results: rustpad_v1::OpenWriterResults,
    ) -> Promise<(), capnp::Error> {
        // The returned TextWriter is a write surface: minting one from a
        // read-only cap would launder away the rights check.
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let writer = WriterImpl { session: self.session.clone() };
        let cap: text_writer::Client = capnp_rpc::new_client(writer);
        results.get().set_writer(cap);
        Promise::ok(())
    }

    // ---------- listen ----------

    fn listen(
        &mut self,
        params: rustpad_v1::ListenParams,
        mut results: rustpad_v1::ListenResults,
    ) -> Promise<(), capnp::Error> {
        let listener = pry!(pry!(params.get()).get_listener());
        let sub = ListenSubscription::start(self.session.clone(), listener);
        let cap: subscription::Client = capnp_rpc::new_client(sub);
        results.get().set_subscription(cap);
        Promise::ok(())
    }

    // ---------- watch (durable; docs/durable-held-caps.md) ----------

    fn watch(
        &mut self,
        params: rustpad_v1::WatchParams,
        mut results: rustpad_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let notify_hook = pry!((|| {
            Ok::<_, capnp::Error>(
                params
                    .get()?
                    .get_req()?
                    .get_notify_me()
                    .get_as_capability::<darude_runtime::persistent::Client>()?
                    .into_client_hook(),
            )
        })());
        // Seed the scope with the hash of the pad as of registration, so
        // the first poll fires only on a real change — not on "the pad
        // has text". The cap's mirror is in lockstep with the server, so
        // hashing it matches what the poller reads over /api/text.
        let scope = WatchScope {
            text_hash: text_hash(&self.session.inner.state.borrow().doc.text),
        };
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: rustpad_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl rustpad_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: rustpad_v1::watch::StopParams,
        _results: rustpad_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

fn write_matches(builder: rustpad_v1::search_results::Builder, matches: &[MatchInfo]) {
    let mut list = builder.init_matches(matches.len() as u32);
    for (i, m) in matches.iter().enumerate() {
        let mut e = list.reborrow().get(i as u32);
        e.set_offset(m.offset as u64);
        e.set_length(m.length as u64);
        e.set_line(m.line);
        e.set_column(m.column);
        e.set_text(&m.text);
    }
}

// =============================================================
// Streaming writer: TextWriter backed by appendText.
// =============================================================

struct WriterImpl {
    session: Rc<PadSession>,
}

impl text_writer::Server for WriterImpl {
    fn append(
        &mut self,
        params: text_writer::AppendParams,
        _results: text_writer::AppendResults,
    ) -> Promise<(), capnp::Error> {
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        let session = self.session.clone();
        Promise::from_future(async move {
            session.append_text(&text).await.map_err(fail)?;
            Ok(())
        })
    }
}

// =============================================================
// Listen subscription: forwards every accepted op summary to a
// ChangeListener.
// =============================================================

struct ListenSubscription {
    /// Dropping this sender closes the receiver in run_listen, which
    /// exits the select! and lets the task return.
    _cancel: tokio::sync::oneshot::Sender<()>,
    /// Held so the JoinHandle isn't detached; we don't need to abort
    /// it explicitly because the cancel channel closure is the
    /// shutdown signal.
    _task: tokio::task::JoinHandle<()>,
}

impl ListenSubscription {
    fn start(session: Rc<PadSession>, listener: change_listener::Client) -> Self {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_local(async move {
            run_listen(session, listener, cancel_rx).await;
        });
        Self { _cancel: cancel_tx, _task: task }
    }
}

impl subscription::Server for ListenSubscription {}

async fn run_listen(
    session: Rc<PadSession>,
    listener: change_listener::Client,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) {
    let mut last_revision = session.inner.state.borrow().doc.revision;
    loop {
        tokio::select! {
            _ = &mut cancel => break,
            _ = session.inner.notify.notified() => {}
        }
        let cur = session.inner.state.borrow().doc.revision;
        if cur > last_revision {
            let description = format!("revision {} → {} ({} chars)", last_revision, cur, session.inner.state.borrow().doc.char_len());
            last_revision = cur;
            let mut req = listener.changed_request();
            req.get().set_description(&description);
            if let Err(e) = req.send().promise.await {
                tracing::debug!("listener.changed failed (assuming cap dropped): {e}");
                break;
            }
        }
    }
}

// =============================================================
// main: connect to platformd, register the root cap.
// =============================================================

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. The pad is one document
        // with no change feed, so the poller re-reads the full text over
        // rustpad-server's /api/text endpoint and fires when its hash moves.
        let watches: Watches =
            WatchSet::load("rustpad.changed", darude_runtime::watch::default_run_dir());
        {
            let http = reqwest::Client::builder().no_proxy().build()?;
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, _cursor| {
                    let http = http.clone();
                    async move {
                        let hash = text_hash(&fetch_pad_text(&http).await?);
                        if hash == scope.text_hash {
                            return Ok(None);
                        }
                        // Changed: fire with the detection time as the opaque
                        // cursor and carry the new hash forward in the scope.
                        Ok(Some(Hit {
                            next_cursor: now_millis(),
                            scope: Some(WatchScope { text_hash: hash }),
                            extras: Vec::new(),
                        }))
                    }
                },
            ));
        }

        // Every session opens its own PadSession against
        // rustpad-server with identity = principal.display(). Each
        // session's RustpadCap is independent — cursor + ClientInfo
        // attribution belong to the principal, not the cap stack.
        let factory: darude_runtime::sessions::SessionFactory = {
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let watches = watches.clone();
                Box::pin(async move {
                    // Mutating methods require an explicit `write` right;
                    // a `read`-only cap gets a read-only view. An owner
                    // session carries `write` concretely (grain_owner_roles).
                    let can_write = rights_allow_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2). Bind each back to its watch.
                    watches.rearm(&mut ctx.restored);

                    let identity = ctx.principal.display().to_string();
                    let session = PadSession::open(identity)
                        .await
                        .map_err(|e| anyhow!("open session: {e}"))?;
                    let cap = RustpadCap::new(session, watches.clone(), can_write);
                    let client: rustpad_v1::Client = capnp_rpc::new_client(cap);
                    Ok(SessionProvides::new()
                        .add_with_schema(
                            "rustpad.v1",
                            client.into_client_hook(),
                            <rustpad_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                            RUSTPAD_V1_SCHEMA.to_vec(),
                        ))
                })
            })
        };
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("rustpad-bridge: serve_sessions ended: {e}");
            }
        });

        tracing::info!("rustpad-bridge: ready (sessions enabled)");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_hash_is_stable() {
        // FNV-1a of empty input is the offset basis — a fixed value, so
        // a hash recorded in watches.json stays comparable across runs
        // (std's DefaultHasher is per-process-seeded; this must not be).
        assert_eq!(text_hash(""), "cbf29ce484222325");
        assert_eq!(text_hash("hello pad"), text_hash("hello pad"));
    }

    #[test]
    fn rights_allow_write_needs_write() {
        // `write` unlocks mutation; `read` alone (or any unrelated right)
        // does not — the declared-rights contract the session factory
        // freezes into each cap. An owner session carries `write`
        // concretely (grain_owner_roles), so it's covered by this same
        // check; a bare `owner` marker never appears on a real grant.
        assert!(rights_allow_write(&["write"]));
        assert!(rights_allow_write(&["read", "write", "owner"]));
        assert!(!rights_allow_write(&["read"]));
        assert!(!rights_allow_write(&["owner"]));
        assert!(!rights_allow_write::<&str>(&[]));
        // No substring/prefix leniency: rights match exactly.
        assert!(!rights_allow_write(&["writer", "read-write"]));
    }

    #[test]
    fn text_hash_discriminates() {
        assert_ne!(text_hash("hello pad"), text_hash("hello pad!"));
        assert_ne!(text_hash(""), text_hash(" "));
        // Unicode text hashes over bytes, not chars — still distinct.
        assert_ne!(text_hash("héllo"), text_hash("hello"));
    }
}

