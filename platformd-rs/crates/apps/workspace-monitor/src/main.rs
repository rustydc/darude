// workspace-monitor — a read-only process dashboard across many workspaces.
//
// One monitor, N workspaces: it receives each wired workspace's
// workspace.v1 cap through a `many:` require (logical `workspaces`) and
// serves an HTTP dashboard aggregating their processes. A workspace wires
// itself in at launch by offering its cap into this slot
// (`offer_to: { grain: workspace-monitor, slot: workspaces }`); the set
// grows/shrinks at runtime, and the SessionFactory re-reads the full set on
// every handshake (replace, not append — the many-requires contract).
//
// The cap is `observe`-scoped, so the dashboard only ever reads (list /
// info / attach); launch and kill stay with each workspace.
//
// Surface: a `command` (native) grain, so it serves HTTP by binding
// $DARUDE_HTTP_SOCKET directly (foreign image grains get a port bridge
// instead; native grains bind the socket — see the supervisor module). Caps are
// !Send, so the HTTP server and serve_sessions share one LocalSet.

use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use anyhow::{anyhow, Result};
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionFactory, SessionProvides, SlotDecl,
};
use darude_runtime::workspace_v1;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;

/// The current set of wired workspaces (label → cap), replaced wholesale on
/// each handshake. Grain-wide and shared with the HTTP server; !Send, lives
/// on the LocalSet.
type Registry = Rc<RefCell<Vec<(String, workspace_v1::Client)>>>;

/// One process row in the aggregated view.
#[derive(Serialize)]
struct ProcRow {
    workspace: String,
    id: String,
    pid: i32,
    argv: Vec<String>,
    principal: String,
    started_at: String,
    running: bool,
    exit_code: i32,
}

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
        let registry: Registry = Rc::new(RefCell::new(Vec::new()));

        // Receive the workspace caps each handshake and replace the set.
        let reg_f = registry.clone();
        let factory: SessionFactory = Rc::new(move |sctx: SessionContext| {
            let registry = reg_f.clone();
            Box::pin(async move {
                let mut requires = sctx.requires;
                // Bindings are platform-channel facts; each platform
                // handshake carries the COMPLETE set, so replace the
                // registry there. User sessions (no requires) must not
                // wipe it.
                if sctx.is_platform {
                    // Initial bindings are a PULL (docs/self-discovery.md
                    // step 5): take the platform's `self` handle out
                    // FIRST (it must not be mistaken for a workspace
                    // below), then merge the `ws` slot bindings in from
                    // Self.held().
                    if let Some(sc) = requires.take::<darude_runtime::self_::Client>("self") {
                        requires.pull_from_self(&sc).await;
                    }
                    let logicals: Vec<String> =
                        requires.logical_names().map(|s| s.to_string()).collect();
                    let mut set: Vec<(String, workspace_v1::Client)> = Vec::new();
                    for logical in &logicals {
                        for (label, cap) in requires.take_all::<workspace_v1::Client>(logical) {
                            set.push((label, cap));
                        }
                    }
                    tracing::info!(count = set.len(), "workspace-monitor: workspaces wired");
                    *registry.borrow_mut() = set;
                }
                Ok(SessionProvides::new())
            })
        });
        tokio::task::spawn_local(async move {
            let profile = GrainProfile {
                // The monitored fleet — code-declared (the manifest
                // exit); each workspace is offered in via the powerbox.
                slots: vec![SlotDecl {
                    name: "workspaces".into(),
                    interface: "workspace.v1".into(),
                    rights: vec!["observe".into()],
                    many: true,
                    doc: "workspace grains this monitor watches".into(),
                }],
                ..Default::default()
            };
            if let Err(e) = serve_grain(factory, profile).await {
                tracing::warn!("workspace-monitor: serve_grain ended: {e}");
            }
        });

        // Serve the dashboard on the platform-provided HTTP socket.
        match std::env::var("DARUDE_HTTP_SOCKET") {
            Ok(path) => serve_http(path, registry).await,
            Err(_) => {
                tracing::warn!("workspace-monitor: DARUDE_HTTP_SOCKET unset; no dashboard");
                std::future::pending::<()>().await;
                Ok(())
            }
        }
    })
}

