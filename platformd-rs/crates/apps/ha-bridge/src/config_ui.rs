// Connection-config web UI.
//
// This grain is the trust terminus for the user's Home Assistant: the
// base URL and long-lived access token are entered here, through the
// grain's own HTTP face (proxied by the shell as a normal grain
// route), and stored in this grain's private state dir. No endpoint
// ever returns the token value; the page only reports whether one is
// set and lets you replace it. Same shape as the LLM providers' key
// UI (llm-openai-provider/src/key_ui.rs).
//
// Writes require edit/owner permission (the platform injects
// X-Darude-Permissions). The in-memory config is shared with the
// homeassistant.v1 server and the watch poller via Rc<RefCell<…>>, so
// a freshly-entered value takes effect on the next call without a
// restart.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

use crate::ha::{self, Config, HaClient, SharedConfig};
use crate::ws::WsClient;

const URL_FILE: &str = "ha_base_url";
const TOKEN_FILE: &str = "ha_token";

/// Load the persisted config from the grain's state dir. The config is
/// grain-private state set through the web UI, with no env-seed
/// fallback.
pub fn load_persisted(state_dir: &Path) -> Config {
    let read = |name: &str| {
        std::fs::read_to_string(state_dir.join(name))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    Config { base_url: read(URL_FILE), token: read(TOKEN_FILE) }
}

/// First-run seed from `init.dat` (Factory.spawn's initialConfig,
/// JSON: {"baseUrl": …, "token": …}). Idempotent: does nothing once a
/// base URL is saved — the web UI stays the durable store.
pub fn seed_from_init(state_dir: &Path) {
    if state_dir.join(URL_FILE).exists() {
        return; // already configured; init.dat is first-run only
    }
    let Ok(bytes) = std::fs::read(state_dir.join("init.dat")) else {
        return;
    };
    let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let get = |k: &str| {
        cfg.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(url) = get("baseUrl").and_then(|u| ha::normalize_base_url(&u).ok()) {
        let _ = std::fs::write(state_dir.join(URL_FILE), &url);
    }
    if let Some(token) = get("token") {
        let _ = std::fs::write(state_dir.join(TOKEN_FILE), &token);
    }
}

// Deliberately NOT the cap-side `write` right: a write grant may call
// services, but re-pointing the grain at a different Home Assistant
// (or swapping the token) stays with the owner.
fn has_write(req: &Request<Incoming>) -> bool {
    req.headers()
        .get("x-darude-permissions")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .map(|p| p.trim())
                .any(|p| p == "owner" || p == "edit" || p == "admin")
        })
        .unwrap_or(false)
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}

fn page(cfg: &Config) -> String {
    let status = if cfg.configured() {
        "<p id=\"status\" class=\"ok\">Connection is configured. Submitting new values replaces them.</p>"
    } else {
        "<p id=\"status\" class=\"warn\">Not configured yet. Agents can't reach Home Assistant until you set a base URL and token.</p>"
    };
    let url_attr = escape_attr(&cfg.base_url);
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Home Assistant — connection</title>
<style>
  body {{ font-family: system-ui, sans-serif; max-width: 34rem; margin: 3rem auto; padding: 0 1rem; }}
  h1 {{ font-size: 1.3rem; }}
  input {{ width: 100%; padding: .5rem; font: inherit; box-sizing: border-box; margin-bottom: .75rem; }}
  button {{ padding: .5rem 1rem; font: inherit; margin-right: .5rem; }}
  .ok {{ color: #137333; }}
  .warn {{ color: #b3261e; }}
  .muted {{ color: #5f6368; font-size: .9rem; }}
  #result {{ margin-top: .75rem; }}
</style></head>
<body>
  <h1>Home Assistant connection</h1>
  {status}
  <p class="muted">These credentials live only in this grain's private
  state. Other grains reach your Home Assistant only through this
  grain's <code>homeassistant.v1</code> capability — every call is
  audited, and a <code>read</code> grant can't call services. Create
  the token in Home Assistant under your profile &rarr; Security &rarr;
  Long-lived access tokens.</p>
  <label for="url">Base URL</label>
  <input id="url" type="text" value="{url_attr}" placeholder="http://192.168.1.10:8123 or https://xyz.ui.nabu.casa" autocomplete="off">
  <label for="token">Long-lived access token</label>
  <input id="token" type="password" placeholder="paste token (leave empty to keep the current one)" autocomplete="off">
  <button id="save">Save</button>
  <button id="test">Test connection</button>
  <div id="result"></div>
  <p class="muted">A LAN address (192.168.…) also needs a platform admin
  to grant this grain private egress to that exact IP (shell &rarr;
  egress tab) — the sandbox refuses private targets otherwise. Public
  hostnames (Nabu Casa) need no grant.</p>
<script>
  const result = document.getElementById("result");
  document.getElementById("save").addEventListener("click", async () => {{
    const baseUrl = document.getElementById("url").value.trim();
    const token = document.getElementById("token").value.trim();
    if (!baseUrl) {{ result.textContent = "Enter a base URL first."; return; }}
    result.textContent = "saving...";
    const r = await fetch("api/config", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ baseUrl, token }}),
    }});
    if (r.ok) {{
      document.getElementById("token").value = "";
      result.textContent = "Saved.";
      const status = document.getElementById("status");
      if (status) {{
        status.className = "ok";
        status.textContent = "Connection is configured. Submitting new values replaces them.";
      }}
    }} else {{
      result.textContent = "Failed: " + (await r.text());
    }}
  }});
  document.getElementById("test").addEventListener("click", async () => {{
    result.textContent = "testing...";
    const r = await fetch("api/test", {{ method: "POST" }});
    result.textContent = await r.text();
  }});
</script>
</body></html>
"#
    )
}

