// process — the OS-side process manager behind workspace.v1.
//
// Deliberately capnp-free so it's unit-testable on its own: launch a
// command, track it in a registry, capture merged stdout+stderr into a
// replayable buffer with a live broadcast tail, feed stdin, signal it,
// and await its exit. The capnp server layer (workspace.rs) is a thin
// adapter that maps method calls onto these primitives and fans the
// broadcast tail out to TextWriter sinks.
//
// Concurrency model: the manager and its handles are Send+Sync (Arc +
// std Mutex), and the per-process reader/waiter work runs on detached
// `tokio::spawn` tasks (byte plumbing only — no capnp), so the manager
// is usable both from the grain's current-thread LocalSet and from
// plain `#[tokio::test]`s. Forwarding a process's output to a (non-Send)
// capnp sink is the server's job, not the manager's.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

/// How much output we keep buffered per process for attach-replay, and
/// the broadcast tail depth. Bounded so a chatty, never-attached process
/// can't grow without limit; an attach replays at most this many bytes
/// of recent output. (v1: simple byte cap; a smarter ring/log comes with
/// the monitor grain.)
const BUFFER_CAP: usize = 256 * 1024;
const BROADCAST_DEPTH: usize = 1024;

/// What to launch. `argv` empty → the grain's default shell; `cwd` None →
/// the manager's default dir.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub pty: bool,
    // Carried for the PTY path (not yet implemented); ignored by the
    // pipe-backed v1 launch.
    #[allow(dead_code)]
    pub cols: u16,
    #[allow(dead_code)]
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
    /// All output captured so far (capped at BUFFER_CAP from the front).
    buffer: String,
    /// A live receiver kept solely to mint more via resubscribe(): doing
    /// the buffer snapshot and the resubscribe under this one lock — the
    /// same lock the readers append+broadcast under — gives an attach a
    /// gap-free, dup-free handoff (everything up to now is in `buffer`,
    /// everything after arrives on the new receiver).
    template: broadcast::Receiver<String>,
}

