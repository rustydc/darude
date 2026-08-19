// CapsScript editor web UI, served on the grain's http.sock behind the
// shell proxy (identity + permissions arrive as X-Darude-* headers).
//
// Reads (files, stash, runs) are open to any accessor of the grain;
// mutations (save/delete a file) and RUNNING the project need
// edit/owner — a run exercises the grain's held authority, so a
// view-only collaborator can read the project and its history but not
// wield its caps.

use crate::deploy::ServedCell;
use crate::{SelfCell, StashInfo};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::path::{Path, PathBuf};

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

fn json_resp(body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(full(body.to_string()))
        .unwrap()
}

/// `?name=<file>` from a query string, if present.
fn query_name(req: &Request<Incoming>) -> Option<String> {
    let q = req.uri().query()?;
    for pair in q.split('&') {
        if let Some(v) = pair.strip_prefix("name=") {
            // Valid project names need no percent-decoding beyond '.'
            // and '-', which are literal in queries.
            return Some(v.to_string());
        }
    }
    None
}

async fn handle(
    self_cell: SelfCell,
    served_cell: ServedCell,
    state_dir: PathBuf,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(full(PAGE))
            .unwrap());
    }

    if method == Method::GET && path == "/assets/editor.js" {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/javascript; charset=utf-8")
            .body(full(EDITOR_BUNDLE))
            .unwrap());
    }

    if method == Method::GET && path == "/api/files" {
        let files = crate::list_files(&state_dir).unwrap_or_default();
        return Ok(json_resp(serde_json::json!({ "files": files })));
    }

    if method == Method::GET && path == "/api/file" {
        let Some(name) = query_name(&req) else {
            return Ok(resp(StatusCode::BAD_REQUEST, "name required"));
        };
        return match crate::read_file(&state_dir, &name) {
            Some(content) => Ok(json_resp(serde_json::json!({ "name": name, "content": content }))),
            None => Ok(resp(StatusCode::NOT_FOUND, "no such file")),
        };
    }

    if method == Method::PUT && path == "/api/file" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let Some(name) = query_name(&req) else {
            return Ok(resp(StatusCode::BAD_REQUEST, "name required"));
        };
        let body = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => return Ok(resp(StatusCode::BAD_REQUEST, "bad body")),
        };
        let Ok(content) = std::str::from_utf8(&body) else {
            return Ok(resp(StatusCode::BAD_REQUEST, "not utf-8"));
        };
        return match crate::write_file(&state_dir, &name, content) {
            Ok(()) => Ok(resp(StatusCode::OK, "ok")),
            Err(e) => Ok(resp(StatusCode::BAD_REQUEST, &format!("save: {e}"))),
        };
    }

    if method == Method::DELETE && path == "/api/file" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let Some(name) = query_name(&req) else {
            return Ok(resp(StatusCode::BAD_REQUEST, "name required"));
        };
        return match crate::delete_file(&state_dir, &name) {
            Ok(()) => Ok(resp(StatusCode::OK, "ok")),
            Err(e) => Ok(resp(StatusCode::BAD_REQUEST, &format!("delete: {e}"))),
        };
    }

    if method == Method::GET && path == "/api/stash" {
        let sc = self_cell.borrow().clone();
        let Some(sc) = sc else {
            return Ok(json_resp(serde_json::json!({ "entries": [], "ready": false })));
        };
        let entries: Vec<StashInfo> =
            crate::stash_entries(&sc).await.into_iter().map(|(info, ..)| info).collect();
        return Ok(json_resp(serde_json::json!({ "entries": entries, "ready": true })));
    }

    if method == Method::GET && path == "/api/runs" {
        let runs = crate::read_runs(&state_dir, 50);
        return Ok(json_resp(serde_json::json!({ "runs": runs })));
    }

    if method == Method::POST && path == "/api/deploy" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        return match crate::deploy::deploy(&state_dir) {
            Ok(out) => {
                // Swap the live serving state; existing sessions pick
                // up the new bodies (stable id/ordinals).
                match crate::deploy::load_served(&state_dir) {
                    Ok(s) => *served_cell.borrow_mut() = s.map(std::rc::Rc::new),
                    Err(e) => tracing::warn!("reload served: {e}"),
                }
                // Publish immediately: Self.announce registers the
                // (possibly evolved) interface with the platform, so
                // the powerbox accepts pins right now — no wake dance.
                // Await it so the deploy response implies offerable.
                let mut announced = false;
                // Bind as separate statements so the RefCell borrows
                // drop immediately — the announce loop awaits, and a
                // concurrent initSession (a fresh platform session)
                // runs this grain's factory, which needs borrow_mut on
                // these same cells.
                let sc_opt = self_cell.borrow().clone();
                let served_opt = served_cell.borrow().clone();
                if let (Some(sc), Some(served)) = (sc_opt, served_opt) {
                    // The project interface, plus every vended
                    // sub-interface under a derived NAME: named claims
                    // are what let the membrane attribute a crossing
                    // fn/closure cap as ITSELF (docs/grain-abi-v2.md
                    // bite 1), so a saved sub-cap introspects as its
                    // single method, not as the whole project. All
                    // claims ship the project CGR — it contains every
                    // node.
                    let key8 = served.iface_name
                        .strip_prefix("script.")
                        .and_then(|r| r.strip_suffix(".v1"))
                        .unwrap_or("")
                        .to_string();
                    let mut to_announce: Vec<(String, u64)> =
                        vec![(served.iface_name.clone(), served.synth.interface_id)];
                    for (fn_name, fid) in &served.synth.fn_ifaces {
                        to_announce.push((format!("script.{key8}.fn.{fn_name}.v1"), *fid));
                    }
                    for (path, cid) in &served.synth.closure_ifaces {
                        to_announce.push((format!("script.{key8}.c.{path}.v1"), *cid));
                    }
                    announced = true;
                    for (name, id) in to_announce {
                        let mut req = sc.announce_request();
                        {
                            let mut a = req.get();
                            a.set_name(&name);
                            a.set_interface_id(id);
                            a.set_schema(&served.synth.cgr);
                        }
                        if let Err(e) = req.send().promise.await {
                            tracing::warn!(interface = %name, "announce after deploy: {e}");
                            announced = false;
                        }
                    }
                }
                Ok(json_resp(serde_json::json!({
                    "version": out.version,
                    "functions": out.functions,
                    "warnings": out.warnings,
                    "ifaceName": out.iface_name,
                    "firstDeploy": out.first_deploy,
                    "announced": announced,
                })))
            }
            Err(e) => Ok(resp(StatusCode::BAD_REQUEST, &format!("deploy: {e}"))),
        };
    }

    if method == Method::GET && path == "/api/deployments" {
        let st = crate::deploy::load_state(&state_dir);
        return Ok(json_resp(serde_json::json!({
            "active": st.active,
            "ifaceName": st.iface_name,
            "history": st.history.iter().rev().take(20).map(|r| serde_json::json!({
                "version": r.version, "tsMillis": r.ts_millis,
                "functions": r.functions, "warnings": r.warnings,
            })).collect::<Vec<_>>(),
        })));
    }

    if method == Method::POST && path == "/api/run" {
        if !has_write(&req) {
            return Ok(resp(StatusCode::FORBIDDEN, "edit permission required"));
        }
        let sc = self_cell.borrow().clone();
        let Some(sc) = sc else {
            return Ok(resp(StatusCode::SERVICE_UNAVAILABLE, "self not delivered yet"));
        };
        let rec = crate::run_project(&sc, &state_dir).await;
        return Ok(json_resp(serde_json::to_value(&rec).unwrap_or_default()));
    }

    Ok(resp(StatusCode::NOT_FOUND, "not found"))
}

