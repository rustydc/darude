// The platformd side, against a REAL grain under gVisor. Dials the grain's
// session socket, runs the REAL session_bootstrap handshake (Principal +
// rights + requires, from darude-wire's actual schema), then calls
// llm.chat.v1.chat across the gVisor boundary and asserts the fake grain's
// deterministic reply. Prints SESSION_SPIKE_OK on success.
//
//   session-host <socket-path>
//
// GRAVEYARD (docs/grain-abi-v2.md, stage 3): this spike proved the v1
// session.sock handshake across the sandbox boundary; that ABI is now
// retired (production grains dial platform.sock and register). The spike
// stays as a self-contained historical artifact — both its halves speak
// v1 to EACH OTHER, so it still runs, but it models nothing current.

use anyhow::{anyhow, Context, Result};
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use darude_wire::session_capnp::session_bootstrap;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow!("usage: session-host <socket-path>"))?;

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
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        );
        let mut rpc = RpcSystem::new(Box::new(network), None);
        let boot: session_bootstrap::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(async move {
            if let Err(e) = rpc.await {
                eprintln!("HOST: rpc system ended: {e}");
            }
        });

        // The real handshake: principal=alice, rights=["chat"], no requires.
        let mut req = boot.handshake_request();
        {
            let mut b = req.get();
            let mut pr = b.reborrow().init_principal();
            pr.set_username("alice");
            pr.set_display_name("Alice");
            let mut rights = b.reborrow().init_rights(1);
            rights.set(0, "chat");
            b.reborrow().init_requires(0);
        }
        let reply = req.send().promise.await.context("handshake")?;
        let provides = reply.get()?.get_provides()?;

        let mut chat: Option<llm_chat_v1::Client> = None;
        for i in 0..provides.len() {
            let e = provides.get(i);
            if e.get_name()?.to_str()? == "llm.chat.v1" {
                chat = Some(e.get_cap().get_as_capability()?);
            }
        }
        let chat = chat.ok_or_else(|| anyhow!("grain did not provide llm.chat.v1"))?;
        println!("HOST: handshake ok — grain provided llm.chat.v1");

        // A real interface call across the boundary.
        let mut creq = chat.chat_request();
        {
            let req = creq.get().init_req();
            let mut msgs = req.init_messages(1);
            let mut m = msgs.reborrow().get(0);
            m.set_role(llm_chat_v1::Role::User);
            let mut parts = m.init_parts(1);
            parts.reborrow().get(0).set_text("ping");
        }
        let cresp = creq.send().promise.await.context("chat() call")?;
        let resp = cresp.get()?.get_resp()?;
        let text = resp.get_text()?.to_str()?.to_string();
        let model = resp.get_model()?.to_str()?.to_string();
        println!("HOST: chat resp text={text:?} model={model:?}");

        if text == "fake-echo: ping" && model == "gpt-4o-mini-fake" {
            println!("SESSION_SPIKE_OK");
            Ok(())
        } else {
            Err(anyhow!("unexpected chat reply: text={text:?} model={model:?}"))
        }
    })
}
