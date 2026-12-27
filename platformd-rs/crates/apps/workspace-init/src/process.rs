// process — the OS-side process manager behind workspace.v1.
//
// Deliberately capnp-free so it's unit-testable on its own: launch a
// command, track it in a registry, capture merged output into a replayable
// buffer with a live broadcast tail, feed stdin, signal it, and await its
// exit. The capnp server layer (workspace.rs) is a thin adapter that maps
// method calls onto these primitives and fans the broadcast tail out to
// TextWriter sinks.
//
// A launch is either pipe-backed or PTY-backed; the difference is confined
// to I/O wiring. Both share one tokio::process::Child, so pid / signal /
// wait / exit are identical either way:
//
//   * pipes — stdout + stderr captured by two reader tasks; stdin is the
//     child's stdin pipe.
//   * pty   — one terminal: a single reader drains the master fd (stdout +
//     stderr are merged by the tty, and the line discipline echoes input),
//     and stdin writes go to that same master fd. resize() is live.
//
// Concurrency: the manager and handles are Send+Sync (Arc + std Mutex) and
// the per-process reader/waiter work runs on detached tokio::spawn tasks
// (byte plumbing only — no capnp), so the manager is usable both from the
// grain's current-thread LocalSet and from plain `#[tokio::test]`s.
// Forwarding output to a (non-Send) capnp sink is the server's job.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

use crate::pty;

/// How much output we keep buffered in memory per process for
/// attach-replay, and the broadcast tail depth. Bounded so a chatty,
/// never-attached process can't grow without limit; an attach replays at
/// most this many bytes of recent output.
const BUFFER_CAP: usize = 256 * 1024;
const BROADCAST_DEPTH: usize = 1024;

/// How much output we spool to disk per process — the FULL record that
/// `read_output` pages and `exec` returns, so a failure can be
/// interrogated after the fact instead of re-run. Generous (a test-suite
/// log is a few MB); past it the spool stops (keeping the head) and is
/// flagged truncated, while the in-memory ring still tracks the tail.
const SPOOL_CAP: u64 = 64 * 1024 * 1024;

/// What to launch. `argv` empty → the grain's default shell; `cwd` None →
/// the manager's default dir.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub pty: bool,
    /// Initial terminal size (PTY launches only).
    pub cols: u16,
    pub rows: u16,
    /// Session principal that requested the launch (attribution).
    pub principal: String,
}

/// Final status of an exited process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    /// Exit code, or -1 if terminated by a signal.
    pub code: i32,
    /// Terminating signal number, or 0 if it exited normally.
    pub signal: i32,
}

/// What the exit-watch probe sees for one id. `Unknown` matters: the
/// registry is in-memory, so after a grain restart every previously
/// launched child is dead by construction and its id is gone — the
/// probe reports that as a lost exit rather than staying silent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcState {
    Unknown,
    Running,
    Exited(Exit),
}

/// Snapshot of one tracked process for info()/list().
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub id: String,
    pub pid: i32,
    pub argv: Vec<String>,
    pub cwd: String,
    pub principal: String,
    pub started_at: String,
    pub running: bool,
    pub exit_code: i32,
}

struct Buffered {
    /// Raw output captured so far (capped at BUFFER_CAP from the front).
    /// Bytes, not String: the text attach decodes lossily at the edge, so
    /// the buffer stays byte-exact for attachRaw.
    buffer: Vec<u8>,
    /// A live receiver kept solely to mint more via resubscribe(): doing
    /// the buffer snapshot and the resubscribe under this one lock — the
    /// same lock the readers append+broadcast under — gives an attach a
    /// gap-free, dup-free handoff (everything up to now is in `buffer`,
    /// everything after arrives on the new receiver). Chunks are `Bytes`
    /// so fan-out to multiple subscribers is a refcount bump, not a copy.
    template: broadcast::Receiver<Bytes>,
    /// Full-output spool on disk (None if creating the file failed —
    /// then `spool_truncated` starts true). Appended under this same
    /// lock, and `spooled` advances only after the write lands, so a
    /// concurrent `read_output` at offset < spooled always sees
    /// fully-written bytes.
    spool: Option<std::fs::File>,
    /// Bytes durably in the spool (== the readable length).
    spooled: u64,
    /// The spool hit SPOOL_CAP (or a write failed) and stopped; the
    /// head is retained, the tail is only in `buffer`.
    spool_truncated: bool,
}

