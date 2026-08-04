// HedgeDoc bridge — capnp `hedgedoc.v1` ↔ HedgeDoc's socket.io OT stream.
//
// Architecture
// ============
// Each capnp cap minted by this grain (one per session handshake) is
// backed by its own socket.io connection to HedgeDoc's realtime server
// and an in-memory UTF-16 mirror of the single note. Reads (getText,
// getLength, getRange) answer from the mirror with no network. Edits
// compose one OT `TextOperation` against the mirror and submit it on the
// same `operation`/`ack` channel the browser editor uses, so an agent
// and a human editing the same note converge.
//
// Why this is more involved than the rustpad bridge:
//
//   * Transport. HedgeDoc speaks socket.io v4 (Engine.IO v4 framing),
//     not rustpad's bare JSON-over-WebSocket. The `sio` module hand-rolls
//     the subset we need (OPEN handshake, CONNECT, `42[...]` events,
//     ping/pong) over tokio-tungstenite.
//   * Auth. `io.use(realtime.secure)` hard-rejects a cookieless socket
//     ("AUTH failed: No cookie transmitted"). We first GET /note over HTTP
//     to mint a signed `connect.sid` (and to auto-create the note), then
//     replay that cookie on the socket.io handshake.
//   * OT in UTF-16. HedgeDoc's ot.js counts in UTF-16 code units (JS
//     `String.length`); the `ot` module is a faithful port of ot.js's
//     TextOperation + Client state machine working in UTF-16 units, so
//     our ops are byte-for-byte wire-compatible with the server.
//
// Identity: the socket.io handshake carries `X-Darude-Display-Name`
// (= the session principal's display name), which the grain's
// 00-darude-display-name patch turns into the editor's guest name — the
// agent shows up as a labeled collaborator.

use anyhow::{anyhow, bail, Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use darude_runtime::{change_listener, subscription, text_writer};
// hedgedoc.v1 is THIS bridge's own interface (not in darude_wire). build.rs
// generates its types here from hedgedoc-v1.capnp, with the shared
// text-writer/change-listener types resolved to darude_wire via crate_provides.
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod hedgedoc_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/hedgedoc_v1_capnp.rs"));
}
use hedgedoc_v1_capnp::hedgedoc_v1;
// The self-contained CGR bytes the bridge ships as OpaqueCap.schema at
// handshake, so the platform learns hedgedoc.v1 at runtime (persist + rehydrate)
// without compiling it in.
const HEDGEDOC_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hedgedoc-v1.schema.bin"));
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::HeaderName;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type WsStream = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

/// HedgeDoc binds loopback TCP 3000 inside the grain netns.
const HOST: &str = "127.0.0.1:3000";
/// The single-document patch pins the grain to one note under the fixed
/// free-URL alias `note`. We address the same one on the handshake.
const NOTE_ALIAS: &str = "note";
/// How long to wait for the socket.io CONNECT + first `doc` frame.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an edit waits for its `ack` before giving up.
const ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the durable-watch poller re-reads the note while the grain
/// is awake (a loopback HTTP GET; cheap).
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);

// =====================================================================
// ot — UTF-16 port of HedgeDoc's lib/ot/{text-operation,client}.js.
//
// TextOperation components count in UTF-16 code units, matching ot.js's
// `String.length` semantics, so `to_json`/`from_json` are wire-identical
// to what the server's TextOperation.fromJSON/toJSON produce/consume.
// =====================================================================
mod ot {
    use anyhow::{bail, Result};
    use serde_json::Value;

    /// A single op component. Retain/Delete carry UTF-16 unit counts;
    /// Insert carries UTF-16 code units (so slicing is exact).
    #[derive(Clone, Debug, PartialEq)]
    pub enum Component {
        Retain(u32),
        Insert(Vec<u16>),
        Delete(u32),
    }
    use Component::*;

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct TextOp {
        pub ops: Vec<Component>,
        pub base_len: u64,
        pub target_len: u64,
    }

    pub fn to_utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    pub fn from_utf16(u: &[u16]) -> String {
        String::from_utf16_lossy(u)
    }

    impl TextOp {
        pub fn new() -> Self {
            Self::default()
        }

        // --- builders (port of ot.js retain/insert/delete) ---

        pub fn retain(&mut self, n: u32) -> &mut Self {
            if n == 0 {
                return self;
            }
            self.base_len += n as u64;
            self.target_len += n as u64;
            if let Some(Retain(last)) = self.ops.last_mut() {
                *last += n;
            } else {
                self.ops.push(Retain(n));
            }
            self
        }

        pub fn insert(&mut self, s: &[u16]) -> &mut Self {
            if s.is_empty() {
                return self;
            }
            self.target_len += s.len() as u64;
            let n = self.ops.len();
            match self.ops.last() {
                Some(Insert(_)) => {
                    if let Some(Insert(prev)) = self.ops.last_mut() {
                        prev.extend_from_slice(s);
                    }
                }
                Some(Delete(_)) => {
                    // ot.js enforces insert-before-delete ordering so that
                    // operations with the same effect compare equal.
                    if n >= 2 {
                        if let Some(Insert(prev)) = self.ops.get_mut(n - 2) {
                            prev.extend_from_slice(s);
                            return self;
                        }
                    }
                    self.ops.insert(n - 1, Insert(s.to_vec()));
                }
                _ => self.ops.push(Insert(s.to_vec())),
            }
            self
        }

        pub fn delete(&mut self, n: u32) -> &mut Self {
            if n == 0 {
                return self;
            }
            self.base_len += n as u64;
            if let Some(Delete(last)) = self.ops.last_mut() {
                *last += n;
            } else {
                self.ops.push(Delete(n));
            }
            self
        }

        /// No effect: empty, or a single retain spanning the document.
        pub fn is_noop(&self) -> bool {
            self.ops.is_empty() || (self.ops.len() == 1 && matches!(self.ops[0], Retain(_)))
        }

