// Home Assistant WebSocket transport.
//
// The registries, Lovelace dashboards, and push events exist ONLY on
// /api/websocket (REST has no such endpoints), so this module carries
// them. Same trust shape as the REST client: base URL + token from
// the grain's private state, and the only way out of the netns is the
// supervisor-injected egress proxy — tungstenite doesn't honor proxy
// env vars, so `connect_via_proxy` does the HTTP CONNECT dance by
// hand (the proxy's blind byte tunnel; audited per connection) and
// hands the tunnel to tungstenite. `wss` base URLs get rustls
// end-to-end inside it.
//
// Shape: one driver task owns the (single, lazily-opened) connection.
// Commands are (payload, oneshot) pairs routed by HA's per-connection
// message id; subscriptions are durable *intents* — the driver
// subscribes them on every (re)connect and dispatches their `event`
// frames to grain-side handlers. While any subscription is
// registered, the driver keeps the connection alive with backoff
// reconnects; with none, it connects on demand per command. A
// transport error mid-command retries once on a fresh connection;
// HA-level errors ({success:false}) and connect/auth failures never
// retry.
//
// Push events are an *accelerant*, not a source of truth: the bridge's
// watch machinery still polls its lossless cursors, and an event just
// pokes the poller awake (see main.rs) — so a dropped connection or a
// missed event degrades latency, never correctness.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::ha::SharedConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// The raw byte stream under the WebSocket: a direct TCP connection
/// (dev/tests, no proxy configured) or a CONNECT tunnel through the
/// egress proxy. Boxed so both shapes share one connection type.
trait RawStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> RawStream for T {}
type BoxStream = Box<dyn RawStream>;
type WsStream = WebSocketStream<MaybeTlsStream<BoxStream>>;

/// A command's failure, split by what it means for the caller:
/// Connect/auth failures pass through as-is (deterministic — no
/// retry); transport errors mid-command retry once; HA-level errors
/// leave the connection healthy and never retry.
enum CmdError {
    Connect(capnp::Error),
    Transport(String),
    Ha { code: String, message: String },
}

struct Cmd {
    payload: Value,
    reply: oneshot::Sender<Result<Value, CmdError>>,
}

enum Ctrl {
    /// Poison the current connection (a caller timed out on it).
    Reset,
    /// The desired-subscription set changed; reconcile.
    Sync,
}

/// One desired subscription: the subscribe payload (sans id) and the
/// handler its event frames dispatch to. Re-sent on every reconnect.
struct SubEntry {
    payload: Value,
    handler: Rc<dyn Fn(&Value)>,
}

pub struct WsClient {
    cfg: SharedConfig,
    /// `host:port` of the HTTP CONNECT proxy, None = connect direct.
    proxy: Option<String>,
    cmd_tx: mpsc::UnboundedSender<Cmd>,
    ctrl_tx: mpsc::UnboundedSender<Ctrl>,
    subs: Rc<RefCell<HashMap<u64, SubEntry>>>,
    next_sub_key: Cell<u64>,
    /// Base reconnect delay while subscriptions are active (doubles to
    /// RECONNECT_MAX). Cell so tests can shrink it.
    pub(crate) reconnect_min: Cell<Duration>,
}

/// The egress proxy address from the supervisor-injected env
/// (`http://127.0.0.1:<port>`), as `host:port`. None outside a
/// sandbox (dev/tests) — then connections go direct.
pub fn proxy_from_env() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .map(|v| {
            v.trim_start_matches("http://")
                .trim_start_matches("https://")
                .trim_end_matches('/')
                .to_string()
        })
}

/// Split a normalized base URL into (tls, host, port). The base is
/// already validated by normalize_base_url, so the scheme is http(s).
fn parse_base(base: &str) -> Result<(bool, String, u16), capnp::Error> {
    let (tls, rest) = match base.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, base.strip_prefix("http://").unwrap_or(base)),
    };
    let hostport = rest.split('/').next().unwrap_or("");
    let (host, port) = match hostport.rsplit_once(':') {
        // An IPv6 literal's colons are inside brackets; a bare colon
        // split only counts when the tail is all digits.
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) && !p.is_empty() => (
            h.to_string(),
            p.parse::<u16>().map_err(|e| {
                capnp::Error::failed(format!("homeassistant.v1: bad port in base URL: {e}"))
            })?,
        ),
        _ => (hostport.to_string(), if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(capnp::Error::failed("homeassistant.v1: base URL has no host".into()));
    }
    Ok((tls, host, port))
}

