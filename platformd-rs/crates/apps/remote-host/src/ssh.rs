// ssh — the SSH-backed process manager behind workspace.v1.
//
// The mirror of workspace-init's `process::ProcessManager`, but the
// bytes on the other end of each launch live on a machine darude does
// not run: an SSH exec (or PTY) channel instead of a local fork/exec.
// The *shape* is deliberately identical — a registry of tracked
// launches, each with an output record and an exit watch — so the capnp
// adapter (workspace.rs) marshals the same way it does for a local
// workspace, and workspace-monitor / agents attach to a remote host
// exactly as they do to a local one.
//
// Two process models live behind one registry (docs/remote-host.md):
//
//   * **Live** — a process that IS a child of an SSH channel: the pty
//     interactive path and the exec() run-to-completion path. Output
//     streams through the channel into a local spool + broadcast tail,
//     stdin/signal/resize go through the channel write half. Low
//     latency, full interactivity — but connection-scoped: a transport
//     drop ends it.
//
//   * **Detached** — the durable path for `launch(pty:false)`: the
//     command is `setsid`-launched on the host, writing to a host-side
//     logfile, with a pidfile and exitfile. The launch channel closes
//     immediately; the process survives disconnects (no SIGHUP, stdio
//     to a file), and we page the logfile / poll the pid over fresh
//     channels. Exact `kill(2)` for signals. No stdin (its stdin is
//     /dev/null — that's the honest cost of detaching). Detached procs
//     are persisted to the grain state dir and re-adopted on boot, so a
//     long job survives a grain hibernation, not just a network blip.
//
// One long-lived SSH transport per grain (SSH multiplexes channels); the
// CONNECT dance + handshake + auth happen at connect/reconnect time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use russh::client::{self, Handle};
use russh::keys::PrivateKeyWithHashAlg;
use russh::{ChannelMsg, Disconnect, Sig};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

use crate::config::{self, AuthMode, Config};

/// Replay-buffer cap (per live process) and broadcast tail depth.
const BUFFER_CAP: usize = 256 * 1024;
const BROADCAST_DEPTH: usize = 1024;
/// Full on-disk output spool cap per live process.
const SPOOL_CAP: u64 = 64 * 1024 * 1024;
/// Detached logfile disk guard (ulimit -f), in 512-byte blocks: ~256 MiB.
const DETACHED_CAP_BLOCKS: u64 = 512 * 1024;
/// How often the detached exit-poller checks a process's liveness.
const DETACHED_POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// The host directory holding detached procs' log/pid/exit files. `$HOME`
/// is expanded remotely (the grain doesn't know the remote home).
const DETACHED_DIR: &str = "\"$HOME/.cache/darude/proc\"";

/// What to launch on the remote host.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub pty: bool,
    pub cols: u16,
    pub rows: u16,
    pub principal: String,
}

/// Final status of an exited remote process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: i32,
    pub signal: i32,
}

/// Running/exited/unknown for one id — the exit-watch probe's read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcState {
    Unknown,
    Running,
    Exited(Exit),
}

/// Snapshot of one tracked remote process for info()/list().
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

/// A live subscription to a live process's output: backlog + tail.
pub struct OutputStream {
    pub backlog: Vec<u8>,
    pub tail: broadcast::Receiver<Bytes>,
}

/// One page of a process's output.
pub struct OutputSlice {
    pub data: Vec<u8>,
    pub total: u64,
    pub running: bool,
    pub truncated: bool,
}

struct Buffered {
    buffer: Vec<u8>,
    template: broadcast::Receiver<Bytes>,
    spool: Option<std::fs::File>,
    spooled: u64,
    spool_truncated: bool,
}

/// A live (channel-backed) process.
struct LiveProc {
    id: String,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
    pty: bool,
    /// The channel write half — stdin, signal, resize.
    write: AsyncMutex<russh::ChannelWriteHalf<client::Msg>>,
    /// Set once close_stdin has sent the channel EOF, making the close
    /// idempotent — russh would happily send CHANNEL_EOF twice, but
    /// what a second one does is the server's guess, so don't.
    stdin_eof: std::sync::atomic::AtomicBool,
    buffered: Arc<Mutex<Buffered>>,
    spool_path: PathBuf,
    exit_rx: watch::Receiver<Option<Exit>>,
}

/// A detached (setsid + host-logfile) process.
struct DetachedProc {
    id: String,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
    /// The host session/group-leader pid — the signal + liveness target.
    pid: i32,
    exit_rx: watch::Receiver<Option<Exit>>,
}

/// One registry entry.
#[derive(Clone)]
enum Proc {
    Live(Arc<LiveProc>),
    Detached(Arc<DetachedProc>),
}

impl Proc {
    fn exit_rx(&self) -> &watch::Receiver<Option<Exit>> {
        match self {
            Proc::Live(h) => &h.exit_rx,
            Proc::Detached(d) => &d.exit_rx,
        }
    }
    fn info(&self) -> ProcInfo {
        let exit = *self.exit_rx().borrow();
        let (id, pid, argv, cwd, principal, started_at) = match self {
            Proc::Live(h) => (&h.id, -1, &h.argv, &h.cwd, &h.principal, &h.started_at),
            Proc::Detached(d) => (&d.id, d.pid, &d.argv, &d.cwd, &d.principal, &d.started_at),
        };
        ProcInfo {
            id: id.clone(),
            pid,
            argv: argv.clone(),
            cwd: cwd.clone(),
            principal: principal.clone(),
            started_at: started_at.clone(),
            running: exit.is_none(),
            exit_code: exit.map(|e| e.code).unwrap_or(0),
        }
    }
}

/// A persisted detached process (grain state dir), so a long remote job
/// is re-adopted after a grain restart — the poller then re-observes its
/// real host state (still running → still durable; gone → fire watch).
#[derive(Clone, Serialize, Deserialize)]
struct DetachedRow {
    id: String,
    pid: i32,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
}

