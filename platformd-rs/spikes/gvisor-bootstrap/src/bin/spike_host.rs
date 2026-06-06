// The platform side. Runs on the HOST (outside the sandbox), exactly as
// platformd dials a grain's session.sock. Connects to the UDS the
// sandboxed grain created, completes the capnp-rpc bootstrap, calls
// hello(), prints the reply, and exits 0 iff the round-trip succeeded.

use anyhow::{anyhow, Context, Result};
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub mod spike_capnp {
    include!(concat!(env!("OUT_DIR"), "/spike_capnp.rs"));
}
use spike_capnp::spike_bootstrap;

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow!("usage: spike-host <socket-path>"))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let stream = tokio::net::UnixStream::connect(&path)
            .await
            .with_context(|| format!("connect {path}"))?;
        let (read, write) = stream.into_split();
        let network = twoparty::VatNetwork::new(
            futures::io::BufReader::new(read.compat()),
            futures::io::BufWriter::new(write.compat_write()),
            // We are the client; the grain is the server.
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        );
        let mut rpc_system = RpcSystem::new(Box::new(network), None);
        let bootstrap: spike_bootstrap::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

        // Drive the RPC system in the background on this LocalSet.
        tokio::task::spawn_local(async move {
            if let Err(e) = rpc_system.await {
                eprintln!("HOST: rpc system ended: {e}");
            }
        });

        let mut req = bootstrap.hello_request();
        req.get().set_name("gvisor");
        let reply = req.send().promise.await.context("hello() call")?;
        let r = reply.get()?;
        let greeting = r.get_greeting()?.to_str()?;
        let pid = r.get_pid();
        let uts = r.get_uts()?.to_str()?;
        println!("HOST: greeting={greeting:?}");
        println!("HOST: grain pid={pid} uts={uts:?}");
        println!("SPIKE_OK");
        Ok::<(), anyhow::Error>(())
    })
}
