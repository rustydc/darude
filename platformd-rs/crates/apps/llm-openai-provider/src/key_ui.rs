// Provider key-entry web UI.
//
// The provider grain owns the OpenAI API key and nothing else may see
// it — not the chat grain, not the enforcer. So the key is entered
// here, through the provider's own HTTP face (proxied by the shell as
// a normal grain route), and stored in this grain's private state dir
// (/darude/state/openai_key). No endpoint ever returns the key value;
// the page only reports whether one is set and lets you replace it.
//
// The default model is also picked here and stored next to the key
// (openai_model). The chat grain leaves the per-request model empty;
// the llm.chat.v1 server falls back to whatever this UI chose.
//
// Writes require edit/owner permission (the platform injects
// X-Darude-Permissions). The in-memory key and model are shared with
// the llm.chat.v1 server via Rc<RefCell<String>>, so a freshly-entered
// value takes effect on the next call without a restart.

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

/// Shared, mutable default model. Same lifetime as KeyState; read on
/// every chat/agent call when the request's model field is empty.
pub type ModelState = Rc<RefCell<String>>;

const KEY_FILE: &str = "openai_key";
const MODEL_FILE: &str = "openai_model";

/// Curated set offered in the UI dropdown. Free-form text is also
/// accepted by /api/model — the input is a combobox with these as
/// suggestions, so users can type any model id the API supports.
const MODEL_OPTIONS: &[&str] = &[
    "gpt-4o-mini",
    "gpt-4o",
    "gpt-4.1-mini",
    "gpt-4.1",
    "gpt-5.4-mini",
    "gpt-5.4",
    "gpt-5.5",
    "o3-mini",
    "o3",
];

/// Load the persisted key from the grain's state dir, if present and
/// non-empty. Returns None when there's no saved key — the key is
/// grain-private state set through the web UI, with no env-seed fallback.
pub fn load_persisted(state_dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(state_dir.join(KEY_FILE)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Load the persisted default model, if one was saved.
pub fn load_persisted_model(state_dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(state_dir.join(MODEL_FILE)).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// First-run seed from `init.dat` (spawn.v1 `params`, JSON — a spawning grain's seed).
/// When the launcher supplied a `key` (and optionally `model`) at
/// launch and no key file exists yet, promote them into the canonical
/// grain-private files — so the web UI stays the durable store and the
/// config is a one-time seed. The key never touches the control plane
/// or audit; it arrives as private grain state and is written to more
/// private grain state. Idempotent: does nothing once a key is saved.
pub fn seed_from_init(state_dir: &Path) {
    if state_dir.join(KEY_FILE).exists() {
        return; // already configured; init.dat is first-run only
    }
    let Ok(bytes) = std::fs::read(state_dir.join("init.dat")) else {
        return;
    };
    let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    if let Some(key) = cfg.get("key").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        let _ = persist(state_dir, key);
    }
    if let Some(model) = cfg.get("model").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        let _ = persist_model(state_dir, model);
    }
}

fn persist(state_dir: &Path, key: &str) -> std::io::Result<()> {
    std::fs::write(state_dir.join(KEY_FILE), key.as_bytes())
}

fn persist_model(state_dir: &Path, model: &str) -> std::io::Result<()> {
    std::fs::write(state_dir.join(MODEL_FILE), model.as_bytes())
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

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}

fn page(has_key: bool, current_model: &str) -> String {
    let status = if has_key {
        "<p id=\"status\" class=\"ok\">An API key is set. Submitting a new one replaces it.</p>"
    } else {
        "<p id=\"status\" class=\"warn\">No API key set yet. The agent can't reach OpenAI until you add one.</p>"
    };
    let datalist_options: String = MODEL_OPTIONS
        .iter()
        .map(|m| format!("<option value=\"{}\"></option>", escape_attr(m)))
        .collect();
    let model_attr = escape_attr(current_model);
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Agent — API key</title>
<style>
  body {{ font-family: system-ui, sans-serif; max-width: 34rem; margin: 3rem auto; padding: 0 1rem; }}
  h1 {{ font-size: 1.3rem; }}
  h2 {{ font-size: 1.05rem; margin-top: 2rem; }}
  input {{ width: 100%; padding: .5rem; font: inherit; box-sizing: border-box; }}
  button {{ margin-top: .75rem; padding: .5rem 1rem; font: inherit; }}
  .ok {{ color: #137333; }}
  .warn {{ color: #b3261e; }}
  .muted {{ color: #5f6368; font-size: .9rem; }}
  #result, #modelResult {{ margin-top: .75rem; }}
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

  <h2>Default model</h2>
  <p class="muted">Used when the chat doesn't specify a model (it
  doesn't, today). Pick from the list or type a model id.</p>
  <label for="model">Model</label>
  <input id="model" list="models" value="{model_attr}" placeholder="gpt-4o-mini" autocomplete="off">
  <datalist id="models">{datalist_options}</datalist>
  <button id="saveModel">Save model</button>
  <div id="modelResult"></div>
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
      const status = document.getElementById("status");
      if (status) {{
        status.className = "ok";
        status.textContent = "An API key is set. Submitting a new one replaces it.";
      }}
    }} else {{
      result.textContent = "Failed: " + (await r.text());
    }}
  }});

  const modelBtn = document.getElementById("saveModel");
  const modelResult = document.getElementById("modelResult");
  modelBtn.addEventListener("click", async () => {{
    const model = document.getElementById("model").value.trim();
    if (!model) {{ modelResult.textContent = "Enter a model id first."; return; }}
    modelResult.textContent = "saving...";
    const r = await fetch("api/model", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ model }}),
    }});
    if (r.ok) {{
      modelResult.textContent = "Saved. Next message uses " + model + ".";
    }} else {{
      modelResult.textContent = "Failed: " + (await r.text());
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
    model: ModelState,
    state_dir: PathBuf,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let has_key = !key.borrow().is_empty();
    let current_model = model.borrow().clone();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full(page(has_key, &current_model)))
            .unwrap());
    }

    if method == Method::GET && path == "/api/status" {
        let body = serde_json::json!({ "hasKey": has_key, "model": current_model });
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(full(body.to_string()))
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

    if method == Method::POST && path == "/api/model" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let body = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return Ok(resp(StatusCode::BAD_REQUEST, "bad body")),
        };
        let new_model = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("model").and_then(|k| k.as_str()).map(|s| s.trim().to_string()))
            .unwrap_or_default();
        if new_model.is_empty() {
            return Ok(resp(StatusCode::BAD_REQUEST, "empty model"));
        }
        if let Err(e) = persist_model(&state_dir, &new_model) {
            tracing::warn!("persist model: {e}");
            return Ok(resp(StatusCode::INTERNAL_SERVER_ERROR, "could not persist model"));
        }
        *model.borrow_mut() = new_model;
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
pub async fn serve(
    socket_path: String,
    key: KeyState,
    model: ModelState,
    state_dir: PathBuf,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    println!("openai-provider: key UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let key = key.clone();
        let model = model.clone();
        let state_dir = state_dir.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        handle(key.clone(), model.clone(), state_dir.clone(), req)
                    }),
                )
                .await
            {
                tracing::debug!("provider key UI conn: {e}");
            }
        });
    }
}