        /// Apply to a UTF-16 document, returning the new document.
        pub fn apply(&self, doc: &[u16]) -> Result<Vec<u16>> {
            if doc.len() as u64 != self.base_len {
                bail!(
                    "op base length {} != document length {}",
                    self.base_len,
                    doc.len()
                );
            }
            let mut out: Vec<u16> = Vec::with_capacity(self.target_len as usize);
            let mut idx = 0usize;
            for c in &self.ops {
                match c {
                    Retain(n) => {
                        let end = idx + *n as usize;
                        if end > doc.len() {
                            bail!("retain past end of document");
                        }
                        out.extend_from_slice(&doc[idx..end]);
                        idx = end;
                    }
                    Insert(s) => out.extend_from_slice(s),
                    Delete(n) => idx += *n as usize,
                }
            }
            if idx != doc.len() {
                bail!("op did not span the whole document");
            }
            Ok(out)
        }

        pub fn to_json(&self) -> Value {
            let mut arr = Vec::with_capacity(self.ops.len());
            for c in &self.ops {
                match c {
                    Retain(n) => arr.push(Value::from(*n)),
                    Delete(n) => arr.push(Value::from(-(*n as i64))),
                    Insert(s) => arr.push(Value::from(from_utf16(s))),
                }
            }
            Value::Array(arr)
        }

        pub fn from_json(arr: &[Value]) -> Result<Self> {
            let mut op = TextOp::new();
            for v in arr {
                if let Some(s) = v.as_str() {
                    op.insert(&to_utf16(s));
                } else if let Some(n) = v.as_i64() {
                    if n > 0 {
                        op.retain(n as u32);
                    } else if n < 0 {
                        op.delete((-n) as u32);
                    }
                } else {
                    bail!("unknown op component: {v}");
                }
            }
            Ok(op)
        }

