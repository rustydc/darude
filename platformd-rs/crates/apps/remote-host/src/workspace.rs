// workspace — the capnp server side of workspace.v1, backed by SSH.
//
// The remote-host analogue of workspace-init's workspace.rs: a thin
// adapter that marshals workspace.v1 calls onto the SSH-backed
// `RemoteManager`. Because it *provides the same interface*, the existing
// ecosystem attaches with zero new schema — workspace-monitor takes this
// grain in its `workspaces` slot, and an agent's OpaqueCap lowering gives
// it remote exec/read/search tools for free (docs/remote-host.md).
//
// Rights are the workspace vocabulary unchanged: `observe` = read
// (list/info/attach/output, readFile/readLines, search/glob); `control`
// = the mutating surface (launch/exec/writeFile/write/signal/resize). An
// observe-only holder — the monitor, or an attenuated diagnosis subagent
// — never gets command execution, which is the whole reason to hand out a
// cap instead of an SSH key.
//
// v1 scope (documented in docs/remote-host.md): `watch` (durable exit
// notification) and `searchOutput` (spool regex) return "not
// implemented" — the process/output/attach paging paths are all live, so
// an agent polls output() instead of watching. search/glob run remotely
// over exec (rg when present, else grep/find); file ops go through SFTP
// with an exec fallback for appliance sshds.

use std::sync::Arc;

use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::pry;
use darude_runtime::byte_writer;
use darude_runtime::text_writer;
use darude_runtime::workspace_v1;
use tokio::sync::broadcast::error::RecvError;

use crate::ssh::{LaunchSpec, OutputStream, ProcInfo, RemoteManager};

/// exec()'s default wait bound when the caller passes timeoutMs = 0.
const EXEC_DEFAULT_TIMEOUT_MS: u32 = 300_000;
/// Process.output() page size (limit = 0) and per-call ceiling.
const OUTPUT_DEFAULT_LIMIT: usize = 64 * 1024;
const OUTPUT_MAX_LIMIT: usize = 1024 * 1024;
/// Ceiling on the output Blob exec() returns (tail-windowed).
const EXEC_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// Per-file ceiling for readFile.
const MAX_FILE_BLOB_BYTES: u64 = 16 * 1024 * 1024;
/// readLines page size (maxLines = 0) and ceiling.
const READ_LINES_DEFAULT_MAX: usize = 500;
const READ_LINES_MAX_MAX: usize = 10_000;
/// search/glob result ceilings.
const SEARCH_DEFAULT_MAX: usize = 200;
const SEARCH_MAX_MAX: usize = 1000;
const GLOB_DEFAULT_MAX: usize = 1000;
const GLOB_MAX_MAX: usize = 10_000;

/// workspace.v1 root over an SSH host. One per session, stamping the
/// session principal onto every launch; `allow_control` gates mutation.
pub struct WorkspaceV1Impl {
    mgr: Arc<RemoteManager>,
    principal: String,
    allow_control: bool,
}

