// Connection-config web UI.
//
// This grain is the trust terminus for the user's music server: the
// server URL and (when the server has `authorize` on) the HTTP username
// and password are entered here, through the grain's own HTTP face, and
// stored in this grain's private state dir. No endpoint ever returns the
// password; the page only reports whether one is set. Same shape as
// ha-bridge's connection UI.
//
// Writes require edit/owner permission (the platform injects
// X-Darude-Permissions). The in-memory config is shared with the rms.v1
// server and the watch poller via Rc<RefCell<…>>, so new values take
// effect on the next call without a restart.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

use crate::lms::{self, Config, LmsClient, SharedConfig};

const URL_FILE: &str = "rms_base_url";
const USER_FILE: &str = "rms_username";
const PASSWORD_FILE: &str = "rms_password";

/// Load the persisted config from the grain's state dir.
pub fn load_persisted(state_dir: &Path) -> Config {
    let read = |name: &str| {
        std::fs::read_to_string(state_dir.join(name))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    Config { base_url: read(URL_FILE), username: read(USER_FILE), password: read(PASSWORD_FILE) }
}

/// First-run seed from `init.dat` (spawn.v1 `params`, JSON:
/// {"baseUrl": …, "username": …, "password": …}). Idempotent: does
/// nothing once a base URL is saved — the web UI stays the durable store.
pub fn seed_from_init(state_dir: &Path) {
    if state_dir.join(URL_FILE).exists() {
        return;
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
    if let Some(url) = get("baseUrl").and_then(|u| lms::normalize_base_url(&u).ok()) {
        let _ = std::fs::write(state_dir.join(URL_FILE), &url);
    }
    if let Some(user) = get("username") {
        let _ = std::fs::write(state_dir.join(USER_FILE), &user);
    }
    if let Some(pw) = get("password") {
        let _ = std::fs::write(state_dir.join(PASSWORD_FILE), &pw);
    }
}

// Deliberately NOT the cap-side `write` right: a write grant may control
// playback, but re-pointing the grain at another server (or swapping the
// credentials) stays with the owner.
fn has_write(req: &Request<Incoming>) -> bool {
    req.headers()
        .get("x-darude-permissions")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',').map(|p| p.trim()).any(|p| p == "owner" || p == "edit" || p == "admin")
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
        "<p id=\"status\" class=\"warn\">Not configured yet. Agents can't reach the music server until you set its URL.</p>"
    };
    let url_attr = escape_attr(&cfg.base_url);
    let user_attr = escape_attr(&cfg.username);
    let pw_placeholder = if cfg.password.is_empty() {
        "only if the server has a password"
    } else {
        "saved — leave empty to keep it"
    };
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Music Server — connection</title>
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
  <h1>Music server connection</h1>
  {status}
  <p class="muted">Point this at an RMS or Lyrion Music Server (the address
  you open its web UI at, usually port 9000). The credentials live only in
  this grain's private state; other grains reach the server only through
  this grain's <code>rms.v1</code> capability — every call is audited, and
  a <code>read</code> grant can see what's playing but not change it.</p>
  <label for="url">Server URL</label>
  <input id="url" type="text" value="{url_attr}" placeholder="http://192.168.1.20:9000" autocomplete="off">
  <label for="user">Username</label>
  <input id="user" type="text" value="{user_attr}" placeholder="only if the server has a password" autocomplete="off">
  <label for="pw">Password</label>
  <input id="pw" type="password" placeholder="{pw_placeholder}" autocomplete="off">
  <button id="save">Save</button>
  <button id="test">Test connection</button>
  <div id="result"></div>
  <p class="muted">A LAN address (192.168.…) also needs an egress capability
  with LAN reach scoped to that IP — the sandbox refuses private targets
  otherwise. If the server runs on this same machine, use its LAN address:
  loopback is always refused. Servers without a password are open to
  anything on their network; on RMS set <code>username</code>,
  <code>password</code> and <code>authorize</code> to require one.</p>
<script>
  const result = document.getElementById("result");
  document.getElementById("save").addEventListener("click", async () => {{
    const baseUrl = document.getElementById("url").value.trim();
    const username = document.getElementById("user").value.trim();
    const password = document.getElementById("pw").value;
    if (!baseUrl) {{ result.textContent = "Enter the server URL first."; return; }}
    result.textContent = "saving...";
    const r = await fetch("api/config", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ baseUrl, username, password }}),
    }});
    if (r.ok) {{
      document.getElementById("pw").value = "";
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

/// Write `value` to `name` in the state dir, or remove the file when
/// empty (an empty username means "no auth").
fn persist(state_dir: &Path, name: &str, value: &str) -> std::io::Result<()> {
    let p = state_dir.join(name);
    if value.is_empty() {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::write(p, value)
    }
}

async fn handle(
    cfg: SharedConfig,
    client: Rc<LmsClient>,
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
        // The password never leaves the grain; report presence only.
        let body = serde_json::json!({
            "configured": c.configured(),
            "baseUrl": c.base_url,
            "username": c.username,
            "hasPassword": !c.password.is_empty(),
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
        let base_url = match lms::normalize_base_url(&get("baseUrl")) {
            Ok(u) => u,
            Err(e) => return Ok(resp(StatusCode::BAD_REQUEST, &e)),
        };
        let username = get("username");
        // Empty password = keep the saved one (so the URL can be edited
        // without re-entering the secret) — unless the username was
        // cleared, which means "no auth" and drops the password too.
        let password = if username.is_empty() { String::new() } else { get("password") };
        let keep_password = !username.is_empty() && password.is_empty();
        let saved = persist(&state_dir, URL_FILE, &base_url)
            .and_then(|_| persist(&state_dir, USER_FILE, &username))
            .and_then(|_| {
                if keep_password {
                    Ok(())
                } else {
                    persist(&state_dir, PASSWORD_FILE, &password)
                }
            });
        if let Err(e) = saved {
            tracing::warn!("persist config: {e}");
            return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, "could not persist"));
        }
        let mut c = cfg.borrow_mut();
        c.base_url = base_url;
        c.username = username;
        if !keep_password {
            c.password = password;
        }
        return Ok(resp(StatusCode::OK, "ok"));
    }

    if method == Method::POST && path == "/api/test" {
        // Reveals only reachability + server metadata, using the stored
        // credentials — never the password.
        return Ok(match client.request("", &["serverstatus", "0", "0"]).await {
            Ok(v) => resp(
                StatusCode::OK,
                &format!(
                    "Connected: server version {}, {} players, {} tracks",
                    lms::text(v.get("version")),
                    lms::num(v.get("player count")),
                    lms::num(v.get("info total songs")),
                ),
            ),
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
    client: Rc<LmsClient>,
    state_dir: PathBuf,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    tracing::info!("rms-bridge: config UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let cfg = cfg.clone();
        let client = client.clone();
        let state_dir = state_dir.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        handle(cfg.clone(), client.clone(), state_dir.clone(), req)
                    }),
                )
                .await
            {
                tracing::debug!("rms-bridge config UI conn: {e}");
            }
        });
    }
}