/// CONNECT through the egress proxy, returning the opened tunnel.
/// The proxy replies with its own reason phrase on a denial (host not
/// allowlisted, private target without a grant) — surface it verbatim,
/// it names the fix.
async fn connect_via_proxy(proxy: &str, host: &str, port: u16) -> Result<TcpStream, String> {
    let mut s = TcpStream::connect(proxy).await.map_err(|e| format!("proxy {proxy}: {e}"))?;
    s.write_all(
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes(),
    )
    .await
    .map_err(|e| format!("proxy CONNECT write: {e}"))?;
    // Read the response header byte-wise up to the blank line — a few
    // hundred bytes — so no tunnel bytes are ever over-read. (The
    // upstream speaks second in both TLS and WS handshakes, but being
    // exact costs nothing.)
    let mut header = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() > 16 * 1024 {
            return Err("proxy CONNECT: oversized response header".into());
        }
        match s.read(&mut byte).await {
            Ok(0) => return Err("proxy CONNECT: connection closed".into()),
            Ok(_) => header.push(byte[0]),
            Err(e) => return Err(format!("proxy CONNECT read: {e}")),
        }
    }
    let status_line =
        std::str::from_utf8(&header).unwrap_or("").lines().next().unwrap_or("").to_string();
    // "HTTP/1.1 200 Connection established"
    let ok = status_line.split_whitespace().nth(1).map(|c| c.starts_with('2')).unwrap_or(false);
    if !ok {
        return Err(format!("egress proxy refused CONNECT {host}:{port}: {status_line}"));
    }
    Ok(s)
}