pub async fn serve(
    socket_path: String,
    self_cell: SelfCell,
    served_cell: ServedCell,
    state_dir: PathBuf,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
    println!("capscript: UI on {socket_path}");
    loop {
        let (stream, _) = listener.accept().await?;
        let self_cell = self_cell.clone();
        let served_cell = served_cell.clone();
        let state_dir = state_dir.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        handle(self_cell.clone(), served_cell.clone(), state_dir.clone(), req)
                    }),
                )
                .await
            {
                tracing::debug!("capscript UI conn: {e}");
            }
        });
    }
}

/// CodeMirror 6 + the completion glue, prebuilt by ui/build.sh
/// (committed — grains serve every asset from their own origin).
const EDITOR_BUNDLE: &str = include_str!("../ui/editor.bundle.js");

const PAGE: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>CapsScript</title>
<style>
  body { font-family: system-ui, sans-serif; margin: 0; display: flex; height: 100vh; }
  #side { width: 16rem; border-right: 1px solid #ddd; padding: 1rem; overflow-y: auto; flex-shrink: 0; }
  #main { flex: 1; display: flex; flex-direction: column; padding: 1rem; min-width: 0; }
  h1 { font-size: 1.1rem; margin: 0 0 .75rem; }
  h2 { font-size: .85rem; text-transform: uppercase; letter-spacing: .05em; color: #5f6368; margin: 1.25rem 0 .4rem; }
  #files li { cursor: pointer; padding: .15rem 0; list-style: none; }
  #files li.active { font-weight: 600; }
  ul { margin: 0; padding: 0; }
  #stash li { list-style: none; padding: .15rem 0; }
  #stash .iface { color: #5f6368; font-size: .8rem; }
  #editor { flex: 1; min-height: 0; border: 1px solid #ddd; overflow: hidden; }
  #editor .cm-editor { height: 100%; }
  #bar { margin: .5rem 0; display: flex; gap: .5rem; align-items: center; }
  button { padding: .4rem .9rem; font: inherit; }
  #out { height: 11rem; overflow-y: auto; background: #f8f9fa; border: 1px solid #ddd; padding: .5rem; font: .85rem/1.4 ui-monospace, monospace; white-space: pre-wrap; }
  .err { color: #b3261e; } .ok { color: #137333; } .muted { color: #5f6368; }
  input#newname { font: inherit; padding: .2rem; width: 9rem; }
  #runs li { list-style: none; font-size: .8rem; padding: .15rem 0; cursor: pointer; }
</style></head>
<body>
<div id="side">
  <h1>CapsScript</h1>
  <h2>Files</h2>
  <ul id="files"></ul>
  <div style="margin-top:.4rem"><input id="newname" placeholder="name.py"><button id="add">+</button></div>
  <h2>Stash</h2>
  <p class="muted" style="font-size:.8rem;margin:.2rem 0">Caps shared into this grain; each label is a script global.</p>
  <ul id="stash"></ul>
  <h2>Deployed</h2>
  <div id="deployed" class="muted" style="font-size:.8rem">none yet</div>
  <h2>Runs</h2>
  <ul id="runs"></ul>
</div>
<div id="main">
  <div id="editor"></div>
  <div id="bar">
    <button id="save">Save</button>
    <button id="run">Save &amp; Run</button>
    <button id="deploy">Deploy</button>
    <button id="del">Delete file</button>
    <span id="status" class="muted"></span>
  </div>
  <div id="out" class="muted">No runs yet.</div>
</div>
<script src="assets/editor.js"></script>
<script>
let current = null;
const $ = id => document.getElementById(id);
const ed = CapsEditor.mount($("editor"), "");

async function refreshFiles(keep) {
  const r = await fetch("api/files"); const j = await r.json();
  const ul = $("files"); ul.innerHTML = "";
  for (const f of j.files) {
    const li = document.createElement("li");
    li.textContent = f;
    if (f === keep) li.className = "active";
    li.onclick = () => openFile(f);
    ul.appendChild(li);
  }
  if (!j.files.includes(current)) current = null;
  if (!current && j.files.length) openFile(keep && j.files.includes(keep) ? keep : j.files[0]);
}

async function openFile(name) {
  const r = await fetch("api/file?name=" + encodeURIComponent(name));
  if (!r.ok) return;
  const j = await r.json();
  current = name;
  ed.setValue(j.content);
  for (const li of $("files").children) li.className = li.textContent === name ? "active" : "";
  $("status").textContent = name;
}

async function saveFile() {
  if (!current) return false;
  const r = await fetch("api/file?name=" + encodeURIComponent(current), { method: "PUT", body: ed.getValue() });
  $("status").textContent = r.ok ? current + " saved" : "save failed: " + await r.text();
  return r.ok;
}

function showRun(rec) {
  const out = $("out");
  const when = new Date(rec.ts_millis).toLocaleTimeString();
  let text = "[" + when + "] " + (rec.ok ? "ok" : "error") + "\n";
  if (rec.globals && rec.globals.length) text += "globals: " + rec.globals.join(", ") + "\n";
  if (rec.stdout) text += "--- stdout ---\n" + rec.stdout;
  if (rec.result) text += "--- result ---\n" + rec.result + "\n";
  if (rec.error) text += "--- error ---\n" + rec.error + "\n";
  out.textContent = text;
  out.className = rec.ok ? "" : "err";
}

async function refreshRuns() {
  const r = await fetch("api/runs"); const j = await r.json();
  const ul = $("runs"); ul.innerHTML = "";
  for (const rec of j.runs) {
    const li = document.createElement("li");
    li.textContent = new Date(rec.ts_millis).toLocaleString() + " — " + (rec.ok ? "ok" : "error");
    li.className = rec.ok ? "ok" : "err";
    li.onclick = () => showRun(rec);
    ul.appendChild(li);
  }
}

async function refreshStash() {
  const r = await fetch("api/stash"); const j = await r.json();
  CapsEditor.setStash(j.entries);
  const ul = $("stash"); ul.innerHTML = "";
  if (!j.entries.length) {
    const li = document.createElement("li");
    li.className = "muted";
    li.textContent = j.ready ? "(empty — share a cap into this grain)" : "(waiting for platform)";
    ul.appendChild(li);
    return;
  }
  for (const e of j.entries) {
    const li = document.createElement("li");
    li.innerHTML = "<b></b> <span class=iface></span>";
    li.querySelector("b").textContent = e.label;
    li.querySelector(".iface").textContent = e.interface;
    ul.appendChild(li);
  }
}

$("save").onclick = saveFile;
$("run").onclick = async () => {
  if (!(await saveFile())) return;
  $("status").textContent = "running...";
  const r = await fetch("api/run", { method: "POST" });
  if (!r.ok) { $("status").textContent = "run failed: " + await r.text(); return; }
  const rec = await r.json();
  $("status").textContent = current + " saved";
  showRun(rec);
  refreshRuns();
};
$("deploy").onclick = async () => {
  if (!(await saveFile())) return;
  $("status").textContent = "deploying...";
  const r = await fetch("api/deploy", { method: "POST" });
  if (!r.ok) { $("status").textContent = "deploy failed: " + await r.text(); return; }
  const d = await r.json();
  let text = "Deployed v" + d.version + " — serving " + d.ifaceName + "\nfunctions: " + d.functions.join(", ") + "\n";
  if (d.warnings.length) text += "--- warnings ---\n" + d.warnings.join("\n") + "\n";
  if (!d.announced) text += "(announce failed — the interface publishes on the grain's next wake)\n";
  $("out").textContent = text; $("out").className = d.warnings.length ? "err" : "ok";
  $("status").textContent = "deployed v" + d.version;
  refreshDeployed();
};
async function refreshDeployed() {
  const r = await fetch("api/deployments"); const j = await r.json();
  $("deployed").textContent = j.active
    ? ("v" + j.active + " as " + j.ifaceName + " — " + (j.history[0]?.functions || []).join(", "))
    : "none yet";
}
$("del").onclick = async () => {
  if (!current || !confirm("Delete " + current + "?")) return;
  await fetch("api/file?name=" + encodeURIComponent(current), { method: "DELETE" });
  current = null;
  refreshFiles();
};
$("add").onclick = async () => {
  const name = $("newname").value.trim();
  if (!name) return;
  const r = await fetch("api/file?name=" + encodeURIComponent(name), { method: "PUT", body: "" });
  if (!r.ok) { $("status").textContent = "create failed: " + await r.text(); return; }
  $("newname").value = "";
  refreshFiles(name);
};

refreshFiles();
refreshStash();
refreshRuns();
refreshDeployed();
setInterval(refreshStash, 10000);
</script>
</body></html>
"#;
