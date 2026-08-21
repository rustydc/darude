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
// The shared file-tree engine (crates/fs): ranged/line reads, mime
// guess, and ripgrep-semantics search/glob — one engine with the
// platform's fs.v1 volume server, so the two tool surfaces stay
// identical.
use darude_fs::fileio::{
    guess_mime, read_lines_range, read_range, MAX_FILE_BLOB_BYTES, READ_LINES_BYTE_CAP,
    READ_LINES_DEFAULT_MAX, READ_LINES_MAX_MAX,
};
use darude_fs::search;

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

/// Parse a LaunchRequest reader into a LaunchSpec — shared by launch()
/// and exec().
fn parse_launch(
    req: workspace_v1::launch_request::Reader<'_>,
    principal: &str,
) -> Result<LaunchSpec, Error> {
    let argv_r = req.get_argv()?;
    let mut argv = Vec::with_capacity(argv_r.len() as usize);
    for i in 0..argv_r.len() {
        argv.push(argv_r.get(i)?.to_str()?.to_string());
    }
    let cwd = req.get_cwd()?.to_str()?.to_string();
    let env_r = req.get_env()?;
    let mut env = Vec::with_capacity(env_r.len() as usize);
    for i in 0..env_r.len() {
        let e = env_r.get(i);
        let name = e.get_name()?.to_str()?.to_string();
        let value = e.get_value()?.to_str()?.to_string();
        env.push((name, value));
    }
    Ok(LaunchSpec {
        argv,
        cwd: if cwd.is_empty() { None } else { Some(cwd) },
        env,
        pty: req.get_pty(),
        cols: req.get_cols(),
        rows: req.get_rows(),
        principal: principal.to_string(),
    })
}

/// exec()'s default wait bound when the caller passes timeoutMs = 0.
const EXEC_DEFAULT_TIMEOUT_MS: u32 = 300_000;

/// Process.output() page size when the caller passes limit = 0, and the
/// per-call ceiling (one page lands in a caller's context — an agent
/// that wants more walks `offset`).
const OUTPUT_DEFAULT_LIMIT: usize = 64 * 1024;
const OUTPUT_MAX_LIMIT: usize = 1024 * 1024;

/// Ceiling on the output Blob exec() returns (the spool keeps up to
/// SPOOL_CAP; the blob carries the most recent EXEC_BLOB_BYTES of it —
/// the tail is where a failure summary lives. Same ceiling as readFile).
const EXEC_BLOB_BYTES: usize = 16 * 1024 * 1024;

