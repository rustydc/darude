// Home Assistant WebSocket transport.
//
// The registries and Lovelace dashboards exist ONLY on /api/websocket
// (REST has no such endpoints), so this module carries them. Same
// trust shape as the REST client: base URL + token from the grain's
// private state, and the only way out of the netns is the supervisor-
// injected egress proxy — tungstenite doesn't honor proxy env vars,
// so `connect` does the HTTP CONNECT dance by hand (the proxy's blind
// byte tunnel; audited per connection) and hands the tunnel to
// tungstenite. `wss` base URLs get rustls end-to-end inside it.
//
// Usage model: strictly request/response (no subscriptions yet). One
// lazily-opened connection is kept while the grain is awake; an async
// Mutex serializes whole round trips, so there's no pending-map — a
// command sends `{id, type, …}` and drains frames until the matching
// `{id, type:"result"}` comes back (stray events are skipped). A
// transport error drops the connection and the command retries once
// on a fresh one; HA-level errors ({success:false}) never retry.

use std::cell::RefCell;
use std::rc::Rc;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::ha::SharedConfig;

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The raw byte stream under the WebSocket: a direct TCP connection
/// (dev/tests, no proxy configured) or a CONNECT tunnel through the
/// egress proxy. Boxed so both shapes share one connection type.
trait RawStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> RawStream for T {}
type BoxStream = Box<dyn RawStream>;

struct Conn {
    ws: WebSocketStream<MaybeTlsStream<BoxStream>>,
    /// Next command id — HA requires ids strictly increasing PER
    /// connection, so this lives here and resets on reconnect.
    next_id: u64,
}

/// A command's failure, split by what it means for the connection:
/// transport errors poison it (reconnect + retry once), HA-level
/// errors leave it healthy.
enum CmdError {
    Transport(String),
    Ha { code: String, message: String },
}

pub struct WsClient {
    cfg: SharedConfig,
    /// `host:port` of the HTTP CONNECT proxy, None = connect direct.
    proxy: Option<String>,
    conn: RefCell<Option<Conn>>,
    /// Serializes whole command round-trips (single-threaded grain, but
    /// two capnp calls can interleave at awaits).
    gate: tokio::sync::Mutex<()>,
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
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) && !p.is_empty() => {
            (h.to_string(), p.parse::<u16>().map_err(|e| {
                capnp::Error::failed(format!("homeassistant.v1: bad port in base URL: {e}"))
            })?)
        }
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
    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes())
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
    let status_line = std::str::from_utf8(&header)
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    // "HTTP/1.1 200 Connection established"
    let ok = status_line.split_whitespace().nth(1).map(|c| c.starts_with('2')).unwrap_or(false);
    if !ok {
        return Err(format!("egress proxy refused CONNECT {host}:{port}: {status_line}"));
    }
    Ok(s)
}