/// Where a process's stdin goes: a pipe (pipe-backed) or the shared PTY
/// master (terminal-backed).
enum Stdin {
    Pipe(AsyncMutex<Option<ChildStdin>>),
    Pty(Arc<AsyncFd<OwnedFd>>),
}

struct ProcHandle {
    id: String,
    pid: i32,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
    stdin: Stdin,
    /// Present only for PTY launches — the master fd, for resize().
    pty_master: Option<Arc<AsyncFd<OwnedFd>>>,
    buffered: Arc<Mutex<Buffered>>,
    /// Where this process's full output spool lives on disk.
    spool_path: PathBuf,
    exit_rx: watch::Receiver<Option<Exit>>,
}

impl ProcHandle {
    fn info(&self) -> ProcInfo {
        let exit = *self.exit_rx.borrow();
        ProcInfo {
            id: self.id.clone(),
            pid: self.pid,
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            principal: self.principal.clone(),
            started_at: self.started_at.clone(),
            running: exit.is_none(),
            exit_code: exit.map(|e| e.code).unwrap_or(0),
        }
    }
}

/// A live subscription to a process's output: the backlog captured at
/// subscribe time plus a tail receiver for everything after it. Both are
/// raw bytes; consumers decode (text attach) or pass through (attachRaw).
pub struct OutputStream {
    pub backlog: Vec<u8>,
    pub tail: broadcast::Receiver<Bytes>,
}

/// Spool coordinates for one process — what a searcher needs to scan
/// the on-disk spool directly (see `spool`). Bytes below `len` are
/// stable (append-only file, `spooled` advances after the write
/// lands), so scanning [0, len) is safe while the process runs.
pub struct SpoolRef {
    pub path: PathBuf,
    /// Acknowledged spooled bytes — the scannable range.
    pub len: u64,
    pub running: bool,
    /// The spool overflowed SPOOL_CAP; `len` is the retained head.
    pub truncated: bool,
}

/// One page of a process's spooled output (see `read_output`).
pub struct OutputSlice {
    pub data: Vec<u8>,
    /// Full spooled size — the range `read_output` can address.
    pub total: u64,
    pub running: bool,
    /// The spool overflowed SPOOL_CAP; `total` is the retained head.
    pub truncated: bool,
}

/// Registry of launched processes for one workspace grain.
pub struct ProcessManager {
    default_cwd: PathBuf,
    default_shell: String,
    /// Per-manager dir holding one full-output spool file per process.
    spool_dir: PathBuf,
    next: AtomicU64,
    /// Insertion-ordered ids (oldest first) alongside the handles.
    procs: Mutex<(Vec<String>, HashMap<String, Arc<ProcHandle>>)>,
}

impl ProcessManager {
    pub fn new(default_cwd: PathBuf) -> Arc<Self> {
        // Spools live under the state dir in a grain (wiped each boot —
        // the process registry is in-memory, so old spools are orphans)
        // or under a per-manager temp dir otherwise (tests run many
        // managers in one process; unique dirs keep them apart).
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let spool_dir = match std::env::var("DARUDE_STATE_DIR") {
            Ok(d) => {
                let root = PathBuf::from(d).join("run/proc-out");
                let _ = std::fs::remove_dir_all(&root);
                root
            }
            Err(_) => std::env::temp_dir().join(format!(
                "darude-proc-out-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            )),
        };
        if let Err(e) = std::fs::create_dir_all(&spool_dir) {
            tracing::warn!("process spool dir {}: {e}; output pull disabled", spool_dir.display());
        }
        Arc::new(Self {
            default_cwd,
            default_shell: std::env::var("SHELL").unwrap_or_else(|_| "bash".into()),
            spool_dir,
            next: AtomicU64::new(1),
            procs: Mutex::new((Vec::new(), HashMap::new())),
        })
    }

    /// The dir launches (and workspace.v1 file paths) resolve against.
    pub fn default_dir(&self) -> &Path {
        &self.default_cwd
    }

    /// Spawn a process and register its handle. Returns the new id.
    pub fn launch(&self, spec: LaunchSpec) -> Result<String> {
        let argv: Vec<String> =
            if spec.argv.is_empty() { vec![self.default_shell.clone()] } else { spec.argv.clone() };
        let cwd = spec
            .cwd
            .clone()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cwd.clone());

        let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed));