struct ProcHandle {
    id: String,
    pid: i32,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
    pty: bool,
    stdin: AsyncMutex<Option<ChildStdin>>,
    buffered: Arc<Mutex<Buffered>>,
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
/// subscribe time plus a tail receiver for everything after it.
pub struct OutputStream {
    pub backlog: String,
    pub tail: broadcast::Receiver<String>,
}

/// Registry of launched processes for one workspace grain.
pub struct ProcessManager {
    default_cwd: PathBuf,
    default_shell: String,
    next: AtomicU64,
    /// Insertion-ordered ids (oldest first) alongside the handles.
    procs: Mutex<(Vec<String>, HashMap<String, Arc<ProcHandle>>)>,
}

impl ProcessManager {
    pub fn new(default_cwd: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            default_cwd,
            default_shell: std::env::var("SHELL").unwrap_or_else(|_| "bash".into()),
            next: AtomicU64::new(1),
            procs: Mutex::new((Vec::new(), HashMap::new())),
        })
    }

    /// Spawn a process and register its handle. Returns the new id.
    pub fn launch(&self, spec: LaunchSpec) -> Result<String> {
        if spec.pty {
            // The wire contract carries the PTY surface, but v1 only
            // implements pipe-backed stdio. Be honest rather than
            // silently handing back a non-TTY.
            return Err(anyhow!("pty launches are not yet implemented (v1 is pipe-backed)"));
        }
        let argv: Vec<String> = if spec.argv.is_empty() {
            vec![self.default_shell.clone()]
        } else {
            spec.argv.clone()
        };
        let cwd = spec
            .cwd
            .clone()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cwd.clone());

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| anyhow!("spawn {:?}: {e}", argv[0]))?;

        let pid = child.id().map(|p| p as i32).unwrap_or(-1);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Output plumbing: one broadcast channel, two reader tasks
        // (stdout + stderr) merged into one capped buffer + tail. The
        // Senders live only in the reader tasks, so when both pipes hit
        // EOF the channel closes and attached streams see `Closed`.
        let (tx, template) = broadcast::channel::<String>(BROADCAST_DEPTH);
        let buffered = Arc::new(Mutex::new(Buffered { buffer: String::new(), template }));
        if let Some(out) = stdout {
            spawn_reader(out, tx.clone(), buffered.clone());
        }
        if let Some(err) = stderr {
            spawn_reader(err, tx.clone(), buffered.clone());
        }
        drop(tx); // readers hold the only Senders now.

        // Exit tracking: a waiter task records the final status into a
        // watch channel that info()/wait() read.
        let (exit_tx, exit_rx) = watch::channel::<Option<Exit>>(None);
        tokio::spawn(async move {
            let exit = match child.wait().await {
                Ok(s) => Exit { code: s.code().unwrap_or(-1), signal: exit_signal(&s) },
                Err(_) => Exit { code: -1, signal: 0 },
            };
            let _ = exit_tx.send(Some(exit));
        });

        let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed));
        let handle = Arc::new(ProcHandle {
            id: id.clone(),
            pid,
            argv,
            cwd: cwd.to_string_lossy().into_owned(),
            principal: spec.principal,
            started_at: now_rfc3339(),
            pty: spec.pty,
            stdin: AsyncMutex::new(stdin),
            buffered,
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

    /// Write to the process's stdin. Errors if the id is unknown or stdin
    /// has already been closed (e.g. the process exited).
    pub async fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let mut g = h.stdin.lock().await;
        match g.as_mut() {
            Some(stdin) => {
                stdin.write_all(data).await.map_err(|e| anyhow!("write stdin: {e}"))?;
                stdin.flush().await.map_err(|e| anyhow!("flush stdin: {e}"))
            }
            None => Err(anyhow!("stdin closed for {id}")),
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

    /// Resize a process's PTY. Always errors in v1 (no PTY support yet).
    pub fn resize(&self, id: &str, _cols: u16, _rows: u16) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        if h.pty {
            Err(anyhow!("resize: pty support not yet implemented"))
        } else {
            Err(anyhow!("resize: process {id} is pipe-backed, no pty to resize"))
        }
    }
}

fn spawn_reader<R>(mut r: R, tx: broadcast::Sender<String>, buffered: Arc<Mutex<Buffered>>)
where
    R: AsyncReadExt + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    // Append to the replay buffer and broadcast the chunk
                    // under one lock, so an attach can't slot in between
                    // and miss or double-count it.
                    let mut g = buffered.lock().unwrap();
                    g.buffer.push_str(&chunk);
                    if g.buffer.len() > BUFFER_CAP {
                        let mut cut = g.buffer.len() - BUFFER_CAP;
                        while cut < g.buffer.len() && !g.buffer.is_char_boundary(cut) {
                            cut += 1;
                        }
                        g.buffer = g.buffer.split_off(cut);
                    }
                    let _ = tx.send(chunk);
                }
            }
        }
    });
}

fn exit_signal(s: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        s.signal().unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        let _ = s;
        0
    }
}

fn now_rfc3339() -> String {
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
        // Emit a line, wait, emit another — so we can subscribe in between
        // and observe both the backlog and the live tail.
        let id = mgr
            .launch(spec(&["sh", "-c", "echo first; sleep 0.3; echo second"]))
            .unwrap();
        // Give the first line time to land in the buffer.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut stream = mgr.subscribe(&id).unwrap();
        assert!(stream.backlog.contains("first"), "backlog={:?}", stream.backlog);
        // The second line arrives on the live tail.
        let mut tail = String::new();
        loop {
            match stream.tail.recv().await {
                Ok(chunk) => {
                    tail.push_str(&chunk);
                    if tail.contains("second") {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(_)) => {}
            }
        }
        assert!(tail.contains("second"), "tail={tail:?}");
    }

    #[tokio::test]
    async fn write_to_stdin_roundtrips_through_cat() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let id = mgr.launch(spec(&["cat"])).unwrap();
        let mut stream = mgr.subscribe(&id).unwrap();
        mgr.write(&id, b"hello\n").await.unwrap();
        let mut got = String::new();
        loop {
            match stream.tail.recv().await {
                Ok(chunk) => {
                    got.push_str(&chunk);
                    if got.contains("hello") {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(_)) => {}
            }
        }
        assert!(got.contains("hello"), "got={got:?}");
        // Close cat by signalling, then confirm it exits.
        mgr.signal(&id, libc::SIGTERM).unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit.signal, libc::SIGTERM);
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
    async fn pty_launch_is_rejected_for_now() {
        let mgr = ProcessManager::new(std::env::temp_dir());
        let mut s = spec(&["bash"]);
        s.pty = true;
        assert!(mgr.launch(s).is_err());
    }
}
