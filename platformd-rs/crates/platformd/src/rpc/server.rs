use std::sync::Arc;
// cap.sock listener — one UDS per instance. Apps connect at
// /darude/run/cap.sock (host side: <run_dir>/cap.sock); we serve them
// a BootstrapApi as the session bootstrap.

use anyhow::{Context, Result};
use capnp::capability::FromClientHook;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_broker::Broker;
use darude_wire::bootstrap_capnp::bootstrap_api;
use std::path::Path;
use std::rc::Rc;
use tokio::net::UnixListener;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use uuid::Uuid;

use super::bootstrap::BootstrapApiImpl;
use super::powerbox::PowerboxState;
use super::providers::ProvidersRegistry;

/// Listen on `socket_path`. Each accepted connection gets its own
/// capnp-rpc session bound to a fresh BootstrapApiImpl. The future
/// returns only on listener failure (or cancellation).
///
/// MUST be called from a tokio LocalSet — capnp-rpc types are !Send.
pub async fn serve_cap_socket(
    socket_path: impl AsRef<Path>,
    broker: Arc<Broker>,
    providers: ProvidersRegistry,
    powerbox: PowerboxState,
    instance_id: String,
) -> Result<()> {
    let path = socket_path.as_ref();
    if path.exists() {
        std::fs::remove_file(path).ok();
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("bind UDS at {}", path.display()))?;
    tracing::info!(socket = %path.display(), instance = %instance_id, "cap-socket: listening");

    loop {
        let (stream, _addr) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("cap-socket accept: {e}");
                continue;
            }
        };
        let broker = broker.clone();
        let providers = providers.clone();
        let powerbox = powerbox.clone();
        let instance_id = instance_id.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = run_session(stream, broker, providers, powerbox, instance_id).await {
                tracing::warn!("cap-socket session ended: {e}");
            }
        });
    }
}