impl WorkspaceV1Impl {
    pub fn new(mgr: Arc<RemoteManager>, principal: String, allow_control: bool) -> Self {
        Self { mgr, principal, allow_control }
    }
}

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
        env.push((e.get_name()?.to_str()?.to_string(), e.get_value()?.to_str()?.to_string()));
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
        let mgr = self.mgr.clone();
        let allow_control = self.allow_control;
        Promise::from_future(async move {
            let id = mgr.launch(spec).await.map_err(|e| Error::failed(e.to_string()))?;
            let client: workspace_v1::process::Client =
                capnp_rpc::new_client(ProcessImpl { mgr, id, allow_control });
            results.get().set_process(client);
            Ok(())
        })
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
        let timeout_ms = match p.get_timeout_ms() {
            0 => EXEC_DEFAULT_TIMEOUT_MS,
            m => m,
        };
        let mgr = self.mgr.clone();
        let allow_control = self.allow_control;
        Promise::from_future(async move {
            let id = mgr.launch(spec).await.map_err(|e| Error::failed(e.to_string()))?;
            let waited = tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms as u64),
                mgr.wait(&id),
            )
            .await;
            let (exit, timed_out) = match waited {
                Ok(Ok(e)) => (Some(e), false),
                Ok(Err(e)) => return Err(Error::failed(e.to_string())),
                Err(_) => (None, true),
            };
            if !timed_out {
                // Drain the tail until the pump closes, so the spool has
                // the final bytes before we window it into the blob.
                if let Some(mut s) = mgr.subscribe(&id) {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        loop {
                            if let Err(RecvError::Closed) = s.tail.recv().await {
                                break;
                            }
                        }
                    })
                    .await;
                }
            }
            let total = mgr.read_output(&id, 0, 0).map(|s| s.total).unwrap_or(0);
            let start = total.saturating_sub(EXEC_BLOB_BYTES as u64);
            let slice =
                mgr.read_output(&id, start, EXEC_BLOB_BYTES).map_err(|e| Error::failed(e.to_string()))?;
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
            let client: workspace_v1::process::Client =
                capnp_rpc::new_client(ProcessImpl { mgr, id, allow_control });
            r.set_process(client);
            Ok(())
        })
    }

    fn open(
        &mut self,
        params: workspace_v1::OpenParams,
        mut results: workspace_v1::OpenResults,
    ) -> Promise<(), Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        if self.mgr.info(&id).is_none() {
            return Promise::err(Error::failed(format!("no such process: {id}")));
        }
        let client: workspace_v1::process::Client = capnp_rpc::new_client(ProcessImpl {
            mgr: self.mgr.clone(),
            id,
            allow_control: self.allow_control,
        });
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
        let p = pry!(params.get());
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        if path.is_empty() {
            return Promise::err(Error::failed("readFile: path is required".into()));
        }
        let offset = p.get_offset();
        let limit = p.get_limit();
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let want = if limit == 0 { 0 } else { (limit as usize).min(MAX_FILE_BLOB_BYTES as usize) };
            let (data, total) =
                mgr.read_file(&path, offset, want).await.map_err(|e| Error::failed(format!("readFile {path}: {e}")))?;
            if limit == 0 && total > MAX_FILE_BLOB_BYTES {
                return Err(Error::failed(format!(
                    "readFile {path}: {total} bytes exceeds the {MAX_FILE_BLOB_BYTES}-byte \
                     ceiling — pass offset/limit to read a range instead"
                )));
            }
            let file_name = path.rsplit('/').next().unwrap_or(&path).to_string();
            let mut r = results.get();
            r.set_total_bytes(total);
            r.set_truncated((data.len() as u64) < total);
            let mut b = r.init_blob();
            b.set_mime_type(guess_mime(&file_name, &data));
            b.set_file_name(&file_name);
            b.set_data(&data);
            Ok(())
        })
    }

    fn read_lines(
        &mut self,
        params: workspace_v1::ReadLinesParams,
        mut results: workspace_v1::ReadLinesResults,
    ) -> Promise<(), Error> {
        let p = pry!(params.get());
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        if path.is_empty() {
            return Promise::err(Error::failed("readLines: path is required".into()));
        }
        let start_line = p.get_start_line();
        let max_lines = match p.get_max_lines() {
            0 => READ_LINES_DEFAULT_MAX,
            m => (m as usize).min(READ_LINES_MAX_MAX),
        };
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            // Read the whole file (bounded) and slice lines locally — the
            // remote read is one SFTP round trip; line math is cheap.
            let (data, _total) = mgr
                .read_file(&path, 0, MAX_FILE_BLOB_BYTES as usize)
                .await
                .map_err(|e| Error::failed(format!("readLines {path}: {e}")))?;
            let read = slice_lines(&data, start_line, max_lines);
            let mut r = results.get();
            r.set_text(&read.text);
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
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        if path.is_empty() {
            return Promise::err(Error::failed("writeFile: path is required".into()));
        }
        let data = pry!(pry!(p.get_blob()).get_data()).to_vec();
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            mgr.write_file(&path, &data)
                .await
                .map_err(|e| Error::failed(format!("writeFile {path}: {e}")))
        })
    }

    fn search(
        &mut self,
        params: workspace_v1::SearchParams,
        mut results: workspace_v1::SearchResults,
    ) -> Promise<(), Error> {
        let req = pry!(pry!(params.get()).get_req());
        let pattern = pry!(pry!(req.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("search: pattern is required".into()));
        }
        let root = pry!(pry!(req.get_path()).to_str()).to_string();
        let glob = pry!(pry!(req.get_glob()).to_str()).to_string();
        let max = match req.get_max_results() {
            0 => SEARCH_DEFAULT_MAX,
            m => (m as usize).min(SEARCH_MAX_MAX),
        };
        let case_insensitive = req.get_case_insensitive();
        let fixed = req.get_fixed_string();
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let cmd = build_search_cmd(&pattern, &root, &glob, max, case_insensitive, fixed);
            let out = mgr.run_capture_bytes(&cmd).await.map_err(|e| Error::failed(e.to_string()))?;
            let (matches, truncated) = parse_grep_output(&out, max);
            let mut resp = results.get().init_resp();
            resp.set_truncated(truncated);
            let mut list = resp.init_matches(matches.len() as u32);
            for (i, m) in matches.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_path(&m.path);
                b.set_line(m.line);
                b.set_byte_offset(0);
                b.set_text(&m.text);
            }
            Ok(())
        })
    }

    fn glob(
        &mut self,
        params: workspace_v1::GlobParams,
        mut results: workspace_v1::GlobResults,
    ) -> Promise<(), Error> {
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("glob: pattern is required".into()));
        }
        let root = pry!(pry!(p.get_path()).to_str()).to_string();
        let max = match p.get_max_results() {
            0 => GLOB_DEFAULT_MAX,
            m => (m as usize).min(GLOB_MAX_MAX),
        };
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let cmd = build_glob_cmd(&pattern, &root, max);
            let out = mgr.run_capture_bytes(&cmd).await.map_err(|e| Error::failed(e.to_string()))?;
            let mut paths: Vec<String> = String::from_utf8_lossy(&out)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            let truncated = paths.len() > max;
            paths.truncate(max);
            let mut r = results.get();
            r.set_truncated(truncated);
            let mut list = r.init_paths(paths.len() as u32);
            for (i, path) in paths.iter().enumerate() {
                list.set(i as u32, path.as_str());
            }
            Ok(())
        })
    }
}

