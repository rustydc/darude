// bridge — the thin client ttyd runs so every terminal tab is a
// workspace.v1 process.
//
// ttyd always allocates its own PTY for the command it launches, so to make
// the *shell* a managed workspace.v1 process we put a bridge in between:
// ttyd ⇄ (PTY-T) ⇄ bridge ⇄ workspace.v1.launch(pty) ⇄ (PTY-W) ⇄ shell.
// The bridge runs on its controlling tty (PTY-T) in raw mode and just
// shuttles bytes — PTY-W's line discipline is the authoritative terminal.
//
//   * output: provide a TextWriter to Process.attach; write what arrives to
//     stdout (→ PTY-T → ttyd → browser). Output is text (UTF-8, lossy on
//     non-UTF-8 bytes) — escape sequences are ASCII so they pass through; a
//     binary-clean path would need a Data sink (future work).
//   * input:  read stdin (raw PTY-T) → Process.write.
//   * resize: SIGWINCH → read our winsize → Process.resize.
//   * exit:   Process.wait → exit with its code (ttyd closes the tab).
//
// It's a separate process from workspace-init (ttyd exec's it), so it
// reaches the manager over the local workspace.v1 socket, not shared memory.

use std::io::Write as _;

use anyhow::{anyhow, Context, Result};
use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::{pry, rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_runtime::{byte_writer, workspace_v1};
use tokio::io::AsyncReadExt;
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::pty;

const STDIN_FD: std::os::fd::RawFd = 0;

/// Entry point for the `__pty-bridge` subcommand. Returns the shell's exit
/// code. Raw mode is held only for the duration of the session and restored
/// before we return (so the caller can exit cleanly).
pub fn run() -> Result<i32> {
    let socket = std::env::var("WORKSPACE_LOCAL_SOCKET")
        .map_err(|_| anyhow!("WORKSPACE_LOCAL_SOCKET not set (bridge must be launched by workspace-init)"))?;
    // argv after the subcommand flag, if any; empty → manager's default shell.
    let argv: Vec<String> = std::env::args().skip(2).collect();

    // Raw mode on our controlling tty (best-effort: if stdin isn't a tty,
    // e.g. under test, carry on without it).
    let _raw = pty::RawMode::enter(STDIN_FD).ok();

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, session(socket, argv))
}

async fn session(socket: String, argv: Vec<String>) -> Result<i32> {
    let stream = tokio::net::UnixStream::connect(&socket)
        .await
        .with_context(|| format!("connect {socket}"))?;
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

    // Launch a PTY shell sized to our terminal.
    let (cols, rows) = pty::get_winsize(STDIN_FD);
    let mut req = ws.launch_request();
    {
        let mut r = req.get().init_req();
        if !argv.is_empty() {
            let mut a = r.reborrow().init_argv(argv.len() as u32);
            for (i, s) in argv.iter().enumerate() {
                a.set(i as u32, s.as_str());
            }
        }
        r.set_pty(true);
        r.set_cols(cols);
        r.set_rows(rows);
    }
    let reply = req.send().promise.await.context("launch")?;
    let proc = reply.get()?.get_process()?;

    // Output: attach a byte-exact sink that writes to our stdout (the ttyd
    // PTY). attachRaw resolves immediately and streams in the background.
    let sink: byte_writer::Client = capnp_rpc::new_client(StdoutSink);
    let mut areq = proc.attach_raw_request();
    areq.get().set_out(sink);
    areq.send().promise.await.context("attachRaw")?;

    // Input: raw stdin → Process.write.
    let proc_in = proc.clone();
    tokio::task::spawn_local(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut w = proc_in.write_request();
                    w.get().set_data(&buf[..n]);
                    if w.send().promise.await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Resize: SIGWINCH → forward our new winsize.
    let proc_rs = proc.clone();
    tokio::task::spawn_local(async move {
        let mut winch = match signal(SignalKind::window_change()) {
            Ok(s) => s,
            Err(_) => return,
        };
        while winch.recv().await.is_some() {
            let (cols, rows) = pty::get_winsize(STDIN_FD);
            let mut rq = proc_rs.resize_request();
            rq.get().set_cols(cols);
            rq.get().set_rows(rows);
            let _ = rq.send().promise.await;
        }
    });

    // Block until the shell exits; its code becomes ours.
    let reply = proc.wait_request().send().promise.await.context("wait")?;
    let code = reply.get()?.get_exit()?.get_code();
    Ok(if code < 0 { 1 } else { code })
}

/// A ByteWriter whose writes go straight to our stdout (the ttyd PTY),
/// byte-for-byte — escape sequences, non-UTF-8, binary all pass through.
struct StdoutSink;

impl byte_writer::Server for StdoutSink {
    fn write(
        &mut self,
        params: byte_writer::WriteParams,
        _results: byte_writer::WriteResults,
    ) -> Promise<(), Error> {
        let data = pry!(pry!(params.get()).get_data());
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(data);
        let _ = out.flush();
        Promise::ok(())
    }
}