async fn serve_http(path: String, registry: Registry) -> Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener =
        tokio::net::UnixListener::bind(&path).map_err(|e| anyhow!("bind {path}: {e}"))?;
    tracing::info!(socket = %path, "workspace-monitor: dashboard ready");
    loop {
        let (stream, _) = listener.accept().await?;
        let reg = registry.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            let svc = service_fn(move |req| route(reg.clone(), req));
            if let Err(e) = http1::Builder::new().serve_connection(io, svc).await {
                tracing::debug!("workspace-monitor conn: {e}");
            }
        });
    }
}

async fn route(reg: Registry, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/") => Ok(html_resp(DASHBOARD_HTML)),
        (&Method::GET, "/api/processes") => {
            let rows = collect(&reg).await;
            let body = serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into());
            Ok(json_resp(body))
        }
        _ => Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from_static(b"not found")))
            .expect("build 404")),
    }
}

/// Aggregate `list()` across every wired workspace, tagged by label.
async fn collect(reg: &Registry) -> Vec<ProcRow> {
    // Snapshot the caps so we don't hold the RefCell borrow across awaits.
    let caps: Vec<(String, workspace_v1::Client)> = reg.borrow().clone();
    let mut rows = Vec::new();
    for (label, cap) in caps {
        let reply = match cap.list_request().send().promise.await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("list {label}: {e}");
                continue;
            }
        };
        let procs = match reply.get().and_then(|g| g.get_processes()) {
            Ok(p) => p,
            Err(_) => continue,
        };
        for i in 0..procs.len() {
            rows.push(row_from(&label, procs.get(i)));
        }
    }
    rows
}