/// A single launched remote process handle.
pub struct ProcessImpl {
    mgr: Arc<RemoteManager>,
    id: String,
    allow_control: bool,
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
        let mgr = self.mgr.clone();
        let id = self.id.clone();
        Promise::from_future(async move {
            mgr.resize(&id, cols, rows).await.map_err(|e| Error::failed(e.to_string()))
        })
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
        let mgr = self.mgr.clone();
        let id = self.id.clone();
        Promise::from_future(async move {
            mgr.signal(&id, sig).await.map_err(|e| Error::failed(e.to_string()))
        })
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
    // watch() and search_output() intentionally fall through to the
    // generated "not implemented" defaults in v1 (docs/remote-host.md).
}

// --- pure helpers (unit-tested) ------------------------------------------

/// One readLines result.
struct LinesRead {
    text: String,
    byte_offset: u64,
    line_count: u32,
    more_lines: bool,
}

/// Slice `data` to `start_line` (1-based; 0 = 1) and take up to
/// `max_lines` lines, keeping terminators so the text is the exact file
/// slice. Reports the first returned line's byte offset and whether the
/// file continues past the returned lines.
fn slice_lines(data: &[u8], start_line: u64, max_lines: usize) -> LinesRead {
    let start = start_line.max(1);
    // Walk to the start line, tracking the byte offset.
    let mut idx = 0usize;
    let mut byte_offset = 0u64;
    let mut line_no = 1u64;
    while line_no < start {
        match memchr(b'\n', &data[idx..]) {
            Some(rel) => {
                idx += rel + 1;
                byte_offset = idx as u64;
                line_no += 1;
            }
            None => {
                // start is past EOF.
                return LinesRead {
                    text: String::new(),
                    byte_offset: data.len() as u64,
                    line_count: 0,
                    more_lines: false,
                };
            }
        }
    }
    let slice_start = idx;
    let mut count = 0u32;
    while count < max_lines as u32 {
        match memchr(b'\n', &data[idx..]) {
            Some(rel) => {
                idx += rel + 1;
                count += 1;
            }
            None => {
                if idx < data.len() {
                    idx = data.len();
                    count += 1;
                }
                break;
            }
        }
    }
    let more_lines = idx < data.len();
    LinesRead {
        text: String::from_utf8_lossy(&data[slice_start..idx]).into_owned(),
        byte_offset,
        line_count: count,
        more_lines,
    }
}