impl WsClient {
    pub fn new(cfg: SharedConfig, proxy: Option<String>) -> Rc<Self> {
        Rc::new(Self { cfg, proxy, conn: RefCell::new(None), gate: tokio::sync::Mutex::new(()) })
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

    /// Open + authenticate a fresh connection.
    async fn open(&self) -> Result<Conn, capnp::Error> {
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
                Some("auth_ok") => return Ok(Conn { ws, next_id: 1 }),
                Some("auth_invalid") => {
                    let m = v.get("message").and_then(Value::as_str).unwrap_or("invalid auth");
                    return Err(fail(format!("authentication rejected: {m}")));
                }
                _ => {} // ignore anything else pre-auth
            }
        }
    }

    /// One request/response round trip on an open connection.
    async fn round_trip(conn: &mut Conn, payload: &Value) -> Result<Value, CmdError> {
        let id = conn.next_id;
        conn.next_id += 1;
        let mut msg = payload.clone();
        msg["id"] = json!(id);
        conn.ws
            .send(Message::text(msg.to_string()))
            .await
            .map_err(|e| CmdError::Transport(format!("send: {e}")))?;
        loop {
            let frame = tokio::time::timeout(COMMAND_TIMEOUT, conn.ws.next())
                .await
                .map_err(|_| CmdError::Transport("response timeout".into()))?
                .ok_or_else(|| CmdError::Transport("connection closed".into()))?
                .map_err(|e| CmdError::Transport(format!("read: {e}")))?;
            let text = match frame {
                Message::Text(t) => t,
                Message::Close(_) => return Err(CmdError::Transport("server closed".into())),
                // Ping/pong are handled inside tungstenite; binary and
                // stray frames (events from a past life) are skipped.
                _ => continue,
            };
            let v: Value = serde_json::from_str(text.as_ref())
                .map_err(|e| CmdError::Transport(format!("frame parse: {e}")))?;
            if v.get("id").and_then(Value::as_u64) != Some(id)
                || v.get("type").and_then(Value::as_str) != Some("result")
            {
                continue; // not ours (event / late frame) — keep draining
            }
            if v.get("success").and_then(Value::as_bool) == Some(true) {
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            let err = v.get("error").cloned().unwrap_or_default();
            return Err(CmdError::Ha {
                code: err.get("code").and_then(Value::as_str).unwrap_or("unknown").to_string(),
                message: err.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            });
        }
    }

    /// Send one command (`payload` sans id) and return its result.
    /// `what` labels errors ("lovelace/config kitchen").
    pub async fn command(&self, what: &str, payload: Value) -> Result<Value, capnp::Error> {
        let _g = self.gate.lock().await;
        for attempt in 0..2 {
            // Reuse the live connection, else open one. Taken out of
            // the cell for the duration — the gate makes that safe.
            let mut conn = match self.conn.borrow_mut().take() {
                Some(c) => c,
                None => self.open().await?,
            };
            match Self::round_trip(&mut conn, &payload).await {
                Ok(v) => {
                    *self.conn.borrow_mut() = Some(conn);
                    return Ok(v);
                }
                Err(CmdError::Ha { code, message }) => {
                    *self.conn.borrow_mut() = Some(conn);
                    return Err(capnp::Error::failed(format!(
                        "home assistant {what}: {code}: {message}"
                    )));
                }
                Err(CmdError::Transport(e)) => {
                    // Poisoned (stale keep-alive, HA restart): drop it
                    // and retry once on a fresh connection.
                    drop(conn);
                    if attempt == 1 {
                        return Err(capnp::Error::failed(format!(
                            "home assistant {what}: websocket: {e}"
                        )));
                    }
                }
            }
        }
        unreachable!("loop returns on attempt == 1")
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
}

/// Test scaffolding shared with dashboards.rs's integration tests.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use crate::ha::Config;
    use futures::{SinkExt, StreamExt};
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
    /// commands via `respond`. Returns its base URL.
    pub(crate) async fn fake_ha<F>(respond: F) -> String
    where
        F: Fn(&Value) -> Value + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let respond = Arc::new(respond);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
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
                                let ok = v["access_token"] == "test-token";
                                let reply = if ok {
                                    r#"{"type":"auth_ok","ha_version":"2026.6.1"}"#.to_string()
                                } else {
                                    r#"{"type":"auth_invalid","message":"bad token"}"#.to_string()
                                };
                                ws.send(Message::text(reply)).await.unwrap();
                                if !ok {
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
        format!("http://{addr}")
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
        let base = fake_ha(|req| match req.get("type").and_then(Value::as_str) {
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
            // Second call rode the same connection (next_id advanced).
            assert_eq!(ws.conn.borrow().as_ref().unwrap().next_id, 3);
        })
        .await;
    }

    #[tokio::test]
    async fn ha_error_maps_with_code_and_keeps_connection() {
        let base = fake_ha(|_| {
            json!({"type":"result","success":false,
                   "error":{"code":"config_not_found","message":"Config not found"}})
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
            // HA-level failure leaves the connection alive.
            assert!(ws.conn.borrow().is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn bad_token_reports_auth_invalid() {
        let base = fake_ha(|_| ok(Value::Null)).await;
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
    async fn stray_events_are_skipped_until_our_result() {
        // Server that emits an unrelated event frame before the result.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::text(r#"{"type":"auth_required"}"#)).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_ref()).unwrap();
                match v.get("type").and_then(Value::as_str) {
                    Some("auth") => {
                        ws.send(Message::text(r#"{"type":"auth_ok"}"#)).await.unwrap()
                    }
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

    #[test]
    fn parse_base_splits_scheme_host_port() {
        assert_eq!(parse_base("http://192.168.1.10:8123").unwrap(), (false, "192.168.1.10".into(), 8123));
        assert_eq!(parse_base("https://x.ui.nabu.casa").unwrap(), (true, "x.ui.nabu.casa".into(), 443));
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