        /// Compose: an op equivalent to applying `self` then `other`.
        /// Port of ot.js TextOperation.prototype.compose.
        pub fn compose(&self, other: &TextOp) -> Result<TextOp> {
            if self.target_len != other.base_len {
                bail!("compose: target_len {} != base_len {}", self.target_len, other.base_len);
            }
            let mut op = TextOp::new();
            let (a, b) = (&self.ops, &other.ops);
            let (mut i1, mut i2) = (1usize, 1usize);
            let mut op1 = a.first().cloned();
            let mut op2 = b.first().cloned();
            loop {
                match (op1.clone(), op2.clone()) {
                    (None, None) => break,
                    (Some(Delete(n)), _) => {
                        op.delete(n);
                        op1 = a.get(i1).cloned();
                        i1 += 1;
                    }
                    (_, Some(Insert(s))) => {
                        op.insert(&s);
                        op2 = b.get(i2).cloned();
                        i2 += 1;
                    }
                    (None, _) => bail!("compose: first operation is too short"),
                    (_, None) => bail!("compose: first operation is too long"),
                    (Some(Retain(r1)), Some(Retain(r2))) => {
                        if r1 > r2 {
                            op.retain(r2);
                            op1 = Some(Retain(r1 - r2));
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else if r1 == r2 {
                            op.retain(r1);
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else {
                            op.retain(r1);
                            op2 = Some(Retain(r2 - r1));
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                        }
                    }
                    (Some(Insert(s)), Some(Delete(d))) => {
                        let slen = s.len() as u32;
                        if slen > d {
                            op1 = Some(Insert(s[d as usize..].to_vec()));
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else if slen == d {
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else {
                            op2 = Some(Delete(d - slen));
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                        }
                    }
                    (Some(Insert(s)), Some(Retain(r2))) => {
                        let slen = s.len() as u32;
                        if slen > r2 {
                            op.insert(&s[..r2 as usize]);
                            op1 = Some(Insert(s[r2 as usize..].to_vec()));
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else if slen == r2 {
                            op.insert(&s);
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else {
                            op.insert(&s);
                            op2 = Some(Retain(r2 - slen));
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                        }
                    }
                    (Some(Retain(r1)), Some(Delete(d))) => {
                        if r1 > d {
                            op.delete(d);
                            op1 = Some(Retain(r1 - d));
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else if r1 == d {
                            op.delete(d);
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                            op2 = b.get(i2).cloned();
                            i2 += 1;
                        } else {
                            op.delete(r1);
                            op2 = Some(Delete(d - r1));
                            op1 = a.get(i1).cloned();
                            i1 += 1;
                        }
                    }
                }
            }
            Ok(op)
        }

        /// Transform two concurrent ops A,B into (A',B') with
        /// apply(apply(S,A),B') == apply(apply(S,B),A'). Port of ot.js
        /// TextOperation.transform.
        pub fn transform(a: &TextOp, b: &TextOp) -> Result<(TextOp, TextOp)> {
            if a.base_len != b.base_len {
                bail!("transform: base lengths differ ({} vs {})", a.base_len, b.base_len);
            }
            let mut ap = TextOp::new();
            let mut bp = TextOp::new();
            let (o1, o2) = (&a.ops, &b.ops);
            let (mut i1, mut i2) = (1usize, 1usize);
            let mut op1 = o1.first().cloned();
            let mut op2 = o2.first().cloned();
            loop {
                match (op1.clone(), op2.clone()) {
                    (None, None) => break,
                    (Some(Insert(s)), _) => {
                        ap.insert(&s);
                        bp.retain(s.len() as u32);
                        op1 = o1.get(i1).cloned();
                        i1 += 1;
                    }
                    (_, Some(Insert(s))) => {
                        ap.retain(s.len() as u32);
                        bp.insert(&s);
                        op2 = o2.get(i2).cloned();
                        i2 += 1;
                    }
                    (None, _) => bail!("transform: first operation is too short"),
                    (_, None) => bail!("transform: first operation is too long"),
                    (Some(Retain(r1)), Some(Retain(r2))) => {
                        let minl;
                        if r1 > r2 {
                            minl = r2;
                            op1 = Some(Retain(r1 - r2));
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else if r1 == r2 {
                            minl = r2;
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else {
                            minl = r1;
                            op2 = Some(Retain(r2 - r1));
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                        }
                        ap.retain(minl);
                        bp.retain(minl);
                    }
                    (Some(Delete(d1)), Some(Delete(d2))) => {
                        if d1 > d2 {
                            op1 = Some(Delete(d1 - d2));
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else if d1 == d2 {
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else {
                            op2 = Some(Delete(d2 - d1));
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                        }
                    }
                    (Some(Delete(d1)), Some(Retain(r2))) => {
                        let minl;
                        if d1 > r2 {
                            minl = r2;
                            op1 = Some(Delete(d1 - r2));
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else if d1 == r2 {
                            minl = r2;
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else {
                            minl = d1;
                            op2 = Some(Retain(r2 - d1));
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                        }
                        ap.delete(minl);
                    }
                    (Some(Retain(r1)), Some(Delete(d2))) => {
                        let minl;
                        if r1 > d2 {
                            minl = d2;
                            op1 = Some(Retain(r1 - d2));
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else if r1 == d2 {
                            minl = r1;
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                            op2 = o2.get(i2).cloned();
                            i2 += 1;
                        } else {
                            minl = r1;
                            op2 = Some(Delete(d2 - r1));
                            op1 = o1.get(i1).cloned();
                            i1 += 1;
                        }
                        bp.delete(minl);
                    }
                }
            }
            Ok((ap, bp))
        }
    }

    /// The ot.js Client synchronization state machine (Synchronized,
    /// AwaitingConfirm, AwaitingWithBuffer). The Stale states are folded
    /// into best-effort handling — a single in-order bridge client never
    /// sees a revision gap > 1 in normal operation.
    #[derive(Debug)]
    pub enum SyncState {
        Synchronized,
        AwaitingConfirm { outstanding: TextOp },
        AwaitingWithBuffer { outstanding: TextOp, buffer: TextOp },
    }

    /// The mirror + sync state for one cap's connection.
    pub struct SyncCore {
        pub doc: Vec<u16>,
        /// Next expected server revision (== operations.length seen).
        pub revision: u64,
        pub state: SyncState,
    }

    impl SyncCore {
        pub fn new(doc: Vec<u16>, revision: u64) -> Self {
            Self { doc, revision, state: SyncState::Synchronized }
        }

        /// Re-seed from a server `doc` frame (initial load or a forced
        /// resync after a server-side error).
        pub fn reset(&mut self, doc: Vec<u16>, revision: u64) {
            self.doc = doc;
            self.revision = revision;
            self.state = SyncState::Synchronized;
        }

        /// Local edit: apply to the mirror immediately (we are the
        /// editor), then advance the sync state. Returns the op to send
        /// to the server, if any.
        pub fn apply_client(&mut self, op: TextOp) -> Result<Option<(u64, TextOp)>> {
            self.doc = op.apply(&self.doc)?;
            let state = std::mem::replace(&mut self.state, SyncState::Synchronized);
            let (new_state, send) = match state {
                SyncState::Synchronized => (
                    SyncState::AwaitingConfirm { outstanding: op.clone() },
                    Some((self.revision, op)),
                ),
                SyncState::AwaitingConfirm { outstanding } => (
                    SyncState::AwaitingWithBuffer { outstanding, buffer: op },
                    None,
                ),
                SyncState::AwaitingWithBuffer { outstanding, buffer } => {
                    let buffer = buffer.compose(&op)?;
                    (SyncState::AwaitingWithBuffer { outstanding, buffer }, None)
                }
            };
            self.state = new_state;
            Ok(send)
        }

        /// A remote operation arrived. Transform it through any pending
        /// local ops and apply the result to the mirror.
        pub fn apply_server(&mut self, revision: u64, op: TextOp) -> Result<()> {
            if revision > self.revision + 1 {
                tracing::warn!(
                    "server op revision gap: {revision} (have {}); best-effort apply",
                    self.revision
                );
            }
            let state = std::mem::replace(&mut self.state, SyncState::Synchronized);
            let new_state = match state {
                SyncState::Synchronized => {
                    self.revision = revision;
                    self.doc = op.apply(&self.doc)?;
                    SyncState::Synchronized
                }
                SyncState::AwaitingConfirm { outstanding } => {
                    self.revision = revision;
                    let (outp, opp) = TextOp::transform(&outstanding, &op)?;
                    self.doc = opp.apply(&self.doc)?;
                    SyncState::AwaitingConfirm { outstanding: outp }
                }
                SyncState::AwaitingWithBuffer { outstanding, buffer } => {
                    self.revision = revision;
                    let (outp, a) = TextOp::transform(&outstanding, &op)?;
                    let (bufp, opp) = TextOp::transform(&buffer, &a)?;
                    self.doc = opp.apply(&self.doc)?;
                    SyncState::AwaitingWithBuffer { outstanding: outp, buffer: bufp }
                }
            };
            self.state = new_state;
            Ok(())
        }

        /// Our outstanding op was acknowledged. Returns the buffered op
        /// to send next, if we were AwaitingWithBuffer.
        pub fn server_ack(&mut self, revision: u64) -> Option<(u64, TextOp)> {
            let state = std::mem::replace(&mut self.state, SyncState::Synchronized);
            match state {
                SyncState::Synchronized => {
                    tracing::warn!("ack with no pending operation");
                    None
                }
                SyncState::AwaitingConfirm { .. } => {
                    self.revision = revision;
                    None
                }
                SyncState::AwaitingWithBuffer { buffer, .. } => {
                    self.revision = revision;
                    let out = buffer.clone();
                    self.state = SyncState::AwaitingConfirm { outstanding: buffer };
                    Some((revision, out))
                }
            }
        }
    }
}

use ot::{from_utf16, to_utf16, SyncCore, SyncState, TextOp};

// =====================================================================
// sio — minimal socket.io v4 (Engine.IO v4) client over a raw WebSocket.
// =====================================================================
mod sio {
    /// A parsed socket.io `42[...]` event: the event name and its
    /// remaining JSON arguments.
    pub struct Event {
        pub name: String,
        pub args: Vec<serde_json::Value>,
    }

    /// Parse one Engine.IO/Socket.IO text frame. Returns:
    ///   - `Ok(Some(Event))` for a `42[...]` EVENT (default namespace),
    ///   - `Ok(None)` for frames we handle/ignore (open, connect, pong…),
    ///   - and signals an engine ping separately via `is_ping`.
    pub enum Frame {
        EnginePing,        // "2" — must reply "3"
        Event(Event),      // "42[...]"
        Connect,           // "40..." socket.io CONNECT ack
        Disconnect,        // "41" / engine close "1"
        Ignore,
    }

    pub fn parse(frame: &str) -> Frame {
        let bytes = frame.as_bytes();
        match bytes.first() {
            Some(b'2') if frame.len() == 1 => Frame::EnginePing, // engine PING
            Some(b'1') if frame.len() == 1 => Frame::Disconnect, // engine CLOSE
            Some(b'4') => parse_message(&frame[1..]),
            Some(b'0') => Frame::Ignore, // engine OPEN (handled at handshake)
            _ => Frame::Ignore,
        }
    }

    // The body after the leading Engine.IO '4' (MESSAGE) digit is a
    // Socket.IO packet: a leading type digit, an optional namespace, an
    // optional ack id, then the JSON payload.
    fn parse_message(body: &str) -> Frame {
        let mut chars = body.char_indices();
        let Some((_, kind)) = chars.next() else {
            return Frame::Ignore;
        };
        match kind {
            '0' => Frame::Connect,    // CONNECT
            '1' => Frame::Disconnect, // DISCONNECT
            '2' => {
                // EVENT. Skip an optional leading ack id (digits) to the
                // start of the JSON array.
                let rest = &body[1..];
                let json_start = rest.find('[').unwrap_or(0);
                match serde_json::from_str::<serde_json::Value>(&rest[json_start..]) {
                    Ok(serde_json::Value::Array(mut arr)) if !arr.is_empty() => {
                        let name = match arr.remove(0) {
                            serde_json::Value::String(s) => s,
                            _ => return Frame::Ignore,
                        };
                        Frame::Event(Event { name, args: arr })
                    }
                    _ => Frame::Ignore,
                }
            }
            _ => Frame::Ignore,
        }
    }

    /// Encode a client→server EVENT: `42` + JSON array `[name, args…]`.
    pub fn encode_event(name: &str, args: Vec<serde_json::Value>) -> String {
        let mut arr = Vec::with_capacity(args.len() + 1);
        arr.push(serde_json::Value::String(name.to_string()));
        arr.extend(args);
        format!("42{}", serde_json::Value::Array(arr))
    }
}

// =====================================================================
// DocSession — one socket.io connection + mirror + sync state per cap.
// =====================================================================

struct DocSession {
    /// Outbound WS sink, serialized.
    sink: Rc<Mutex<WsSink>>,
    /// Document mirror + OT sync state.
    core: RefCell<SyncCore>,
    /// Notified after any state change (incoming op, ack, resync) so
    /// edit waiters and listeners can re-check.
    notify: Notify,
    /// Serializes bridge edits: one op in flight (through ack) at a time.
    edit_lock: Mutex<()>,
    /// Background tasks (read loop), aborted on Drop.
    tasks: RefCell<Vec<tokio::task::JoinHandle<()>>>,
}

impl Drop for DocSession {
    fn drop(&mut self) {
        for t in self.tasks.borrow_mut().drain(..) {
            t.abort();
        }
    }
}

impl DocSession {
    /// HTTP-fetch a session cookie (and auto-create the note), open the
    /// socket.io connection, await the first `doc`, and spawn the read
    /// loop. Returns once the session is ready to serve calls.
    async fn open(identity: String) -> Result<Rc<Self>> {
        let cookie = fetch_session_cookie().await.context("mint connect.sid")?;
        let (sink, mut stream) = sio_connect(&cookie, &identity)
            .await
            .context("socket.io connect")?;
        let sink = Rc::new(Mutex::new(sink));

        // Bootstrap: read frames until the initial `doc` lands.
        let (doc, revision) = bootstrap_doc(&sink, &mut stream)
            .await
            .context("await initial doc")?;
        tracing::debug!(revision, len = doc.len(), "hedgedoc-bridge: doc loaded");

        let session = Rc::new(Self {
            sink: sink.clone(),
            core: RefCell::new(SyncCore::new(doc, revision)),
            notify: Notify::new(),
            edit_lock: Mutex::new(()),
            tasks: RefCell::new(Vec::new()),
        });

        let read_session = session.clone();
        let task = tokio::task::spawn_local(async move {
            if let Err(e) = read_loop(read_session, stream).await {
                tracing::warn!("hedgedoc-bridge read loop ended: {e}");
            }
        });
        session.tasks.borrow_mut().push(task);
        Ok(session)
    }

    async fn emit_operation(&self, revision: u64, op: &TextOp) -> Result<()> {
        let payload = sio::encode_event("operation", vec![json!(revision), op.to_json(), Value::Null]);
        self.sink.lock().await.send(Message::Text(payload)).await?;
        Ok(())
    }

    /// Build an op against the current mirror (via `build`), apply it
    /// locally, submit it, and await the ack. Returns the new document
    /// length (UTF-16 units).
    async fn submit_edit(
        self: &Rc<Self>,
        build: impl FnOnce(&[u16]) -> TextOp,
    ) -> Result<u64> {
        let _guard = self.edit_lock.lock().await;
        let send = {
            let mut core = self.core.borrow_mut();
            let op = build(&core.doc);
            if op.is_noop() {
                return Ok(core.doc.len() as u64);
            }
            core.apply_client(op)?
        };
        if let Some((rev, op)) = send {
            self.emit_operation(rev, &op).await?;
        }
        // Wait for our op to be acknowledged (state back to Synchronized).
        let deadline = Instant::now() + ACK_TIMEOUT;
        loop {
            if matches!(self.core.borrow().state, SyncState::Synchronized) {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                bail!("timed out waiting for HedgeDoc to ack our edit");
            };
            let _ = tokio::time::timeout(remaining, self.notify.notified()).await;
        }
        Ok(self.core.borrow().doc.len() as u64)
    }
}

// --- HTTP cookie + note bootstrap ------------------------------------

/// GET /note over HTTP to (a) auto-create the single note and (b)
/// capture the signed `connect.sid` the socket.io handshake needs.
async fn fetch_session_cookie() -> Result<String> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = format!("http://{HOST}/{NOTE_ALIAS}");
    // On a fresh instance the fixed note doesn't exist until the first
    // visit: HedgeDoc's free-URL path answers that GET with a bare 302
    // back to the alias (auto-create), and only the FOLLOW-UP request
    // serves the note page with a connect.sid. Found live: the owner
    // session opens ~400ms after ready — before any human visit — so a
    // single un-retried GET made every first session fail. A couple of
    // retries ride out the create (and patch 04's create race).
    for attempt in 0..3 {
        let resp = http.get(&url).send().await.with_context(|| format!("GET {url}"))?;
        for v in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            let Ok(s) = v.to_str() else { continue };
            if let Some(rest) = s.strip_prefix("connect.sid=") {
                let val = rest.split(';').next().unwrap_or(rest);
                return Ok(format!("connect.sid={val}"));
            }
        }
        if !resp.status().is_redirection() {
            break;
        }
        tracing::debug!(attempt, "hedgedoc-bridge: note auto-create redirect, retrying");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    bail!("no connect.sid in HedgeDoc response (is the grain up?)")
}

// --- socket.io handshake ---------------------------------------------

async fn sio_connect(cookie: &str, display_name: &str) -> Result<(WsSink, WsStream)> {
    let url = format!("ws://{HOST}/socket.io/?EIO=4&transport=websocket&noteId={NOTE_ALIAS}");
    let mut request = url.into_client_request().context("build ws request")?;
    let headers = request.headers_mut();
    headers.insert(
        HeaderName::from_static("cookie"),
        HeaderValue::from_str(cookie).context("cookie header")?,
    );
    if !display_name.is_empty() {
        if let Ok(v) = HeaderValue::from_str(display_name) {
            headers.insert(HeaderName::from_static("x-darude-display-name"), v);
        }
    }
    let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request))
        .await
        .map_err(|_| anyhow!("ws connect timeout"))?
        .context("ws connect")?;
    let (mut sink, mut stream) = ws.split();

    // Engine.IO OPEN ('0{...}') then Socket.IO CONNECT.
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    wait_for(&mut stream, deadline, |f| matches!(f.as_bytes().first(), Some(b'0')))
        .await
        .context("await engine.io OPEN")?;
    sink.send(Message::Text("40".to_string())).await.context("send CONNECT")?;
    wait_for(&mut stream, deadline, |f| matches!(sio::parse(f), sio::Frame::Connect))
        .await
        .context("await socket.io CONNECT")?;
    Ok((sink, stream))
}

/// Read text frames until `pred` matches, answering engine pings.
async fn wait_for(
    stream: &mut WsStream,
    deadline: Instant,
    pred: impl Fn(&str) -> bool,
) -> Result<()> {
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            bail!("handshake timed out");
        };
        let frame = match tokio::time::timeout(remaining, next_text(stream)).await {
            Ok(Some(Ok(s))) => s,
            Ok(Some(Err(e))) => return Err(e),
            Ok(None) => bail!("ws closed during handshake"),
            Err(_) => bail!("handshake timed out"),
        };
        if pred(&frame) {
            return Ok(());
        }
    }
}

/// Read frames until the initial `doc` event; seed the mirror from it.
async fn bootstrap_doc(
    sink: &Rc<Mutex<WsSink>>,
    stream: &mut WsStream,
) -> Result<(Vec<u16>, u64)> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            bail!("timed out waiting for doc");
        };
        let frame = match tokio::time::timeout(remaining, next_text(stream)).await {
            Ok(Some(Ok(s))) => s,
            Ok(Some(Err(e))) => return Err(e),
            Ok(None) => bail!("ws closed before doc"),
            Err(_) => bail!("timed out waiting for doc"),
        };
        match sio::parse(&frame) {
            sio::Frame::EnginePing => {
                let _ = sink.lock().await.send(Message::Text("3".to_string())).await;
            }
            sio::Frame::Event(ev) if ev.name == "doc" => {
                let obj = ev.args.first().ok_or_else(|| anyhow!("doc event has no payload"))?;
                let str_field = obj.get("str").and_then(|v| v.as_str()).unwrap_or("");
                let revision = obj.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
                return Ok((to_utf16(str_field), revision));
            }
            sio::Frame::Disconnect => bail!("server disconnected before doc"),
            _ => {}
        }
    }
}

/// Pull the next text frame, skipping WS control/binary frames.
async fn next_text(stream: &mut WsStream) -> Option<Result<String>> {
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(s))) => return Some(Ok(s.to_string())),
            Some(Ok(_)) => continue, // ping/pong/binary/close-handshake
            Some(Err(e)) => return Some(Err(anyhow!("ws read: {e}"))),
            None => return None,
        }
    }
}

// --- read loop -------------------------------------------------------

async fn read_loop(session: Rc<DocSession>, mut stream: WsStream) -> Result<()> {
    while let Some(item) = next_text(&mut stream).await {
        let frame = item?;
        match sio::parse(&frame) {
            sio::Frame::EnginePing => {
                let _ = session.sink.lock().await.send(Message::Text("3".to_string())).await;
            }
            sio::Frame::Disconnect => break,
            sio::Frame::Event(ev) => handle_event(&session, ev).await,
            _ => {}
        }
    }
    Ok(())
}

async fn handle_event(session: &Rc<DocSession>, ev: sio::Event) {
    match ev.name.as_str() {
        // Forced resync / initial reload: re-seed the mirror.
        "doc" => {
            if let Some(obj) = ev.args.first() {
                let s = obj.get("str").and_then(|v| v.as_str()).unwrap_or("");
                let rev = obj.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
                session.core.borrow_mut().reset(to_utf16(s), rev);
                session.notify.notify_waiters();
            }
        }
        // Broadcast of another client's op:
        //   ["operation", clientId, revision, opJson, selection]
        "operation" => {
            let revision = ev.args.get(1).and_then(|v| v.as_u64());
            let op_json = ev.args.get(2).and_then(|v| v.as_array());
            if let (Some(revision), Some(op_json)) = (revision, op_json) {
                match TextOp::from_json(op_json) {
                    Ok(op) => {
                        if let Err(e) = session.core.borrow_mut().apply_server(revision, op) {
                            tracing::warn!("apply remote op: {e}");
                        }
                        session.notify.notify_waiters();
                    }
                    Err(e) => tracing::warn!("parse remote op: {e}"),
                }
            }
        }
        // Our op was accepted: ["ack", revision].
        "ack" => {
            let revision = ev.args.first().and_then(|v| v.as_u64()).unwrap_or(0);
            let resend = session.core.borrow_mut().server_ack(revision);
            session.notify.notify_waiters();
            if let Some((rev, op)) = resend {
                if let Err(e) = session.emit_operation(rev, &op).await {
                    tracing::warn!("resend buffered op: {e}");
                }
            }
        }
        _ => {} // selection / set_name / online users / etc. — not modeled
    }
}

// =====================================================================
// HedgedocCap — the per-cap capnp Server impl.
// =====================================================================

fn fail<E: std::fmt::Display>(e: E) -> capnp::Error {
    capnp::Error::failed(e.to_string())
}

struct HedgedocCap {
    session: Rc<DocSession>,
    /// Whether this cap's grant carries a write-granting right (see
    /// `rights_grant_write`). Frozen at session-handshake time, like the
    /// miniflux bridge: a `read`-only cap can read/listen/watch but not
    /// edit the note or obtain a TextWriter.
    can_write: bool,
    /// Loopback HTTP client for seeding a new watch's content hash —
    /// the same read path the watch poller probes.
    http: reqwest::Client,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

/// Whether a session's grant rights allow mutating the note. The manifest
/// declares `rights: [read, write]`, and the owner session additionally
/// carries the `owner` marker (grain_owner_roles) — so `write` and `owner`
/// are the rights actually minted today. `edit` is accepted too so a
/// share-dialog "edit" spelling keeps working if the vocabulary ever
/// shifts; the HTTP-side realtime patch accepts the same three.
fn rights_grant_write(rights: &[String]) -> bool {
    rights::allow_write(rights) || rights::allows(rights, "edit")
}

impl HedgedocCap {
    /// Reject a mutating call made through a read-only cap. Returns the
    /// guard error to hand straight back as the method's Promise.
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("hedgedoc", "write", self.can_write)
    }
}

impl hedgedoc_v1::Server for HedgedocCap {
    fn get_text(
        &mut self,
        _params: hedgedoc_v1::GetTextParams,
        mut results: hedgedoc_v1::GetTextResults,
    ) -> Promise<(), capnp::Error> {
        let text = from_utf16(&self.session.core.borrow().doc);
        results.get().set_text(text.as_str());
        Promise::ok(())
    }

