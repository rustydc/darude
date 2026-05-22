// End-to-end-ish integration: spawn the three app binaries as
// subprocesses (no bwrap), each pointing at a different cap.sock the
// platform listens on, exercise the chat→enforcer→provider chain via
// a fourth "client" connecting to provider's chat directly through
// the wired caretakers, and assert the fake-mode response round-trips.
//
// This is the proof-of-life that ties slices 5/6/7/9 + the Rust apps
// together end-to-end, without needing the full main-glue HTTP API
// surface. e2e-mvp.sh's actual assertions land once main.rs grows
// the /api/instances + /api/audit + /api/capabilities endpoints.

use anyhow::Result;
use capnp::capability::FromClientHook;
use darude_broker::{Broker, Db, GrantParams};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const BUDGET: u64 = 10_000;

#[test]
fn chat_to_enforcer_to_provider_fake_mode() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    // Build the workspace so the binaries we'll spawn are up to date.
    // Running `cargo test` already builds the workspace, but the test
    // depends on the binaries by path, not by Cargo dependency, so we
    // need to make that dependency explicit.
    let build = Command::new(env!("CARGO"))
        .args(["build", "--workspace", "--release", "--quiet"])
        .output()
        .expect("cargo build");
    if !build.status.success() {
        panic!(
            "cargo build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let temp = tempdir();
        let provider_run = temp.join("provider/run");
        let enforcer_run = temp.join("enforcer/run");
        let chat_run = temp.join("chat/run");
        for d in [&provider_run, &enforcer_run, &chat_run] {
            std::fs::create_dir_all(d).unwrap();
        }

        // Set up the platform-side state: broker + providers registry +
        // capability rows linking the instances. The instance ids are
        // chosen so the cap rows match the sockets the apps will
        // listen on.
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let providers = darude_platformd_lib::rpc::ProvidersRegistry::new();
        seed_instances_and_caps(&db, &broker).unwrap();

        // Three cap-socket listeners (one per instance) — the same
        // pattern the supervisor uses, but lifted out for the test.
        for (instance_id, run_dir) in [
            ("prov", &provider_run),
            ("enf", &enforcer_run),
            ("chat", &chat_run),
        ] {
            let sock = run_dir.join("cap.sock");
            let broker = broker.clone();
            let providers = providers.clone();
            let id = instance_id.to_string();
            tokio::task::spawn_local(async move {
                let _ = darude_platformd_lib::rpc::serve_cap_socket(
                    sock,
                    broker,
                    providers,
                    darude_platformd_lib::rpc::PowerboxState::new(),
                    id,
                )
                .await;
            });
        }
        wait_for_socks(&[
            provider_run.join("cap.sock"),
            enforcer_run.join("cap.sock"),
            chat_run.join("cap.sock"),
        ])
        .await;

        // Start provider + enforcer (no bwrap; direct subprocesses).
        // Provider goes first so its handshake completes before the
        // enforcer asks for its cap.
        let mut prov_child = spawn_app(
            "llm-openai-provider",
            &provider_run.join("cap.sock"),
            &[("DARUDE_FAKE_OPENAI", "1"), ("DARUDE_INSTANCE_ID", "prov")],
            None,
        );
        let mut enf_child = spawn_app(
            "llm-enforcer",
            &enforcer_run.join("cap.sock"),
            &[
                ("DARUDE_BUDGET_TOKENS", &BUDGET.to_string()),
                ("DARUDE_INSTANCE_ID", "enf"),
            ],
            None,
        );
        // Give the provider + enforcer a moment to handshake. The
        // provider is C++ — first start dynamically links libcapnp /
        // libcurl / libstdc++ which takes a beat. We wait for the
        // providers registry to actually see "llm.chat.v1" from the
        // prov instance instead of using a fixed sleep.
        for _ in 0..200 {
            if providers.get("prov", "llm.chat.v1").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            providers.get("prov", "llm.chat.v1").is_some(),
            "provider didn't register llm.chat.v1 within 5s"
        );
        // Then a brief pause for the enforcer's bootstrap requires to
        // resolve (the broker hands it the provider cap, which it
        // stashes in upstream_holder).
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Act as the chat: connect to its cap.sock and do the
        // bootstrap handshake (no provides — chat is leaf-side).
        let chat_sock = chat_run.join("cap.sock");
        let stream = tokio::net::UnixStream::connect(&chat_sock).await.unwrap();
        let (read, write) = stream.into_split();
        use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        let network = twoparty::VatNetwork::new(
            futures::io::BufReader::new(read.compat()),
            futures::io::BufWriter::new(write.compat_write()),
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        );
        let mut rpc_system = RpcSystem::new(Box::new(network), None);
        let bootstrap: darude_wire::bootstrap_capnp::bootstrap_api::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(rpc_system);

        let resp = bootstrap
            .handshake_request()
            .send()
            .promise
            .await
            .expect("chat handshake");
        let requires = resp.get().unwrap().get_requires().unwrap();
        assert!(
            requires.len() >= 1,
            "chat handshake should return at least the llm cap"
        );
        let mut llm: Option<darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client> = None;
        for i in 0..requires.len() {
            let entry = requires.get(i);
            let name = entry.get_name().unwrap().to_str().unwrap();
            if name == "llm" {
                let any: darude_wire::bootstrap_capnp::bootstrap_api::Client =
                    entry.get_cap().get_as_capability().unwrap();
                llm = Some(FromClientHook::new(any.into_client_hook()));
            }
        }
        let llm = llm.expect("chat: 'llm' requires");

        // Send "hello" through the chain.
        let mut req = llm.chat_request();
        {
            let mut req_b = req.get().init_req();
            let mut msgs = req_b.reborrow().init_messages(1);
            let mut m = msgs.reborrow().get(0);
            m.set_role(darude_wire::llm_chat_v1_capnp::llm_chat_v1::Role::User);
            m.set_content("hello");
        }
        let chat_resp = req.send().promise.await.expect("chat() through chain");
        let r = chat_resp.get().unwrap().get_resp().unwrap();
        let text = r.get_text().unwrap().to_str().unwrap();
        assert_eq!(text, "fake-echo: hello", "two-hop chain delivered reply");

        // Audit: there should be at least one OK 'complete' row.
        // 'complete' (not 'chat') matches what the caretaker emits —
        // see rpc/caretakers.rs::audit. The same operation name is
        // what the e2e scripts query against.
        let ok_count: i64 = db.with(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM audit_events
                 WHERE operation = 'complete' AND status = 'ok'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert!(
            ok_count >= 1,
            "expected at least one ok 'complete' audit row, got {ok_count}"
        );

        kill_child(&mut prov_child);
        kill_child(&mut enf_child);
    });
}

