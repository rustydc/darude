// Provider key-entry web UI.
//
// The provider grain owns the OpenAI API key and nothing else may see
// it — not the chat grain, not the enforcer. So the key is entered
// here, through the provider's own HTTP face (proxied by the shell as
// a normal grain route), and stored in this grain's private state dir
// (/darude/state/openai_key). No endpoint ever returns the key value;
// the page only reports whether one is set and lets you replace it.
//
// Writes require edit/owner permission (the platform injects
// X-Darude-Permissions). The in-memory key is shared with the
// llm.chat.v1 server via an Rc<RefCell<String>>, so a freshly-entered
// key takes effect on the next call without a restart.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

/// Shared, mutable API key. The llm.chat.v1 server reads it per call;
/// this UI writes it.
pub type KeyState = Rc<RefCell<String>>;

const KEY_FILE: &str = "openai_key";

/// Load the persisted key from the grain's state dir, if present and
/// non-empty. Returns None when there's no saved key (caller falls
/// back to the OPENAI_API_KEY env seed).
pub fn load_persisted(state_dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(state_dir.join(KEY_FILE)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn persist(state_dir: &Path, key: &str) -> std::io::Result<()> {
    std::fs::write(state_dir.join(KEY_FILE), key.as_bytes())
}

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

fn page(has_key: bool) -> String {
    let status = if has_key {
        "<p class=\"ok\">An API key is set. Submitting a new one replaces it.</p>"
    } else {
        "<p class=\"warn\">No API key set yet. The agent can't reach OpenAI until you add one.</p>"
    };
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Agent — API key</title>
<style>
  body {{ font-family: system-ui, sans-serif; max-width: 34rem; margin: 3rem auto; padding: 0 1rem; }}
  h1 {{ font-size: 1.3rem; }}
  input {{ width: 100%; padding: .5rem; font: inherit; box-sizing: border-box; }}
  button {{ margin-top: .75rem; padding: .5rem 1rem; font: inherit; }}
  .ok {{ color: #137333; }}
  .warn {{ color: #b3261e; }}
  .muted {{ color: #5f6368; font-size: .9rem; }}
  #result {{ margin-top: .75rem; }}
</style></head>
<body>
  <h1>OpenAI API key</h1>
  {status}
  <p class="muted">This key lives only in this provider grain's private
  state. The chat grain and the budget enforcer never see it.</p>
  <label for="key">API key</label>
  <input id="key" type="password" placeholder="sk-..." autocomplete="off">
  <button id="save">Save key</button>
  <div id="result"></div>
<script>
  const btn = document.getElementById("save");
  const result = document.getElementById("result");
  btn.addEventListener("click", async () => {{
    const key = document.getElementById("key").value.trim();
    if (!key) {{ result.textContent = "Enter a key first."; return; }}
    result.textContent = "saving...";
    const r = await fetch("api/key", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ key }}),
    }});
    if (r.ok) {{
      document.getElementById("key").value = "";
      result.textContent = "Saved. The agent will use this key on its next message.";
    }} else {{
      result.textContent = "Failed: " + (await r.text());
    }}
  }});
</script>
</body></html>
"#
    )
}

fn full(b: impl Into<Bytes>) -> Full<Bytes> {
    Full::new(b.into())
}

async fn handle(
    key: KeyState,
    state_dir: PathBuf,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let has_key = !key.borrow().is_empty();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full(page(has_key)))
            .unwrap());
    }

    if method == Method::GET && path == "/api/status" {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(full(format!("{{\"hasKey\":{has_key}}}")))
            .unwrap());
    }

    if method == Method::POST && path == "/api/key" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let body = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return Ok(resp(StatusCode::BAD_REQUEST, "bad body")),
        };
        let new_key = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("key").and_then(|k| k.as_str()).map(|s| s.trim().to_string()))
            .unwrap_or_default();
        if new_key.is_empty() {
            return Ok(resp(StatusCode::BAD_REQUEST, "empty key"));
        }
        if let Err(e) = persist(&state_dir, &new_key) {
            tracing::warn!("persist key: {e}");
            return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, "could not persist key"));
        }
        *key.borrow_mut() = new_key;
        return Ok(resp(StatusCode::OK, "ok"));
    }

    Ok(resp(StatusCode::NOT_FOUND, "not found"))
}

fn resp(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(full(msg.to_string()))
        .unwrap()
}

/// Serve the key UI on the grain's http.sock. Runs forever on the
/// LocalSet alongside the capnp session.
pub async fn serve(socket_path: String, key: KeyState, state_dir: PathBuf) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    println!("openai-provider: key UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let key = key.clone();
        let state_dir = state_dir.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| handle(key.clone(), state_dir.clone(), req)),
                )
                .await
            {
                tracing::debug!("provider key UI conn: {e}");
            }
        });
    }
}