    fn get_length(
        &mut self,
        _params: hedgedoc_v1::GetLengthParams,
        mut results: hedgedoc_v1::GetLengthResults,
    ) -> Promise<(), capnp::Error> {
        results.get().set_length(self.session.core.borrow().doc.len() as u64);
        Promise::ok(())
    }

    fn get_range(
        &mut self,
        params: hedgedoc_v1::GetRangeParams,
        mut results: hedgedoc_v1::GetRangeResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let offset = p.get_offset();
        let length = p.get_length();
        let doc = &self.session.core.borrow().doc;
        let start = (offset as usize).min(doc.len());
        let end = (start + length as usize).min(doc.len());
        let out = from_utf16(&doc[start..end]);
        results.get().set_text(out.as_str());
        Promise::ok(())
    }

    fn insert_text(
        &mut self,
        params: hedgedoc_v1::InsertTextParams,
        mut results: hedgedoc_v1::InsertTextResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let offset = p.get_offset();
        let text = to_utf16(pry!(pry!(p.get_text()).to_str()));
        let session = self.session.clone();
        Promise::from_future(async move {
            let len = session
                .submit_edit(move |doc| {
                    let off = (offset as usize).min(doc.len()) as u32;
                    let mut op = TextOp::new();
                    op.retain(off).insert(&text).retain(doc.len() as u32 - off);
                    op
                })
                .await
                .map_err(fail)?;
            results.get().set_length(len);
            Ok(())
        })
    }