/// russh client handler: the host-key gate (TOFU-pin on first contact,
/// refuse a changed key — docs/remote-host.md).
struct ClientHandler {
    state_dir: PathBuf,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // A host certificate is pinned by the key it certifies: the pin
        // file has always held a bare public key, and that is what an
        // admin compares against `ssh-keyscan` output.
        let presented = match server_public_key.public_key().to_openssh() {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        let pinned = config::read_pinned_host_key(&self.state_dir);
        match config::host_key_decision(pinned.as_deref(), &presented) {
            config::HostKeyDecision::PinAndAccept => {
                if let Err(e) = config::pin_host_key(&self.state_dir, &presented) {
                    tracing::warn!("remote-host: pin host key: {e}");
                }
                tracing::info!("remote-host: pinned host key on first contact");
                Ok(true)
            }
            config::HostKeyDecision::Accept => Ok(true),
            config::HostKeyDecision::Reject => {
                tracing::warn!(
                    "remote-host: REFUSING changed host key — re-accept in the config UI"
                );
                Ok(false)
            }
        }
    }
}

/// The SSH-backed manager: the live transport plus the process registry.
pub struct RemoteManager {
    state_dir: PathBuf,
    proxy: Option<String>,
    spool_dir: PathBuf,
    next: AtomicU64,
    procs: Mutex<(Vec<String>, HashMap<String, Proc>)>,
    conn: AsyncMutex<Option<Arc<Handle<ClientHandler>>>>,
}

impl RemoteManager {
    pub fn new(state_dir: PathBuf, proxy: Option<String>) -> Arc<Self> {
        let spool_dir = state_dir.join("run/proc-out");
        let _ = std::fs::remove_dir_all(&spool_dir);
        if let Err(e) = std::fs::create_dir_all(&spool_dir) {
            tracing::warn!("remote-host: spool dir {}: {e}", spool_dir.display());
        }
        Arc::new(Self {
            state_dir,
            proxy,
            spool_dir,
            next: AtomicU64::new(1),
            procs: Mutex::new((Vec::new(), HashMap::new())),
            conn: AsyncMutex::new(None),
        })
    }

    // --- connection ------------------------------------------------------

    async fn connection(&self) -> Result<Arc<Handle<ClientHandler>>> {
        let mut guard = self.conn.lock().await;
        if let Some(h) = guard.as_ref() {
            if !h.is_closed() {
                return Ok(h.clone());
            }
        }
        let cfg = config::load(&self.state_dir);
        if !cfg.configured() {
            return Err(anyhow!(
                "remote-host: not configured — set the host, user, and enroll the key \
                 in the grain's web UI"
            ));
        }
        let handle = Arc::new(self.dial_and_auth(&cfg).await?);
        *guard = Some(handle.clone());
        Ok(handle)
    }

    async fn dial_and_auth(&self, cfg: &Config) -> Result<Handle<ClientHandler>> {
        let tcp = crate::connect::dial(self.proxy.as_deref(), &cfg.host, cfg.port)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let config = Arc::new(client::Config::default());
        let handler = ClientHandler { state_dir: self.state_dir.clone() };
        let mut handle = client::connect_stream(config, tcp, handler)
            .await
            .map_err(|e| anyhow!("ssh handshake with {}:{}: {e}", cfg.host, cfg.port))?;
        let authed = match cfg.auth {
            AuthMode::Key => {
                let key = config::load_or_mint_key(&self.state_dir)?;
                let kh = PrivateKeyWithHashAlg::new(Arc::new(key), None);
                handle
                    .authenticate_publickey(&cfg.user, kh)
                    .await
                    .map_err(|e| anyhow!("publickey auth as {}: {e}", cfg.user))?
            }
            AuthMode::Password => {
                let pw = config::load_password(&self.state_dir);
                handle
                    .authenticate_password(&cfg.user, pw)
                    .await
                    .map_err(|e| anyhow!("password auth as {}: {e}", cfg.user))?
            }
        };
        if !authed.success() {
            return Err(anyhow!(
                "remote-host: authentication refused as {} — is the public key enrolled in \
                 the host's authorized_keys?",
                cfg.user
            ));
        }
        tracing::info!("remote-host: connected to {}:{} as {}", cfg.host, cfg.port, cfg.user);
        Ok(handle)
    }

    async fn drop_connection(&self) {
        let mut guard = self.conn.lock().await;
        if let Some(h) = guard.take() {
            let _ = h.disconnect(Disconnect::ByApplication, "", "").await;
        }
    }

    /// Connectivity probe for the config UI's "test connection".
    pub async fn probe(&self) -> Result<String> {
        let out = self.run_capture("uname -sr 2>/dev/null || true").await?;
        let uname = out.trim().to_string();
        Ok(if uname.is_empty() { "connected".into() } else { uname })
    }

    // --- live launch (pty / exec) ---------------------------------------

    /// Launch a live (channel-backed) command — the pty interactive path
    /// and the exec() run-to-completion path. Registers a tracked handle.
    pub async fn launch(&self, spec: LaunchSpec) -> Result<String> {
        let handle = self.connection().await?;
        let ch = match handle.channel_open_session().await {
            Ok(c) => c,
            Err(e) => {
                self.drop_connection().await;
                return Err(anyhow!("open ssh channel: {e}"));
            }
        };
        let command = build_remote_command(&spec);
        let (read_half, write_half) = ch.split();
        if spec.pty {
            write_half
                .request_pty(false, "xterm-256color", spec.cols as u32, spec.rows as u32, 0, 0, &[])
                .await?;
        }
        write_half.exec(true, command.into_bytes()).await?;

        let id = self.next_id();
        let (tx, template) = broadcast::channel::<Bytes>(BROADCAST_DEPTH);
        let spool_path = self.spool_dir.join(format!("{id}.out"));
        let spool = std::fs::File::create(&spool_path).ok();
        let buffered = Arc::new(Mutex::new(Buffered {
            buffer: Vec::new(),
            spool_truncated: spool.is_none(),
            spool,
            spooled: 0,
            template,
        }));
        let (exit_tx, exit_rx) = watch::channel::<Option<Exit>>(None);
        {
            let buffered = buffered.clone();
            tokio::spawn(pump_channel(read_half, tx, buffered, exit_tx));
        }
        let proc = Arc::new(LiveProc {
            id: id.clone(),
            argv: spec.argv,
            cwd: spec.cwd.unwrap_or_default(),
            principal: spec.principal,
            started_at: now_epoch(),
            pty: spec.pty,
            write: AsyncMutex::new(write_half),
            stdin_eof: std::sync::atomic::AtomicBool::new(false),
            buffered,
            spool_path,
            exit_rx,
        });
        self.insert(id.clone(), Proc::Live(proc));
        Ok(id)
    }