        // One output channel + buffer + full-output spool, fed by
        // whichever reader(s) the launch mode wires up.
        let (tx, template) = broadcast::channel::<Bytes>(BROADCAST_DEPTH);
        let spool_path = self.spool_dir.join(format!("{id}.out"));
        let spool = match std::fs::File::create(&spool_path) {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!(
                    "spool {}: {e}; output pull disabled for {id}",
                    spool_path.display()
                );
                None
            }
        };
        let buffered = Arc::new(Mutex::new(Buffered {
            buffer: Vec::new(),
            template,
            spool_truncated: spool.is_none(),
            spool,
            spooled: 0,
        }));

        let (child, stdin, pty_master) = if spec.pty {
            spawn_pty(&argv, &cwd, &spec, tx, buffered.clone())?
        } else {
            spawn_pipes(&argv, &cwd, &spec, tx, buffered.clone())?
        };

        let pid = child.id().map(|p| p as i32).unwrap_or(-1);

        // Exit tracking: a waiter task records the final status into a
        // watch channel that info()/wait() read.
        let (exit_tx, exit_rx) = watch::channel::<Option<Exit>>(None);
        let mut child = child;
        tokio::spawn(async move {
            let exit = match child.wait().await {
                Ok(s) => Exit { code: s.code().unwrap_or(-1), signal: exit_signal(&s) },
                Err(_) => Exit { code: -1, signal: 0 },
            };
            let _ = exit_tx.send(Some(exit));
        });

        let handle = Arc::new(ProcHandle {
            id: id.clone(),
            pid,
            argv,
            cwd: cwd.to_string_lossy().into_owned(),
            principal: spec.principal,
            started_at: now_epoch(),
            stdin,
            pty_master,
            buffered,
            spool_path,
            exit_rx,
        });
        let mut g = self.procs.lock().unwrap();
        g.0.push(id.clone());
        g.1.insert(id.clone(), handle);
        Ok(id)
    }

    fn get(&self, id: &str) -> Option<Arc<ProcHandle>> {
        self.procs.lock().unwrap().1.get(id).cloned()
    }

    /// Snapshot of one process, or None if the id is unknown.
    pub fn info(&self, id: &str) -> Option<ProcInfo> {
        self.get(id).map(|h| h.info())
    }

    /// Running/exited/unknown for one id — the exit-watch probe's read.
    /// Unlike info(), carries the full Exit (code + signal) so the fired
    /// payload can report both.
    pub fn state(&self, id: &str) -> ProcState {
        match self.get(id) {
            None => ProcState::Unknown,
            Some(h) => match *h.exit_rx.borrow() {
                None => ProcState::Running,
                Some(e) => ProcState::Exited(e),
            },
        }
    }

    /// Snapshot of every tracked process, newest first.
    pub fn list(&self) -> Vec<ProcInfo> {
        let g = self.procs.lock().unwrap();
        g.0.iter().rev().filter_map(|id| g.1.get(id)).map(|h| h.info()).collect()
    }

    /// Subscribe to a process's output: the backlog so far plus a tail
    /// receiver. Returns None for an unknown id.
    pub fn subscribe(&self, id: &str) -> Option<OutputStream> {
        let h = self.get(id)?;
        let g = h.buffered.lock().unwrap();
        Some(OutputStream { backlog: g.buffer.clone(), tail: g.template.resubscribe() })
    }

    /// Page through a process's full-output spool — the pull-style
    /// sibling of subscribe(), readable while the process runs. Bytes
    /// below `total` are stable (the spool is append-only and `spooled`
    /// advances after the write), so pollers can walk `offset` forward
    /// without re-reads.
    pub fn read_output(&self, id: &str, offset: u64, limit: usize) -> Result<OutputSlice> {
        use std::io::{Read, Seek, SeekFrom};
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let (total, truncated) = {
            let g = h.buffered.lock().unwrap();
            (g.spooled, g.spool_truncated)
        };
        let running = h.exit_rx.borrow().is_none();
        let start = offset.min(total);
        let want = (total - start).min(limit as u64) as usize;
        let mut data = Vec::with_capacity(want);
        if want > 0 {
            let mut f = std::fs::File::open(&h.spool_path)
                .map_err(|e| anyhow!("open spool for {id}: {e}"))?;
            f.seek(SeekFrom::Start(start)).map_err(|e| anyhow!("seek spool for {id}: {e}"))?;
            f.take(want as u64)
                .read_to_end(&mut data)
                .map_err(|e| anyhow!("read spool for {id}: {e}"))?;
        }
        Ok(OutputSlice { data, total, running, truncated })
    }

    /// The spool's path + acknowledged length for one process — the
    /// read `run_search_output` scans without paging through
    /// `read_output`. Metadata mirrors `read_output`'s.
    pub fn spool(&self, id: &str) -> Result<SpoolRef> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let (len, truncated) = {
            let g = h.buffered.lock().unwrap();
            (g.spooled, g.spool_truncated)
        };
        let running = h.exit_rx.borrow().is_none();
        Ok(SpoolRef { path: h.spool_path.clone(), len, running, truncated })
    }

    /// Write to the process's stdin (pipe or PTY master). Errors if the id
    /// is unknown or the stream has closed (e.g. the process exited).
    pub async fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        match &h.stdin {
            Stdin::Pty(master) => {
                write_fd(master, data).await.map_err(|e| anyhow!("write pty: {e}"))
            }
            Stdin::Pipe(pipe) => {
                let mut g = pipe.lock().await;
                match g.as_mut() {
                    Some(stdin) => {
                        stdin.write_all(data).await.map_err(|e| anyhow!("write stdin: {e}"))?;
                        stdin.flush().await.map_err(|e| anyhow!("flush stdin: {e}"))
                    }
                    None => Err(anyhow!("stdin closed for {id}")),
                }
            }
        }
    }

    /// Close the process's stdin so it sees EOF — the step a
    /// read-to-EOF consumer (sort, wc, cat > file) is waiting on
    /// before it can finish. Dropping the ChildStdin closes the pipe's
    /// write end; idempotent, since closing what's already closed
    /// changes nothing the child can observe. A PTY master has no
    /// half-close (closing it hangs up the whole terminal), so PTY
    /// launches error with the terminal-native alternative instead.
    pub async fn close_stdin(&self, id: &str) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        match &h.stdin {
            Stdin::Pipe(pipe) => {
                pipe.lock().await.take();
                Ok(())
            }
            Stdin::Pty(_) => Err(anyhow!(
                "a PTY has no stdin close; send EOF by writing the VEOF byte 0x04 \
                 (Ctrl-D) at the start of a line"
            )),
        }
    }

    /// Send a signal to the process. No-op for an already-exited process;
    /// errors only on an unknown id.
    pub fn signal(&self, id: &str, sig: i32) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        if h.pid > 0 && h.exit_rx.borrow().is_none() {
            // SAFETY: kill(2) with a pid we spawned; harmless ESRCH if it
            // raced an exit.
            unsafe { libc::kill(h.pid as libc::pid_t, sig) };
        }
        Ok(())
    }

    /// Resolve when the process exits. Errors only on an unknown id.
    pub async fn wait(&self, id: &str) -> Result<Exit> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let mut rx = h.exit_rx.clone();
        loop {
            if let Some(e) = *rx.borrow() {
                return Ok(e);
            }
            if rx.changed().await.is_err() {
                return Err(anyhow!("exit watcher dropped for {id}"));
            }
        }
    }

    /// Resize a process's PTY. Errors for a pipe-backed process or an
    /// unknown id.
    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        match &h.pty_master {
            Some(master) => pty::set_winsize(master.as_raw_fd(), cols, rows),
            None => Err(anyhow!("resize: process {id} is pipe-backed, no pty to resize")),
        }
    }
}