async fn run_session(
    stream: tokio::net::UnixStream,
    broker: Arc<Broker>,
    providers: ProvidersRegistry,
    powerbox: PowerboxState,
    instance_id: String,
) -> Result<()> {
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    );

    let session_id = Uuid::new_v4().to_string();
    let bootstrap_impl = BootstrapApiImpl {
        broker,
        providers,
        powerbox,
        instance_id,
        session_id,
    };
    let bootstrap_client: bootstrap_api::Client = capnp_rpc::new_client(bootstrap_impl);

    let mut rpc_system = RpcSystem::new(
        Box::new(network),
        Some(capnp::capability::Client::new(
            bootstrap_client.into_client_hook(),
        )),
    );
    // Suppress the unused must-use Future-returning bootstrap-driver
    // pattern: RpcSystem is itself the future we await on.
    let _disconnector = rpc_system.get_disconnector();
    rpc_system.await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::{Broker, Db, GrantParams};
    use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
    use std::time::Duration;
    use tokio::task::LocalSet;

    /// End-to-end-y: spin a cap.sock listener and connect a capnp-rpc
    /// client. The client sends an empty provides set and gets back
    /// an empty requires set — verifying the bootstrap wire works.
    #[test]
    fn empty_handshake_round_trip() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let sock = dir.join("cap.sock");

            let db = Db::memory().unwrap();
            let broker = Arc::new(Broker::new(db).unwrap());
            let providers = ProvidersRegistry::new();
            let instance_id = "test-instance".to_string();

            // Listener.
            let listener_sock = sock.clone();
            let listener_broker = broker.clone();
            let listener_providers = providers.clone();
            let listener_powerbox = crate::rpc::PowerboxState::new();
            let listener_instance = instance_id.clone();
            let listener_task = tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(
                    listener_sock,
                    listener_broker,
                    listener_providers,
                    listener_powerbox,
                    listener_instance,
                )
                .await;
            });

            // Wait for the socket to appear.
            for _ in 0..50 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(sock.exists(), "cap.sock didn't appear");

            // Client.
            let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
            let (read, write) = stream.into_split();
            let network = twoparty::VatNetwork::new(
                futures::io::BufReader::new(read.compat()),
                futures::io::BufWriter::new(write.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc_system = RpcSystem::new(Box::new(network), None);
            let bootstrap: bootstrap_api::Client = rpc_system
                .bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc_system);

            let req = bootstrap.handshake_request();
            let resp = req.send().promise.await.unwrap();
            let requires = resp.get().unwrap().get_requires().unwrap();
            assert_eq!(requires.len(), 0);

            listener_task.abort();
            let _ = listener_task.await;
        });
    }

    /// Real cross-session relay: provider instance registers an
    /// llm.chat.v1 cap, then a consumer instance with a capability
    /// row pointing at the provider hands shakes and gets back a
    /// caretaker stub that actually invokes the provider's chat.
    #[test]
    fn llm_chat_caretaker_round_trip() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let prov_sock = dir.join("provider.sock");
            let cons_sock = dir.join("consumer.sock");

            let db = Db::memory().unwrap();
            // Provider + consumer rows + a llm cap from consumer→provider.
            db.with(|c| {
                for id in ["prov", "cons"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(Broker::new(db.clone()).unwrap());
            broker
                .grant_capability(&GrantParams {
                    subject_id: "cons".into(),
                    object_id: "prov".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let powerbox = crate::rpc::PowerboxState::new();

            // Provider listener.
            {
                let s = prov_sock.clone();
                let b = broker.clone();
                let p = providers.clone();
                let pb = powerbox.clone();
                tokio::task::spawn_local(async move {
                    let _ = serve_cap_socket(s, b, p, pb, "prov".into()).await;
                });
            }
            // Consumer listener.
            {
                let s = cons_sock.clone();
                let b = broker.clone();
                let p = providers.clone();
                let pb = powerbox.clone();
                tokio::task::spawn_local(async move {
                    let _ = serve_cap_socket(s, b, p, pb, "cons".into()).await;
                });
            }
            for _ in 0..50 {
                if prov_sock.exists() && cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Provider connects, registers an llm.chat.v1 impl.
            let prov_stream =
                tokio::net::UnixStream::connect(&prov_sock).await.unwrap();
            let (r, w) = prov_stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut prov_rpc = RpcSystem::new(Box::new(net), None);
            let prov_boot: bootstrap_api::Client =
                prov_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(prov_rpc);

            let echo: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
            let mut req = prov_boot.handshake_request();
            {
                let mut provides = req.get().init_provides(1);
                let mut entry = provides.reborrow().get(0);
                // Provides are keyed by interface name (matches what
                // the TS apps do — see apps/llm-openai-provider/src/
                // main.ts: provides: { "llm.chat.v1": impl }).
                entry.set_name("llm.chat.v1");
                entry.get_cap().set_as_capability(echo.into_client_hook());
            }
            req.send().promise.await.unwrap();

            // Consumer connects, expects to receive a wrapped llm cap.
            let cons_stream =
                tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
            let (r, w) = cons_stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut cons_rpc = RpcSystem::new(Box::new(net), None);
            let cons_boot: bootstrap_api::Client =
                cons_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(cons_rpc);

            let resp = cons_boot
                .handshake_request()
                .send()
                .promise
                .await
                .unwrap();
            let requires = resp.get().unwrap().get_requires().unwrap();
            assert_eq!(requires.len(), 1);
            let entry = requires.get(0);
            assert_eq!(entry.get_name().unwrap().to_str().unwrap(), "llm");
            let llm: llm_chat_v1::Client =
                entry.get_cap().get_as_capability().unwrap();

            // Call chat() through the caretaker. The echo impl returns
            // a deterministic response so we can assert on it.
            let mut chat_req = llm.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("hi");
            }
            let chat_resp = chat_req.send().promise.await.unwrap();
            let resp_struct = chat_resp.get().unwrap().get_resp().unwrap();
            let text = resp_struct.get_text().unwrap().to_str().unwrap();
            assert_eq!(text, "echo: hi");
        });
    }

    fn tempdir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("darude-rpc-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Stub llm.chat.v1 impl that just echoes the last user message.
    /// Used to prove the caretaker forward path works without
    /// involving a real OpenAI provider.
    struct EchoLlm;
    impl llm_chat_v1::Server for EchoLlm {
        fn chat(
            &mut self,
            params: llm_chat_v1::ChatParams,
            mut results: llm_chat_v1::ChatResults,
        ) -> capnp::capability::Promise<(), capnp::Error> {
            let in_req = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_req());
            let msgs = capnp_rpc::pry!(in_req.get_messages());
            let last_content = if msgs.len() > 0 {
                capnp_rpc::pry!(capnp_rpc::pry!(msgs.get(msgs.len() - 1).get_content()).to_str())
                    .to_string()
            } else {
                String::new()
            };
            let mut resp = results.get().init_resp();
            resp.set_text(&format!("echo: {last_content}"));
            resp.set_model("echo-1");
            resp.set_input_tokens(0);
            resp.set_output_tokens(0);
            capnp::capability::Promise::ok(())
        }
    }
}

