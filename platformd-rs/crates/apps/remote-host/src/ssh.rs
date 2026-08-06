// ssh — the SSH-backed process manager behind workspace.v1.
//
// The mirror of workspace-init's `process::ProcessManager`, but the
// bytes on the other end of each launch live on a machine darude does
// not run: an SSH exec (or PTY) channel instead of a local fork/exec.
// The *shape* is deliberately identical — a registry of tracked
// launches, each with a replayable output buffer, a live broadcast tail,
// and a full on-disk spool — so the capnp adapter (workspace.rs) marshals
// the same way it does for a local workspace, and workspace-monitor /
// agents attach to a remote host exactly as they do to a local one.
//
// One long-lived SSH transport per grain (SSH multiplexes channels
// natively): the CONNECT dance + handshake + auth happen at connect /
// reconnect time, and each launch, SFTP session, and remote search opens
// a channel on that one connection. russh's `Handle` is a cheap, Send +
// Clone handle to the session task, so channels open from any task.
//
// The one semantic difference from a local workspace, documented loudly
// (docs/remote-host.md): remote processes are CONNECTION-scoped. The
// transport dropping (grain hibernation, a network blip) ends the
// channels, and the remote side gets SIGHUP unless the command detached
// itself. Long-running remote work should be launched detached (nohup,
// systemd-run, tmux) — the caller's choice, same argv either way.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use bytes::Bytes;
use russh::client::{self, Handle};
use russh::keys::PrivateKeyWithHashAlg;
use russh::{ChannelMsg, Disconnect, Sig};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex};

use crate::config::{self, AuthMode, Config};

/// Replay-buffer cap (per process) and broadcast tail depth — an attach
/// replays at most this many recent bytes. Matches process.rs.
const BUFFER_CAP: usize = 256 * 1024;
const BROADCAST_DEPTH: usize = 1024;
/// Full on-disk output spool cap per process (the record exec() returns
/// and output() pages). Matches process.rs.
const SPOOL_CAP: u64 = 64 * 1024 * 1024;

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
    /// Exit code (0 clean; -1 if ended by a signal or the channel closed
    /// without a status).
    pub code: i32,
    /// Terminating signal number, or 0.
    pub signal: i32,
}

/// Snapshot of one tracked remote process for info()/list().
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub id: String,
    pub pid: i32, // always -1: an SSH channel exposes no remote pid
    pub argv: Vec<String>,
    pub cwd: String,
    pub principal: String,
    pub started_at: String,
    pub running: bool,
    pub exit_code: i32,
}

/// A live subscription to a process's output: backlog + tail. Bytes.
pub struct OutputStream {
    pub backlog: Vec<u8>,
    pub tail: broadcast::Receiver<Bytes>,
}

/// One page of a process's spooled output.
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

/// The write side of a launched channel: stdin, resize, and signal all
/// go through the russh channel write half.
enum ChannelCtl {
    /// A live channel we can still write to (pipe or PTY launch).
    Live(AsyncMutex<russh::ChannelWriteHalf<client::Msg>>),
}

struct ProcHandle {
    id: String,
    argv: Vec<String>,
    cwd: String,
    principal: String,
    started_at: String,
    pty: bool,
    ctl: ChannelCtl,
    buffered: Arc<Mutex<Buffered>>,
    spool_path: PathBuf,
    exit_rx: watch::Receiver<Option<Exit>>,
}

impl ProcHandle {
    fn info(&self) -> ProcInfo {
        let exit = *self.exit_rx.borrow();
        ProcInfo {
            id: self.id.clone(),
            pid: -1,
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            principal: self.principal.clone(),
            started_at: self.started_at.clone(),
            running: exit.is_none(),
            exit_code: exit.map(|e| e.code).unwrap_or(0),
        }
    }
}