/// Pipe-backed launch: stdout + stderr → two reader tasks, stdin → pipe.
fn spawn_pipes(
    argv: &[String],
    cwd: &PathBuf,
    spec: &LaunchSpec,
    tx: broadcast::Sender<Bytes>,
    buffered: Arc<Mutex<Buffered>>,
) -> Result<(tokio::process::Child, Stdin, Option<Arc<AsyncFd<OwnedFd>>>)> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    if let Some(p) = path_default(spec) {
        cmd.env("PATH", p);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| anyhow!("spawn {:?}: {e}", argv[0]))?;
    let stdin = child.stdin.take();
    if let Some(out) = child.stdout.take() {
        spawn_reader(out, tx.clone(), buffered.clone());
    }
    if let Some(err) = child.stderr.take() {
        spawn_reader(err, tx, buffered);
    }
    Ok((child, Stdin::Pipe(AsyncMutex::new(stdin)), None))
}

/// PTY-backed launch: one terminal, drained by a single master reader;
/// stdin + resize go to the master fd.
/// A grain's environment is minimal — the supervisor injects DARUDE_* and
/// little else — so PATH is often absent entirely. std's spawn resolves a
/// bare program name ("bash", "git", "node") through PATH, which then
/// fails with a bare-looking ENOENT even though the binary is right there
/// in the image. Give every launched process a sane default when neither
/// our own env nor the LaunchSpec supplies one.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn path_default(spec: &LaunchSpec) -> Option<String> {
    if spec.env.iter().any(|(k, _)| k == "PATH") {
        return None;
    }
    match std::env::var("PATH") {
        Ok(p) if !p.trim().is_empty() => None,
        _ => Some(DEFAULT_PATH.to_string()),
    }
}