impl workspace_v1::Server for WorkspaceV1Impl {
    fn launch(
        &mut self,
        params: workspace_v1::LaunchParams,
        mut results: workspace_v1::LaunchResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("launch requires 'control' rights".into()));
        }
        let spec = pry!(parse_launch(pry!(pry!(params.get()).get_req()), &self.principal));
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

    fn exec(
        &mut self,
        params: workspace_v1::ExecParams,
        mut results: workspace_v1::ExecResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("exec requires 'control' rights".into()));
        }
        let p = pry!(params.get());
        let spec = pry!(parse_launch(pry!(p.get_req()), &self.principal));
        let timeout_ms = p.get_timeout_ms();
        let timeout_ms = if timeout_ms == 0 { EXEC_DEFAULT_TIMEOUT_MS } else { timeout_ms };
        let id = match self.mgr.launch(spec) {
            Ok(id) => id,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        let mgr = self.mgr.clone();
        let watches = self.watches.clone();
        let allow_control = self.allow_control;
        Promise::from_future(async move {
            // exec's Process cap is only handed back at completion or
            // timeout, so nothing could ever feed this stdin — leaving
            // it open just makes a read-to-EOF command (sort, wc) hang
            // the whole timeout. Close it now for `< /dev/null` batch
            // semantics. Errors are deliberately dropped: a PTY exec
            // refuses the close (a master has no half-close, and
            // closing it would hang up the terminal mid-run), keeping
            // its old behavior; an unknown id surfaces via wait().
            let _ = mgr.close_stdin(&id).await;
            let waited = tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms as u64),
                mgr.wait(&id),
            )
            .await;
            let (exit, timed_out) = match waited {
                Ok(Ok(e)) => (Some(e), false),
                Ok(Err(e)) => return Err(Error::failed(e.to_string())),
                // Timed out: the process keeps running; the caller gets
                // the output so far plus the live handle to keep
                // interrogating (or kill).
                Err(_) => (None, true),
            };
            if !timed_out {
                // wait() resolves on child exit, but the pipe readers may
                // not have landed the final chunks in the spool yet. Drain
                // the tail until the broadcast closes (readers done), with
                // a short grace so a grandchild holding the pipe open
                // can't stall exec.
                if let Some(mut s) = mgr.subscribe(&id) {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        loop {
                            if let Err(RecvError::Closed) = s.tail.recv().await { break }
                        }
                    })
                    .await;
                }
            }
            // The complete spool, tail-windowed into the blob ceiling.
            // Lossy-UTF-8 so the blob is always a viewable text payload;
            // byte-exact access stays on process.output().
            let total = mgr.read_output(&id, 0, 0).map(|s| s.total).unwrap_or(0);
            let start = total.saturating_sub(EXEC_BLOB_BYTES as u64);
            let slice = mgr
                .read_output(&id, start, EXEC_BLOB_BYTES)
                .map_err(|e| Error::failed(e.to_string()))?;
            let text = String::from_utf8_lossy(&slice.data);

            let mut r = results.get();
            r.set_timed_out(timed_out);
            r.set_output_bytes(slice.total);
            {
                let mut e = r.reborrow().init_exit();
                e.set_code(exit.map(|e| e.code).unwrap_or(-1));
                e.set_signal(exit.map(|e| e.signal).unwrap_or(0));
            }
            {
                let mut b = r.reborrow().init_output();
                b.set_mime_type("text/plain");
                b.set_file_name("output.log");
                b.set_data(text.as_bytes());
            }
            let proc = ProcessImpl { mgr, id, allow_control, watches };
            let client: workspace_v1::process::Client = capnp_rpc::new_client(proc);
            r.set_process(client);
            Ok(())
        })
    }

    /// Re-obtain a handle for a process this grain already tracks — how
    /// the ttyd bridge re-attaches to the live shell after a page reload
    /// instead of launching a new one. 'observe'-scoped like list(); the
    /// returned handle still enforces 'control' per mutating call.
    fn open(
        &mut self,
        params: workspace_v1::OpenParams,
        mut results: workspace_v1::OpenResults,
    ) -> Promise<(), Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        if self.mgr.info(&id).is_none() {
            return Promise::err(Error::failed(format!("no such process: {id}")));
        }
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

    fn read_file(
        &mut self,
        params: workspace_v1::ReadFileParams,
        mut results: workspace_v1::ReadFileResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped: reading the tree is the read-only tier's
        // authority, like reading process output.
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let offset = p.get_offset();
        let limit = p.get_limit();
        let path = match resolve_rel(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => return Promise::err(Error::failed(format!("readFile {rel}: {e}"))),
        };
        if meta.is_dir() {
            return Promise::err(Error::failed(format!("readFile {rel}: is a directory")));
        }
        let total = meta.len();
        if limit == 0 && total > MAX_FILE_BLOB_BYTES {
            return Promise::err(Error::failed(format!(
                "readFile {rel}: {total} bytes exceeds the {MAX_FILE_BLOB_BYTES}-byte ceiling — \
                 pass offset/limit to read a range instead"
            )));
        }
        let want = if limit == 0 {
            total as usize
        } else {
            (limit as usize).min(MAX_FILE_BLOB_BYTES as usize)
        };
        let data = match read_range(&path, offset, want) {
            Ok(d) => d,
            Err(e) => return Promise::err(Error::failed(format!("readFile {rel}: {e}"))),
        };
        let file_name =
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut r = results.get();
        r.set_total_bytes(total);
        r.set_truncated((data.len() as u64) < total);
        let mut b = r.init_blob();
        b.set_mime_type(guess_mime(&file_name, &data));
        b.set_file_name(&file_name);
        b.set_data(&data);
        Promise::ok(())
    }

    fn read_lines(
        &mut self,
        params: workspace_v1::ReadLinesParams,
        mut results: workspace_v1::ReadLinesResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, same tier as readFile.
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let start_line = p.get_start_line();
        let max_lines = match p.get_max_lines() {
            0 => READ_LINES_DEFAULT_MAX,
            m => (m as usize).min(READ_LINES_MAX_MAX),
        };
        let path = match resolve_rel(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        Promise::from_future(async move {
            // spawn_blocking: reaching a deep startLine scans the file
            // sequentially, which must not stall the shared executor.
            let read = tokio::task::spawn_blocking(move || {
                let meta = std::fs::metadata(&path)?;
                if meta.is_dir() {
                    return Err(std::io::Error::other("is a directory"));
                }
                read_lines_range(&path, start_line, max_lines, READ_LINES_BYTE_CAP)
            })
            .await
            .map_err(|e| Error::failed(format!("readLines {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("readLines {rel}: {e}")))?;
            let mut r = results.get();
            r.set_text(read.text.as_str());
            r.set_byte_offset(read.byte_offset);
            r.set_line_count(read.line_count);
            r.set_more_lines(read.more_lines);
            Ok(())
        })
    }

    fn write_file(
        &mut self,
        params: workspace_v1::WriteFileParams,
        _results: workspace_v1::WriteFileResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("writeFile requires 'control' rights".into()));
        }
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let data = pry!(pry!(p.get_blob()).get_data()).to_vec();
        let path = match resolve_rel(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return Promise::err(Error::failed(format!("writeFile {rel}: mkdir: {e}")));
            }
        }
        match std::fs::write(&path, &data) {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(format!("writeFile {rel}: {e}"))),
        }
    }

    fn search(
        &mut self,
        params: workspace_v1::SearchParams,
        mut results: workspace_v1::SearchResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, like readFile: code browsing is the
        // read-only tier's authority.
        let req = pry!(pry!(params.get()).get_req());
        let pattern = pry!(pry!(req.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("search: pattern is required".into()));
        }
        let rel = pry!(pry!(req.get_path()).to_str()).to_string();
        let root = match resolve_root(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        let spec = search::SearchSpec {
            pattern,
            glob: pry!(pry!(req.get_glob()).to_str()).to_string(),
            max_results: match req.get_max_results() {
                0 => search::SEARCH_DEFAULT_MAX,
                m => (m as usize).min(search::SEARCH_MAX_MAX),
            },
            case_insensitive: req.get_case_insensitive(),
            fixed_string: req.get_fixed_string(),
            context_before: (req.get_context_before() as usize).min(search::SEARCH_CONTEXT_MAX),
            context_after: (req.get_context_after() as usize).min(search::SEARCH_CONTEXT_MAX),
            include_ignored: req.get_include_ignored(),
        };
        Promise::from_future(async move {
            // spawn_blocking: a big tree must not stall the grain's
            // single-threaded executor (every other session shares it).
            let (matches, truncated) =
                tokio::task::spawn_blocking(move || search::run_search(&root, &spec))
                    .await
                    .map_err(|e| Error::failed(format!("search: {e}")))?
                    .map_err(|e| Error::failed(format!("search: {e}")))?;
            let mut resp = results.get().init_resp();
            resp.set_truncated(truncated);
            let mut list = resp.init_matches(matches.len() as u32);
            for (i, m) in matches.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_path(m.path.as_str());
                b.set_line(m.line);
                b.set_byte_offset(m.byte_offset);
                b.set_text(m.text.as_str());
                fill_text_list(b.reborrow().init_before(m.before.len() as u32), &m.before);
                fill_text_list(b.init_after(m.after.len() as u32), &m.after);
            }
            Ok(())
        })
    }

    fn glob(
        &mut self,
        params: workspace_v1::GlobParams,
        mut results: workspace_v1::GlobResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, same tier as search.
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("glob: pattern is required".into()));
        }
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let root = match resolve_root(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        let max = match p.get_max_results() {
            0 => search::GLOB_DEFAULT_MAX,
            m => (m as usize).min(search::GLOB_MAX_MAX),
        };
        let include_ignored = p.get_include_ignored();
        Promise::from_future(async move {
            let (paths, truncated) = tokio::task::spawn_blocking(move || {
                search::run_glob(&root, &pattern, max, include_ignored)
            })
                    .await
                    .map_err(|e| Error::failed(format!("glob: {e}")))?
                    .map_err(|e| Error::failed(format!("glob: {e}")))?;
            let mut r = results.get();
            r.set_truncated(truncated);
            let mut list = r.init_paths(paths.len() as u32);
            for (i, path) in paths.iter().enumerate() {
                list.set(i as u32, path.as_str());
            }
            Ok(())
        })
    }

    fn stat(
        &mut self,
        params: workspace_v1::StatParams,
        mut results: workspace_v1::StatResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, like readFile.
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = match resolve_root(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        let mut r = results.get();
        match darude_fs::tree::stat_entry(&path) {
            Ok(e) => {
                r.set_exists(true);
                fill_entry(r.init_entry(), &e);
                Promise::ok(())
            }
            // Missing is the answer, not an error — existence checks
            // are stat's main job.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                r.set_exists(false);
                Promise::ok(())
            }
            Err(err) => Promise::err(Error::failed(format!("stat {rel}: {err}"))),
        }
    }

    fn list_dir(
        &mut self,
        params: workspace_v1::ListDirParams,
        mut results: workspace_v1::ListDirResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, like readFile. A plain readdir: hidden and
        // gitignored children are listed — enumeration is the point.
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let path = match resolve_root(self.mgr.default_dir(), &rel) {
            Ok(p) => p,
            Err(e) => return Promise::err(Error::failed(e)),
        };
        let max = match p.get_max_entries() {
            0 => LIST_DIR_DEFAULT_MAX,
            m => (m as usize).min(LIST_DIR_MAX_MAX),
        };
        let mut entries = match darude_fs::tree::list_dir(&path) {
            Ok(e) => e,
            Err(err) => return Promise::err(Error::failed(format!("listDir {rel}: {err}"))),
        };
        let truncated = entries.len() > max;
        entries.truncate(max);
        let mut r = results.get();
        r.set_truncated(truncated);
        let mut list = r.init_entries(entries.len() as u32);
        for (i, e) in entries.iter().enumerate() {
            fill_entry(list.reborrow().get(i as u32), e);
        }
        Promise::ok(())
    }
}

