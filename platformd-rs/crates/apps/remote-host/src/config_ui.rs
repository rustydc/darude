// Connection + enrollment web UI.
//
// This grain is the trust terminus for one remote host. The host, port,
// and username are entered here; the SSH keypair is minted in-grain (the
// private half never leaves), and this page shows only the *public* key
// plus the one-liner to enroll it on the host — performed by someone who
// already has access, which is the correct direction for the trust
// bootstrap (docs/remote-host.md). Same shape as the ha-bridge config UI
// (llm-provider pattern): writes require edit/owner permission
// (X-Darude-Permissions), and no endpoint ever returns the private key.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

use crate::config::{self, AuthMode};
use crate::ssh::RemoteManager;

fn has_write(req: &Request<Incoming>) -> bool {
    req.headers()
        .get("x-darude-permissions")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',').map(|p| p.trim()).any(|p| p == "owner" || p == "edit" || p == "admin")
        })
        .unwrap_or(false)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn page(dir: &Path, instance: &str) -> String {
    let cfg = config::load(dir);
    let pubkey = config::load_or_mint_key(dir)
        .and_then(|k| config::public_openssh(&k, instance))
        .unwrap_or_else(|e| format!("(key error: {e})"));
    let fp = config::pinned_fingerprint(dir);
    let status = if cfg.configured() {
        "<p id=\"status\" class=\"ok\">Target set. Enroll the key below on the host, then test the connection.</p>"
    } else {
        "<p id=\"status\" class=\"warn\">Not configured yet. Set the host and user, then enroll the public key.</p>"
    };
    let host = escape(&cfg.host);
    let user = escape(&cfg.user);
    let port = cfg.port;
    let pubkey_e = escape(&pubkey);
    let enroll = escape(&format!("echo '{pubkey}' >> ~/.ssh/authorized_keys"));
    let fp_html = match fp {
        Some(f) => format!(
            "<p class=\"muted\">Pinned host key fingerprint (compare with <code>ssh-keygen -lf \
             /etc/ssh/ssh_host_ed25519_key.pub</code> on the host):<br><code>{}</code> \
             <button id=\"forget\" class=\"link\">re-accept a changed key</button></p>",
            escape(&f)
        ),
        None => "<p class=\"muted\">No host key pinned yet — the first successful connection pins it (trust-on-first-use).</p>".to_string(),
    };
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Remote host — connection</title>
<style>
  body {{ font-family: system-ui, sans-serif; max-width: 40rem; margin: 3rem auto; padding: 0 1rem; }}
  h1 {{ font-size: 1.3rem; }}
  input, select {{ padding: .5rem; font: inherit; box-sizing: border-box; margin-bottom: .75rem; }}
  input[type=text], input[type=password] {{ width: 100%; }}
  button {{ padding: .5rem 1rem; font: inherit; margin-right: .5rem; }}
  button.link {{ background: none; border: none; color: #1a73e8; cursor: pointer; padding: 0; }}
  pre {{ background: #f5f5f5; padding: .75rem; overflow-x: auto; border-radius: 4px; }}
  .ok {{ color: #137333; }} .warn {{ color: #b3261e; }}
  .muted {{ color: #5f6368; font-size: .9rem; }}
  #result {{ margin-top: .75rem; }}
</style></head>
<body>
  <h1>Remote host connection</h1>
  {status}
  <p class="muted">This grain reaches one machine over SSH. The private key
  lives only in this grain's private state — it was minted here and is never
  shown. Other grains reach the host only through this grain's
  <code>workspace.v1</code> capability: every call is audited, and an
  <code>observe</code> grant can read but never run commands.</p>

  <label for="host">Host</label>
  <input id="host" type="text" value="{host}" placeholder="home-server.example or 192.168.1.5" autocomplete="off">
  <label for="port">Port</label>
  <input id="port" type="text" value="{port}" placeholder="22" style="width:6rem">
  <label for="user">Username</label>
  <input id="user" type="text" value="{user}" placeholder="admin" autocomplete="off">
  <div><button id="save">Save target</button>
  <button id="test">Test connection</button></div>
  <div id="result"></div>

  <h2 style="font-size:1.05rem;margin-top:1.5rem">Enroll the key on the host</h2>
  <p class="muted">Run this on the host, using access you already have. That
  line <em>is</em> the grant — remove it from <code>authorized_keys</code>
  to revoke this grain. You can also scope it with stock sshd options
  (<code>from=…</code>, a dedicated user, <code>no-port-forwarding</code>).</p>
  <pre>{enroll}</pre>
  {fp_html}

  <details><summary class="muted">Advanced: password auth (discouraged)</summary>
    <p class="muted">Stored the same way as the key, in private state. Prefer
    the key — nothing to paste, and the secret never existed elsewhere.</p>
    <input id="password" type="password" placeholder="password (sets auth mode to password)" autocomplete="off">
    <button id="savepw">Save password</button>
  </details>

<script>
  const result = document.getElementById("result");
  const pub = {pubkey_json};
  document.getElementById("save").addEventListener("click", async () => {{
    const host = document.getElementById("host").value.trim();
    const port = document.getElementById("port").value.trim();
    const user = document.getElementById("user").value.trim();
    if (!host || !user) {{ result.textContent = "Enter a host and username first."; return; }}
    result.textContent = "saving...";
    const r = await fetch("api/config", {{ method: "POST", headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ host, port, user }}) }});
    result.textContent = r.ok ? "Saved." : "Failed: " + (await r.text());
  }});
  document.getElementById("test").addEventListener("click", async () => {{
    result.textContent = "testing...";
    const r = await fetch("api/test", {{ method: "POST" }});
    result.textContent = await r.text();
  }});
  document.getElementById("savepw").addEventListener("click", async () => {{
    const password = document.getElementById("password").value;
    if (!password) {{ result.textContent = "Enter a password first."; return; }}
    const r = await fetch("api/password", {{ method: "POST", headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ password }}) }});
    document.getElementById("password").value = "";
    result.textContent = r.ok ? "Password saved (auth mode = password)." : "Failed: " + (await r.text());
  }});
  const forget = document.getElementById("forget");
  if (forget) forget.addEventListener("click", async () => {{
    if (!confirm("Forget the pinned host key? The next connection will pin whatever the host presents.")) return;
    const r = await fetch("api/forget-hostkey", {{ method: "POST" }});
    result.textContent = r.ok ? "Host key forgotten; reconnect to re-pin." : "Failed: " + (await r.text());
  }});
</script>
</body></html>
"#,
        pubkey_json = serde_json::to_string(&pubkey_e).unwrap_or_else(|_| "\"\"".into()),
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
    dir: PathBuf,
    instance: String,
    mgr: Arc<RemoteManager>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full(page(&dir, &instance)))
            .unwrap());
    }

    if method == Method::GET && path == "/api/status" {
        let c = config::load(&dir);
        let body = serde_json::json!({
            "configured": c.configured(),
            "host": c.host, "port": c.port, "user": c.user,
            "auth": match c.auth { AuthMode::Key => "key", AuthMode::Password => "password" },
            "hostKeyPinned": config::pinned_fingerprint(&dir).is_some(),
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
        let host = get("host");
        let user = get("user");
        if host.is_empty() || user.is_empty() {
            return Ok(resp(StatusCode::BAD_REQUEST, "host and user are required"));
        }
        let port: u16 = get("port").parse().unwrap_or(22);
        let port = if port == 0 { 22 } else { port };
        // Keep the existing auth mode (a saved password stays password
        // mode; otherwise key).
        let auth = config::load(&dir).auth;
        match config::save(&dir, &host, port, &user, auth) {
            Ok(()) => return Ok(resp(StatusCode::OK, "ok")),
            Err(e) => return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("persist: {e}"))),
        }
    }

    if method == Method::POST && path == "/api/password" {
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
        let password = v.get("password").and_then(|x| x.as_str()).unwrap_or("");
        if password.is_empty() {
            return Ok(resp(StatusCode::BAD_REQUEST, "password required"));
        }
        if let Err(e) = config::save_password(&dir, password) {
            return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, &format!("persist: {e}")));
        }
        // Switch auth mode to password.
        let c = config::load(&dir);
        let _ = config::save(&dir, &c.host, c.port, &c.user, AuthMode::Password);
        return Ok(resp(StatusCode::OK, "ok"));
    }

    if method == Method::POST && path == "/api/forget-hostkey" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        config::clear_host_key(&dir);
        return Ok(resp(StatusCode::OK, "ok"));
    }

    if method == Method::POST && path == "/api/test" {
        return Ok(match mgr.probe().await {
            Ok(summary) => resp(StatusCode::OK, &format!("Connected — {summary}")),
            Err(e) => resp(StatusCode::BAD_GATEWAY, &format!("Connection failed: {e}")),
        });
    }

    Ok(resp(StatusCode::NOT_FOUND, "not found"))
}

/// Serve the config UI on the grain's http.sock. Runs forever on the
/// LocalSet alongside the capnp session.
pub async fn serve(
    socket_path: String,
    dir: PathBuf,
    instance: String,
    mgr: Arc<RemoteManager>,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    tracing::info!("remote-host: config UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let (dir, instance, mgr) = (dir.clone(), instance.clone(), mgr.clone());
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| handle(dir.clone(), instance.clone(), mgr.clone(), req)),
                )
                .await
            {
                tracing::debug!("remote-host config UI conn: {e}");
            }
        });
    }
}