fn spawn_pty(
    argv: &[String],
    cwd: &PathBuf,
    spec: &LaunchSpec,
    tx: broadcast::Sender<Bytes>,
    buffered: Arc<Mutex<Buffered>>,
) -> Result<(tokio::process::Child, Stdin, Option<Arc<AsyncFd<OwnedFd>>>)> {
    let pair = pty::open(spec.cols, spec.rows)?;
    let slave_fd = pair.slave.as_raw_fd();

    let mut std_cmd = std::process::Command::new(&argv[0]);
    std_cmd.args(&argv[1..]).current_dir(cwd);
    // A PTY process needs TERM or curses tools break ("reset: unknown
    // terminal type unknown"): we inherit workspace-init's environment,
    // and a grain's init has no TERM. ttyd advertises xterm-256color and
    // the devcontainer image ships that terminfo entry. An explicit
    // spec.env entry still wins (the loop below runs after).
    if !spec.env.iter().any(|(k, _)| k == "TERM") {
        std_cmd.env("TERM", "xterm-256color");
    }
    if let Some(p) = path_default(spec) {
        std_cmd.env("PATH", p);
    }
    for (k, v) in &spec.env {
        std_cmd.env(k, v);
    }
    // null stdio: we rewire 0/1/2 onto the slave ourselves in pre_exec, so
    // nothing of the parent's leaks even if pre_exec aborts.
    std_cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: the closure only touches async-signal-safe syscalls and the
    // inherited slave fd; see pty::make_controlling_tty.
    unsafe {
        std_cmd.pre_exec(move || pty::make_controlling_tty(slave_fd));
    }

    let mut cmd = Command::from(std_cmd);
    cmd.kill_on_drop(false);
    let child = cmd.spawn().map_err(|e| anyhow!("spawn pty {:?}: {e}", argv[0]))?;
    // The child holds its own dup of the slave now; drop the parent's so
    // the master sees EOF (EIO) once the child exits.
    drop(pair.slave);

    // SAFETY: the AsyncFd takes the OwnedFd by value, so the fd is open,
    // always the same one, and closed only when the AsyncFd drops it.
    let master =
        unsafe { AsyncFd::register(pair.master) }.map_err(|e| anyhow!("async master fd: {e}"))?;
    let master = Arc::new(master);
    spawn_pty_reader(master.clone(), tx, buffered);
    Ok((child, Stdin::Pty(master.clone()), Some(master)))
}