/// listDir bounds: `maxEntries` 0 = the default, capped at the max.
const LIST_DIR_DEFAULT_MAX: usize = 1000;
const LIST_DIR_MAX_MAX: usize = 10_000;

fn fill_entry(mut b: workspace_v1::entry::Builder, e: &darude_fs::tree::Entry) {
    b.set_name(&e.name);
    b.set_kind(e.kind);
    b.set_size_bytes(e.size_bytes);
    b.set_modified_ms(e.modified_ms);
}

/// Resolve the optional search/glob root: empty means the repos dir,
/// anything else resolves like a readFile path.
fn resolve_root(base: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    if rel.is_empty() {
        return Ok(base.to_path_buf());
    }
    resolve_rel(base, rel)
}

/// Resolve a caller path: absolute paths pass through, "~/" expands to
/// the (persistent) home, anything else resolves against the repos dir.
/// No confinement — the grain is the sandbox; launch() can already run
/// anything inside it.
fn resolve_rel(base: &Path, rel: &str) -> Result<std::path::PathBuf, String> {
    if rel.is_empty() {
        return Err("path is required".into());
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    if rel == "~" || rel.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        return Ok(Path::new(&home).join(rel.trim_start_matches('~').trim_start_matches('/')));
    }
    Ok(base.join(p))
}

