// workspace — the capnp server side of workspace.v1.
//
// A thin adapter over `process::ProcessManager`: WorkspaceV1Impl serves
// launch/list, minting a Process cap per launched child; ProcessImpl
// serves the per-process handle (info/attach/write/resize/signal/wait).
// All real work lives in the manager — this layer only marshals capnp
// in/out and fans a process's output broadcast onto a TextWriter sink.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp::Error;
use capnp_rpc::{pry, rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_runtime::byte_writer;
use darude_runtime::text_writer;
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use darude_runtime::workspace_v1;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::process::{LaunchSpec, OutputStream, ProcInfo, ProcState, ProcessManager};

// ---------------------------------------------------------------------
// Durable exit notifications (docs/durable-held-caps.md)
// ---------------------------------------------------------------------

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet
/// owns persistence to run/watches.json, handshake re-arm, and the
/// poll-and-fire loop. A watch here is one-shot — "this process exited"
/// — so the scope carries the process id plus a `notified` latch: once
/// fired, the scope is replaced with notified=true and the probe goes
/// silent until the holder stop()s the row.
pub type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct WatchScope {
    #[serde(default)]
    pub process_id: String,
    #[serde(default)]
    pub notified: bool,
}

/// How often the durable-watch poller re-reads the registry while awake.
/// Cheap (an in-memory map lookup per watch), so poll tightly.
pub const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The one-shot probe decision, pure so it's unit-testable: given a
/// watch's scope and the registry's view of its process, fire or stay
/// silent. Running → wait; exited → fire once with {processId,
/// exitCode, signal}; unknown id → the grain restarted before the exit
/// was observed, so the child is dead by construction: fire once with
/// exitCode -1, signal 0, lost = "true". Every fire flips the scope's
/// `notified` latch, which silences all later polls.
pub fn exit_hit(scope: &WatchScope, state: ProcState) -> Option<Hit<WatchScope>> {
    if scope.notified {
        return None;
    }
    let (code, signal, lost) = match state {
        ProcState::Running => return None,
        ProcState::Exited(e) => (e.code, e.signal, false),
        ProcState::Unknown => (-1, 0, true),
    };
    let mut hit = Hit {
        next_cursor: now_millis(),
        scope: Some(WatchScope { process_id: scope.process_id.clone(), notified: true }),
        extras: vec![
            ("processId".to_string(), scope.process_id.clone()),
            ("exitCode".to_string(), code.to_string()),
            ("signal".to_string(), signal.to_string()),
        ],
    };
    if lost {
        hit = hit.with_extra("lost", "true");
    }
    Some(hit)
}

/// Serve workspace.v1 on a local Unix socket for in-grain consumers (the
/// ttyd bridge). Unlike the platform session, there's no handshake — the
/// bootstrap *is* the workspace.v1 cap, stamped with `principal` for the
/// processes these local callers launch. Runs until the listener fails.
pub async fn serve_local(
    path: &Path,
    mgr: Arc<ProcessManager>,
    principal: String,
    watches: Watches,
) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("bind {}", path.display()))?;
    tracing::info!(socket = %path.display(), "workspace.v1: local socket ready");
    loop {
        let (stream, _) = listener.accept().await?;
        let (mgr, principal, watches) = (mgr.clone(), principal.clone(), watches.clone());
        tokio::task::spawn_local(async move {
            let (read, write) = stream.into_split();
            let network = twoparty::VatNetwork::new(
                futures::io::BufReader::new(read.compat()),
                futures::io::BufWriter::new(write.compat_write()),
                rpc_twoparty_capnp::Side::Server,
                Default::default(),
            );
            // Local in-grain callers (the ttyd bridge) get full control —
            // they launch and steer the human's shell.
            let cap: workspace_v1::Client =
                capnp_rpc::new_client(WorkspaceV1Impl::new(mgr, principal, true, watches));
            let rpc = RpcSystem::new(
                Box::new(network),
                Some(capnp::capability::Client::new(cap.into_client_hook())),
            );
            if let Err(e) = rpc.await {
                tracing::debug!("workspace.v1 local connection ended: {e}");
            }
        });
    }
}