    fn delete_range(
        &mut self,
        params: hedgedoc_v1::DeleteRangeParams,
        mut results: hedgedoc_v1::DeleteRangeResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let offset = p.get_offset();
        let length = p.get_length();
        let session = self.session.clone();
        Promise::from_future(async move {
            let len = session
                .submit_edit(move |doc| {
                    let off = (offset as usize).min(doc.len());
                    let del = (length as usize).min(doc.len() - off);
                    let mut op = TextOp::new();
                    op.retain(off as u32)
                        .delete(del as u32)
                        .retain((doc.len() - off - del) as u32);
                    op
                })
                .await
                .map_err(fail)?;
            results.get().set_length(len);
            Ok(())
        })
    }

    fn append_text(
        &mut self,
        params: hedgedoc_v1::AppendTextParams,
        _results: hedgedoc_v1::AppendTextResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let text = to_utf16(pry!(pry!(pry!(params.get()).get_text()).to_str()));
        let session = self.session.clone();
        Promise::from_future(async move {
            session
                .submit_edit(move |doc| {
                    let mut op = TextOp::new();
                    op.retain(doc.len() as u32).insert(&text);
                    op
                })
                .await
                .map_err(fail)?;
            Ok(())
        })
    }

    fn replace_all(
        &mut self,
        params: hedgedoc_v1::ReplaceAllParams,
        mut results: hedgedoc_v1::ReplaceAllResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let text = to_utf16(pry!(pry!(pry!(params.get()).get_text()).to_str()));
        let session = self.session.clone();
        Promise::from_future(async move {
            let len = session
                .submit_edit(move |doc| {
                    let mut op = TextOp::new();
                    op.delete(doc.len() as u32).insert(&text);
                    op
                })
                .await
                .map_err(fail)?;
            results.get().set_length(len);
            Ok(())
        })
    }