    // --- detached launch (setsid + host logfile) ------------------------

    /// Launch a durable, detached command: `setsid` on the host, output
    /// to a host logfile, tracked by pid. Survives disconnects and grain
    /// hibernation. Returns the tracked id.
    pub async fn launch_detached(self: &Arc<Self>, spec: LaunchSpec) -> Result<String> {
        let id = self.next_id();
        let command = build_detached_command(&spec, &id);
        let out = self.run_capture(&command).await?;
        let pid: i32 = out.trim().parse().map_err(|_| {
            anyhow!("detached launch: could not read remote pid (got {:?})", out.trim())
        })?;
        let (exit_tx, exit_rx) = watch::channel::<Option<Exit>>(None);
        let proc = Arc::new(DetachedProc {
            id: id.clone(),
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone().unwrap_or_default(),
            principal: spec.principal.clone(),
            started_at: now_epoch(),
            pid,
            exit_rx,
        });
        self.insert(id.clone(), Proc::Detached(proc.clone()));
        self.persist_detached(&DetachedRow {
            id: id.clone(),
            pid,
            argv: spec.argv,
            cwd: spec.cwd.unwrap_or_default(),
            principal: spec.principal,
            started_at: proc.started_at.clone(),
        });
        self.spawn_detached_poller(id.clone(), pid, exit_tx);
        Ok(id)
    }

    /// Re-adopt detached processes persisted before a grain restart:
    /// re-register each and start its poller, which re-checks the real
    /// host state on the next connection. This is what makes a long
    /// detached job survive grain hibernation, not just a network blip.
    pub fn reload_detached(self: &Arc<Self>) {
        for row in self.load_detached_rows() {
            let (exit_tx, exit_rx) = watch::channel::<Option<Exit>>(None);
            let proc = Arc::new(DetachedProc {
                id: row.id.clone(),
                argv: row.argv,
                cwd: row.cwd,
                principal: row.principal,
                started_at: row.started_at,
                pid: row.pid,
                exit_rx,
            });
            self.insert(row.id.clone(), Proc::Detached(proc));
            self.spawn_detached_poller(row.id.clone(), row.pid, exit_tx);
        }
    }

    /// The exit poller for one detached process: every DETACHED_POLL,
    /// check liveness on the host; on exit, record the code, prune the
    /// persisted row, and stop. Runs on the grain's LocalSet.
    fn spawn_detached_poller(
        self: &Arc<Self>,
        id: String,
        pid: i32,
        exit_tx: watch::Sender<Option<Exit>>,
    ) {
        let mgr = self.clone();
        tokio::task::spawn_local(async move {
            let cmd = detached_poll_cmd(pid, &id);
            loop {
                match mgr.run_capture(&cmd).await {
                    Ok(s) if s.trim_start().starts_with("RUNNING") => {
                        tokio::time::sleep(DETACHED_POLL).await;
                    }
                    Ok(s) => {
                        // "EXIT <code>" — or the poll couldn't read it.
                        let code = s
                            .trim()
                            .strip_prefix("EXIT")
                            .map(|c| c.trim().parse().unwrap_or(-1))
                            .unwrap_or(-1);
                        let _ = exit_tx.send(Some(Exit { code, signal: 0 }));
                        mgr.prune_detached(&id);
                        break;
                    }
                    Err(_) => {
                        // Connection down: keep the process (it's
                        // detached, still alive on the host) and retry.
                        tokio::time::sleep(DETACHED_POLL * 2).await;
                    }
                }
            }
        });
    }

    // --- registry --------------------------------------------------------

    fn next_id(&self) -> String {
        format!("r{}", self.next.fetch_add(1, Ordering::Relaxed))
    }

    fn insert(&self, id: String, proc: Proc) {
        let mut g = self.procs.lock().unwrap();
        if !g.1.contains_key(&id) {
            g.0.push(id.clone());
        }
        g.1.insert(id, proc);
    }

    fn get(&self, id: &str) -> Option<Proc> {
        self.procs.lock().unwrap().1.get(id).cloned()
    }

    pub fn info(&self, id: &str) -> Option<ProcInfo> {
        self.get(id).map(|p| p.info())
    }

    pub fn list(&self) -> Vec<ProcInfo> {
        let g = self.procs.lock().unwrap();
        g.0.iter().rev().filter_map(|id| g.1.get(id)).map(|p| p.info()).collect()
    }

    /// Running/exited/unknown — the exit-watch probe's read.
    pub fn state(&self, id: &str) -> ProcState {
        match self.get(id) {
            None => ProcState::Unknown,
            Some(p) => match *p.exit_rx().borrow() {
                None => ProcState::Running,
                Some(e) => ProcState::Exited(e),
            },
        }
    }

    /// Subscribe to a LIVE process's output (backlog + tail). Returns
    /// None for a detached or unknown id — attach() polls read_output for
    /// those.
    pub fn subscribe(&self, id: &str) -> Option<OutputStream> {
        match self.get(id)? {
            Proc::Live(h) => {
                let g = h.buffered.lock().unwrap();
                Some(OutputStream { backlog: g.buffer.clone(), tail: g.template.resubscribe() })
            }
            Proc::Detached(_) => None,
        }
    }