/// A single launched process. Holds the manager + the process id; the
/// manager owns the actual child and its I/O.
pub struct ProcessImpl {
    mgr: Arc<ProcessManager>,
    id: String,
    /// Gates write/resize/signal; an observe-only holder gets read methods
    /// (info/attach/attachRaw/output/searchOutput/wait/watch) only.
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

    fn output(
        &mut self,
        params: workspace_v1::process::OutputParams,
        mut results: workspace_v1::process::OutputResults,
    ) -> Promise<(), Error> {
        let p = pry!(params.get());
        let offset = p.get_offset();
        let limit = match p.get_limit() {
            0 => OUTPUT_DEFAULT_LIMIT,
            l => (l as usize).min(OUTPUT_MAX_LIMIT),
        };
        let slice = match self.mgr.read_output(&self.id, offset, limit) {
            Ok(s) => s,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        let mut r = results.get();
        r.set_data(&slice.data);
        r.set_total_bytes(slice.total);
        r.set_running(slice.running);
        r.set_spool_truncated(slice.truncated);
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

    fn close_stdin(
        &mut self,
        _params: workspace_v1::process::CloseStdinParams,
        _results: workspace_v1::process::CloseStdinResults,
    ) -> Promise<(), Error> {
        if !self.allow_control {
            return Promise::err(Error::failed("closeStdin requires 'control' rights".into()));
        }
        let mgr = self.mgr.clone();
        let id = self.id.clone();
        Promise::from_future(async move {
            mgr.close_stdin(&id).await.map_err(|e| Error::failed(e.to_string()))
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

    fn search_output(
        &mut self,
        params: workspace_v1::process::SearchOutputParams,
        mut results: workspace_v1::process::SearchOutputResults,
    ) -> Promise<(), Error> {
        // 'observe'-scoped, like output(): searching what a holder
        // could already page is a read.
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("searchOutput: pattern is required".into()));
        }
        let spec = search::SearchSpec {
            pattern,
            glob: String::new(),
            max_results: match p.get_max_results() {
                0 => search::SEARCH_DEFAULT_MAX,
                m => (m as usize).min(search::SEARCH_MAX_MAX),
            },
            case_insensitive: p.get_case_insensitive(),
            fixed_string: p.get_fixed_string(),
            context_before: (p.get_context_before() as usize).min(search::SEARCH_CONTEXT_MAX),
            context_after: (p.get_context_after() as usize).min(search::SEARCH_CONTEXT_MAX),
            // One spool file, no walk — nothing to filter.
            include_ignored: false,
        };
        let spool = match self.mgr.spool(&self.id) {
            Ok(s) => s,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        Promise::from_future(async move {
            // spawn_blocking for the same reason as tree search: a
            // 64 MiB spool must not stall the grain's shared executor.
            let (path, len) = (spool.path.clone(), spool.len);
            let (matches, truncated) =
                tokio::task::spawn_blocking(move || search::run_search_output(&path, len, &spec))
                    .await
                    .map_err(|e| Error::failed(format!("searchOutput: {e}")))?
                    .map_err(|e| Error::failed(format!("searchOutput: {e}")))?;
            let mut r = results.get();
            r.set_truncated(truncated);
            r.set_total_bytes(spool.len);
            r.set_running(spool.running);
            r.set_spool_truncated(spool.truncated);
            let mut list = r.init_matches(matches.len() as u32);
            for (i, m) in matches.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_line(m.line);
                b.set_byte_offset(m.byte_offset);
                b.set_text(m.text.as_str());
                fill_text_list(b.reborrow().init_before(m.before.len() as u32), &m.before);
                fill_text_list(b.init_after(m.after.len() as u32), &m.after);
            }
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
                    .get_as_capability::<darude_runtime::cap_v1::Client>()?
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

fn fill_text_list(mut b: capnp::text_list::Builder, items: &[String]) {
    for (i, s) in items.iter().enumerate() {
        b.set(i as u32, s.as_str());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn resolve_rel_anchors_relative_and_passes_absolute() {
        let base = Path::new("/w/repos");
        assert_eq!(resolve_rel(base, "a/b.txt").unwrap(), Path::new("/w/repos/a/b.txt"));
        assert_eq!(resolve_rel(base, "/tmp/scratch.json").unwrap(), Path::new("/tmp/scratch.json"));
        assert!(resolve_rel(base, "").is_err());
        // "~/" expands against $HOME.
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
        assert_eq!(resolve_rel(base, "~/notes.txt").unwrap(), Path::new(&home).join("notes.txt"));
        assert_eq!(resolve_rel(base, "~").unwrap(), Path::new(&home).to_path_buf());
    }


    // exec runs to completion and returns the exit status plus the FULL
    // output as a text blob — stderr included, nothing truncated — and
    // the exited process handle still serves output() pages.
    #[tokio::test]
    async fn exec_of_a_stdin_reader_returns_instead_of_hanging() {
        // `wc -c` reads stdin to EOF. Before exec closed the child's
        // stdin at spawn, this hung the full timeout and came back
        // timedOut; now it gets `< /dev/null` semantics and finishes
        // immediately, counting zero bytes.
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = ProcessManager::new(std::env::temp_dir());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "tester".into(),
                    true,
                    test_watches("exec-stdin"),
                ));
                let mut req = ws.exec_request();
                {
                    let mut r = req.get().init_req();
                    let mut a = r.reborrow().init_argv(2);
                    a.set(0, "wc");
                    a.set(1, "-c");
                }
                // Bounded so a regression fails the assertions in 10s
                // rather than stalling the suite for the 300s default.
                req.get().set_timeout_ms(10_000);
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(!r.get_timed_out(), "exec hung on an open stdin");
                assert_eq!(r.get_exit().unwrap().get_code(), 0);
                let blob = r.get_output().unwrap();
                let text = std::str::from_utf8(blob.get_data().unwrap()).unwrap();
                assert_eq!(text.trim(), "0", "output: {text:?}");
            })
            .await;
    }

    #[tokio::test]
    async fn exec_returns_exit_and_complete_output() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = ProcessManager::new(std::env::temp_dir());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "tester".into(),
                    true,
                    test_watches("exec"),
                ));
                let mut req = ws.exec_request();
                {
                    let mut r = req.get().init_req();
                    let mut a = r.reborrow().init_argv(3);
                    a.set(0, "sh");
                    a.set(1, "-c");
                    a.set(2, "echo out-line; echo err-line >&2; exit 3");
                }
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(!r.get_timed_out());
                assert_eq!(r.get_exit().unwrap().get_code(), 3);
                let blob = r.get_output().unwrap();
                assert_eq!(blob.get_mime_type().unwrap(), "text/plain");
                let text = std::str::from_utf8(blob.get_data().unwrap()).unwrap();
                assert!(text.contains("out-line"), "output: {text:?}");
                assert!(text.contains("err-line"), "output: {text:?}");
                assert_eq!(r.get_output_bytes(), blob.get_data().unwrap().len() as u64);

                // The returned handle pages the byte-exact spool.
                let proc = r.get_process().unwrap();
                let mut oreq = proc.output_request();
                oreq.get().set_offset(0);
                let out = oreq.send().promise.await.unwrap();
                let o = out.get().unwrap();
                assert!(!o.get_running());
                assert!(!o.get_spool_truncated());
                assert_eq!(o.get_total_bytes(), r.get_output_bytes());
            })
            .await;
    }

    // A timed-out exec is not a dead end: it returns the output so far
    // and a LIVE process handle the caller can poll, signal, and wait on.
    #[tokio::test]
    async fn exec_timeout_returns_live_handle() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = ProcessManager::new(std::env::temp_dir());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "tester".into(),
                    true,
                    test_watches("exec-timeout"),
                ));
                let mut req = ws.exec_request();
                {
                    let mut p = req.get();
                    p.set_timeout_ms(100);
                    let mut r = p.init_req();
                    let mut a = r.reborrow().init_argv(3);
                    a.set(0, "sh");
                    a.set(1, "-c");
                    a.set(2, "echo started; sleep 30");
                }
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(r.get_timed_out());
                let text =
                    std::str::from_utf8(r.get_output().unwrap().get_data().unwrap()).unwrap();
                assert!(text.contains("started"), "output so far: {text:?}");

                let proc = r.get_process().unwrap();
                let info = proc.info_request().send().promise.await.unwrap();
                assert!(info.get().unwrap().get_info().unwrap().get_running());
                // Kill it through the handle; wait resolves with the signal.
                let mut sig = proc.signal_request();
                sig.get().set_sig(9);
                sig.send().promise.await.unwrap();
                let w = proc.wait_request().send().promise.await.unwrap();
                assert_eq!(w.get().unwrap().get_exit().unwrap().get_signal(), 9);
            })
            .await;
    }

    // writeFile then readFile through the capnp surface: bytes round-trip,
    // parents are created, metadata (mime/fileName) is derived, and an
    // observe-only holder is rejected on both.
    #[tokio::test]
    async fn write_then_read_file_roundtrips() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir =
                    std::env::temp_dir().join(format!("ws-files-{}", std::process::id()));
                let _ = std::fs::create_dir_all(&dir);
                let mgr = ProcessManager::new(dir.clone());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr.clone(),
                    "tester".into(),
                    true,
                    test_watches("files"),
                ));

                let mut wreq = ws.write_file_request();
                {
                    let mut p = wreq.get();
                    p.set_path("sub/report.csv");
                    let mut b = p.init_blob();
                    b.set_mime_type("text/csv");
                    b.set_file_name("report.csv");
                    b.set_data(b"a,b\n1,2");
                }
                wreq.send().promise.await.unwrap();

                let mut rreq = ws.read_file_request();
                rreq.get().set_path("sub/report.csv");
                let reply = rreq.send().promise.await.unwrap();
                let blob = reply.get().unwrap().get_blob().unwrap();
                assert_eq!(blob.get_data().unwrap(), b"a,b\n1,2");
                assert_eq!(blob.get_mime_type().unwrap(), "text/csv");
                assert_eq!(blob.get_file_name().unwrap(), "report.csv");

                // Absolute paths work — the grain is the boundary.
                let mut wabs = ws.write_file_request();
                {
                    let mut p = wabs.get();
                    let abs = dir.join("abs.txt");
                    p.set_path(abs.to_str().unwrap());
                    p.init_blob().set_data(b"abs");
                }
                wabs.send().promise.await.unwrap();
                assert_eq!(std::fs::read(dir.join("abs.txt")).unwrap(), b"abs");

                // A missing file errors in-band.
                let mut bad = ws.read_file_request();
                bad.get().set_path("no/such/file");
                assert!(bad.send().promise.await.is_err());

                // Observe-only holders read (the read-only tier's
                // authority) but never write.
                let obs: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("files-obs"),
                ));
                let mut oreq = obs.read_file_request();
                oreq.get().set_path("sub/report.csv");
                let oreply = oreq.send().promise.await.unwrap();
                assert_eq!(
                    oreply.get().unwrap().get_blob().unwrap().get_data().unwrap(),
                    b"a,b\n1,2"
                );
                let mut owreq = obs.write_file_request();
                {
                    let mut p = owreq.get();
                    p.set_path("sub/report.csv");
                    p.init_blob().set_data(b"clobber");
                }
                assert!(owreq.send().promise.await.is_err(), "observe-only write must be rejected");

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // readFile's offset/limit page through a file the way output()
    // pages the spool: ranged reads report totalBytes + truncated, and
    // limit = 0 keeps whole-file semantics.
    #[tokio::test]
    async fn read_file_pages_byte_ranges() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("ws-range-{}", std::process::id()));
                let _ = std::fs::create_dir_all(&dir);
                std::fs::write(dir.join("digits.txt"), b"0123456789").unwrap();
                let mgr = ProcessManager::new(dir.clone());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "tester".into(),
                    true,
                    test_watches("range"),
                ));

                // A middle slice.
                let mut req = ws.read_file_request();
                {
                    let mut p = req.get();
                    p.set_path("digits.txt");
                    p.set_offset(2);
                    p.set_limit(3);
                }
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert_eq!(r.get_blob().unwrap().get_data().unwrap(), b"234");
                assert_eq!(r.get_total_bytes(), 10);
                assert!(r.get_truncated());

                // A range past EOF is empty, not an error.
                let mut req = ws.read_file_request();
                {
                    let mut p = req.get();
                    p.set_path("digits.txt");
                    p.set_offset(50);
                    p.set_limit(3);
                }
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert_eq!(r.get_blob().unwrap().get_data().unwrap(), b"");
                assert_eq!(r.get_total_bytes(), 10);

                // limit = 0 still reads the whole file.
                let mut req = ws.read_file_request();
                req.get().set_path("digits.txt");
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert_eq!(r.get_blob().unwrap().get_data().unwrap(), b"0123456789");
                assert!(!r.get_truncated());

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }


    // readLines over the capnp surface: line-native paging that hands
    // back the byte seam, observe-scoped, and in-band errors.
    #[tokio::test]
    async fn stat_and_list_dir_serve_observe_holders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("ws-stat-rpc-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(dir.join("target")).unwrap();
                std::fs::write(dir.join("a.txt"), "hello").unwrap();
                std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
                let mgr = ProcessManager::new(dir.clone());
                // Observe-only: enumeration is read-tier authority —
                // the whole reason these methods exist is that glob's
                // relevance filters left this tier unable to see
                // ignored or hidden paths at all.
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("stat-rpc"),
                ));

                let mut req = ws.stat_request();
                req.get().set_path("a.txt");
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(r.get_exists());
                let e = r.get_entry().unwrap();
                assert_eq!(e.get_kind().unwrap(), "file");
                assert_eq!(e.get_size_bytes(), 5);
                assert!(e.get_modified_ms() > 0);

                // Missing is an answer, not an error.
                let mut req = ws.stat_request();
                req.get().set_path("nope/missing.txt");
                let reply = req.send().promise.await.unwrap();
                assert!(!reply.get().unwrap().get_exists());

                // listDir is a plain readdir: hidden and build dirs
                // show, name-sorted.
                let mut req = ws.list_dir_request();
                req.get().set_path("");
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(!r.get_truncated());
                let entries = r.get_entries().unwrap();
                let names: Vec<String> = (0..entries.len())
                    .map(|i| entries.get(i).get_name().unwrap().to_str().unwrap().to_string())
                    .collect();
                assert_eq!(names, vec![".env", "a.txt", "target"]);
                assert_eq!(entries.get(2).get_kind().unwrap(), "dir");

                // A file is not a directory: in-band error, stat first
                // to distinguish.
                let mut req = ws.list_dir_request();
                req.get().set_path("a.txt");
                assert!(req.send().promise.await.is_err());

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    #[tokio::test]
    async fn read_lines_serves_observe_holders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir =
                    std::env::temp_dir().join(format!("ws-lines-rpc-{}", std::process::id()));
                let _ = std::fs::create_dir_all(&dir);
                std::fs::write(dir.join("app.log"), "one\ntwo\nthree\n").unwrap();
                let mgr = ProcessManager::new(dir.clone());
                // Observe-only on purpose: reading lines is the
                // read-only tier's authority, like readFile.
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("lines-rpc"),
                ));

                let mut req = ws.read_lines_request();
                {
                    let mut p = req.get();
                    p.set_path("app.log");
                    p.set_start_line(2);
                    p.set_max_lines(1);
                }
                let reply = req.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert_eq!(r.get_text().unwrap(), "two\n");
                assert_eq!(r.get_byte_offset(), 4);
                assert_eq!(r.get_line_count(), 1);
                assert!(r.get_more_lines());

                // The byte seam composes back into readFile.
                let mut rreq = ws.read_file_request();
                {
                    let mut p = rreq.get();
                    p.set_path("app.log");
                    p.set_offset(r.get_byte_offset());
                    p.set_limit(4);
                }
                let reply = rreq.send().promise.await.unwrap();
                assert_eq!(
                    reply.get().unwrap().get_blob().unwrap().get_data().unwrap(),
                    b"two\n"
                );

                // Missing files and directories error in-band, like
                // readFile.
                let mut bad = ws.read_lines_request();
                bad.get().set_path("no/such.log");
                assert!(bad.send().promise.await.is_err());
                let mut badd = ws.read_lines_request();
                badd.get().set_path(dir.to_str().unwrap());
                assert!(badd.send().promise.await.is_err());

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // search/glob over the capnp surface: structured matches with
    // line numbers come back, and an observe-only holder may call both.
    #[tokio::test]
    async fn search_and_glob_serve_observe_holders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("ws-search-rpc-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(dir.join("src")).unwrap();
                std::fs::write(dir.join("src/lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
                std::fs::write(dir.join("README.md"), "alpha docs\n").unwrap();
                let mgr = ProcessManager::new(dir.clone());
                // Observe-only on purpose: the read-only tier holds both.
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("search-rpc"),
                ));

                let mut req = ws.search_request();
                {
                    let mut r = req.get().init_req();
                    r.set_pattern("alpha");
                    r.set_glob("*.rs");
                    r.set_context_after(1);
                }
                let reply = req.send().promise.await.unwrap();
                let resp = reply.get().unwrap().get_resp().unwrap();
                assert!(!resp.get_truncated());
                let matches = resp.get_matches().unwrap();
                assert_eq!(matches.len(), 1);
                let m = matches.get(0);
                assert_eq!(m.get_path().unwrap(), "src/lib.rs");
                assert_eq!(m.get_line(), 1);
                assert_eq!(m.get_text().unwrap(), "fn alpha() {}");
                assert_eq!(m.get_before().unwrap().len(), 0);
                let after = m.get_after().unwrap();
                assert_eq!(after.len(), 1);
                assert_eq!(after.get(0).unwrap(), "fn beta() {}");

                // An empty pattern errors in-band.
                let bad = ws.search_request();
                assert!(bad.send().promise.await.is_err());

                // The byte offset composes with readFile: reading the
                // file at the match's offset yields the matching line.
                let m0 = (m.get_byte_offset(), m.get_text().unwrap().to_str().unwrap().to_string());
                let mut rreq = ws.read_file_request();
                {
                    let mut p = rreq.get();
                    p.set_path("src/lib.rs");
                    p.set_offset(m0.0);
                    p.set_limit(m0.1.len() as u32);
                }
                let reply = rreq.send().promise.await.unwrap();
                let data = reply.get().unwrap().get_blob().unwrap().get_data().unwrap().to_vec();
                assert_eq!(data, m0.1.as_bytes(), "readFile at byteOffset reads the match");

                let mut greq = ws.glob_request();
                greq.get().set_pattern("**/*.rs");
                let reply = greq.send().promise.await.unwrap();
                let g = reply.get().unwrap();
                assert!(!g.get_truncated());
                let paths = g.get_paths().unwrap();
                assert_eq!(paths.len(), 1);
                assert_eq!(paths.get(0).unwrap(), "src/lib.rs");

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // searchOutput over the capnp surface: finds a line in the spool
    // without paging, the byteOffset composes with output(offset), an
    // observe-only holder may call it (it's a read, like output), and
    // an empty pattern errors in-band.
    #[tokio::test]
    async fn search_output_composes_with_output_paging() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mgr = ProcessManager::new(std::env::temp_dir());
                let ws: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr.clone(),
                    "tester".into(),
                    true,
                    test_watches("search-output"),
                ));
                let mut req = ws.exec_request();
                {
                    let mut r = req.get().init_req();
                    let mut a = r.reborrow().init_argv(3);
                    a.set(0, "sh");
                    a.set(1, "-c");
                    a.set(2, "printf 'alpha\\nbeta\\ngamma\\n'");
                }
                let reply = req.send().promise.await.unwrap();
                let proc = reply.get().unwrap().get_process().unwrap();

                let mut sreq = proc.search_output_request();
                {
                    let mut p = sreq.get();
                    p.set_pattern("beta");
                    p.set_context_before(1);
                    p.set_context_after(1);
                }
                let reply = sreq.send().promise.await.unwrap();
                let r = reply.get().unwrap();
                assert!(!r.get_truncated());
                assert!(!r.get_running());
                assert!(!r.get_spool_truncated());
                assert_eq!(r.get_total_bytes(), 17);
                let matches = r.get_matches().unwrap();
                assert_eq!(matches.len(), 1);
                let m = matches.get(0);
                assert_eq!(m.get_line(), 2);
                assert_eq!(m.get_byte_offset(), 6, "line 2 starts after \"alpha\\n\"");
                assert_eq!(m.get_text().unwrap(), "beta");
                let before = m.get_before().unwrap();
                assert_eq!(before.len(), 1);
                assert_eq!(before.get(0).unwrap(), "alpha");
                let after = m.get_after().unwrap();
                assert_eq!(after.len(), 1);
                assert_eq!(after.get(0).unwrap(), "gamma");

                // The offset seeks the byte-exact spool via output().
                let mut oreq = proc.output_request();
                oreq.get().set_offset(m.get_byte_offset());
                let out = oreq.send().promise.await.unwrap();
                let data = out.get().unwrap().get_data().unwrap().to_vec();
                assert!(data.starts_with(b"beta\n"), "output at byteOffset: {data:?}");

                // Observe-only holders reach the same process via open()
                // and may search its output — a read, like output().
                let obs: workspace_v1::Client = capnp_rpc::new_client(WorkspaceV1Impl::new(
                    mgr,
                    "obs".into(),
                    false,
                    test_watches("search-output-obs"),
                ));
                let id = proc
                    .info_request()
                    .send()
                    .promise
                    .await
                    .unwrap()
                    .get()
                    .unwrap()
                    .get_info()
                    .unwrap()
                    .get_id()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                let mut open = obs.open_request();
                open.get().set_id(id.as_str());
                let oproc =
                    open.send().promise.await.unwrap().get().unwrap().get_process().unwrap();
                let mut sreq = oproc.search_output_request();
                sreq.get().set_pattern("gamma");
                let reply = sreq.send().promise.await.unwrap();
                assert_eq!(reply.get().unwrap().get_matches().unwrap().len(), 1);

                // An empty pattern errors in-band.
                let bad = oproc.search_output_request();
                assert!(bad.send().promise.await.is_err());
            })
            .await;
    }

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