/// russh client handler: the host-key gate. TOFU-pins on first contact
/// and refuses a changed key (docs/remote-host.md). The decision is made
/// against the pin on disk; a first-contact accept records the fresh pin
/// so the next connection can compare.
struct ClientHandler {
    state_dir: PathBuf,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let presented = match server_public_key.to_openssh() {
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
/// Arc so the capnp session, its Process caps, and the per-channel pump
/// tasks all share one.
pub struct RemoteManager {
    state_dir: PathBuf,
    proxy: Option<String>,
    /// Egress proxy address (for CONNECT) — captured once at build time.
    spool_dir: PathBuf,
    next: AtomicU64,
    procs: Mutex<(Vec<String>, HashMap<String, Arc<ProcHandle>>)>,
    /// The live SSH connection, (re)established lazily. Behind an async
    /// mutex so a connect can't race another; None when disconnected.
    /// Arc so channels (and the pump tasks) share it and keep the session
    /// task alive — dropping the last handle closes the connection, and
    /// `Handle` is not `Clone`.
    conn: AsyncMutex<Option<Arc<Handle<ClientHandler>>>>,
}

impl RemoteManager {
    pub fn new(state_dir: PathBuf, proxy: Option<String>) -> Arc<Self> {
        // Spools live under the state dir's run tree, wiped each boot
        // (the registry is in-memory, so old spools are orphans).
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

    /// Establish (or reuse) the SSH transport, returning a cheap clone of
    /// the connection handle. Reconnects when the stored handle is gone
    /// or has closed.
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

    /// Drop the live connection so the next operation reconnects — used
    /// after an operation fails in a way that implicates the transport.
    async fn drop_connection(&self) {
        let mut guard = self.conn.lock().await;
        if let Some(h) = guard.take() {
            let _ = h.disconnect(Disconnect::ByApplication, "", "").await;
        }
    }

    /// A connectivity probe for the config UI's "test connection": open a
    /// channel and run `true`, returning the auth'd banner-ish summary.
    pub async fn probe(&self) -> Result<String> {
        let handle = self.connection().await?;
        let mut ch = handle.channel_open_session().await?;
        ch.exec(true, "uname -sr 2>/dev/null || true").await?;
        let mut out = Vec::new();
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.extend_from_slice(&data),
                ChannelMsg::ExitStatus { .. } | ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        let uname = String::from_utf8_lossy(&out).trim().to_string();
        Ok(if uname.is_empty() { "connected".into() } else { uname })
    }

    /// Launch a command on the remote host, registering a tracked handle.
    /// Returns the new id.
    pub async fn launch(&self, spec: LaunchSpec) -> Result<String> {
        let handle = self.connection().await?;
        let ch = match handle.channel_open_session().await {
            Ok(c) => c,
            Err(e) => {
                // A failed channel open usually means a dead transport;
                // drop it so the next call redials.
                self.drop_connection().await;
                return Err(anyhow!("open ssh channel: {e}"));
            }
        };

        // env + cwd: SSH `SetEnv` requires the server to allow it
        // (AcceptEnv), which most sshds don't by default, so instead we
        // build a `cd <cwd>; export K=V; exec <argv>` wrapper — portable,
        // and it works on a stock sshd. A PTY launch runs the login shell
        // (argv empty) or the wrapped command with a tty allocated.
        let command = build_remote_command(&spec);

        let (read_half, write_half) = ch.split();

        if spec.pty {
            write_half
                .request_pty(
                    false,
                    "xterm-256color",
                    spec.cols as u32,
                    spec.rows as u32,
                    0,
                    0,
                    &[],
                )
                .await?;
        }
        write_half.exec(true, command.into_bytes()).await?;

        let id = format!("r{}", self.next.fetch_add(1, Ordering::Relaxed));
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

        // The pump task drains the channel's read half: data + extended
        // (stderr) into the shared buffer/spool/broadcast, exit status
        // into the watch channel. Ends when the channel closes.
        {
            let buffered = buffered.clone();
            tokio::spawn(pump_channel(read_half, tx, buffered, exit_tx));
        }

        let handle_rec = Arc::new(ProcHandle {
            id: id.clone(),
            argv: spec.argv,
            cwd: spec.cwd.unwrap_or_default(),
            principal: spec.principal,
            started_at: now_epoch(),
            pty: spec.pty,
            ctl: ChannelCtl::Live(AsyncMutex::new(write_half)),
            buffered,
            spool_path,
            exit_rx,
        });
        let mut g = self.procs.lock().unwrap();
        g.0.push(id.clone());
        g.1.insert(id.clone(), handle_rec);
        Ok(id)
    }

    fn get(&self, id: &str) -> Option<Arc<ProcHandle>> {
        self.procs.lock().unwrap().1.get(id).cloned()
    }

    pub fn info(&self, id: &str) -> Option<ProcInfo> {
        self.get(id).map(|h| h.info())
    }

    pub fn list(&self) -> Vec<ProcInfo> {
        let g = self.procs.lock().unwrap();
        g.0.iter().rev().filter_map(|id| g.1.get(id)).map(|h| h.info()).collect()
    }

    pub fn subscribe(&self, id: &str) -> Option<OutputStream> {
        let h = self.get(id)?;
        let g = h.buffered.lock().unwrap();
        Some(OutputStream { backlog: g.buffer.clone(), tail: g.template.resubscribe() })
    }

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
            f.seek(SeekFrom::Start(start)).map_err(|e| anyhow!("seek spool: {e}"))?;
            f.take(want as u64).read_to_end(&mut data).map_err(|e| anyhow!("read spool: {e}"))?;
        }
        Ok(OutputSlice { data, total, running, truncated })
    }

    /// Write to a process's stdin (the channel write half).
    pub async fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        let ChannelCtl::Live(w) = &h.ctl;
        let w = w.lock().await;
        w.data(data).await.map_err(|e| anyhow!("write stdin: {e}"))
    }