/// Drain a pipe (stdout or stderr) into the shared buffer + tail.
fn spawn_reader<R>(mut r: R, tx: broadcast::Sender<Bytes>, buffered: Arc<Mutex<Buffered>>)
where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => push_chunk(&buffered, &tx, &buf[..n]),
            }
        }
    });
}

/// Drain a PTY master fd into the shared buffer + tail. A read returning
/// EIO means the child closed the slave (it exited) — treat as EOF.
fn spawn_pty_reader(
    master: Arc<AsyncFd<OwnedFd>>,
    tx: broadcast::Sender<Bytes>,
    buffered: Arc<Mutex<Buffered>>,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            let mut guard = match master.readable().await {
                Ok(g) => g,
                Err(_) => break,
            };
            let res = guard.try_io(|inner| {
                let fd = inner.get_ref().as_raw_fd();
                // SAFETY: fd is the live master; buf is valid for `len`.
                let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match res {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => push_chunk(&buffered, &tx, &buf[..n]),
                Ok(Err(_)) => break, // EIO (child gone) or other read error
                Err(_would_block) => continue,
            }
        }
    });
}

/// Append bytes to the replay buffer, the full-output spool, and the
/// broadcast — all under one lock, so an attach can't slot in between
/// and miss or double-count a chunk, and a read_output at offset <
/// spooled always sees landed bytes.
fn push_chunk(buffered: &Mutex<Buffered>, tx: &broadcast::Sender<Bytes>, bytes: &[u8]) {
    use std::io::Write;
    let chunk = Bytes::copy_from_slice(bytes);
    let mut g = buffered.lock().unwrap();
    g.buffer.extend_from_slice(bytes);
    if g.buffer.len() > BUFFER_CAP {
        let cut = g.buffer.len() - BUFFER_CAP;
        g.buffer.drain(..cut);
    }
    if !g.spool_truncated {
        if g.spooled + bytes.len() as u64 > SPOOL_CAP {
            g.spool_truncated = true;
        } else {
            let ok = g.spool.as_mut().is_some_and(|f| f.write_all(bytes).is_ok());
            if ok {
                g.spooled += bytes.len() as u64;
            } else {
                g.spool_truncated = true;
            }
        }
    }
    let _ = tx.send(chunk);
}