    /// Page a process's output. Live: the local spool. Detached: the
    /// host logfile (`wc -c` for total, `tail -c | head -c` for the
    /// slice).
    pub async fn read_output(&self, id: &str, offset: u64, limit: usize) -> Result<OutputSlice> {
        match self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))? {
            Proc::Live(h) => read_local_spool(&h, offset, limit),
            Proc::Detached(d) => self.read_host_log(&d, offset, limit).await,
        }
    }

    async fn read_host_log(
        &self,
        d: &DetachedProc,
        offset: u64,
        limit: usize,
    ) -> Result<OutputSlice> {
        let log = log_expr(&d.id);
        let total: u64 = self
            .run_capture(&format!("wc -c < {log} 2>/dev/null || echo 0"))
            .await?
            .trim()
            .parse()
            .unwrap_or(0);
        let running = d.exit_rx.borrow().is_none();
        let start = offset.min(total);
        let want = (total - start).min(limit as u64);
        let data = if want > 0 {
            self.run_capture_bytes(&format!(
                "tail -c +{} {log} 2>/dev/null | head -c {}",
                start + 1,
                want
            ))
            .await?
        } else {
            Vec::new()
        };
        Ok(OutputSlice { data, total, running, truncated: false })
    }

    /// Write to a live process's stdin. Detached processes have no stdin
    /// (their stdin is /dev/null) — a clear error names the fix.
    pub async fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        match self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))? {
            Proc::Live(h) => {
                let w = h.write.lock().await;
                w.data(data).await.map_err(|e| anyhow!("write stdin: {e}"))
            }
            Proc::Detached(_) => Err(anyhow!(
                "stdin unavailable on a detached process — launch with pty for an \
                 interactive session"
            )),
        }
    }

    /// Close a live process's stdin: send the SSH channel EOF, which the
    /// remote sshd turns into a stdin close — the read-to-EOF consumer
    /// (sort, wc, cat > file) finishes instead of hanging. Idempotent
    /// via `stdin_eof`. PTY sessions refuse, like the local grain: a
    /// terminal's EOF is the VEOF byte, not a channel event. Detached
    /// processes launch with stdin on /dev/null, so theirs was closed
    /// by construction — Ok, nothing to do.
    pub async fn close_stdin(&self, id: &str) -> Result<()> {
        match self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))? {
            Proc::Live(h) => {
                if h.pty {
                    return Err(anyhow!(
                        "a PTY has no stdin close; send EOF by writing the VEOF byte \
                         0x04 (Ctrl-D) at the start of a line"
                    ));
                }
                if h.stdin_eof.swap(true, Ordering::SeqCst) {
                    return Ok(());
                }
                let w = h.write.lock().await;
                w.eof().await.map_err(|e| anyhow!("stdin eof: {e}"))
            }
            Proc::Detached(_) => Ok(()),
        }
    }

    /// Signal a process. Live: the SSH signal message (support varies by
    /// server). Detached: an exact `kill(2)` on the host, to the whole
    /// process group.
    pub async fn signal(&self, id: &str, sig: i32) -> Result<()> {
        match self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))? {
            Proc::Live(h) => {
                if h.exit_rx.borrow().is_some() {
                    return Ok(());
                }
                let w = h.write.lock().await;
                let _ = w.signal(sig_name(sig)).await;
                Ok(())
            }
            Proc::Detached(d) => {
                if d.exit_rx.borrow().is_some() {
                    return Ok(());
                }
                // Group then leader; ignore "no such process" races.
                let _ = self
                    .run_capture(&format!(
                        "kill -{sig} -{pid} 2>/dev/null; kill -{sig} {pid} 2>/dev/null; true",
                        sig = sig,
                        pid = d.pid
                    ))
                    .await;
                Ok(())
            }
        }
    }

    pub async fn wait(&self, id: &str) -> Result<Exit> {
        let p = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let mut rx = p.exit_rx().clone();
        loop {
            if let Some(e) = *rx.borrow() {
                return Ok(e);
            }
            if rx.changed().await.is_err() {
                return Err(anyhow!("exit watcher dropped for {id}"));
            }
        }
    }

    pub async fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        match self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))? {
            Proc::Live(h) if h.pty => {
                let w = h.write.lock().await;
                w.window_change(cols as u32, rows as u32, 0, 0)
                    .await
                    .map_err(|e| anyhow!("resize: {e}"))
            }
            Proc::Live(_) => Err(anyhow!("resize: process {id} is pipe-backed, no pty to resize")),
            Proc::Detached(_) => Err(anyhow!("resize: detached process has no pty")),
        }
    }

    // --- detached persistence -------------------------------------------

    fn detached_file(&self) -> PathBuf {
        self.state_dir.join("detached.json")
    }

    fn load_detached_rows(&self) -> Vec<DetachedRow> {
        std::fs::read_to_string(self.detached_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn persist_detached(&self, row: &DetachedRow) {
        let mut rows = self.load_detached_rows();
        rows.retain(|r| r.id != row.id);
        rows.push(row.clone());
        if let Ok(s) = serde_json::to_string(&rows) {
            let _ = std::fs::write(self.detached_file(), s);
        }
    }

    fn prune_detached(&self, id: &str) {
        let mut rows = self.load_detached_rows();
        let before = rows.len();
        rows.retain(|r| r.id != id);
        if rows.len() != before {
            if let Ok(s) = serde_json::to_string(&rows) {
                let _ = std::fs::write(self.detached_file(), s);
            }
        }
    }

    // --- file exchange (SFTP, exec fallback) — unchanged ----------------

    pub async fn read_file(&self, path: &str, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
        match self.sftp_read(path, offset, limit).await {
            Ok(v) => Ok(v),
            Err(SftpUnavailable::NoSubsystem) => self.exec_read(path, offset, limit).await,
            Err(SftpUnavailable::Io(e)) => Err(anyhow!("{e}")),
        }
    }

    pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        match self.sftp_write(path, data).await {
            Ok(()) => Ok(()),
            Err(SftpUnavailable::NoSubsystem) => self.exec_write(path, data).await,
            Err(SftpUnavailable::Io(e)) => Err(anyhow!("{e}")),
        }
    }

    // --- fs.v1 provider face (docs/fs-caps.md) --------------------------
    // The metadata/tree ops the FUSE-bridge mount needs, over SFTP (no
    // exec fallback — the fs.v1 face requires the subsystem; readFile/
    // writeFile still fall back via read_file/write_file above). Every
    // op opens a fresh SFTP channel, matching read_file/write_file — the
    // grain is not on a hot path and this keeps the session stateless
    // across hibernation.

    pub async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let sftp = self.open_sftp_any().await?;
        let rd = sftp.read_dir(norm(path)).await.map_err(|e| anyhow!("readdir {path}: {e}"))?;
        let mut out = Vec::new();
        for ent in rd {
            let name = ent.file_name();
            // SFTP returns "." / ".." in some servers; the fs.v1 contract
            // is bare names within the dir.
            if name == "." || name == ".." {
                continue;
            }
            out.push(RemoteEntry::from_meta(name, &ent.metadata()));
        }
        Ok(out)
    }

    pub async fn stat(&self, path: &str) -> Result<RemoteEntry> {
        let sftp = self.open_sftp_any().await?;
        let meta = sftp.metadata(norm(path)).await.map_err(|e| anyhow!("stat {path}: {e}"))?;
        let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("").to_string();
        Ok(RemoteEntry::from_meta(name, &meta))
    }

    /// stat, with "missing" as an answer instead of an error — the
    /// workspace.v1 stat contract (existence checks are the point).
    /// Any other failure (no SFTP, permission, transport) still errors.
    pub async fn stat_opt(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let sftp = self.open_sftp_any().await?;
        match sftp.metadata(norm(path)).await {
            Ok(meta) => {
                let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("").to_string();
                Ok(Some(RemoteEntry::from_meta(name, &meta)))
            }
            Err(russh_sftp::client::error::Error::Status(s))
                if s.status_code == russh_sftp::protocol::StatusCode::NoSuchFile =>
            {
                Ok(None)
            }
            Err(e) => Err(anyhow!("stat {path}: {e}")),
        }
    }

    pub async fn mkdir(&self, path: &str) -> Result<()> {
        let sftp = self.open_sftp_any().await?;
        // Create parents, idempotent (mirrors sftp_write's parent walk).
        let mut acc = String::new();
        for seg in path.split('/') {
            if seg.is_empty() {
                continue;
            }
            acc.push('/');
            acc.push_str(seg);
            let _ = sftp.create_dir(acc.clone()).await;
        }
        // Verify it exists as a directory (create_dir errors we swallowed
        // above include "already exists", but a real failure must surface).
        match sftp.metadata(norm(path)).await {
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(anyhow!("mkdir {path}: exists as a file")),
            Err(e) => Err(anyhow!("mkdir {path}: {e}")),
        }
    }

    pub async fn remove(&self, path: &str, recursive: bool) -> Result<()> {
        let sftp = self.open_sftp_any().await?;
        let meta = sftp.metadata(norm(path)).await.map_err(|e| anyhow!("remove {path}: {e}"))?;
        if meta.is_dir() {
            if recursive {
                // SFTP has no recursive delete; shell it out (robust, and
                // the exec channel is always available where SFTP is).
                let code_ok = self
                    .run_capture(&format!("rm -rf {} && echo ok", shell_quote(path)))
                    .await
                    .map(|s| s.trim() == "ok")
                    .unwrap_or(false);
                return if code_ok { Ok(()) } else { Err(anyhow!("remove -r {path}: failed")) };
            }
            sftp.remove_dir(norm(path)).await.map_err(|e| anyhow!("rmdir {path}: {e}"))
        } else {
            sftp.remove_file(norm(path)).await.map_err(|e| anyhow!("rm {path}: {e}"))
        }
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let sftp = self.open_sftp_any().await?;
        // Create the destination's parent dirs (the fs.v1 rename contract).
        if let Some(parent) = parent_dir(to) {
            let mut acc = String::new();
            for seg in parent.split('/') {
                if seg.is_empty() {
                    continue;
                }
                acc.push('/');
                acc.push_str(seg);
                let _ = sftp.create_dir(acc.clone()).await;
            }
        }
        // Overwrite a same-name destination (rename(2) semantics); SFTP
        // rename fails if the target exists, so clear it first.
        let _ = sftp.remove_file(norm(to)).await;
        sftp.rename(norm(from), norm(to)).await.map_err(|e| anyhow!("rename {from}->{to}: {e}"))
    }

    /// open_sftp with the error flattened to anyhow — for the fs.v1
    /// face, which (unlike read_file/write_file) has no exec fallback.
    async fn open_sftp_any(&self) -> Result<russh_sftp::client::SftpSession> {
        self.open_sftp().await.map_err(|e| match e {
            SftpUnavailable::NoSubsystem => anyhow!("remote has no SFTP subsystem"),
            SftpUnavailable::Io(s) => anyhow!("sftp: {s}"),
        })
    }

    async fn open_sftp(&self) -> Result<russh_sftp::client::SftpSession, SftpUnavailable> {
        let handle = self.connection().await.map_err(|e| SftpUnavailable::Io(e.to_string()))?;
        let mut ch = handle
            .channel_open_session()
            .await
            .map_err(|e| SftpUnavailable::Io(format!("open channel: {e}")))?;
        if ch.request_subsystem(true, "sftp").await.is_err() {
            return Err(SftpUnavailable::NoSubsystem);
        }
        // `request_subsystem` only SENDS the request. With want_reply the
        // server answers CHANNEL_SUCCESS/FAILURE before any subsystem
        // bytes, so read that here: a host without SFTP then fails over
        // to the exec path immediately instead of waiting out the SFTP
        // INIT timeout (10 s) on every read_file/write_file.
        loop {
            match ch.wait().await {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::Failure) | Some(ChannelMsg::Close) | Some(ChannelMsg::Eof) => {
                    return Err(SftpUnavailable::NoSubsystem)
                }
                None => return Err(SftpUnavailable::NoSubsystem),
                Some(_) => continue,
            }
        }
        russh_sftp::client::SftpSession::new(ch.into_stream())
            .await
            .map_err(|_| SftpUnavailable::NoSubsystem)
    }

    async fn sftp_read(
        &self,
        path: &str,
        offset: u64,
        limit: usize,
    ) -> Result<(Vec<u8>, u64), SftpUnavailable> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let sftp = self.open_sftp().await?;
        let meta = sftp
            .metadata(path)
            .await
            .map_err(|e| SftpUnavailable::Io(format!("stat {path}: {e}")))?;
        if meta.is_dir() {
            return Err(SftpUnavailable::Io(format!("{path}: is a directory")));
        }
        let total = meta.size.unwrap_or(0);
        let mut f =
            sftp.open(path).await.map_err(|e| SftpUnavailable::Io(format!("open {path}: {e}")))?;
        if offset > 0 {
            f.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| SftpUnavailable::Io(format!("seek {path}: {e}")))?;
        }
        let want = if limit == 0 { total.saturating_sub(offset) as usize } else { limit };
        let mut data = Vec::new();
        f.take(want as u64)
            .read_to_end(&mut data)
            .await
            .map_err(|e| SftpUnavailable::Io(format!("read {path}: {e}")))?;
        Ok((data, total))
    }

    async fn sftp_write(&self, path: &str, data: &[u8]) -> Result<(), SftpUnavailable> {
        use tokio::io::AsyncWriteExt;
        let sftp = self.open_sftp().await?;
        if let Some(parent) = parent_dir(path) {
            let mut acc = String::new();
            for seg in parent.split('/') {
                if seg.is_empty() {
                    acc.push('/');
                    continue;
                }
                if !acc.ends_with('/') {
                    acc.push('/');
                }
                acc.push_str(seg);
                let _ = sftp.create_dir(acc.clone()).await;
            }
        }
        let mut f = sftp
            .create(path)
            .await
            .map_err(|e| SftpUnavailable::Io(format!("create {path}: {e}")))?;
        f.write_all(data).await.map_err(|e| SftpUnavailable::Io(format!("write {path}: {e}")))?;
        f.shutdown().await.map_err(|e| SftpUnavailable::Io(format!("flush {path}: {e}")))?;
        Ok(())
    }

    async fn exec_read(&self, path: &str, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
        let q = shell_quote(path);
        let total: u64 = self
            .run_capture(&format!("wc -c < {q} 2>/dev/null || echo 0"))
            .await?
            .trim()
            .parse()
            .unwrap_or(0);
        let count = if limit == 0 { total.saturating_sub(offset) } else { limit as u64 };
        let data = self
            .run_capture_bytes(&format!(
                "tail -c +{} {q} 2>/dev/null | head -c {}",
                offset + 1,
                count
            ))
            .await?;
        Ok((data, total))
    }

    async fn exec_write(&self, path: &str, data: &[u8]) -> Result<()> {
        let q = shell_quote(path);
        let mkparent = parent_dir(path)
            .map(|p| format!("mkdir -p {} && ", shell_quote(&p)))
            .unwrap_or_default();
        let handle = self.connection().await?;
        let ch = handle.channel_open_session().await?;
        let (mut read_half, write_half) = ch.split();
        write_half.exec(true, format!("{mkparent}cat > {q}").into_bytes()).await?;
        write_half.data(data).await.map_err(|e| anyhow!("pipe write: {e}"))?;
        write_half.eof().await.map_err(|e| anyhow!("eof: {e}"))?;
        let mut code = 0i32;
        while let Some(msg) = read_half.wait().await {
            match msg {
                ChannelMsg::ExitStatus { exit_status } => code = exit_status as i32,
                ChannelMsg::Close | ChannelMsg::Eof => break,
                _ => {}
            }
        }
        if code != 0 {
            return Err(anyhow!("write {path}: remote exit {code}"));
        }
        Ok(())
    }

    /// Run a command on the remote host to completion, returning merged
    /// stdout+stderr as bytes. The primitive behind remote search/glob,
    /// the detached wrapper, and the file-op fallbacks.
    pub async fn run_capture_bytes(&self, command: &str) -> Result<Vec<u8>> {
        let handle = self.connection().await?;
        let mut ch = handle.channel_open_session().await?;
        ch.exec(true, command.as_bytes()).await?;
        let mut out = Vec::new();
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => out.extend_from_slice(&data),
                ChannelMsg::ExitStatus { .. } | ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(out)
    }

    async fn run_capture(&self, command: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run_capture_bytes(command).await?).into_owned())
    }
}