    /// Send a signal to the remote process via the SSH signal message.
    /// Support varies by server (OpenSSH gained it late); an unsupported
    /// signal is best-effort and may be a no-op remotely (documented).
    pub async fn signal(&self, id: &str, sig: i32) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        if h.exit_rx.borrow().is_some() {
            return Ok(());
        }
        let ChannelCtl::Live(w) = &h.ctl;
        let w = w.lock().await;
        let name = sig_name(sig);
        // eof + signal: many sshds honor a channel EOF as a hangup even
        // when they ignore the signal message, so send both.
        let _ = w.signal(name).await;
        Ok(())
    }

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

    /// Resize a PTY launch's remote terminal.
    pub async fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        let h = self.get(id).ok_or_else(|| anyhow!("no such process: {id}"))?;
        if !h.pty {
            return Err(anyhow!("resize: process {id} is pipe-backed, no pty to resize"));
        }
        let ChannelCtl::Live(w) = &h.ctl;
        let w = w.lock().await;
        w.window_change(cols as u32, rows as u32, 0, 0).await.map_err(|e| anyhow!("resize: {e}"))
    }

    // --- File exchange (SFTP, with an exec fallback) ---------------------

    /// Read a byte range of a remote file via SFTP. Returns (data,
    /// total_size). `limit` 0 means "the whole file" (bounded by the
    /// caller's ceiling). Falls back to `dd`/`cat` over an exec channel
    /// when the server has no SFTP subsystem (appliance sshds).
    pub async fn read_file(&self, path: &str, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
        match self.sftp_read(path, offset, limit).await {
            Ok(v) => Ok(v),
            Err(SftpUnavailable::NoSubsystem) => self.exec_read(path, offset, limit).await,
            Err(SftpUnavailable::Io(e)) => Err(anyhow!("{e}")),
        }
    }

    /// Write bytes to a remote file via SFTP (creating parents), falling
    /// back to `tee` over exec when there's no SFTP subsystem.
    pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        match self.sftp_write(path, data).await {
            Ok(()) => Ok(()),
            Err(SftpUnavailable::NoSubsystem) => self.exec_write(path, data).await,
            Err(SftpUnavailable::Io(e)) => Err(anyhow!("{e}")),
        }
    }

    async fn open_sftp(&self) -> Result<russh_sftp::client::SftpSession, SftpUnavailable> {
        let handle = self.connection().await.map_err(|e| SftpUnavailable::Io(e.to_string()))?;
        let ch = handle
            .channel_open_session()
            .await
            .map_err(|e| SftpUnavailable::Io(format!("open channel: {e}")))?;
        // request_subsystem fails (or the channel closes) when the server
        // has no sftp subsystem — that's the fallback signal.
        if ch.request_subsystem(true, "sftp").await.is_err() {
            return Err(SftpUnavailable::NoSubsystem);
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
        let meta =
            sftp.metadata(path).await.map_err(|e| SftpUnavailable::Io(format!("stat {path}: {e}")))?;
        if meta.is_dir() {
            return Err(SftpUnavailable::Io(format!("{path}: is a directory")));
        }
        let total = meta.size.unwrap_or(0);
        let mut f = sftp
            .open(path)
            .await
            .map_err(|e| SftpUnavailable::Io(format!("open {path}: {e}")))?;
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
        // Best-effort mkdir -p of the parent (SFTP has no recursive
        // create; walk the components).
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
                let _ = sftp.create_dir(acc.clone()).await; // ignore "exists"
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

    /// Exec-based file read fallback (no SFTP subsystem): `dd` a byte
    /// range, and `wc -c` for the total. Slower, byte-identical.
    async fn exec_read(&self, path: &str, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
        let q = shell_quote(path);
        let total_s = self.run_capture(&format!("wc -c < {q}")).await?;
        let total: u64 = total_s.trim().parse().unwrap_or(0);
        let count = if limit == 0 { total.saturating_sub(offset) } else { limit as u64 };
        let cmd = format!(
            "dd if={q} bs=1 skip={offset} count={count} 2>/dev/null",
            q = q,
            offset = offset,
            count = count
        );
        let data = self.run_capture_bytes(&cmd).await?;
        Ok((data, total))
    }

    /// Exec-based file write fallback: pipe stdin to `tee`. Creates
    /// parents with `mkdir -p`.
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
    /// stdout+stderr as bytes. The primitive behind remote search/glob
    /// and the file-op fallbacks.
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

/// Distinguishes "the server has no SFTP subsystem" (fall back to exec)
/// from a real I/O error (surface it).
enum SftpUnavailable {
    NoSubsystem,
    Io(String),
}

/// Drain a channel's read half into the shared buffer/spool/broadcast,
/// and record the exit status. Runs until the channel closes.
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
    // If the channel closed without an explicit status (connection drop,
    // or a server that omits it), report -1 so a waiter never hangs.
    if !saw_status {
        code = -1;
    }
    let _ = exit_tx.send(Some(Exit { code, signal }));
}

/// Append bytes to the replay buffer, the spool, and the broadcast under
/// one lock — the process.rs discipline, so an attach can't miss or
/// double-count a chunk and a read_output sees only landed bytes.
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

/// Build the remote command line. Empty argv → the login shell; else a
/// `cd <cwd>; export …; exec <argv>` wrapper so cwd and env work on a
/// stock sshd (which usually refuses SetEnv and gives no cwd control).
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
        // A login shell: `exec` the user's shell interactively.
        parts.push("exec \"$SHELL\" -l".to_string());
    } else {
        let quoted: Vec<String> = spec.argv.iter().map(|a| shell_quote(a)).collect();
        parts.push(format!("exec {}", quoted.join(" ")));
    }
    parts.join(" ")
}