fn row_from(label: &str, p: workspace_v1::process_info::Reader) -> ProcRow {
    let text = |r: ::capnp::Result<::capnp::text::Reader>| {
        r.ok().and_then(|t| t.to_str().ok()).unwrap_or("").to_string()
    };
    let argv = p
        .get_argv()
        .map(|a| {
            (0..a.len())
                .filter_map(|i| a.get(i).ok().and_then(|t| t.to_str().ok()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ProcRow {
        workspace: label.to_string(),
        id: text(p.get_id()),
        pid: p.get_pid(),
        argv,
        principal: text(p.get_principal()),
        started_at: text(p.get_started_at()),
        running: p.get_running(),
        exit_code: p.get_exit_code(),
    }
}

fn json_resp(body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("build json response")
}

fn html_resp(body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .expect("build html response")
}

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Workspace Monitor</title>
<style>
  body { font: 14px/1.4 system-ui, sans-serif; margin: 1.5rem; color: #1a1a1a; }
  h1 { font-size: 1.1rem; }
  table { border-collapse: collapse; width: 100%; }
  th, td { text-align: left; padding: .35rem .6rem; border-bottom: 1px solid #e3e3e3; }
  th { font-weight: 600; color: #555; }
  tr.exited td { color: #999; }
  .dot { display: inline-block; width: .6rem; height: .6rem; border-radius: 50%; }
  .run { background: #2ecc40; } .stop { background: #aaa; }
  code { font-family: ui-monospace, monospace; }
  .muted { color: #888; }
</style>
</head>
<body>
<h1>Workspace Monitor <span class="muted" id="meta"></span></h1>
<table>
  <thead><tr><th></th><th>Workspace</th><th>PID</th><th>Command</th><th>Principal</th><th>Exit</th></tr></thead>
  <tbody id="rows"></tbody>
</table>
<script>
async function refresh() {
  try {
    const r = await fetch('/api/processes');
    const procs = await r.json();
    const tb = document.getElementById('rows');
    tb.innerHTML = '';
    for (const p of procs) {
      const tr = document.createElement('tr');
      if (!p.running) tr.className = 'exited';
      const dot = p.running ? '<span class="dot run"></span>' : '<span class="dot stop"></span>';
      const exit = p.running ? '' : p.exit_code;
      tr.innerHTML = `<td>${dot}</td><td>${p.workspace}</td><td>${p.pid}</td>`
        + `<td><code>${(p.argv||[]).join(' ').replace(/</g,'&lt;')}</code></td>`
        + `<td>${p.principal}</td><td>${exit}</td>`;
      tb.appendChild(tr);
    }
    document.getElementById('meta').textContent =
      `— ${procs.length} process(es), updated ${new Date().toLocaleTimeString()}`;
  } catch (e) { /* keep last view on transient errors */ }
}
refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;
    use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    /// A fake workspace.v1 serving a canned `list()` — enough to test the
    /// monitor's aggregation across several workspaces.
    struct FakeWorkspace {
        procs: Vec<(String, Vec<String>)>, // (id, argv)
    }
    impl workspace_v1::Server for FakeWorkspace {
        fn list(
            &mut self,
            _p: workspace_v1::ListParams,
            mut results: workspace_v1::ListResults,
        ) -> Promise<(), capnp::Error> {
            let mut b = results.get().init_processes(self.procs.len() as u32);
            for (i, (id, argv)) in self.procs.iter().enumerate() {
                let mut row = b.reborrow().get(i as u32);
                row.set_id(id.as_str());
                row.set_pid(1000 + i as i32);
                row.set_principal("local");
                row.set_running(true);
                let mut a = row.init_argv(argv.len() as u32);
                for (j, s) in argv.iter().enumerate() {
                    a.set(j as u32, s.as_str());
                }
            }
            Promise::ok(())
        }
    }

    async fn serve_fake(sock: std::path::PathBuf, fake: FakeWorkspace) {
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let cap: workspace_v1::Client = capnp_rpc::new_client(fake);
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(_) => return,
            };
            let cap = cap.clone();
            tokio::task::spawn_local(async move {
                use capnp::capability::FromClientHook;
                let (read, write) = stream.into_split();
                let network = twoparty::VatNetwork::new(
                    futures::io::BufReader::new(read.compat()),
                    futures::io::BufWriter::new(write.compat_write()),
                    rpc_twoparty_capnp::Side::Server,
                    Default::default(),
                );
                let rpc = RpcSystem::new(
                    Box::new(network),
                    Some(capnp::capability::Client::new(cap.into_client_hook())),
                );
                let _ = rpc.await;
            });
        }
    }

    async fn connect(sock: &std::path::Path) -> workspace_v1::Client {
        let stream = tokio::net::UnixStream::connect(sock).await.unwrap();
        let (read, write) = stream.into_split();
        let network = twoparty::VatNetwork::new(
            futures::io::BufReader::new(read.compat()),
            futures::io::BufWriter::new(write.compat_write()),
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        );
        let mut rpc = RpcSystem::new(Box::new(network), None);
        let cap: workspace_v1::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(async move {
            let _ = rpc.await;
        });
        cap
    }

    #[tokio::test]
    async fn aggregates_processes_across_workspaces() {
        let task = tokio::task::LocalSet::new();
        task.run_until(async {
            let dir = std::env::temp_dir();
            let s1 = dir.join(format!("wsmon-a-{}.sock", std::process::id()));
            let s2 = dir.join(format!("wsmon-b-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&s1);
            let _ = std::fs::remove_file(&s2);

            tokio::task::spawn_local(serve_fake(
                s1.clone(),
                FakeWorkspace { procs: vec![("p1".into(), vec!["bash".into()])] },
            ));
            tokio::task::spawn_local(serve_fake(
                s2.clone(),
                FakeWorkspace {
                    procs: vec![
                        ("p1".into(), vec!["vim".into(), "x".into()]),
                        ("p2".into(), vec!["top".into()]),
                    ],
                },
            ));
            for _ in 0..200 {
                if s1.exists() && s2.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }

            let registry: Registry = Rc::new(RefCell::new(vec![
                ("alpha".into(), connect(&s1).await),
                ("beta".into(), connect(&s2).await),
            ]));

            let rows = collect(&registry).await;
            assert_eq!(
                rows.len(),
                3,
                "rows={rows:?}",
                rows = rows.iter().map(|r| &r.id).collect::<Vec<_>>()
            );
            assert_eq!(rows.iter().filter(|r| r.workspace == "alpha").count(), 1);
            assert_eq!(rows.iter().filter(|r| r.workspace == "beta").count(), 2);
            assert!(rows.iter().any(|r| r.workspace == "beta" && r.argv == vec!["vim", "x"]));

            let _ = std::fs::remove_file(&s1);
            let _ = std::fs::remove_file(&s2);
        })
        .await;
    }
}