/// Read a page of a live process's local spool (sync file IO).
fn read_local_spool(h: &LiveProc, offset: u64, limit: usize) -> Result<OutputSlice> {
    use std::io::{Read, Seek, SeekFrom};
    let (total, truncated) = {
        let g = h.buffered.lock().unwrap();
        (g.spooled, g.spool_truncated)
    };
    let running = h.exit_rx.borrow().is_none();
    let start = offset.min(total);
    let want = (total - start).min(limit as u64) as usize;
    let mut data = Vec::with_capacity(want);
    if want > 0 {
        let mut f = std::fs::File::open(&h.spool_path).map_err(|e| anyhow!("open spool: {e}"))?;
        f.seek(SeekFrom::Start(start)).map_err(|e| anyhow!("seek spool: {e}"))?;
        f.take(want as u64).read_to_end(&mut data).map_err(|e| anyhow!("read spool: {e}"))?;
    }
    Ok(OutputSlice { data, total, running, truncated })
}

enum SftpUnavailable {
    NoSubsystem,
    Io(String),
}

/// Drain a live channel's read half into the shared buffer/spool/
/// broadcast, and record the exit status.
async fn pump_channel(
    mut read_half: russh::ChannelReadHalf,
    tx: broadcast::Sender<Bytes>,
    buffered: Arc<Mutex<Buffered>>,
    exit_tx: watch::Sender<Option<Exit>>,
) {
    let mut code: i32 = 0;
    let mut signal: i32 = 0;
    let mut saw_status = false;
    while let Some(msg) = read_half.wait().await {
        match msg {
            ChannelMsg::Data { data } => push_chunk(&buffered, &tx, &data),
            ChannelMsg::ExtendedData { data, .. } => push_chunk(&buffered, &tx, &data),
            ChannelMsg::ExitStatus { exit_status } => {
                code = exit_status as i32;
                saw_status = true;
            }
            ChannelMsg::ExitSignal { signal_name, .. } => {
                signal = sig_number(&signal_name);
                code = -1;
                saw_status = true;
            }
            ChannelMsg::Close | ChannelMsg::Eof => break,
            _ => {}
        }
    }
    if !saw_status {
        code = -1;
    }
    let _ = exit_tx.send(Some(Exit { code, signal }));
}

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

