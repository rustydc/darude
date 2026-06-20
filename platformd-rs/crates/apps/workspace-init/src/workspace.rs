// workspace — the capnp server side of workspace.v1.
//
// A thin adapter over `process::ProcessManager`: WorkspaceV1Impl serves
// launch/list, minting a Process cap per launched child; ProcessImpl
// serves the per-process handle (info/attach/write/resize/signal/wait).
// All real work lives in the manager — this layer only marshals capnp
// in/out and fans a process's output broadcast onto a TextWriter sink.

use std::sync::Arc;

use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::pry;
use darude_runtime::text_writer;
use darude_runtime::workspace_v1;
use tokio::sync::broadcast::error::RecvError;

use crate::process::{LaunchSpec, OutputStream, ProcInfo, ProcessManager};

/// workspace.v1 root: launch processes + list them. One per session, so
/// it can stamp the session principal onto every launch.
pub struct WorkspaceV1Impl {
    mgr: Arc<ProcessManager>,
    principal: String,
}

impl WorkspaceV1Impl {
    pub fn new(mgr: Arc<ProcessManager>, principal: String) -> Self {
        Self { mgr, principal }
    }
}

impl workspace_v1::Server for WorkspaceV1Impl {
    fn launch(
        &mut self,
        params: workspace_v1::LaunchParams,
        mut results: workspace_v1::LaunchResults,
    ) -> Promise<(), Error> {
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
        let proc = ProcessImpl { mgr: self.mgr.clone(), id };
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
        tokio::task::spawn_local(forward(sink, stream));
        Promise::ok(())
    }

    fn write(
        &mut self,
        params: workspace_v1::process::WriteParams,
        _results: workspace_v1::process::WriteResults,
    ) -> Promise<(), Error> {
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
}

/// Pump a process's output (backlog then live tail) into a TextWriter
/// sink until the process exits or the sink goes away.
async fn forward(sink: text_writer::Client, mut stream: OutputStream) {
    if !stream.backlog.is_empty() {
        let mut r = sink.append_request();
        r.get().set_text(stream.backlog.as_str());
        if r.send().promise.await.is_err() {
            return;
        }
    }
    loop {
        match stream.tail.recv().await {
            Ok(chunk) => {
                let mut r = sink.append_request();
                r.get().set_text(chunk.as_str());
                if r.send().promise.await.is_err() {
                    return;
                }
            }
            Err(RecvError::Closed) => return,
            Err(RecvError::Lagged(_)) => {}
        }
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