/// Write all of `data` to a non-blocking fd via AsyncFd readiness.
async fn write_fd(master: &AsyncFd<OwnedFd>, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let mut guard = master.writable().await?;
        let res = guard.try_io(|inner| {
            let fd = inner.get_ref().as_raw_fd();
            // SAFETY: fd is the live master; data is valid for `len`.
            let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match res {
            Ok(Ok(n)) => data = &data[n..],
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

fn exit_signal(s: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    s.signal().unwrap_or(0)
}

fn now_epoch() -> String {
    // Epoch-seconds string: enough for v1 ordering/attribution display
    // without pulling a date crate. The monitor grain can layer real
    // formatting on top.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{now}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast::error::RecvError;

    fn spec(argv: &[&str]) -> LaunchSpec {
        LaunchSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            env: Vec::new(),
            pty: false,
            cols: 0,
            rows: 0,
            principal: "tester@local.net".into(),
        }
    }

    /// Drain a tail until the accumulated output contains `needle` (or the
    /// stream closes). Decodes lossily for the substring check; returns the
    /// decoded text.
    async fn read_until(stream: &mut OutputStream, needle: &str) -> String {
        let mut got = stream.backlog.clone();
        let decode = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        if decode(&got).contains(needle) {
            return decode(&got);
        }
        loop {
            match stream.tail.recv().await {
                Ok(chunk) => {
                    got.extend_from_slice(&chunk);
                    if decode(&got).contains(needle) {
                        return decode(&got);
                    }
                }
                Err(RecvError::Closed) => return decode(&got),
                Err(RecvError::Lagged(_)) => {}
            }
        }
    }

    // The spool is the FULL record: bigger than the in-memory attach
    // ring, byte-exact, and pageable by offset after (or during) the run.
    #[tokio::test]
    async fn spool_retains_more_than_ring_and_pages() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        // ~400 KiB of output — past BUFFER_CAP (256 KiB) but tiny for the spool.
        let n: usize = 400 * 1024;
        let id = mgr
            .launch(spec(&["sh", "-c", &format!("head -c {n} /dev/zero | tr '\\0' 'x'")]))
            .unwrap();
        mgr.wait(&id).await.unwrap();
        // Readers may land the last chunk just after the exit; settle.
        for _ in 0..100 {
            if mgr.read_output(&id, 0, 0).unwrap().total == n as u64 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let head = mgr.read_output(&id, 0, 16).unwrap();
        assert_eq!(head.total, n as u64, "full output spooled");
        assert!(!head.truncated);
        assert_eq!(head.data, vec![b'x'; 16]);
        // The in-memory ring only kept the tail.
        assert!(mgr.subscribe(&id).unwrap().backlog.len() <= BUFFER_CAP);
        // Paging: an offset near the end returns the remainder.
        let tail = mgr.read_output(&id, n as u64 - 5, 1024).unwrap();
        assert_eq!(tail.data.len(), 5);
        // Past-the-end offset is an empty page, not an error.
        assert!(mgr.read_output(&id, n as u64 + 100, 1024).unwrap().data.is_empty());
    }

    #[tokio::test]
    async fn launch_wait_reports_exit_code() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["sh", "-c", "exit 7"])).unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit.code, 7);
        let info = mgr.info(&id).unwrap();
        assert!(!info.running);
        assert_eq!(info.exit_code, 7);
        assert_eq!(info.principal, "tester@local.net");
    }

    #[tokio::test]
    async fn attach_replays_then_tails_output() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["sh", "-c", "echo first; sleep 0.3; echo second"])).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut stream = mgr.subscribe(&id).unwrap();
        let backlog = String::from_utf8_lossy(&stream.backlog);
        assert!(backlog.contains("first"), "backlog={backlog:?}");
        let tail = read_until(&mut stream, "second").await;
        assert!(tail.contains("second"), "tail={tail:?}");
    }

    #[tokio::test]
    async fn write_to_stdin_roundtrips_through_cat() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["cat"])).unwrap();
        let mut stream = mgr.subscribe(&id).unwrap();
        mgr.write(&id, b"hello\n").await.unwrap();
        let got = read_until(&mut stream, "hello").await;
        assert!(got.contains("hello"), "got={got:?}");
        mgr.signal(&id, libc::SIGTERM).unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit.signal, libc::SIGTERM);
    }

    #[tokio::test]
    async fn close_stdin_delivers_eof_so_sort_can_finish() {
        // sort is the canonical read-to-EOF consumer: it emits nothing
        // until stdin closes, so this exercises exactly the step that
        // was missing — without close_stdin, wait() here blocks forever.
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["sort"])).unwrap();
        mgr.write(&id, b"banana\napple\n").await.unwrap();
        let mut stream = mgr.subscribe(&id).unwrap();
        mgr.close_stdin(&id).await.unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit.code, 0);
        let got = read_until(&mut stream, "banana").await;
        assert!(got.contains("apple\nbanana"), "got={got:?}");
        // Idempotent: closing closed stdin is fine...
        mgr.close_stdin(&id).await.unwrap();
        // ...and a write after the close hits the (previously
        // unreachable) closed-stdin error rather than a broken pipe.
        let err = mgr.write(&id, b"late").await.unwrap_err().to_string();
        assert!(err.contains("stdin closed"), "err={err}");
    }

    #[tokio::test]
    async fn close_stdin_refuses_a_pty() {
        // A PTY master has no half-close — closing it hangs up the whole
        // terminal — so the refusal must point at the terminal-native
        // EOF instead.
        let mgr = ProcessManager::new(std::env::temp_dir());
        let mut s = spec(&["cat"]);
        s.pty = true;
        s.cols = 80;
        s.rows = 24;
        let id = mgr.launch(s).unwrap();
        let err = mgr.close_stdin(&id).await.unwrap_err().to_string();
        assert!(err.contains("VEOF"), "err={err}");
        mgr.signal(&id, libc::SIGKILL).unwrap();
        let _ = mgr.wait(&id).await;
    }

    #[tokio::test]
    async fn signal_kills_running_process() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["sleep", "30"])).unwrap();
        mgr.signal(&id, libc::SIGKILL).unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit.signal, libc::SIGKILL);
    }

    #[tokio::test]
    async fn state_tracks_unknown_running_exited() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        // Unknown id — what every pre-restart id looks like to a fresh
        // (in-memory) registry.
        assert_eq!(mgr.state("p999"), ProcState::Unknown);
        let id = mgr.launch(spec(&["sleep", "30"])).unwrap();
        assert_eq!(mgr.state(&id), ProcState::Running);
        mgr.signal(&id, libc::SIGKILL).unwrap();
        let _ = mgr.wait(&id).await;
        assert_eq!(mgr.state(&id), ProcState::Exited(Exit { code: -1, signal: libc::SIGKILL }));
    }

    #[tokio::test]
    async fn list_is_newest_first() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let a = mgr.launch(spec(&["true"])).unwrap();
        let b = mgr.launch(spec(&["true"])).unwrap();
        let list = mgr.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, b);
        assert_eq!(list[1].id, a);
    }

    #[tokio::test]
    async fn pty_launch_captures_output() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let mut s = spec(&["sh", "-c", "echo ptyhello"]);
        s.pty = true;
        s.cols = 80;
        s.rows = 24;
        let id = mgr.launch(s).unwrap();
        let mut stream = mgr.subscribe(&id).unwrap();
        let got = read_until(&mut stream, "ptyhello").await;
        assert!(got.contains("ptyhello"), "got={got:?}");
        let _ = mgr.wait(&id).await;
    }

    #[tokio::test]
    async fn pty_stdin_echoes_through_terminal() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let mut s = spec(&["cat"]);
        s.pty = true;
        s.cols = 80;
        s.rows = 24;
        let id = mgr.launch(s).unwrap();
        let mut stream = mgr.subscribe(&id).unwrap();
        // resize is live on a PTY.
        mgr.resize(&id, 120, 40).unwrap();
        mgr.write(&id, b"ptyecho\n").await.unwrap();
        // The tty echoes input (and cat re-emits it), so we see it back.
        let got = read_until(&mut stream, "ptyecho").await;
        assert!(got.contains("ptyecho"), "got={got:?}");
        mgr.signal(&id, libc::SIGKILL).unwrap();
        let _ = mgr.wait(&id).await;
    }

    #[tokio::test]
    async fn resize_rejected_for_pipe_backed() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["sleep", "5"])).unwrap();
        assert!(mgr.resize(&id, 80, 24).is_err());
        mgr.signal(&id, libc::SIGKILL).unwrap();
        let _ = mgr.wait(&id).await;
    }
}