// --- command builders (pure, unit-tested) --------------------------------

/// Build a live remote command: empty argv → login shell; else a `cd;
/// export; exec argv` wrapper so cwd/env work on a stock sshd.
fn build_remote_command(spec: &LaunchSpec) -> String {
    let mut parts = Vec::new();
    if let Some(cwd) = spec.cwd.as_deref().filter(|c| !c.is_empty()) {
        parts.push(format!("cd {} &&", shell_quote(cwd)));
    }
    for (k, v) in &spec.env {
        if is_env_name(k) {
            parts.push(format!("export {}={} &&", k, shell_quote(v)));
        }
    }
    if spec.argv.is_empty() {
        parts.push("exec \"$SHELL\" -l".to_string());
    } else {
        let quoted: Vec<String> = spec.argv.iter().map(|a| shell_quote(a)).collect();
        parts.push(format!("exec {}", quoted.join(" ")));
    }
    parts.join(" ")
}

/// Build the detached launch command: `setsid` a wrapper that runs the
/// command with stdio to a host logfile and records its exit, prints the
/// session-leader pid. The wrapper is quoted whole (single sh escaping),
/// so the caller's argv/env quoting nests cleanly.
fn build_detached_command(spec: &LaunchSpec, id: &str) -> String {
    let log = log_expr(id);
    let exit = exit_expr(id);
    let pid = pid_expr(id);

    let mut inner = format!("ulimit -f {DETACHED_CAP_BLOCKS} 2>/dev/null || true; ");
    match spec.cwd.as_deref().filter(|c| !c.is_empty()) {
        Some(cwd) => {
            inner.push_str(&format!("cd {} 2>/dev/null || cd \"$HOME\"; ", shell_quote(cwd)))
        }
        None => inner.push_str("cd \"$HOME\"; "),
    }
    for (k, v) in &spec.env {
        if is_env_name(k) {
            inner.push_str(&format!("export {}={}; ", k, shell_quote(v)));
        }
    }
    if spec.argv.is_empty() {
        inner.push_str("true");
    } else {
        let quoted: Vec<String> = spec.argv.iter().map(|a| shell_quote(a)).collect();
        inner.push_str(&quoted.join(" "));
    }
    inner.push_str(&format!("; printf %s \"$?\" > {exit}"));

    format!(
        "mkdir -p {dir}; setsid /bin/sh -c {inner} </dev/null >{log} 2>&1 & \
         p=$!; printf %s \"$p\" > {pid}; printf '%s\\n' \"$p\"",
        dir = DETACHED_DIR,
        inner = shell_quote(&inner),
        log = log,
        pid = pid,
    )
}