    fn open_writer(
        &mut self,
        _params: hedgedoc_v1::OpenWriterParams,
        mut results: hedgedoc_v1::OpenWriterResults,
    ) -> Promise<(), capnp::Error> {
        // A TextWriter is a write surface (its append routes to
        // appendText), so vending one needs the write right too.
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let writer = WriterImpl { session: self.session.clone() };
        let cap: text_writer::Client = capnp_rpc::new_client(writer);
        results.get().set_writer(cap);
        Promise::ok(())
    }

    fn listen(
        &mut self,
        params: hedgedoc_v1::ListenParams,
        mut results: hedgedoc_v1::ListenResults,
    ) -> Promise<(), capnp::Error> {
        let listener = pry!(pry!(params.get()).get_listener());
        let sub = ListenSubscription::start(self.session.clone(), listener);
        let cap: subscription::Client = capnp_rpc::new_client(sub);
        results.get().set_subscription(cap);
        Promise::ok(())
    }

    fn watch(
        &mut self,
        params: hedgedoc_v1::WatchParams,
        mut results: hedgedoc_v1::WatchResults,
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
        let http = self.http.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // Seed the scope with the note's current hash — read through
            // the same HTTP path the poller probes — so a fresh watch
            // fires on the first change AFTER registration, not on its
            // first poll.
            let text = fetch_note_text(&http).await.map_err(fail)?;
            let scope = WatchScope { text_hash: fnv1a_hex(&text) };
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: hedgedoc_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

// --- TextWriter backed by appendText ---------------------------------

struct WriterImpl {
    session: Rc<DocSession>,
}

impl text_writer::Server for WriterImpl {
    fn append(
        &mut self,
        params: text_writer::AppendParams,
        _results: text_writer::AppendResults,
    ) -> Promise<(), capnp::Error> {
        let text = to_utf16(pry!(pry!(pry!(params.get()).get_text()).to_str()));
        let session = self.session.clone();
        Promise::from_future(async move {
            session
                .submit_edit(move |doc| {
                    let mut op = TextOp::new();
                    op.retain(doc.len() as u32).insert(&text);
                    op
                })
                .await
                .map_err(fail)?;
            Ok(())
        })
    }
}

// --- listen subscription ---------------------------------------------

struct ListenSubscription {
    _cancel: tokio::sync::oneshot::Sender<()>,
    _task: tokio::task::JoinHandle<()>,
}

impl ListenSubscription {
    fn start(session: Rc<DocSession>, listener: change_listener::Client) -> Self {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_local(run_listen(session, listener, cancel_rx));
        Self { _cancel: cancel_tx, _task: task }
    }
}

impl subscription::Server for ListenSubscription {}

async fn run_listen(
    session: Rc<DocSession>,
    listener: change_listener::Client,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) {
    let mut last_revision = session.core.borrow().revision;
    loop {
        tokio::select! {
            _ = &mut cancel => break,
            _ = session.notify.notified() => {}
        }
        let (cur, len) = {
            let core = session.core.borrow();
            (core.revision, core.doc.len())
        };
        if cur > last_revision {
            let description = format!("revision {last_revision} → {cur} ({len} units)");
            last_revision = cur;
            let mut req = listener.changed_request();
            req.get().set_description(description.as_str());
            if let Err(e) = req.send().promise.await {
                tracing::debug!("listener dropped: {e}");
                break;
            }
        }
    }
}

// --- durable watch (docs/durable-held-caps.md) ------------------------

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop. The grain is one note, so the only probe context a watch needs is
/// the content fingerprint it last fired for.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    /// FNV-1a hex of the note text as of the last fire — seeded at
    /// register time so a fresh watch doesn't fire on its first poll.
    #[serde(default)]
    text_hash: String,
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl hedgedoc_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: hedgedoc_v1::watch::StopParams,
        _results: hedgedoc_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// GET the note's raw markdown over plain HTTP: HedgeDoc serves
/// `note.content` at /<alias>/download, and this anonymous grain
/// (allowAnonymous + defaultPermission=freely) needs no cookie for reads.
/// So the watch poller never opens a socket.io connection of its own and
/// keeps working when no session cap (hence no DocSession) is alive.
async fn fetch_note_text(http: &reqwest::Client) -> Result<String> {
    let url = format!("http://{HOST}/{NOTE_ALIAS}/download");
    let resp = http
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .context("note download")?;
    resp.text().await.context("note download body")
}

/// FNV-1a 64-bit over the note text, hex-encoded: a cheap, stable
/// "did the text change" fingerprint. Not cryptographic — just collision-
/// unlikely enough for change detection, with no new deps.
fn fnv1a_hex(text: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut h = OFFSET_BASIS;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:016x}")
}

// =====================================================================
// main
// =====================================================================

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
        // no_proxy(): the watch probe reads the note on loopback; it must
        // never route via any HTTPS_PROXY the supervisor injects.
        let http = reqwest::Client::builder().no_proxy().build()?;

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. The poller re-downloads
        // the note and fires when its content hash moves.
        let watches: Watches =
            WatchSet::load("hedgedoc.changed", darude_runtime::watch::default_run_dir());
        {
            let http = http.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, _cursor| {
                    let http = http.clone();
                    async move {
                        let text = fetch_note_text(&http).await?;
                        let hash = fnv1a_hex(&text);
                        Ok((hash != scope.text_hash).then(|| Hit {
                            next_cursor: now_millis(),
                            scope: Some(WatchScope { text_hash: hash }),
                            extras: Vec::new(),
                        }))
                    }
                },
            ));
        }