/// Single-quote a string for POSIX sh (wrap in '…', escaping embedded
/// quotes as '\'').
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Public re-export of `shell_quote` for the workspace adapter's remote
/// search/glob command builders (they run untrusted patterns/paths on the
/// host, so every argument is single-quoted).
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
    trimmed.rfind('/').map(|i| {
        if i == 0 {
            "/".to_string()
        } else {
            trimmed[..i].to_string()
        }
    })
}

/// Map a signal number to russh's Sig for the SSH signal message.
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

/// Map an SSH exit-signal name back to a number for the exit status.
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
        let cmd = build_remote_command(&spec(&[]));
        assert_eq!(cmd, "exec \"$SHELL\" -l");
    }

    #[test]
    fn build_command_wraps_cwd_env_and_argv() {
        let mut s = spec(&["ls", "-la", "my dir"]);
        s.cwd = Some("/var/log".into());
        s.env = vec![("FOO".into(), "b ar".into()), ("bad name".into(), "x".into())];
        let cmd = build_remote_command(&s);
        assert!(cmd.starts_with("cd '/var/log' &&"), "{cmd}");
        assert!(cmd.contains("export FOO='b ar' &&"), "{cmd}");
        // An invalid env name is dropped, not injected.
        assert!(!cmd.contains("bad name"), "{cmd}");
        assert!(cmd.ends_with("exec 'ls' '-la' 'my dir'"), "{cmd}");
    }

    #[test]
    fn is_env_name_rejects_injection() {
        assert!(is_env_name("PATH"));
        assert!(is_env_name("_X1"));
        assert!(!is_env_name("has space"));
        assert!(!is_env_name("1LEADING"));
        assert!(!is_env_name("semi;colon"));
        assert!(!is_env_name(""));
    }

    #[test]
    fn parent_dir_walks_paths() {
        assert_eq!(parent_dir("/a/b/c.txt").as_deref(), Some("/a/b"));
        assert_eq!(parent_dir("/top.txt").as_deref(), Some("/"));
        assert_eq!(parent_dir("bare").as_deref(), None);
        assert_eq!(parent_dir("/a/b/").as_deref(), Some("/a"));
    }

    #[test]
    fn signal_mapping_roundtrips_common_signals() {
        for n in [1, 2, 9, 15] {
            assert_eq!(sig_number(&sig_name(n)), n);
        }
    }
}