/// The liveness/exit poll command for a detached pid.
fn detached_poll_cmd(pid: i32, id: &str) -> String {
    format!(
        "if kill -0 {pid} 2>/dev/null; then echo RUNNING; \
         else printf 'EXIT '; cat {exit} 2>/dev/null || echo -1; fi",
        pid = pid,
        exit = exit_expr(id),
    )
}

/// Quoted shell expressions for a detached proc's host files. `$HOME` is
/// expanded remotely; `id` is `r<n>` (safe, no metacharacters).
fn log_expr(id: &str) -> String {
    format!("\"$HOME/.cache/darude/proc/{id}.log\"")
}
fn exit_expr(id: &str) -> String {
    format!("\"$HOME/.cache/darude/proc/{id}.exit\"")
}
fn pid_expr(id: &str) -> String {
    format!("\"$HOME/.cache/darude/proc/{id}.pid\"")
}

/// Single-quote a string for POSIX sh.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Public re-export for the workspace adapter's remote search/glob
/// builders (they run untrusted patterns/paths on the host).
pub fn shell_quote_pub(s: &str) -> String {
    shell_quote(s)
}

fn is_env_name(k: &str) -> bool {
    !k.is_empty()
        && k.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false)
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parent_dir(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    trimmed.rfind('/').map(|i| if i == 0 { "/".to_string() } else { trimmed[..i].to_string() })
}

/// A directory entry as the fs.v1 provider face reports it — the SFTP
/// metadata projected onto fs.v1's Entry vocabulary (docs/fs-caps.md).
pub struct RemoteEntry {
    pub name: String,
    /// "file", "dir", or "symlink".
    pub kind: &'static str,
    pub size: u64,
    pub mtime_ms: u64,
}

