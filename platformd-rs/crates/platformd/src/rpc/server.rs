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
use super::lazy_provider::InstanceStarter;
use super::providers::ProvidersRegistry;

/// Listen on `socket_path`. Each accepted connection gets its own
/// capnp-rpc session bound to a fresh BootstrapApiImpl. The future
/// returns only on listener failure (or cancellation).
///
/// `starter` is the wake-on-call hook: caretakers vended through this
/// listener call it before forwarding a method, so providers that
/// have hibernated (or never started) come up on first use. Tests
/// pass `Rc::new(NoopStarter)`; production passes `SupervisorStarter`.
///
/// MUST be called from a tokio LocalSet — capnp-rpc types are !Send.
pub async fn serve_cap_socket(
    socket_path: impl AsRef<Path>,
    broker: Arc<Broker>,
    providers: ProvidersRegistry,
    starter: Rc<dyn InstanceStarter>,
    data_dir: std::path::PathBuf,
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
        let starter = starter.clone();
        let data_dir = data_dir.clone();
        let instance_id = instance_id.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = run_session(stream, broker, providers, starter, data_dir, instance_id).await {
                tracing::warn!("cap-socket session ended: {e}");
            }
        });
    }
}

async fn run_session(
    stream: tokio::net::UnixStream,
    broker: Arc<Broker>,
    providers: ProvidersRegistry,
    starter: Rc<dyn InstanceStarter>,
    data_dir: std::path::PathBuf,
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
        starter,
        data_dir,
        instance_id,
        session_id,
    };
    let bootstrap_client: bootstrap_api::Client = capnp_rpc::new_client(bootstrap_impl);

    let rpc_system = RpcSystem::new(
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
    use crate::rpc::lazy_provider::NoopStarter;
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
            let listener_instance = instance_id.clone();
            let listener_task = tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(
                    listener_sock,
                    listener_broker,
                    listener_providers,
                    Rc::new(NoopStarter) as Rc<dyn InstanceStarter>,
                    std::path::PathBuf::from("/tmp"),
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
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();

            // Provider listener.
            {
                let s = prov_sock.clone();
                let b = broker.clone();
                let p = providers.clone();
                let st: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
                tokio::task::spawn_local(async move {
                    let _ = serve_cap_socket(s, b, p, st, std::path::PathBuf::from("/tmp"), "prov".into()).await;
                });
            }
            // Consumer listener.
            {
                let s = cons_sock.clone();
                let b = broker.clone();
                let p = providers.clone();
                let st: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
                tokio::task::spawn_local(async move {
                    let _ = serve_cap_socket(s, b, p, st, std::path::PathBuf::from("/tmp"), "cons".into()).await;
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

    /// withTag is a platform delegation-tagging primitive: the
    /// generic caretaker intercepts it (the provider's withTag is
    /// never called), mints a broker tagged-child cap, and returns a
    /// child caretaker. Calls through the child still reach the
    /// provider. Regression guard for the "with_tag not implemented"
    /// breakage after the typed caretaker was removed — the enforcer
    /// (and EchoLlm here) don't implement withTag, but it works
    /// anyway because the caretaker handles it.
    #[test]
    fn with_tag_mints_child_and_forwards() {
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
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let st: std::rc::Rc<dyn InstanceStarter> = std::rc::Rc::new(NoopStarter);
            for (sock, id) in [(&prov_sock, "prov"), (&cons_sock, "cons")] {
                let s = sock.clone();
                let b = broker.clone();
                let p = providers.clone();
                let st = st.clone();
                let id = id.to_string();
                tokio::task::spawn_local(async move {
                    let _ = serve_cap_socket(s, b, p, st, std::path::PathBuf::from("/tmp"), id).await;
                });
            }
            for _ in 0..50 {
                if prov_sock.exists() && cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Provider registers EchoLlm (whose own withTag is the
            // default unimplemented — proving the caretaker, not the
            // provider, handles withTag).
            let prov_stream = tokio::net::UnixStream::connect(&prov_sock).await.unwrap();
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
                entry.set_name("llm.chat.v1");
                entry.get_cap().set_as_capability(echo.into_client_hook());
            }
            req.send().promise.await.unwrap();

            // Consumer handshakes, gets its llm caretaker.
            let cons_stream = tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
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
            let resp = cons_boot.handshake_request().send().promise.await.unwrap();
            let llm: llm_chat_v1::Client = resp
                .get()
                .unwrap()
                .get_requires()
                .unwrap()
                .get(0)
                .get_cap()
                .get_as_capability()
                .unwrap();

            // withTag("alice") via the generic Taggable interface —
            // cast the llm cap to Taggable; the caretaker handles it.
            let taggable: darude_wire::taggable_capnp::taggable::Client =
                capnp::capability::FromClientHook::new(llm.clone().into_client_hook());
            let mut wt = taggable.with_tag_request();
            wt.get().set_tag("alice");
            let tagged: llm_chat_v1::Client = wt
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability()
                .unwrap();

            // Chat through the tagged child still reaches EchoLlm.
            let mut chat_req = tagged.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("tagged");
            }
            let chat_resp = chat_req.send().promise.await.unwrap();
            let text = chat_resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: tagged");

            // The broker recorded a tagged-child cap under display_tag
            // "alice", parented to the cons→prov grant.
            let tagged_rows: i64 = db.with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM capabilities
                     WHERE display_tag = 'alice' AND subject_id = 'cons'
                       AND interface = 'llm.chat.v1' AND parent_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
            });
            assert_eq!(tagged_rows, 1, "withTag should mint one tagged-child cap");
        });
    }

    /// Wake-on-call: the consumer's handshake completes BEFORE the
    /// provider has registered. The caretaker's first chat() call is
    /// what triggers the (test-supplied) starter, which then plugs the
    /// provider hook into the registry. Proves the lazy-resolve path
    /// end-to-end through a real capnp-rpc session.
    #[test]
    fn caretaker_wakes_provider_on_first_call() {
        use crate::rpc::lazy_provider::InstanceStarter;
        use std::cell::RefCell;
        use std::future::Future;
        use std::pin::Pin;

        // Starter that registers the provider hook the first time it's
        // called. The test counts calls to assert wake-on-call vs cold
        // dispatch.
        struct LateStarter {
            providers: ProvidersRegistry,
            calls: RefCell<usize>,
        }
        impl InstanceStarter for LateStarter {
            fn ensure_running<'a>(
                &'a self,
                _instance_id: &'a str,
            ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
                *self.calls.borrow_mut() += 1;
                if self.providers.get("prov", "llm.chat.v1").is_none() {
                    let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
                    self.providers.register(
                        "prov",
                        "llm.chat.v1",
                        capnp::capability::FromClientHook::into_client_hook(stub),
                    );
                }
                Box::pin(async { Ok(()) })
            }
            fn note_call_start(
                &self,
                _instance_id: &str,
            ) -> Box<dyn crate::rpc::CallGuard> {
                Box::new(crate::rpc::NoopGuard)
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let cons_sock = dir.join("consumer.sock");

            let db = Db::memory().unwrap();
            db.with(|c| {
                for id in ["prov", "cons"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(Broker::new(db).unwrap());
            broker
                .grant_capability(&GrantParams {
                    subject_id: "cons".into(),
                    object_id: "prov".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let starter = std::rc::Rc::new(LateStarter {
                providers: providers.clone(),
                calls: RefCell::new(0),
            });
            // Provider is NOT pre-registered. Crucially we don't
            // start a listener for the provider — the test proves the
            // caretaker's call triggers ensure_running, which is the
            // hook the real Supervisor uses to spawn bwrap.

            // Consumer listener only.
            let starter_dyn: std::rc::Rc<dyn InstanceStarter> = starter.clone();
            let cons_starter = starter_dyn.clone();
            let cons_sock_clone = cons_sock.clone();
            let cons_broker = broker.clone();
            let cons_providers = providers.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(
                    cons_sock_clone,
                    cons_broker,
                    cons_providers,
                    cons_starter,
                    std::path::PathBuf::from("/tmp"),
                    "cons".into(),
                )
                .await;
            });
            for _ in 0..50 {
                if cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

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

            // Handshake completes immediately even though the provider
            // is absent. Pre-wake refactor this would have blocked for
            // 15s in providers.resolve before returning an empty
            // requires list.
            let resp = cons_boot
                .handshake_request()
                .send()
                .promise
                .await
                .unwrap();
            let requires = resp.get().unwrap().get_requires().unwrap();
            assert_eq!(requires.len(), 1);
            assert_eq!(*starter.calls.borrow(), 0, "starter not called yet");

            let llm: llm_chat_v1::Client =
                requires.get(0).get_cap().get_as_capability().unwrap();
            let mut chat_req = llm.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("hi");
            }
            let chat_resp = chat_req.send().promise.await.unwrap();
            let text = chat_resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: hi");
            assert_eq!(*starter.calls.borrow(), 1, "starter called by chat()");

            // A second call should still go through, exercising the
            // resolve-per-call path. Starter called again
            // (idempotent in real Supervisor; LateStarter just
            // increments).
            let mut chat_req = llm.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("bye");
            }
            let _ = chat_req.send().promise.await.unwrap();
            assert_eq!(*starter.calls.borrow(), 2, "starter called on every call");
        });
    }

    /// saveBy + restore round-trip through a real cap.sock session.
    /// The consumer grain handshakes (gets `llm` cap), calls
    /// `saveBy("llm")` to mint a token, then calls `restore(token)`
    /// and exercises the recovered cap. Proves Phase 2 end-to-end.
    #[test]
    fn save_by_then_restore_round_trip() {
        use crate::rpc::lazy_provider::InstanceStarter;
        use std::cell::RefCell;
        use std::future::Future;
        use std::pin::Pin;

        // Same LateStarter shape as the wake-on-call test: the
        // provider only registers once ensure_running is invoked.
        struct LateStarter {
            providers: ProvidersRegistry,
            calls: RefCell<usize>,
        }
        impl InstanceStarter for LateStarter {
            fn ensure_running<'a>(
                &'a self,
                _id: &'a str,
            ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
                *self.calls.borrow_mut() += 1;
                if self.providers.get("prov", "llm.chat.v1").is_none() {
                    let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
                    self.providers.register(
                        "prov",
                        "llm.chat.v1",
                        capnp::capability::FromClientHook::into_client_hook(stub),
                    );
                }
                Box::pin(async { Ok(()) })
            }
            fn note_call_start(
                &self,
                _instance_id: &str,
            ) -> Box<dyn crate::rpc::CallGuard> {
                Box::new(crate::rpc::NoopGuard)
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let cons_sock = dir.join("cons.sock");

            let db = Db::memory().unwrap();
            db.with(|c| {
                for id in ["prov", "cons"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(Broker::new(db).unwrap());
            broker
                .grant_capability(&GrantParams {
                    subject_id: "cons".into(),
                    object_id: "prov".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let starter = std::rc::Rc::new(LateStarter {
                providers: providers.clone(),
                calls: RefCell::new(0),
            });
            let starter_dyn: std::rc::Rc<dyn InstanceStarter> = starter.clone();

            let sock = cons_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st = starter_dyn.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st, std::path::PathBuf::from("/tmp"), "cons".into()).await;
            });
            for _ in 0..50 {
                if cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Connect, handshake, mint a token.
            let stream = tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);

            boot.handshake_request().send().promise.await.unwrap();

            let save_resp = {
                let mut req = boot.save_by_request();
                req.get().set_logical("llm");
                req.send().promise.await.unwrap()
            };
            let token = save_resp.get().unwrap().get_token().unwrap().to_vec();
            assert!(!token.is_empty(), "token should be non-empty");

            // Restore. The cap returned should be a fresh caretaker
            // pointing at the same provider; calling chat() proves it.
            let restore_resp = {
                let mut req = boot.restore_request();
                req.get().set_token(&token);
                req.send().promise.await.unwrap()
            };
            let restored: llm_chat_v1::Client = restore_resp
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability()
                .unwrap();

            let mut chat_req: capnp::capability::Request<
                llm_chat_v1::chat_params::Owned,
                llm_chat_v1::chat_results::Owned,
            > = restored.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("via restore");
            }
            let resp = chat_req.send().promise.await.unwrap();
            let text = resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: via restore");
            assert!(
                *starter.calls.borrow() >= 1,
                "restored cap should also wake-on-call",
            );

            // Restoring an unknown token errors.
            let mut req = boot.restore_request();
            req.get().set_token(b"bogus");
            let err = match req.send().promise.await {
                Ok(_) => panic!("unknown token should fail"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("unknown token") || err.to_string().contains("restore"),
                "unexpected error: {err}",
            );
        });
    }

    /// SaveBy persists with a parent_cap_id pointing at the handshake
    /// grant. Severing that grant invalidates the token: restore
    /// returns an error rather than yielding a usable cap.
    #[test]
    fn restore_fails_after_parent_severed() {
        use crate::rpc::lazy_provider::NoopStarter;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let cons_sock = dir.join("cons.sock");

            let db = Db::memory().unwrap();
            db.with(|c| {
                for id in ["prov", "cons"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(Broker::new(db).unwrap());
            let cap_id = broker
                .grant_capability(&GrantParams {
                    subject_id: "cons".into(),
                    object_id: "prov".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            // Pre-register so handshake/saveBy works.
            let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
            providers.register("prov", "llm.chat.v1", stub.into_client_hook());
            let st: std::rc::Rc<dyn crate::rpc::InstanceStarter> = std::rc::Rc::new(NoopStarter);

            let sock = cons_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st_clone = st.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st_clone, std::path::PathBuf::from("/tmp"), "cons".into()).await;
            });
            for _ in 0..50 {
                if cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let stream = tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);
            boot.handshake_request().send().promise.await.unwrap();

            let mut req = boot.save_by_request();
            req.get().set_logical("llm");
            let token = req
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_token()
                .unwrap()
                .to_vec();

            // Sever the underlying grant — the token's parent.
            broker.sever(&cap_id, "owner revoked share").unwrap();

            // Restore now fails.
            let mut req = boot.restore_request();
            req.get().set_token(&token);
            let err = match req.send().promise.await {
                Ok(_) => panic!("restore should fail after sever"),
                Err(e) => e,
            };
            assert!(
                err.to_string().to_lowercase().contains("sever")
                    || err.to_string().contains("unknown"),
                "expected sever-related error, got: {err}",
            );
        });
    }

    /// Phase 3: a grain saves one of its sub-objects via
    /// saveSubObject(interface, objectId), gets a token, restores
    /// it later, and the platform calls back into the grain's
    /// restorable.v1 cap to reconstitute. The test grain hands
    /// every restore-request the same chat impl, so a chat round-
    /// trip on the restored cap proves the full path works.
    #[test]
    fn save_sub_object_round_trip_via_restorable() {
        use crate::rpc::lazy_provider::NoopStarter;
        use darude_wire::restorable_capnp::restorable;

        // A restorable.v1 impl that returns an EchoLlm for any
        // object_id. Real grains would key off the bytes; for the
        // test the body doesn't matter — we just need the wire to
        // round-trip.
        struct RestorableImpl;
        impl restorable::Server for RestorableImpl {
            fn restore(
                &mut self,
                _params: restorable::RestoreParams,
                mut results: restorable::RestoreResults,
            ) -> capnp::capability::Promise<(), capnp::Error> {
                let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
                results
                    .get()
                    .get_cap()
                    .set_as_capability(stub.into_client_hook());
                capnp::capability::Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let cons_sock = dir.join("cons.sock");

            let db = Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at) VALUES ('cons', 'instance', 'cons', 0)",
                    [],
                )
                .unwrap();
            });
            let broker = Arc::new(Broker::new(db).unwrap());

            // The consumer is ALSO the provider of restorable.v1 —
            // grains save their OWN sub-objects. Pre-register the
            // restorable impl so the platform can reach it.
            let providers = ProvidersRegistry::new();
            let restorable_cap: restorable::Client = capnp_rpc::new_client(RestorableImpl);
            providers.register(
                "cons",
                "restorable.v1",
                restorable_cap.into_client_hook(),
            );

            let st: std::rc::Rc<dyn crate::rpc::InstanceStarter> = std::rc::Rc::new(NoopStarter);

            let sock = cons_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st_clone = st.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st_clone, std::path::PathBuf::from("/tmp"), "cons".into()).await;
            });
            for _ in 0..50 {
                if cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let stream = tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);
            boot.handshake_request().send().promise.await.unwrap();

            // Mint a sub-object token. ObjectId = arbitrary bytes
            // ("row-42") that only the grain interprets.
            let mut req = boot.save_sub_object_request();
            req.get().set_interface("llm.chat.v1");
            req.get().set_object_id(b"row-42");
            let token = req
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_token()
                .unwrap()
                .to_vec();

            // Restore. Platform mints a caretaker whose every chat()
            // call back-asks the grain's restorable.v1 for the cap,
            // then forwards through it.
            let mut req = boot.restore_request();
            req.get().set_token(&token);
            let restored: llm_chat_v1::Client = req
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability()
                .unwrap();

            let mut chat_req: capnp::capability::Request<
                llm_chat_v1::chat_params::Owned,
                llm_chat_v1::chat_results::Owned,
            > = restored.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("sub-obj");
            }
            let resp = chat_req.send().promise.await.unwrap();
            let text = resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: sub-obj");
        });
    }

    /// `cap.save()` directly on a typed cap: schema-level extends
    /// gives LlmChatV1 a save() method, and the caretaker overrides
    /// it to mint a SturdyRef token equivalent to saveBy. The
    /// returned token round-trips through restore() and yields a
    /// working cap.
    #[test]
    fn typed_cap_save_then_restore_round_trip() {
        use crate::rpc::lazy_provider::NoopStarter;
        use darude_wire::persistent_capnp::persistent;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let cons_sock = dir.join("cons.sock");

            let db = Db::memory().unwrap();
            db.with(|c| {
                for id in ["prov", "cons"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(Broker::new(db).unwrap());
            broker
                .grant_capability(&GrantParams {
                    subject_id: "cons".into(),
                    object_id: "prov".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
            providers.register("prov", "llm.chat.v1", stub.into_client_hook());
            let st: std::rc::Rc<dyn crate::rpc::InstanceStarter> = std::rc::Rc::new(NoopStarter);

            let sock = cons_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st_clone = st.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st_clone, std::path::PathBuf::from("/tmp"), "cons".into()).await;
            });
            for _ in 0..50 {
                if cons_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let stream = tokio::net::UnixStream::connect(&cons_sock).await.unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);

            let requires_resp = boot.handshake_request().send().promise.await.unwrap();
            let requires = requires_resp.get().unwrap().get_requires().unwrap();
            let llm: llm_chat_v1::Client =
                requires.get(0).get_cap().get_as_capability().unwrap();

            // Direct cap.save() — no logical name needed. The
            // caretaker's persistent::Server impl handles dispatch.
            // We cast through Persistent's typed client (the
            // server-side dispatch routes by interface_id).
            let persistent_view: persistent::Client =
                capnp::capability::FromClientHook::new(llm.clone().into_client_hook());
            let save_resp = persistent_view
                .save_request()
                .send()
                .promise
                .await
                .unwrap();
            let token = save_resp.get().unwrap().get_token().unwrap().to_vec();
            assert!(!token.is_empty(), "save should yield a non-empty token");

            // Restore the token; the resulting cap forwards chat
            // through to EchoLlm, proving the wire is intact.
            let mut req = boot.restore_request();
            req.get().set_token(&token);
            let restored: llm_chat_v1::Client = req
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability()
                .unwrap();

            let mut chat_req: capnp::capability::Request<
                llm_chat_v1::chat_params::Owned,
                llm_chat_v1::chat_results::Owned,
            > = restored.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("typed save");
            }
            let resp = chat_req.send().promise.await.unwrap();
            let text = resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: typed save");
        });
    }

    /// Handshake vends a Spawn cap when the spawner's manifest
    /// declared `requires: { spawner: { interface: spawn.v1 } }`,
    /// and calling spawn() on it creates a new app_instance row
    /// + returns a working cap parented to the spawner's authority.
    #[test]
    fn spawn_cap_handshake_and_invoke() {
        use darude_wire::spawn_capnp::spawn;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let spawner_sock = dir.join("spawner.sock");

            // Target package: lives on disk so
            // read_manifest_for_package can parse it. Provides
            // llm.chat.v1 so spawn() has an interface to vend.
            let target_pkg_dir = dir.join("target-pkg");
            std::fs::create_dir_all(&target_pkg_dir).unwrap();
            std::fs::write(
                target_pkg_dir.join("darude.app.yaml"),
                "id: targetapp\nname: Target\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: llm.chat.v1\n    rights: []\n",
            )
            .unwrap();

            let db = Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('target-pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", target_pkg_dir.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at)
                     VALUES ('spawner', 'instance', 'spawner', 0)",
                    [],
                )
                .unwrap();
            });
            let broker = Arc::new(Broker::new(db.clone()).unwrap());

            // Pre-mint the spawn.v1 grant for the spawner — what
            // install::grant_spawn_caps would do at install time.
            // Logical name "spawner" matches what we'd put in the
            // spawner's manifest's requires map.
            broker
                .grant_capability(&GrantParams {
                    subject_id: "spawner".into(),
                    object_id: "spawner".into(), // self-ref convention
                    interface: "spawn.v1".into(),
                    // Allowlist scopes the cap to target-pkg.
                    rights: vec!["spawn:target-pkg".into()],
                    parent_id: None,
                    logical: Some("spawner".into()),
                    display_tag: Some("platform:spawn".into()),
                    offerer_username: None,
                })
                .unwrap();

            // Custom starter: instead of actually starting bwrap,
            // pre-register a stub llm.chat.v1 cap under the new
            // instance id the moment ensure_running is called.
            // Captures the instance id so the test can verify it.
            struct FakeBoot {
                providers: ProvidersRegistry,
            }
            impl crate::rpc::lazy_provider::InstanceStarter for FakeBoot {
                fn ensure_running<'a>(
                    &'a self,
                    instance_id: &'a str,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<()>> + 'a>,
                > {
                    let providers = self.providers.clone();
                    let id = instance_id.to_string();
                    Box::pin(async move {
                        let stub: llm_chat_v1::Client = capnp_rpc::new_client(EchoLlm);
                        providers.register(
                            &id,
                            "llm.chat.v1",
                            FromClientHook::into_client_hook(stub),
                        );
                        Ok(())
                    })
                }
                fn note_call_start(
                    &self,
                    _: &str,
                ) -> Box<dyn crate::rpc::CallGuard> {
                    Box::new(crate::rpc::NoopGuard)
                }
            }

            let providers = ProvidersRegistry::new();
            let starter: Rc<dyn crate::rpc::InstanceStarter> = Rc::new(FakeBoot {
                providers: providers.clone(),
            });
            // Also need a no-op starter ahead of spawn time for
            // the SPAWNER itself; the FakeBoot is what spawn() will
            // call on the NEW instance. Spawner is never started
            // by ensure_running (test connects directly).

            // Spawner cap.sock listener. data_dir is real because
            // spawn() will call create_instance which writes dirs.
            let data_dir = dir.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let sock = spawner_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st = starter.clone();
            let dd = data_dir.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st, dd, "spawner".into()).await;
            });
            for _ in 0..50 {
                if spawner_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Handshake: requires.spawner = a spawn.v1 cap.
            let stream = tokio::net::UnixStream::connect(&spawner_sock)
                .await
                .unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);

            let resp = boot.handshake_request().send().promise.await.unwrap();
            let requires = resp.get().unwrap().get_requires().unwrap();
            assert_eq!(requires.len(), 1);
            assert_eq!(
                requires.get(0).get_name().unwrap().to_str().unwrap(),
                "spawner"
            );
            let spawner_cap: spawn::Client = requires
                .get(0)
                .get_cap()
                .get_as_capability()
                .unwrap();

            // Call spawn(target-pkg, llm.chat.v1). The FakeBoot
            // starter registers the cap under the new instance id;
            // spawn() resolves it, mints a caretaker, returns.
            let mut req = spawner_cap.spawn_request();
            {
                let mut r = req.get();
                r.set_package_id("target-pkg");
                r.set_interface("llm.chat.v1");
                r.set_params(b"");
            }
            let spawn_resp = req
                .send()
                .promise
                .await
                .expect("spawn should succeed");
            let new_instance_id = spawn_resp
                .get()
                .unwrap()
                .get_instance_id()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert!(!new_instance_id.is_empty());
            let new_cap: llm_chat_v1::Client = spawn_resp
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability()
                .unwrap();

            // The returned cap forwards through to EchoLlm.
            let mut chat_req: capnp::capability::Request<
                llm_chat_v1::chat_params::Owned,
                llm_chat_v1::chat_results::Owned,
            > = new_cap.chat_request();
            {
                let mut req_b = chat_req.get().init_req();
                let mut msgs = req_b.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content("via spawn");
            }
            let chat_resp = chat_req.send().promise.await.unwrap();
            let text = chat_resp
                .get()
                .unwrap()
                .get_resp()
                .unwrap()
                .get_text()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_eq!(text, "echo: via spawn");

            // The broker recorded a row: new instance is owned by
            // the spawner, parented to its spawn.v1 grant.
            let intro: (String, Option<String>) = db.with(|c| {
                c.query_row(
                    "SELECT id, parent_id FROM capabilities
                     WHERE subject_id = 'spawner'
                       AND object_id = ?1
                       AND interface = 'llm.chat.v1'",
                    rusqlite::params![new_instance_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
            });
            assert!(intro.1.is_some(), "spawn grant should have parent_id");
        });
    }

    /// A Spawn cap scoped to package A must refuse to spawn package
    /// B. Proves the allowlist is enforced (default-deny), not just
    /// recorded. Setup mirrors the positive test but grants
    /// rights=[spawn:allowed-pkg] then asks to spawn other-pkg.
    #[test]
    fn spawn_cap_rejects_out_of_allowlist_package() {
        use darude_wire::spawn_capnp::spawn;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let dir = tempdir();
            let spawner_sock = dir.join("spawner.sock");

            // Two packages on disk. The spawner is allowed to spawn
            // "allowed-pkg" but will try "other-pkg".
            for (pkg_id, app_id) in [("allowed-pkg", "allowedapp"), ("other-pkg", "otherapp")] {
                let pkg_dir = dir.join(pkg_id);
                std::fs::create_dir_all(&pkg_dir).unwrap();
                std::fs::write(
                    pkg_dir.join("darude.app.yaml"),
                    format!(
                        "id: {app_id}\nname: X\nversion: 0.0.0\n\
                         runtime:\n  type: command\n  command: [/bin/true]\n\
                         provides:\n  - interface: llm.chat.v1\n    rights: []\n"
                    ),
                )
                .unwrap();
            }

            let db = Db::memory().unwrap();
            db.with(|c| {
                for (pkg_id, dir_name) in
                    [("allowed-pkg", "allowed-pkg"), ("other-pkg", "other-pkg")]
                {
                    c.execute(
                        "INSERT INTO app_packages (id, source_url, source_ref,
                           resolved_commit, manifest_json, created_at)
                         VALUES (?1, ?2, 'local', 'local', '{}', 0)",
                        rusqlite::params![
                            pkg_id,
                            format!("file://{}", dir.join(dir_name).display())
                        ],
                    )
                    .unwrap();
                }
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at)
                     VALUES ('spawner', 'instance', 'spawner', 0)",
                    [],
                )
                .unwrap();
            });
            let broker = Arc::new(Broker::new(db.clone()).unwrap());
            broker
                .grant_capability(&GrantParams {
                    subject_id: "spawner".into(),
                    object_id: "spawner".into(),
                    interface: "spawn.v1".into(),
                    rights: vec!["spawn:allowed-pkg".into()], // NOT other-pkg
                    parent_id: None,
                    logical: Some("spawner".into()),
                    display_tag: Some("platform:spawn".into()),
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let starter: Rc<dyn crate::rpc::InstanceStarter> =
                Rc::new(crate::rpc::lazy_provider::NoopStarter);
            let data_dir = dir.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();

            let sock = spawner_sock.clone();
            let b = broker.clone();
            let p = providers.clone();
            let st = starter.clone();
            let dd = data_dir.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_cap_socket(sock, b, p, st, dd, "spawner".into()).await;
            });
            for _ in 0..50 {
                if spawner_sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let stream = tokio::net::UnixStream::connect(&spawner_sock)
                .await
                .unwrap();
            let (r, w) = stream.into_split();
            let net = twoparty::VatNetwork::new(
                futures::io::BufReader::new(r.compat()),
                futures::io::BufWriter::new(w.compat_write()),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut rpc = RpcSystem::new(Box::new(net), None);
            let boot: bootstrap_api::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            tokio::task::spawn_local(rpc);

            let resp = boot.handshake_request().send().promise.await.unwrap();
            let spawner_cap: spawn::Client = resp
                .get()
                .unwrap()
                .get_requires()
                .unwrap()
                .get(0)
                .get_cap()
                .get_as_capability()
                .unwrap();

            // Allowed package → would succeed (but NoopStarter never
            // registers, so we don't actually exercise it here).
            // The point of this test is the DENY path:
            let mut req = spawner_cap.spawn_request();
            {
                let mut r = req.get();
                r.set_package_id("other-pkg"); // not on allowlist
                r.set_interface("llm.chat.v1");
                r.set_params(b"");
            }
            let err = match req.send().promise.await {
                Ok(_) => panic!("spawn of out-of-allowlist package should fail"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("not authorized")
                    && err.to_string().contains("other-pkg"),
                "expected authorization error, got: {err}"
            );

            // No instance row should have been created for other-pkg.
            let count: i64 = db.with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM app_instances WHERE package_id = 'other-pkg'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
            });
            assert_eq!(count, 0, "denied spawn must not create an instance");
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
    impl darude_wire::persistent_capnp::persistent::Server for EchoLlm {}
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