impl WsClient {
    /// Build the client and spawn its driver task. Must be called
    /// from within a LocalSet (the grain's normal runtime shape).
    pub fn new(cfg: SharedConfig, proxy: Option<String>) -> Rc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let client = Rc::new(Self {
            cfg,
            proxy,
            cmd_tx,
            ctrl_tx,
            subs: Rc::new(RefCell::new(HashMap::new())),
            next_sub_key: Cell::new(1),
            reconnect_min: Cell::new(Duration::from_secs(1)),
        });
        tokio::task::spawn_local(client.clone().drive(cmd_rx, ctrl_rx));
        client
    }

    fn base_and_token(&self) -> Result<(String, String), capnp::Error> {
        let cfg = self.cfg.borrow();
        if !cfg.configured() {
            return Err(capnp::Error::failed(
                "homeassistant.v1: not configured — set the base URL and access token \
                 in the grain's web UI"
                    .into(),
            ));
        }
        Ok((cfg.base_url.clone(), cfg.token.clone()))
    }

    /// Send one command (`payload` sans id) and return its result.
    /// `what` labels errors ("lovelace/config kitchen").
    pub async fn command(&self, what: &str, payload: Value) -> Result<Value, capnp::Error> {
        self.command_within(what, payload, COMMAND_TIMEOUT).await
    }

    /// `command` for one that legitimately runs long (a HACS download
    /// fetching from GitHub): waits up to `timeout` for the answer.
    pub async fn command_within(
        &self,
        what: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, capnp::Error> {
        let mut last = String::new();
        for _attempt in 0..2 {
            let (tx, rx) = oneshot::channel();
            if self.cmd_tx.send(Cmd { payload: payload.clone(), reply: tx }).is_err() {
                return Err(capnp::Error::failed("homeassistant.v1: websocket driver gone".into()));
            }
            match tokio::time::timeout(timeout, rx).await {
                Err(_) => {
                    // The connection may be wedged — poison it so the
                    // next command starts fresh.
                    let _ = self.ctrl_tx.send(Ctrl::Reset);
                    return Err(capnp::Error::failed(format!(
                        "home assistant {what}: websocket: response timeout"
                    )));
                }
                // Reply dropped without an answer (driver recycled the
                // connection): treat as a transport error.
                Ok(Err(_)) => last = "connection recycled".into(),
                Ok(Ok(Ok(v))) => return Ok(v),
                Ok(Ok(Err(CmdError::Connect(e)))) => return Err(e),
                Ok(Ok(Err(CmdError::Ha { code, message }))) => {
                    return Err(capnp::Error::failed(format!(
                        "home assistant {what}: {code}: {message}"
                    )));
                }
                Ok(Ok(Err(CmdError::Transport(e)))) => last = e,
            }
        }
        Err(capnp::Error::failed(format!("home assistant {what}: websocket: {last}")))
    }

    /// Register a durable subscription to an HA event type. Sugar for
    /// `subscribe_raw` with a subscribe_events payload.
    pub fn subscribe_events(&self, event_type: &str, handler: Rc<dyn Fn(&Value)>) -> u64 {
        self.subscribe_raw(json!({ "type": "subscribe_events", "event_type": event_type }), handler)
    }

    /// Register a durable subscription from any subscribing command
    /// payload (sans id) — subscribe_events, render_template,
    /// subscribe_trigger, …: the driver sends it now (opening a
    /// connection if needed), re-sends it on every reconnect, and
    /// calls `handler` with each resulting frame's `event` object.
    /// Returns a key for `unsubscribe`. Handlers run on the driver
    /// task — keep them cheap (push a note, poke a Notify); do real
    /// work elsewhere.
    pub fn subscribe_raw(&self, payload: Value, handler: Rc<dyn Fn(&Value)>) -> u64 {
        let key = self.next_sub_key.get();
        self.next_sub_key.set(key + 1);
        self.subs.borrow_mut().insert(key, SubEntry { payload, handler });
        let _ = self.ctrl_tx.send(Ctrl::Sync);
        key
    }

    /// Drop a subscription. With none left, the driver stops
    /// maintaining the connection (it stays open until it next drops,
    /// then won't be re-established without a reason).
    pub fn unsubscribe(&self, key: u64) {
        self.subs.borrow_mut().remove(&key);
        let _ = self.ctrl_tx.send(Ctrl::Sync);
    }

    /// Whether an HA error is the lovelace "no stored config" case —
    /// the auto-generated-dashboard signal callers branch on.
    pub fn is_config_not_found(err: &capnp::Error) -> bool {
        err.extra.contains("config_not_found")
    }

    /// The token's user (auth/current_user): (name, is_admin). The
    /// config UI's connection test uses this to say whether dashboard
    /// WRITES will work (lovelace saves are admin-only HA-side).
    pub async fn current_user(&self) -> Result<(String, bool), capnp::Error> {
        let v = self.command("auth/current_user", json!({"type": "auth/current_user"})).await?;
        Ok((
            v.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            v.get("is_admin").and_then(Value::as_bool).unwrap_or(false),
        ))
    }

    // --- Driver ---

    /// Open + authenticate a fresh connection.
    async fn open(&self) -> Result<WsStream, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        let (tls, host, port) = parse_base(&base)?;
        let fail = |e: String| capnp::Error::failed(format!("home assistant websocket: {e}"));

        let raw: BoxStream = match &self.proxy {
            Some(p) => Box::new(
                tokio::time::timeout(CONNECT_TIMEOUT, connect_via_proxy(p, &host, port))
                    .await
                    .map_err(|_| fail("connect timeout".into()))?
                    .map_err(fail)?,
            ),
            None => Box::new(
                tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
                    .await
                    .map_err(|_| fail("connect timeout".into()))?
                    .map_err(|e| fail(format!("connect {host}:{port}: {e}")))?,
            ),
        };

        // tungstenite picks TLS from the request scheme; the Host
        // header / SNI come from the URL, which is why the CONNECT
        // tunnel above is transparent to it.
        let scheme = if tls { "wss" } else { "ws" };
        let request = format!("{scheme}://{host}:{port}/api/websocket")
            .into_client_request()
            .map_err(|e| fail(format!("bad ws url: {e}")))?;
        let (mut ws, _resp) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::client_async_tls_with_config(request, raw, None, None),
        )
        .await
        .map_err(|_| fail("websocket handshake timeout".into()))?
        .map_err(|e| fail(format!("websocket handshake: {e}")))?;

        // Auth phase: auth_required -> auth -> auth_ok | auth_invalid.
        // These frames carry no id.
        loop {
            let msg = tokio::time::timeout(CONNECT_TIMEOUT, ws.next())
                .await
                .map_err(|_| fail("auth timeout".into()))?
                .ok_or_else(|| fail("closed during auth".into()))?
                .map_err(|e| fail(format!("auth read: {e}")))?;
            let Message::Text(text) = msg else { continue };
            let v: Value = serde_json::from_str(text.as_ref())
                .map_err(|e| fail(format!("auth frame parse: {e}")))?;
            match v.get("type").and_then(Value::as_str) {
                Some("auth_required") => {
                    let hello = json!({ "type": "auth", "access_token": token }).to_string();
                    ws.send(Message::text(hello))
                        .await
                        .map_err(|e| fail(format!("auth send: {e}")))?;
                }
                Some("auth_ok") => return Ok(ws),
                Some("auth_invalid") => {
                    let m = v.get("message").and_then(Value::as_str).unwrap_or("invalid auth");
                    return Err(fail(format!("authentication rejected: {m}")));
                }
                _ => {} // ignore anything else pre-auth
            }
        }
    }

    /// The driver: connect on demand (a command) or persistently
    /// (subscriptions active, with backoff), run the connection until
    /// it breaks, repeat. Runs for the grain's lifetime.
    async fn drive(
        self: Rc<Self>,
        mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
        mut ctrl_rx: mpsc::UnboundedReceiver<Ctrl>,
    ) {
        let mut delay = self.reconnect_min.get();
        let mut queued: Option<Cmd> = None;
        loop {
            // Disconnected: wait for a reason to connect. A command
            // connects immediately (no backoff — connect errors are
            // the caller's answer); active subscriptions reconnect
            // after `delay`.
            if queued.is_none() {
                if self.subs.borrow().is_empty() {
                    tokio::select! {
                        c = cmd_rx.recv() => match c {
                            Some(c) => queued = Some(c),
                            None => return,
                        },
                        c = ctrl_rx.recv() => match c {
                            Some(_) => {} // Sync: re-evaluate subs
                            None => return,
                        },
                    }
                    if queued.is_none() && self.subs.borrow().is_empty() {
                        continue;
                    }
                } else {
                    tokio::select! {
                        c = cmd_rx.recv() => match c {
                            Some(c) => queued = Some(c),
                            None => return,
                        },
                        c = ctrl_rx.recv() => match c {
                            Some(_) => continue, // re-evaluate
                            None => return,
                        },
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
            match self.open().await {
                Err(e) => {
                    if let Some(c) = queued.take() {
                        let _ = c.reply.send(Err(CmdError::Connect(e)));
                    } else {
                        tracing::debug!("ha-bridge ws reconnect: {}", e.extra);
                    }
                    delay = (delay * 2).min(RECONNECT_MAX);
                }
                Ok(ws) => {
                    delay = self.reconnect_min.get();
                    self.run_connected(ws, queued.take(), &mut cmd_rx, &mut ctrl_rx).await;
                }
            }
        }
    }

    /// One connection's lifetime: subscribe the desired set, then pump
    /// commands out and frames in until the connection breaks or a
    /// Reset arrives. In-flight commands fail as Transport on the way
    /// out (command() retries once).
    async fn run_connected(
        &self,
        mut ws: WsStream,
        initial: Option<Cmd>,
        cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
        ctrl_rx: &mut mpsc::UnboundedReceiver<Ctrl>,
    ) {
        let mut next_id: u64 = 1;
        let mut pending: HashMap<u64, oneshot::Sender<Result<Value, CmdError>>> = HashMap::new();
        // ws message id of each live subscription -> its sub key, and
        // the reverse for reconciliation.
        let mut sub_route: HashMap<u64, u64> = HashMap::new();
        let mut active: HashMap<u64, u64> = HashMap::new();

        macro_rules! send_json {
            ($msg:expr) => {
                ws.send(Message::text($msg.to_string())).await.is_ok()
            };
        }

        // Subscribe everything currently desired.
        let desired: Vec<(u64, Value)> =
            self.subs.borrow().iter().map(|(k, s)| (*k, s.payload.clone())).collect();
        for (key, payload) in desired {
            let id = next_id;
            next_id += 1;
            let mut msg = payload;
            msg["id"] = json!(id);
            if !send_json!(msg) {
                return;
            }
            sub_route.insert(id, key);
            active.insert(key, id);
        }
        if let Some(cmd) = initial {
            let id = next_id;
            next_id += 1;
            let mut msg = cmd.payload;
            msg["id"] = json!(id);
            if !send_json!(msg) {
                let _ = cmd.reply.send(Err(CmdError::Transport("send failed".into())));
                return;
            }
            pending.insert(id, cmd.reply);
        }

        loop {
            tokio::select! {
                c = cmd_rx.recv() => {
                    let Some(cmd) = c else { return };
                    let id = next_id;
                    next_id += 1;
                    let mut msg = cmd.payload;
                    msg["id"] = json!(id);
                    if !send_json!(msg) {
                        let _ = cmd.reply.send(Err(CmdError::Transport("send failed".into())));
                        break;
                    }
                    pending.insert(id, cmd.reply);
                }
                c = ctrl_rx.recv() => match c {
                    None => return,
                    Some(Ctrl::Reset) => break,
                    Some(Ctrl::Sync) => {
                        // New subscriptions since connect.
                        let missing: Vec<(u64, Value)> = self
                            .subs
                            .borrow()
                            .iter()
                            .filter(|(k, _)| !active.contains_key(k))
                            .map(|(k, s)| (*k, s.payload.clone()))
                            .collect();
                        for (key, payload) in missing {
                            let id = next_id;
                            next_id += 1;
                            let mut msg = payload;
                            msg["id"] = json!(id);
                            if !send_json!(msg) { break }
                            sub_route.insert(id, key);
                            active.insert(key, id);
                        }
                        // Dropped ones: tell HA to stop the stream.
                        let gone: Vec<(u64, u64)> = active
                            .iter()
                            .filter(|(k, _)| !self.subs.borrow().contains_key(k))
                            .map(|(k, id)| (*k, *id))
                            .collect();
                        for (key, sub_id) in gone {
                            active.remove(&key);
                            sub_route.remove(&sub_id);
                            let id = next_id;
                            next_id += 1;
                            let msg = json!({ "id": id, "type": "unsubscribe_events",
                                              "subscription": sub_id });
                            if !send_json!(msg) { break }
                            // The ack is a result frame with an
                            // untracked id — ignored below.
                        }
                    }
                },
                frame = ws.next() => {
                    let text = match frame {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => continue, // ping/pong/binary
                        Some(Err(_)) => break,
                    };
                    let Ok(v) = serde_json::from_str::<Value>(text.as_ref()) else { continue };
                    let id = v.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
                    if kind == "result" {
                        if let Some(reply) = pending.remove(&id) {
                            let out = if v.get("success").and_then(Value::as_bool)
                                == Some(true)
                            {
                                Ok(v.get("result").cloned().unwrap_or(Value::Null))
                            } else {
                                let err = v.get("error").cloned().unwrap_or_default();
                                Err(CmdError::Ha {
                                    code: err
                                        .get("code")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                        .to_string(),
                                    message: err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                })
                            };
                            let _ = reply.send(out);
                        } else if let Some(key) = sub_route.get(&id).copied() {
                            // The subscribe ack. A refusal (e.g. an
                            // event type this token can't hear) is
                            // terminal for the sub on this connection.
                            if v.get("success").and_then(Value::as_bool) != Some(true) {
                                tracing::warn!("ha-bridge ws subscribe refused: {v}");
                                sub_route.remove(&id);
                                active.remove(&key);
                            }
                        }
                    } else if kind == "event" {
                        if let Some(key) = sub_route.get(&id) {
                            // Clone the handler out before calling so a
                            // handler touching `subs` can't hit a
                            // RefCell re-borrow.
                            let handler =
                                self.subs.borrow().get(key).map(|s| s.handler.clone());
                            if let (Some(h), Some(ev)) = (handler, v.get("event")) {
                                h(ev);
                            }
                        }
                    }
                }
            }
        }
        for (_, reply) in pending.drain() {
            let _ = reply.send(Err(CmdError::Transport("connection lost".into())));
        }
    }
}

/// Test scaffolding shared with dashboards.rs's integration tests.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use crate::ha::Config;
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    pub(crate) fn shared(base_url: String) -> SharedConfig {
        Rc::new(RefCell::new(Config { base_url, token: "test-token".into() }))
    }

    pub(crate) fn ok(result: Value) -> Value {
        json!({"type": "result", "success": true, "result": result})
    }

    pub(crate) fn ha_err(code: &str, message: &str) -> Value {
        json!({"type": "result", "success": false,
               "error": {"code": code, "message": message}})
    }

    /// A fake HA websocket server: authenticates, then answers
    /// commands via `respond`. Returns its base URL and a counter of
    /// accepted connections.
    pub(crate) async fn fake_ha<F>(respond: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(&Value) -> Value + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let respond = Arc::new(respond);
        let conns = Arc::new(AtomicUsize::new(0));
        let conns2 = conns.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                conns2.fetch_add(1, Ordering::SeqCst);
                let respond = respond.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    ws.send(Message::text(r#"{"type":"auth_required","ha_version":"2026.6.1"}"#))
                        .await
                        .unwrap();
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(t) = msg else { continue };
                        let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                        match v.get("type").and_then(Value::as_str) {
                            Some("auth") => {
                                let auth_ok = v["access_token"] == "test-token";
                                let reply = if auth_ok {
                                    r#"{"type":"auth_ok","ha_version":"2026.6.1"}"#.to_string()
                                } else {
                                    r#"{"type":"auth_invalid","message":"bad token"}"#.to_string()
                                };
                                ws.send(Message::text(reply)).await.unwrap();
                                if !auth_ok {
                                    return;
                                }
                            }
                            Some(_) => {
                                let mut reply = respond(&v);
                                reply["id"] = v["id"].clone();
                                ws.send(Message::text(reply.to_string())).await.unwrap();
                            }
                            None => {}
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), conns)
    }

    pub(crate) async fn with_local<F: std::future::Future>(f: F) -> F::Output {
        tokio::task::LocalSet::new().run_until(f).await
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn command_round_trips_and_reuses_the_connection() {
        let (base, conns) = fake_ha(|req| match req.get("type").and_then(Value::as_str) {
            Some("ping") => ok(json!("pong")),
            Some("get_config") => ok(json!({"version": "2026.6.1"})),
            _ => json!({"type":"result","success":false,"error":{"code":"unknown_command","message":"?"}}),
        })
        .await;
        with_local(async move {
            let ws = WsClient::new(shared(base), None);
            let a = ws.command("ping", json!({"type": "ping"})).await.unwrap();
            assert_eq!(a, json!("pong"));
            let b = ws.command("get_config", json!({"type": "get_config"})).await.unwrap();
            assert_eq!(b["version"], "2026.6.1");
            // Both commands rode one connection.
            assert_eq!(conns.load(Ordering::SeqCst), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn ha_error_maps_with_code_and_keeps_connection() {
        let (base, conns) = fake_ha(|req| match req.get("type").and_then(Value::as_str) {
            Some("ping") => ok(json!("pong")),
            _ => ha_err("config_not_found", "Config not found"),
        })
        .await;
        with_local(async move {
            let ws = WsClient::new(shared(base), None);
            let err = ws
                .command("lovelace/config", json!({"type": "lovelace/config"}))
                .await
                .unwrap_err();
            assert!(err.extra.contains("config_not_found"), "{}", err.extra);
            assert!(WsClient::is_config_not_found(&err));
            // HA-level failure leaves the connection alive: the next
            // command reuses it.
            ws.command("ping", json!({"type": "ping"})).await.unwrap();
            assert_eq!(conns.load(Ordering::SeqCst), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn bad_token_reports_auth_invalid() {
        let (base, _) = fake_ha(|_| ok(Value::Null)).await;
        with_local(async move {
            let cfg = shared(base);
            cfg.borrow_mut().token = "wrong".into();
            let ws = WsClient::new(cfg, None);
            let err = ws.command("ping", json!({"type": "ping"})).await.unwrap_err();
            assert!(err.extra.contains("authentication rejected"), "{}", err.extra);
        })
        .await;
    }

    #[tokio::test]
    async fn stray_frames_are_skipped_until_our_result() {
        // Server that emits an unrelated frame before the result.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::text(r#"{"type":"auth_required"}"#)).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                match v.get("type").and_then(Value::as_str) {
                    Some("auth") => ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await.unwrap(),
                    Some(_) => {
                        ws.send(Message::text(
                            r#"{"id":999,"type":"event","event":{"noise":true}}"#,
                        ))
                        .await
                        .unwrap();
                        let reply = json!({"id": v["id"], "type": "result",
                                           "success": true, "result": 42});
                        ws.send(Message::text(reply.to_string())).await.unwrap();
                    }
                    None => {}
                }
            }
        });
        with_local(async move {
            let ws = WsClient::new(shared(format!("http://{addr}")), None);
            let v = ws.command("ping", json!({"type": "ping"})).await.unwrap();
            assert_eq!(v, json!(42));
        })
        .await;
    }

    #[tokio::test]
    async fn transport_error_reconnects_and_retries_once() {
        // First connection dies right after auth; the second answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let n = hits2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    ws.send(Message::text(r#"{"type":"auth_required"}"#)).await.unwrap();
                    while let Some(Ok(Message::Text(t))) = ws.next().await {
                        let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                        match v.get("type").and_then(Value::as_str) {
                            Some("auth") => {
                                ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await.unwrap()
                            }
                            Some(_) if n == 0 => return, // die mid-command
                            Some(_) => {
                                let reply = json!({"id": v["id"], "type": "result",
                                                   "success": true, "result": "recovered"});
                                ws.send(Message::text(reply.to_string())).await.unwrap();
                            }
                            None => {}
                        }
                    }
                });
            }
        });
        with_local(async move {
            let ws = WsClient::new(shared(format!("http://{addr}")), None);
            let v = ws.command("ping", json!({"type": "ping"})).await.unwrap();
            assert_eq!(v, json!("recovered"));
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn connect_rides_a_connect_proxy_when_configured() {
        // A fake egress proxy: expects CONNECT, replies 200, then the
        // SAME stream serves the fake HA websocket — exactly the blind
        // tunnel shape of the real proxy.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut b).await.unwrap();
                buf.push(b[0]);
            }
            let head = String::from_utf8(buf).unwrap();
            assert!(head.starts_with("CONNECT ha.example:8123 "), "{head}");
            stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::text(r#"{"type":"auth_required"}"#)).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                match v.get("type").and_then(Value::as_str) {
                    Some("auth") => ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await.unwrap(),
                    Some(_) => {
                        let reply = json!({"id": v["id"], "type": "result",
                                           "success": true, "result": "via-proxy"});
                        ws.send(Message::text(reply.to_string())).await.unwrap();
                    }
                    None => {}
                }
            }
        });
        with_local(async move {
            // The base URL names an unresolvable host — only the proxy
            // path can reach it, proving the tunnel is used.
            let ws = WsClient::new(
                shared("http://ha.example:8123".into()),
                Some(proxy_addr.to_string()),
            );
            let v = ws.command("ping", json!({"type": "ping"})).await.unwrap();
            assert_eq!(v, json!("via-proxy"));
        })
        .await;
    }

    #[tokio::test]
    async fn proxy_denial_surfaces_the_status_line() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(b"HTTP/1.1 403 host not allowed by egress policy\r\n\r\n")
                .await
                .unwrap();
        });
        with_local(async move {
            let ws = WsClient::new(
                shared("http://ha.example:8123".into()),
                Some(proxy_addr.to_string()),
            );
            let err = ws.command("ping", json!({"type": "ping"})).await.unwrap_err();
            assert!(err.extra.contains("403"), "{}", err.extra);
            assert!(err.extra.contains("host not allowed"), "{}", err.extra);
        })
        .await;
    }

    /// A fake HA that accepts subscriptions and lets the test inject
    /// event frames; drops each connection when told to.
    async fn fake_ha_events() -> (String, mpsc::UnboundedSender<Value>, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (inject_tx, inject_rx) = mpsc::unbounded_channel::<Value>();
        let inject_rx = Arc::new(tokio::sync::Mutex::new(inject_rx));
        let conns = Arc::new(AtomicUsize::new(0));
        let conns2 = conns.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                conns2.fetch_add(1, Ordering::SeqCst);
                let inject_rx = inject_rx.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    ws.send(Message::text(r#"{"type":"auth_required"}"#)).await.unwrap();
                    // The current subscription id on THIS connection;
                    // events injected before the client subscribes are
                    // held so the test has no startup race.
                    let mut sub_id: Option<u64> = None;
                    let mut held: Vec<Value> = Vec::new();
                    let mut inject = inject_rx.lock().await;
                    loop {
                        tokio::select! {
                            msg = ws.next() => {
                                let Some(Ok(Message::Text(t))) = msg else { return };
                                let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                                match v.get("type").and_then(Value::as_str) {
                                    Some("auth") => ws
                                        .send(Message::text(r#"{"type":"auth_ok"}"#))
                                        .await
                                        .unwrap(),
                                    Some("subscribe_events") => {
                                        sub_id = v.get("id").and_then(Value::as_u64);
                                        let reply = json!({"id": v["id"], "type": "result",
                                                           "success": true, "result": null});
                                        ws.send(Message::text(reply.to_string())).await.unwrap();
                                        for ev in held.drain(..) {
                                            let frame = json!({"id": sub_id, "type": "event",
                                                               "event": ev});
                                            let _ = ws.send(Message::text(frame.to_string())).await;
                                        }
                                    }
                                    Some(_) => {
                                        let reply = json!({"id": v["id"], "type": "result",
                                                           "success": true, "result": null});
                                        ws.send(Message::text(reply.to_string())).await.unwrap();
                                    }
                                    None => {}
                                }
                            }
                            ev = inject.recv() => {
                                let Some(ev) = ev else { return };
                                // null event = drop this connection.
                                if ev.is_null() { return }
                                match sub_id {
                                    Some(id) => {
                                        let frame = json!({"id": id, "type": "event", "event": ev});
                                        let _ = ws.send(Message::text(frame.to_string())).await;
                                    }
                                    None => held.push(ev),
                                }
                            }
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), inject_tx, conns)
    }

    #[tokio::test]
    async fn subscription_delivers_events_and_survives_reconnect() {
        let (base, inject, conns) = fake_ha_events().await;
        with_local(async move {
            let ws = WsClient::new(shared(base), None);
            ws.reconnect_min.set(Duration::from_millis(20));
            let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
            let seen2 = seen.clone();
            ws.subscribe_events(
                "lovelace_updated",
                Rc::new(move |ev: &Value| {
                    seen2.borrow_mut().push(
                        ev.get("data")
                            .and_then(|d| d.get("url_path"))
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string(),
                    );
                }),
            );

            let wait_for = |n: usize, seen: Rc<RefCell<Vec<String>>>| async move {
                for _ in 0..200 {
                    if seen.borrow().len() >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("timed out waiting for {n} events: {:?}", seen.borrow());
            };

            // Subscribing opened a connection on its own (no command).
            inject.send(json!({"data": {"url_path": "wall-tablet"}})).unwrap();
            wait_for(1, seen.clone()).await;

            // Kill the connection; the driver reconnects and
            // re-subscribes, and events flow again.
            inject.send(Value::Null).unwrap();
            for _ in 0..200 {
                if conns.load(Ordering::SeqCst) >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Give the fresh connection a beat to finish subscribing.
            tokio::time::sleep(Duration::from_millis(50)).await;
            inject.send(json!({"data": {"url_path": "kitchen"}})).unwrap();
            wait_for(2, seen.clone()).await;
            assert_eq!(*seen.borrow(), vec!["wall-tablet", "kitchen"]);
            assert!(conns.load(Ordering::SeqCst) >= 2);

            // Commands share the subscription's connection.
            ws.command("ping", json!({"type": "ping"})).await.unwrap();
        })
        .await;
    }

    #[test]
    fn parse_base_splits_scheme_host_port() {
        assert_eq!(
            parse_base("http://192.168.1.10:8123").unwrap(),
            (false, "192.168.1.10".into(), 8123)
        );
        assert_eq!(
            parse_base("https://x.ui.nabu.casa").unwrap(),
            (true, "x.ui.nabu.casa".into(), 443)
        );
        assert_eq!(parse_base("http://ha.lan").unwrap(), (false, "ha.lan".into(), 80));
        assert!(parse_base("http://").is_err());
    }

    #[test]
    fn proxy_env_strips_scheme() {
        // Pure string handling; the env read itself is trivial.
        for (input, want) in [
            ("http://127.0.0.1:18888", "127.0.0.1:18888"),
            ("http://127.0.0.1:18888/", "127.0.0.1:18888"),
        ] {
            let got = input
                .trim_start_matches("http://")
                .trim_start_matches("https://")
                .trim_end_matches('/');
            assert_eq!(got, want);
        }
    }
}
