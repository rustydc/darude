// The sandboxed side. Runs UNDER gVisor/runsc. Binds a UDS listener at
// the given path (Darude grains do exactly this: serve_sessions binds
// DARUDE_SESSION_SOCKET and platformd dials in), then serves the
// SpikeBootstrap capability over vendored capnp-rpc twoparty. The host
// dials the socket from OUTSIDE the sandbox; for that to work the socket
// the sandbox creates must be visible on the host, which is the
// --host-uds=create/all path we're here to prove.

use anyhow::{anyhow, Context, Result};
use capnp::capability::Promise;
use capnp_rpc::{pry, rpc_twoparty_capnp, twoparty, RpcSystem};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub mod spike_capnp {
    include!(concat!(env!("OUT_DIR"), "/spike_capnp.rs"));
}
use spike_capnp::spike_bootstrap;

struct SpikeBootstrapImpl;

impl spike_bootstrap::Server for SpikeBootstrapImpl {
    fn hello(
        &mut self,
        params: spike_bootstrap::HelloParams,
        mut results: spike_bootstrap::HelloResults,
    ) -> Promise<(), capnp::Error> {
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        let pid = std::process::id();
        let uts = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".into());
        eprintln!("GRAIN: hello(name={name:?}) pid={pid} uts={uts}");
        let mut r = results.get();
        r.set_greeting(&format!("hello, {name} — served from inside the sandbox"));
        r.set_pid(pid);
        r.set_uts(&uts);
        Promise::ok(())
    }
}

async fn run_one(stream: tokio::net::UnixStream) -> Result<()> {
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        // We are the server from the dialer's perspective.
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    );
    let client: spike_bootstrap::Client = capnp_rpc::new_client(SpikeBootstrapImpl);
    let rpc_system = RpcSystem::new(Box::new(network), Some(client.client));
    rpc_system.await?;
    Ok(())
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("DARUDE_SESSION_SOCKET").ok())
        .ok_or_else(|| anyhow!("usage: spike-grain <socket-path> (or $DARUDE_SESSION_SOCKET)"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path)
            .with_context(|| format!("bind {path}"))?;
        // The host harness waits for this socket file to appear before dialing.
        eprintln!("GRAIN: bound {path} (pid {})", std::process::id());
        loop {
            let (stream, _) = listener.accept().await.context("accept")?;
            eprintln!("GRAIN: accepted a connection");
            tokio::task::spawn_local(async move {
                if let Err(e) = run_one(stream).await {
                    eprintln!("GRAIN: connection ended: {e}");
                }
            });
        }
    })
}