        let factory: darude_runtime::sessions::SessionFactory = {
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let http = http.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    let identity = ctx.principal.display().to_string();

                    // Mutating methods require a write-granting right
                    // (`write`, or the owner session's `owner` marker); a
                    // `read`-only grant gets a read-only view of the note.
                    // Same split the miniflux bridge enforces.
                    let can_write = rights_grant_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2). Bind each back to its watch.
                    // PULL-FIRST re-arm (docs/self-discovery.md step 5):
                    // re-derive each saved token's durable Trigger via
                    // Self.restore. The pushed `restored` re-vend below
                    // stays as the fallback until every consumer is
                    // migrated and the push arm is deleted.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        watches.rearm_from_self(&sc).await;
                    }
                    watches.rearm(&mut ctx.restored);

                    let session = DocSession::open(identity)
                        .await
                        .map_err(|e| anyhow!("open hedgedoc session: {e}"))?;
                    let cap = HedgedocCap { session, can_write, http, watches };
                    let client: hedgedoc_v1::Client = capnp_rpc::new_client(cap);
                    Ok(SessionProvides::new().add_with_schema(
                        "hedgedoc.v1",
                        client.into_client_hook(),
                        <hedgedoc_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        HEDGEDOC_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("hedgedoc-bridge: serve_sessions ended: {e}");
            }
        });
        tracing::info!("hedgedoc-bridge: ready (sessions enabled)");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ot::{from_utf16, to_utf16, SyncCore, TextOp};
    use serde_json::json;

    fn apply_str(op: &TextOp, s: &str) -> String {
        from_utf16(&op.apply(&to_utf16(s)).unwrap())
    }

    #[test]
    fn apply_insert_delete_retain() {
        // "hello world" -> delete "hello ", keep "world", append "!"
        let mut op = TextOp::new();
        op.delete(6).retain(5).insert(&to_utf16("!"));
        assert_eq!(apply_str(&op, "hello world"), "world!");
    }

    #[test]
    fn json_roundtrip_matches_otjs_encoding() {
        // ot.js flat encoding: retain=+n, delete=-n, insert=string.
        let mut op = TextOp::new();
        op.retain(5).insert(&to_utf16("hi")).delete(3);
        assert_eq!(op.to_json(), json!([5, "hi", -3]));
        let back = TextOp::from_json(&[json!(5), json!("hi"), json!(-3)]).unwrap();
        assert_eq!(back.to_json(), json!([5, "hi", -3]));
        assert_eq!(back.base_len, 8);
        assert_eq!(back.target_len, 7);
    }

    #[test]
    fn utf16_counts_astral_chars() {
        // "😀" is one scalar but two UTF-16 units; lengths/offsets are
        // UTF-16, so retaining 2 skips the whole emoji.
        let doc = "😀";
        assert_eq!(to_utf16(doc).len(), 2);
        let mut op = TextOp::new();
        op.retain(2).insert(&to_utf16("x"));
        assert_eq!(apply_str(&op, doc), "😀x");
    }

    #[test]
    fn transform_converges() {
        // Two concurrent inserts at the start of "abc": apply(A,B') ==
        // apply(B,A'). This is the OT convergence property.
        let base = "abc";
        let mut a = TextOp::new();
        a.insert(&to_utf16("X")).retain(3);
        let mut b = TextOp::new();
        b.insert(&to_utf16("Y")).retain(3);
        let (ap, bp) = TextOp::transform(&a, &b).unwrap();
        let left = from_utf16(&bp.apply(&a.apply(&to_utf16(base)).unwrap()).unwrap());
        let right = from_utf16(&ap.apply(&b.apply(&to_utf16(base)).unwrap()).unwrap());
        assert_eq!(left, right);
    }

    #[test]
    fn compose_chains_two_ops() {
        // insert "X" at front, then insert "Y" after it: "XYabc".
        let base = "abc";
        let mut a = TextOp::new();
        a.insert(&to_utf16("X")).retain(3);
        let mut b = TextOp::new();
        b.retain(1).insert(&to_utf16("Y")).retain(3);
        let ab = a.compose(&b).unwrap();
        assert_eq!(apply_str(&ab, base), "XYabc");
    }

    #[test]
    fn client_local_edit_then_remote_converges() {
        // Mirror starts "abc" at rev 0. We locally append "Z" (sent,
        // AwaitingConfirm). A concurrent remote insert "Q" at front
        // arrives at rev 1; transform keeps our buffer consistent. Then
        // our ack at rev 2 returns us to Synchronized. Final doc must be
        // "Qabc" + "Z" == "QabcZ".
        let mut core = SyncCore::new(to_utf16("abc"), 0);
        let mut local = TextOp::new();
        local.retain(3).insert(&to_utf16("Z"));
        let send = core.apply_client(local).unwrap();
        assert!(send.is_some());
        assert_eq!(from_utf16(&core.doc), "abcZ");

        // Remote op is concurrent → based on the pre-our-edit doc ("abc"),
        // so base length 3.
        let mut remote = TextOp::new();
        remote.insert(&to_utf16("Q")).retain(3);
        core.apply_server(1, remote).unwrap();
        assert_eq!(from_utf16(&core.doc), "QabcZ");

        let resend = core.server_ack(2);
        assert!(resend.is_none());
        assert!(matches!(core.state, super::ot::SyncState::Synchronized));
        assert_eq!(core.revision, 2);
    }

    #[test]
    fn parse_event_frame() {
        // A socket.io EVENT frame for ack.
        match super::sio::parse("42[\"ack\",7]") {
            super::sio::Frame::Event(ev) => {
                assert_eq!(ev.name, "ack");
                assert_eq!(ev.args, vec![json!(7)]);
            }
            _ => panic!("expected event"),
        }
        // Engine ping.
        assert!(matches!(super::sio::parse("2"), super::sio::Frame::EnginePing));
        // socket.io CONNECT ack.
        assert!(matches!(super::sio::parse("40{\"sid\":\"x\"}"), super::sio::Frame::Connect));
    }

    #[test]
    fn encode_event_frame() {
        let f = super::sio::encode_event("operation", vec![json!(3), json!([5, "hi"]), json!(null)]);
        assert_eq!(f, "42[\"operation\",3,[5,\"hi\"],null]");
    }

    #[test]
    fn rights_grant_write_matches_manifest_vocabulary() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The manifest declares [read, write]; owner sessions add `owner`.
        assert!(super::rights_grant_write(&s(&["read", "write"])));
        assert!(super::rights_grant_write(&s(&["read", "write", "owner"])));
        assert!(super::rights_grant_write(&s(&["owner"])));
        // Tolerated alias spelling.
        assert!(super::rights_grant_write(&s(&["edit"])));
        // A read-only share (or an empty rights list) must not write.
        assert!(!super::rights_grant_write(&s(&["read"])));
        assert!(!super::rights_grant_write(&s(&[])));
    }

    #[test]
    fn fnv1a_hex_is_stable_and_content_sensitive() {
        // Standard FNV-1a 64 test vectors: the offset basis for "",
        // 0xaf63dc4c8601ec8c for "a". Stability matters — the hash is
        // persisted in watch scopes across restarts.
        assert_eq!(super::fnv1a_hex(""), "cbf29ce484222325");
        assert_eq!(super::fnv1a_hex("a"), "af63dc4c8601ec8c");
        // Same text -> same hash; any edit -> a different hash.
        assert_eq!(super::fnv1a_hex("# note\nbody"), super::fnv1a_hex("# note\nbody"));
        assert_ne!(super::fnv1a_hex("# note\nbody"), super::fnv1a_hex("# note\nbody!"));
        // Watch payloads / persistence themselves are the shared helper's —
        // covered by darude_runtime::watch's own tests.
    }
}