fn memchr(needle: u8, hay: &[u8]) -> Option<usize> {
    hay.iter().position(|&b| b == needle)
}

/// A search match: path + 1-based line + the matching line text.
#[derive(Debug, PartialEq, Eq)]
struct GrepMatch {
    path: String,
    line: u64,
    text: String,
}

/// Build the remote search command: `rg` when present (gitignore-aware,
/// fast), else a portable `grep -rn`. Both emit `path:line:text`, so one
/// parser handles either. The pattern/root/glob are shell-quoted.
fn build_search_cmd(
    pattern: &str,
    root: &str,
    glob: &str,
    max: usize,
    case_insensitive: bool,
    fixed: bool,
) -> String {
    let root = if root.is_empty() { "." } else { root };
    let q = crate::ssh::shell_quote_pub(pattern);
    let qroot = crate::ssh::shell_quote_pub(root);
    let rg_flags = format!(
        "--line-number --no-heading --color never {}{}{}--max-count {}",
        if case_insensitive { "-i " } else { "" },
        if fixed { "-F " } else { "" },
        if glob.is_empty() { String::new() } else { format!("-g {} ", crate::ssh::shell_quote_pub(glob)) },
        max,
    );
    let grep_flags = format!(
        "-rn {}{}",
        if case_insensitive { "-i " } else { "" },
        if fixed { "-F " } else { "" },
    );
    let grep_include = if glob.is_empty() {
        String::new()
    } else {
        format!("--include {} ", crate::ssh::shell_quote_pub(glob))
    };
    // Prefer rg; fall back to grep. `head` bounds the byte stream even if
    // the tool ignores the count.
    format!(
        "if command -v rg >/dev/null 2>&1; then rg {rg} -e {q} {qroot}; \
         else grep {gf}{gi}-e {q} {qroot}; fi 2>/dev/null | head -n {max}",
        rg = rg_flags,
        gf = grep_flags,
        gi = grep_include,
        q = q,
        qroot = qroot,
        max = max,
    )
}

/// Build the remote glob command: `find` filtered by a shell `case`
/// glob. Portable, no bashisms.
fn build_glob_cmd(pattern: &str, root: &str, max: usize) -> String {
    let root = if root.is_empty() { "." } else { root };
    let qroot = crate::ssh::shell_quote_pub(root);
    // Translate a `**/x` style pattern loosely: match the tail with
    // find's -path. Keep it simple and portable — a name/path -path match
    // plus a head bound.
    let qpat = crate::ssh::shell_quote_pub(&format!("*{}", pattern.trim_start_matches("**/")));
    format!(
        "find {qroot} -type f -path {qpat} 2>/dev/null | head -n {max}",
        qroot = qroot,
        qpat = qpat,
        max = max,
    )
}