impl RemoteEntry {
    fn from_meta(name: String, m: &russh_sftp::protocol::FileAttributes) -> Self {
        use russh_sftp::protocol::FileType;
        let kind = match m.file_type() {
            FileType::Dir => "dir",
            FileType::Symlink => "symlink",
            _ => "file",
        };
        RemoteEntry {
            name,
            kind,
            size: m.size.unwrap_or(0),
            // SFTP mtime is unix SECONDS; fs.v1 wants millis.
            mtime_ms: m.mtime.map(|s| s as u64 * 1000).unwrap_or(0),
        }
    }
}

/// Map an fs.v1 relative path (rooted at this cap's tree) to the SFTP
/// path. The fs.v1 root "" is the remote login directory (".": SFTP
/// resolves a relative path against the session's start dir); deeper
/// paths ride relative so the whole view is confined to the home tree.
fn norm(rel: &str) -> String {
    let r = rel.trim_start_matches('/');
    if r.is_empty() {
        ".".to_string()
    } else {
        r.to_string()
    }
}

fn sig_name(sig: i32) -> Sig {
    match sig {
        1 => Sig::HUP,
        2 => Sig::INT,
        3 => Sig::QUIT,
        6 => Sig::ABRT,
        9 => Sig::KILL,
        14 => Sig::ALRM,
        15 => Sig::TERM,
        n => Sig::Custom(format!("{n}")),
    }
}

fn sig_number(sig: &Sig) -> i32 {
    match sig {
        Sig::HUP => 1,
        Sig::INT => 2,
        Sig::QUIT => 3,
        Sig::ILL => 4,
        Sig::ABRT => 6,
        Sig::FPE => 8,
        Sig::KILL => 9,
        Sig::SEGV => 11,
        Sig::PIPE => 13,
        Sig::ALRM => 14,
        Sig::TERM => 15,
        Sig::USR1 => 10,
        Sig::Custom(s) => s.parse().unwrap_or(0),
    }
}

fn now_epoch() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{now}")
}

#[cfg(test)]
#[path = "ssh_loopback.rs"]
mod loopback;

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(argv: &[&str]) -> LaunchSpec {
        LaunchSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            env: Vec::new(),
            pty: false,
            cols: 0,
            rows: 0,
            principal: "tester@local".into(),
        }
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn build_command_login_shell_when_argv_empty() {
        assert_eq!(build_remote_command(&spec(&[])), "exec \"$SHELL\" -l");
    }

    #[test]
    fn build_command_wraps_cwd_env_and_argv() {
        let mut s = spec(&["ls", "-la", "my dir"]);
        s.cwd = Some("/var/log".into());
        s.env = vec![("FOO".into(), "b ar".into()), ("bad name".into(), "x".into())];
        let cmd = build_remote_command(&s);
        assert!(cmd.starts_with("cd '/var/log' &&"), "{cmd}");
        assert!(cmd.contains("export FOO='b ar' &&"), "{cmd}");
        assert!(!cmd.contains("bad name"), "{cmd}");
        assert!(cmd.ends_with("exec 'ls' '-la' 'my dir'"), "{cmd}");
    }

    #[test]
    fn detached_command_setsids_redirects_and_prints_pid() {
        let mut s = spec(&["sleep", "100"]);
        s.cwd = Some("/srv".into());
        let cmd = build_detached_command(&s, "r7");
        // setsid detaches; stdio -> the host logfile; exit recorded; pid printed.
        assert!(cmd.contains("setsid /bin/sh -c"), "{cmd}");
        assert!(cmd.contains("</dev/null >\"$HOME/.cache/darude/proc/r7.log\" 2>&1 &"), "{cmd}");
        assert!(cmd.contains("printf '%s\\n' \"$p\""), "prints the pid: {cmd}");
        // The inner (single-quoted) wrapper carries cwd, the command, and
        // the exitfile write — tokens survive the nested quoting.
        assert!(cmd.contains("cd ") && cmd.contains("srv"), "{cmd}");
        assert!(cmd.contains("sleep") && cmd.contains("100"), "{cmd}");
        assert!(cmd.contains(".exit"), "records exit: {cmd}");
        assert!(cmd.contains("ulimit -f"), "disk guard: {cmd}");
    }

    #[test]
    fn detached_command_nests_quotes_safely() {
        // A single-quote in an argument must survive both quoting layers.
        let cmd = build_detached_command(&spec(&["echo", "it's"]), "r1");
        assert!(cmd.contains("setsid /bin/sh -c '"), "outer single-quote: {cmd}");
        // No unescaped bare quote can prematurely close the wrapper.
        assert!(cmd.contains(r"'\''"), "embedded quote is escaped: {cmd}");
    }

    #[test]
    fn poll_cmd_reports_running_or_exit() {
        let cmd = detached_poll_cmd(4321, "r3");
        assert!(cmd.contains("kill -0 4321"), "{cmd}");
        assert!(cmd.contains("echo RUNNING"), "{cmd}");
        assert!(cmd.contains("printf 'EXIT '"), "{cmd}");
        assert!(cmd.contains(".exit"), "{cmd}");
    }

    #[test]
    fn is_env_name_rejects_injection() {
        assert!(is_env_name("PATH"));
        assert!(is_env_name("_X1"));
        assert!(!is_env_name("has space"));
        assert!(!is_env_name("1LEADING"));
        assert!(!is_env_name("semi;colon"));
    }

    #[test]
    fn parent_dir_walks_paths() {
        assert_eq!(parent_dir("/a/b/c.txt").as_deref(), Some("/a/b"));
        assert_eq!(parent_dir("/top.txt").as_deref(), Some("/"));
        assert_eq!(parent_dir("bare").as_deref(), None);
    }

    #[test]
    fn signal_mapping_roundtrips() {
        for n in [1, 2, 9, 15] {
            assert_eq!(sig_number(&sig_name(n)), n);
        }
    }
}