fn full(b: impl Into<Bytes>) -> Full<Bytes> {
    Full::new(b.into())
}

fn resp(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(full(msg.to_string()))
        .unwrap()
}

async fn handle(
    cfg: SharedConfig,
    client: Rc<HaClient>,
    ws: Rc<WsClient>,
    state_dir: PathBuf,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        let snapshot = cfg.borrow().clone();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full(page(&snapshot)))
            .unwrap());
    }

    if method == Method::GET && path == "/api/status" {
        let c = cfg.borrow();
        // The token value never leaves the grain; report presence only.
        let body = serde_json::json!({
            "configured": c.configured(),
            "baseUrl": c.base_url,
            "hasToken": !c.token.is_empty(),
        });
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(full(body.to_string()))
            .unwrap());
    }

    if method == Method::POST && path == "/api/config" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let body = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return Ok(resp(StatusCode::BAD_REQUEST, "bad body")),
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return Ok(resp(StatusCode::BAD_REQUEST, "bad json"));
        };
        let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let base_url = match ha::normalize_base_url(&get("baseUrl")) {
            Ok(u) => u,
            Err(e) => return Ok(resp(StatusCode::BAD_REQUEST, &e)),
        };
        // Empty token = keep the saved one (so the URL can be edited
        // without re-pasting the secret).
        let token = get("token");
        if let Err(e) = std::fs::write(state_dir.join(URL_FILE), &base_url) {
            tracing::warn!("persist base url: {e}");
            return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, "could not persist"));
        }
        if !token.is_empty() {
            if let Err(e) = std::fs::write(state_dir.join(TOKEN_FILE), &token) {
                tracing::warn!("persist token: {e}");
                return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, "could not persist"));
            }
        }
        let mut c = cfg.borrow_mut();
        c.base_url = base_url;
        if !token.is_empty() {
            c.token = token;
        }
        return Ok(resp(StatusCode::OK, "ok"));
    }

    if method == Method::POST && path == "/api/test" {
        // Reveals only reachability + instance metadata, using the
        // stored credentials — never the token. The WebSocket probe
        // also reports whether the token's user is an HA admin:
        // dashboard SAVES are admin-only on the HA side, so a
        // non-admin token means dashboards are read-only.
        return Ok(match client.info().await {
            Ok(info) => {
                let dash_note = match ws.current_user().await {
                    Ok((_, true)) => "dashboards editable (admin token)".to_string(),
                    Ok((name, false)) => format!(
                        "dashboards READ-ONLY — token user \"{name}\" is not an HA admin"
                    ),
                    Err(e) => format!("websocket probe failed: {e}"),
                };
                resp(
                    StatusCode::OK,
                    &format!(
                        "Connected: \"{}\" — Home Assistant {} ({}); {}",
                        info.location_name, info.version, info.time_zone, dash_note
                    ),
                )
            }
            Err(e) => resp(StatusCode::BAD_GATEWAY, &format!("Connection failed: {e}")),
        });
    }

    Ok(resp(StatusCode::NOT_FOUND, "not found"))
}

/// Serve the config UI on the grain's http.sock. Runs forever on the
/// LocalSet alongside the capnp session.
pub async fn serve(
    socket_path: String,
    cfg: SharedConfig,
    client: Rc<HaClient>,
    ws: Rc<WsClient>,
    state_dir: PathBuf,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    tracing::info!("ha-bridge: config UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let cfg = cfg.clone();
        let client = client.clone();
        let ws = ws.clone();
        let state_dir = state_dir.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        handle(cfg.clone(), client.clone(), ws.clone(), state_dir.clone(), req)
                    }),
                )
                .await
            {
                tracing::debug!("ha-bridge config UI conn: {e}");
            }
        });
    }
}