/// workspace.v1 root: launch processes + list them. One per session, so
/// it can stamp the session principal onto every launch. `allow_control`
/// gates the mutating surface (launch + per-process write/resize/signal):
/// an `observe`-only grant (e.g. the monitor) gets read methods only.
pub struct WorkspaceV1Impl {
    mgr: Arc<ProcessManager>,
    principal: String,
    allow_control: bool,
    /// Shared durable-subscription registry (grain-global), threaded onto
    /// every Process cap this session mints so Process.watch can register.
    watches: Watches,
}

impl WorkspaceV1Impl {
    pub fn new(
        mgr: Arc<ProcessManager>,
        principal: String,
        allow_control: bool,
        watches: Watches,
    ) -> Self {
        Self { mgr, principal, allow_control, watches }
    }
}

impl workspace_v1::Server for WorkspaceV1Impl {
    fn launch(
        &mut self,
        params: workspace_v1::LaunchParams,
        mut results: workspace_v1::LaunchResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("launch requires 'control' rights".into()));
        }
        let req = pry!(pry!(params.get()).get_req());

        let argv_r = pry!(req.get_argv());
        let mut argv = Vec::with_capacity(argv_r.len() as usize);
        for i in 0..argv_r.len() {
            argv.push(pry!(pry!(argv_r.get(i)).to_str()).to_string());
        }
        let cwd = pry!(pry!(req.get_cwd()).to_str()).to_string();
        let env_r = pry!(req.get_env());
        let mut env = Vec::with_capacity(env_r.len() as usize);
        for i in 0..env_r.len() {
            let e = env_r.get(i);
            let name = pry!(pry!(e.get_name()).to_str()).to_string();
            let value = pry!(pry!(e.get_value()).to_str()).to_string();
            env.push((name, value));
        }
        let spec = LaunchSpec {
            argv,
            cwd: if cwd.is_empty() { None } else { Some(cwd) },
            env,
            pty: req.get_pty(),
            cols: req.get_cols(),
            rows: req.get_rows(),
            principal: self.principal.clone(),
        };

        let id = match self.mgr.launch(spec) {
            Ok(id) => id,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        let proc = ProcessImpl {
            mgr: self.mgr.clone(),
            id,
            allow_control: self.allow_control,
            watches: self.watches.clone(),
        };
        let client: workspace_v1::process::Client = capnp_rpc::new_client(proc);
        results.get().set_process(client);
        Promise::ok(())
    }

    fn list(
        &mut self,
        _params: workspace_v1::ListParams,
        mut results: workspace_v1::ListResults,
    ) -> Promise<(), Error> {
        let infos = self.mgr.list();
        let mut b = results.get().init_processes(infos.len() as u32);
        for (i, info) in infos.iter().enumerate() {
            fill_info(b.reborrow().get(i as u32), info);
        }
        Promise::ok(())
    }
}

/// A single launched process. Holds the manager + the process id; the
/// manager owns the actual child and its I/O.
pub struct ProcessImpl {
    mgr: Arc<ProcessManager>,
    id: String,
    /// Gates write/resize/signal; an observe-only holder gets read methods
    /// (info/attach/attachRaw/wait/watch) only.
    allow_control: bool,
    /// Shared durable-subscription registry, for watch().
    watches: Watches,
}

impl workspace_v1::process::Server for ProcessImpl {
    fn info(
        &mut self,
        _params: workspace_v1::process::InfoParams,
        mut results: workspace_v1::process::InfoResults,
    ) -> Promise<(), Error> {
        match self.mgr.info(&self.id) {
            Some(info) => {
                fill_info(results.get().init_info(), &info);
                Promise::ok(())
            }
            None => Promise::err(Error::failed(format!("no such process: {}", self.id))),
        }
    }

    fn attach(
        &mut self,
        params: workspace_v1::process::AttachParams,
        _results: workspace_v1::process::AttachResults,
    ) -> Promise<(), Error> {
        let sink = pry!(pry!(params.get()).get_out());
        let stream = match self.mgr.subscribe(&self.id) {
            Some(s) => s,
            None => return Promise::err(Error::failed(format!("no such process: {}", self.id))),
        };
        // Stream in the background so attach() resolves immediately; the
        // task ends when the process exits (Closed) or the sink is
        // dropped (append errors). spawn_local because the capnp sink is
        // not Send — we're already on the grain's LocalSet.
        tokio::task::spawn_local(forward_text(sink, stream));
        Promise::ok(())
    }