/// Parse `path:line:text` lines (rg/grep output) into matches. A line
/// with fewer than two colons is skipped. `max` caps the returned set;
/// truncation is reported when more lines were present.
fn parse_grep_output(out: &[u8], max: usize) -> (Vec<GrepMatch>, bool) {
    let text = String::from_utf8_lossy(out);
    let mut matches = Vec::new();
    let mut total = 0usize;
    for raw in text.lines() {
        if raw.is_empty() {
            continue;
        }
        total += 1;
        if matches.len() >= max {
            continue;
        }
        // Split into path, line, text on the first two colons.
        let mut it = raw.splitn(3, ':');
        let (Some(path), Some(line_s), Some(body)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let Ok(line) = line_s.parse::<u64>() else {
            continue;
        };
        matches.push(GrepMatch { path: path.to_string(), line, text: body.to_string() });
    }
    (matches, total > max)
}

fn guess_mime(file_name: &str, data: &[u8]) -> &'static str {
    let ext = file_name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "txt" | "rs" | "py" | "go" | "ts" | "js" | "c" | "h" | "sh" | "conf" | "cfg" | "ini"
        | "log" | "service" => "text/plain",
        _ if std::str::from_utf8(data).is_ok() => "text/plain",
        _ => "application/octet-stream",
    }
}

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

    #[test]
    fn slice_lines_pages_and_reports_more() {
        let data = b"l1\nl2\nl3\nl4\n";
        let r = slice_lines(data, 2, 2);
        assert_eq!(r.text, "l2\nl3\n");
        assert_eq!(r.byte_offset, 3);
        assert_eq!(r.line_count, 2);
        assert!(r.more_lines);

        // Last page: no more.
        let r = slice_lines(data, 4, 10);
        assert_eq!((r.text.as_str(), r.more_lines), ("l4\n", false));

        // startLine 0 reads from the top.
        let r = slice_lines(data, 0, 1);
        assert_eq!((r.text.as_str(), r.byte_offset), ("l1\n", 0));
        assert!(r.more_lines);

        // Past EOF: empty at EOF offset.
        let r = slice_lines(data, 99, 5);
        assert_eq!((r.text.as_str(), r.byte_offset, r.line_count), ("", 12, 0));

        // A final line without a trailing newline still reads.
        let r = slice_lines(b"a\nb", 2, 10);
        assert_eq!((r.text.as_str(), r.more_lines), ("b", false));
    }

    #[test]
    fn parse_grep_output_splits_path_line_text() {
        let out = b"src/main.rs:42:    let x = 1;\nREADME.md:3:# Title\ngarbage-no-colons\n";
        let (matches, truncated) = parse_grep_output(out, 10);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0], GrepMatch { path: "src/main.rs".into(), line: 42, text: "    let x = 1;".into() });
        assert_eq!(matches[1], GrepMatch { path: "README.md".into(), line: 3, text: "# Title".into() });
        assert!(!truncated);
        // A text field with a colon (a URL) survives — only first two
        // colons split.
        let out2 = b"f.txt:7:see http://x\n";
        let (m2, _) = parse_grep_output(out2, 10);
        assert_eq!(m2[0].text, "see http://x");
    }

    #[test]
    fn parse_grep_output_reports_truncation() {
        let out = b"a:1:x\nb:2:y\nc:3:z\n";
        let (matches, truncated) = parse_grep_output(out, 2);
        assert_eq!(matches.len(), 2);
        assert!(truncated);
    }

    #[test]
    fn build_search_cmd_prefers_rg_then_grep() {
        let cmd = build_search_cmd("TODO", "src", "*.rs", 50, true, false);
        assert!(cmd.contains("command -v rg"), "{cmd}");
        assert!(cmd.contains("rg "), "{cmd}");
        assert!(cmd.contains("grep "), "{cmd}");
        assert!(cmd.contains("-i "), "case-insensitive flag: {cmd}");
        assert!(cmd.contains("'TODO'"), "quoted pattern: {cmd}");
        assert!(cmd.contains("head -n 50"), "byte bound: {cmd}");
    }

    #[test]
    fn build_glob_cmd_uses_find_path() {
        let cmd = build_glob_cmd("**/*.rs", "/srv", 100);
        assert!(cmd.starts_with("find '/srv' -type f -path"), "{cmd}");
        // `**/` is stripped and a leading `*` prepended so find's -path
        // (whose `*` spans slashes) matches the tail anywhere in the tree.
        assert!(cmd.contains("'**.rs'"), "{cmd}");
        assert!(cmd.contains("head -n 100"), "{cmd}");
    }
}