fn seed_instances_and_caps(db: &Db, broker: &Broker) -> Result<()> {
    db.with(|c| {
        for (id, name) in [
            ("prov", "llm-openai-provider"),
            ("enf", "llm-enforcer"),
            ("chat", "basic-chat"),
        ] {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', ?2, 0)",
                rusqlite::params![id, name],
            )
            .unwrap();
        }
    });
    // chat → enforcer (logical "llm")
    broker.grant_capability(&GrantParams {
        subject_id: "chat".into(),
        object_id: "enf".into(),
        interface: "llm.chat.v1".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    // enforcer → provider (logical "llm")
    broker.grant_capability(&GrantParams {
        subject_id: "enf".into(),
        object_id: "prov".into(),
        interface: "llm.chat.v1".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    Ok(())
}

fn tempdir() -> PathBuf {
    let p = std::env::temp_dir().join(format!("darude-three-hop-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn workspace_target_release() -> PathBuf {
    // The tests run from the platformd crate's dir, so target/ is two
    // levels up.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir.parent().unwrap().parent().unwrap();
    workspace.join("target/release")
}

fn spawn_app(name: &str, sock: &std::path::Path, env: &[(&str, &str)], _: Option<()>) -> Child {
    // The OpenAI provider is C++; everything else is a Rust binary
    // in target/release/. The C++ binary lives next to its sources
    // under platformd-rs/cpp/llm-openai-provider/build/, built by
    // the e2e scripts (or by hand). We assume it's present here —
    // the test panics with a clear message if not.
    let bin = if name == "llm-openai-provider" {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace = manifest_dir.parent().unwrap().parent().unwrap();
        let p = workspace.join("cpp/llm-openai-provider/build/llm-openai-provider");
        assert!(
            p.exists(),
            "missing C++ provider binary at {} — run \
             `cd platformd-rs/cpp/llm-openai-provider && mkdir -p build && \
             cd build && cmake -DFOUND_LIBATOMIC=ON .. && cmake --build . -j`",
            p.display()
        );
        p
    } else {
        workspace_target_release().join(name)
    };
    let mut cmd = Command::new(&bin);
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("DARUDE_SOCKET", sock)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect(&format!("spawn {name}"));
    // Echo child output to the test's stderr, prefixed.
    if let Some(out) = child.stdout.as_ref().map(|_| ()) {
        let _ = out;
    }
    child
}

async fn wait_for_socks(socks: &[PathBuf]) {
    for _ in 0..100 {
        if socks.iter().all(|s| s.exists()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("sockets never appeared: {socks:?}");
}

fn kill_child(c: &mut Child) {
    let _ = c.kill();
    let _ = c.wait();
}