    fn attach_raw(
        &mut self,
        params: workspace_v1::process::AttachRawParams,
        _results: workspace_v1::process::AttachRawResults,
    ) -> Promise<(), Error> {
        let sink = pry!(pry!(params.get()).get_out());
        let stream = match self.mgr.subscribe(&self.id) {
            Some(s) => s,
            None => return Promise::err(Error::failed(format!("no such process: {}", self.id))),
        };
        // Byte-exact sibling of attach: forward raw bytes, no decode.
        tokio::task::spawn_local(forward_raw(sink, stream));
        Promise::ok(())
    }

    fn write(
        &mut self,
        params: workspace_v1::process::WriteParams,
        _results: workspace_v1::process::WriteResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("write requires 'control' rights".into()));
        }
        let data = pry!(pry!(params.get()).get_data()).to_vec();
        let mgr = self.mgr.clone();
        let id = self.id.clone();
        Promise::from_future(async move {
            mgr.write(&id, &data).await.map_err(|e| Error::failed(e.to_string()))
        })
    }

    fn resize(
        &mut self,
        params: workspace_v1::process::ResizeParams,
        _results: workspace_v1::process::ResizeResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("resize requires 'control' rights".into()));
        }
        let p = pry!(params.get());
        let (cols, rows) = (p.get_cols(), p.get_rows());
        match self.mgr.resize(&self.id, cols, rows) {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(e.to_string())),
        }
    }

    fn signal(
        &mut self,
        params: workspace_v1::process::SignalParams,
        _results: workspace_v1::process::SignalResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("signal requires 'control' rights".into()));
        }
        let sig = pry!(params.get()).get_sig();
        match self.mgr.signal(&self.id, sig) {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(e.to_string())),
        }
    }

    fn wait(
        &mut self,
        _params: workspace_v1::process::WaitParams,
        mut results: workspace_v1::process::WaitResults,
    ) -> Promise<(), Error> {
        let mgr = self.mgr.clone();
        let id = self.id.clone();
        Promise::from_future(async move {
            let exit = mgr.wait(&id).await.map_err(|e| Error::failed(e.to_string()))?;
            let mut b = results.get().init_exit();
            b.set_code(exit.code);
            b.set_signal(exit.signal);
            Ok(())
        })
    }

    // === Durable exit notifications (docs/durable-held-caps.md) ===

    fn watch(
        &mut self,
        params: workspace_v1::process::WatchParams,
        mut results: workspace_v1::process::WatchResults,
    ) -> Promise<(), Error> {
        // Read-side like info/wait: no allow_control gate — an
        // observe-only holder (the monitor) may watch for exits.
        let notify_hook = pry!((|| {
            Ok::<_, Error>(
                params
                    .get()?
                    .get_req()?
                    .get_notify_me()
                    .get_as_capability::<darude_runtime::persistent::Client>()?
                    .into_client_hook(),
            )
        })());
        let watches = self.watches.clone();
        // No pre-check against the registry: if the process has already
        // exited (or is even unknown) at watch() time, registering is
        // still right — the first poll fires immediately, which is
        // exactly what a caller racing the exit wants.
        let scope = WatchScope { process_id: self.id.clone(), notified: false };
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: workspace_v1::process::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `Process.watch()`: `stop()` forgets the
/// saved Trigger and drops the grain's watch row. Idempotent.
pub struct WatchImpl {
    token: String,
    watches: Watches,
}

impl workspace_v1::process::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: workspace_v1::process::watch::StopParams,
        _results: workspace_v1::process::watch::StopResults,
    ) -> Promise<(), Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Pump a process's output (backlog then live tail) into a TextWriter
/// sink as UTF-8 (lossy) until the process exits or the sink goes away.
async fn forward_text(sink: text_writer::Client, mut stream: OutputStream) {
    if !stream.backlog.is_empty() {
        let s = String::from_utf8_lossy(&stream.backlog);
        let mut r = sink.append_request();
        r.get().set_text(s.as_ref());
        if r.send().promise.await.is_err() {
            return;
        }
    }
    loop {
        match stream.tail.recv().await {
            Ok(chunk) => {
                let s = String::from_utf8_lossy(&chunk);
                let mut r = sink.append_request();
                r.get().set_text(s.as_ref());
                if r.send().promise.await.is_err() {
                    return;
                }
            }
            Err(RecvError::Closed) => return,
            Err(RecvError::Lagged(_)) => {}
        }
    }
}

/// Byte-exact sibling of forward_text: pump the same output into a
/// ByteWriter sink with no decode.
async fn forward_raw(sink: byte_writer::Client, mut stream: OutputStream) {
    if !stream.backlog.is_empty() {
        let mut r = sink.write_request();
        r.get().set_data(&stream.backlog);
        if r.send().promise.await.is_err() {
            return;
        }
    }
    loop {
        match stream.tail.recv().await {
            Ok(chunk) => {
                let mut r = sink.write_request();
                r.get().set_data(&chunk);
                if r.send().promise.await.is_err() {
                    return;
                }
            }
            Err(RecvError::Closed) => return,
            Err(RecvError::Lagged(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A TextWriter that records appended text (covers the text attach).
    struct RecordSink(Rc<RefCell<String>>);
    impl text_writer::Server for RecordSink {
        fn append(
            &mut self,
            params: text_writer::AppendParams,
            _results: text_writer::AppendResults,
        ) -> Promise<(), Error> {
            let t = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
            self.0.borrow_mut().push_str(&t);
            Promise::ok(())
        }
    }

    /// A throwaway WatchSet on a unique temp dir (each test gets its own
    /// watches.json so runs can't cross-contaminate).
    fn test_watches(tag: &str) -> Watches {
        WatchSet::load(
            "workspace.exited",
            std::env::temp_dir().join(format!("ws-watch-{tag}-{}", std::process::id())),
        )
    }

    /// A ByteWriter that records raw bytes — the bridge's stdout sink.
    struct ByteRecordSink(Rc<RefCell<Vec<u8>>>);
    impl byte_writer::Server for ByteRecordSink {
        fn write(
            &mut self,
            params: byte_writer::WriteParams,
            _results: byte_writer::WriteResults,
        ) -> Promise<(), Error> {
            let d = pry!(pry!(params.get()).get_data()).to_vec();
            self.0.borrow_mut().extend_from_slice(&d);
            Promise::ok(())
        }
    }

    // An observe-only holder (allow_control = false) can read but not
    // launch — the rights gate the monitor relies on.
    #[tokio::test]
    async fn observe_only_rejects_launch() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = ProcessManager::new(std::env::temp_dir());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("observe"),
                ));
                let mut req = ws.launch_request();
                {
                    let mut r = req.get().init_req();
                    let mut a = r.reborrow().init_argv(1);
                    a.set(0, "true");
                }
                assert!(
                    req.send().promise.await.is_err(),
                    "observe-only launch must be rejected"
                );
                // But list() (read) still works.
                assert!(ws.list_request().send().promise.await.is_ok());
            })
            .await;
    }

    // End-to-end over the local socket: serve workspace.v1, dial it as a
    // capnp client (as the ttyd bridge does), launch a command, attach both
    // a text and a raw recording sink, and confirm output flows back over
    // each. Exercises the full launch → attach{,Raw} → wait path across a
    // real twoparty connection.
    #[tokio::test]
    async fn local_socket_launch_attach_roundtrips() {
        let task = tokio::task::LocalSet::new();
        task.run_until(async {
            let dir = std::env::temp_dir();
            let sock = dir.join(format!("ws-v1-test-{}.sock", std::process::id()));
            let mgr = ProcessManager::new(dir.clone());
            {
                let (mgr, sock) = (mgr.clone(), sock.clone());
                let watches = test_watches("local-socket");
                tokio::task::spawn_local(async move {
                    let _ = serve_local(&sock, mgr, "tester".into(), watches).await;
                });
            }
            for _ in 0..200 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }

            let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
            let (read, write) = stream.into_split();
            let network = twoparty::VatNetwork::new(
                futures::io::BufReader::new(read.compat()),
                futures::io::BufWriter::new(write.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(network), None);
            let ws: workspace_v1::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(async move {
                let _ = rpc.await;
            });

            let mut req = ws.launch_request();
            {
                let mut r = req.get().init_req();
                let mut a = r.reborrow().init_argv(3);
                a.set(0, "sh");
                a.set(1, "-c");
                a.set(2, "echo localhello");
            }
            let reply = req.send().promise.await.unwrap();
            let proc = reply.get().unwrap().get_process().unwrap();

            let captured = Rc::new(RefCell::new(String::new()));
            let sink: text_writer::Client = capnp_rpc::new_client(RecordSink(captured.clone()));
            let mut areq = proc.attach_request();
            areq.get().set_out(sink);
            areq.send().promise.await.unwrap();

            let raw = Rc::new(RefCell::new(Vec::new()));
            let raw_sink: byte_writer::Client = capnp_rpc::new_client(ByteRecordSink(raw.clone()));
            let mut rreq = proc.attach_raw_request();
            rreq.get().set_out(raw_sink);
            rreq.send().promise.await.unwrap();

            let _ = proc.wait_request().send().promise.await.unwrap();
            for _ in 0..200 {
                let raw_has = raw.borrow().windows(10).any(|w| w == b"localhello");
                if captured.borrow().contains("localhello") && raw_has {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(
                captured.borrow().contains("localhello"),
                "text captured={:?}",
                captured.borrow()
            );
            let raw_str = String::from_utf8_lossy(&raw.borrow()).into_owned();
            assert!(raw_str.contains("localhello"), "raw captured={raw_str:?}");
            let _ = std::fs::remove_file(&sock);
        })
        .await;
    }

    // --- exit_hit: the one-shot probe decision, table-tested pure ---

    fn extra<'a>(hit: &'a darude_runtime::watch::Hit<WatchScope>, name: &str) -> Option<&'a str> {
        hit.extras.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn exit_hit_stays_silent_while_running() {
        let scope = WatchScope { process_id: "p1".into(), notified: false };
        assert!(exit_hit(&scope, ProcState::Running).is_none());
    }

    #[test]
    fn exit_hit_fires_once_with_status_extras() {
        let scope = WatchScope { process_id: "p1".into(), notified: false };
        let hit = exit_hit(&scope, ProcState::Exited(crate::process::Exit { code: 7, signal: 0 }))
            .expect("exited process fires");
        assert!(hit.next_cursor > 0, "cursor is detection millis");
        assert_eq!(extra(&hit, "processId"), Some("p1"));
        assert_eq!(extra(&hit, "exitCode"), Some("7"));
        assert_eq!(extra(&hit, "signal"), Some("0"));
        assert_eq!(extra(&hit, "lost"), None, "a real exit is not lost");
        // The replacement scope latches notified, spending the watch.
        let next = hit.scope.expect("scope carries the latch");
        assert!(next.notified);
        assert_eq!(next.process_id, "p1");
    }

    #[test]
    fn exit_hit_reports_signal_kills() {
        let scope = WatchScope { process_id: "p2".into(), notified: false };
        let hit = exit_hit(&scope, ProcState::Exited(crate::process::Exit { code: -1, signal: 9 }))
            .expect("killed process fires");
        assert_eq!(extra(&hit, "exitCode"), Some("-1"));
        assert_eq!(extra(&hit, "signal"), Some("9"));
    }

    #[test]
    fn exit_hit_unknown_id_is_a_lost_exit() {
        // After a grain restart the registry is empty: the child is dead
        // by construction, so the watch still fires — as lost.
        let scope = WatchScope { process_id: "p9".into(), notified: false };
        let hit = exit_hit(&scope, ProcState::Unknown).expect("unknown id fires as lost");
        assert_eq!(extra(&hit, "processId"), Some("p9"));
        assert_eq!(extra(&hit, "exitCode"), Some("-1"));
        assert_eq!(extra(&hit, "signal"), Some("0"));
        assert_eq!(extra(&hit, "lost"), Some("true"));
        assert!(hit.scope.expect("latch").notified);
    }

    #[test]
    fn exit_hit_notified_scope_is_spent() {
        // Once fired, the watch is silent regardless of what the registry
        // says — even the lost path must not re-fire.
        let scope = WatchScope { process_id: "p1".into(), notified: true };
        assert!(exit_hit(&scope, ProcState::Running).is_none());
        assert!(exit_hit(&scope, ProcState::Exited(crate::process::Exit { code: 0, signal: 0 }))
            .is_none());
        assert!(exit_hit(&scope, ProcState::Unknown).is_none());
    }
}

fn fill_info(mut b: workspace_v1::process_info::Builder, info: &ProcInfo) {
    b.set_id(info.id.as_str());
    b.set_pid(info.pid);
    b.set_cwd(info.cwd.as_str());
    b.set_principal(info.principal.as_str());
    b.set_started_at(info.started_at.as_str());
    b.set_running(info.running);
    b.set_exit_code(info.exit_code);
    let mut argv = b.reborrow().init_argv(info.argv.len() as u32);
    for (i, a) in info.argv.iter().enumerate() {
        argv.set(i as u32, a.as_str());
    }
}
