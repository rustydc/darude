// Migration steps 4+5 (docs/self-discovery.md): the handshake's `requires`
// resolution is answered OVER the discovery walk, and — blocker (b) closed —
// the handshake pushes only the PLATFORM-SYNTH BOOTSTRAP. Provider-backed
// bindings are pulled by the grain from Self.held() at factory time
// (SessionRequires::pull_from_self). This proves both halves against a real
// install + wire (no sandbox): the resolver delivers `self` and NOT the
// provider binding, and the same broker state projects that binding as a
// vendable Self.held() slot — the pull's source of truth.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use darude_broker::{Broker, Db};
use darude_platformd_lib::install;
use darude_platformd_lib::rpc::session_pool::{PrincipalKey, RequiresResolver};
use darude_platformd_lib::snapshot::SupervisorSnapshot;
use darude_platformd_lib::supervisor::{Supervisor, SupervisorRequiresResolver};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root above crates/platformd")
        .to_path_buf()
}

#[test]
fn handshake_requires_are_sourced_from_discovery() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let tmp = std::env::temp_dir().join(format!("darude-hod-{}", uuid::Uuid::new_v4()));
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        // Two single-grain packages, wired POST-LAUNCH the way the
        // powerbox does (launch wiring is gone) — a slot-bound grant
        // into chat's `llm`.
        let mk = |id: &str, yaml: &str| {
            let dir = tmp.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
            install::install_app(&db, &tmp, &dir).unwrap()
        };
        let provider_pkg = mk(
            "provider",
            "id: provider\nname: P\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             abi: 2\n\
             api: llm.chat.v1\n",
        );
        let chat_pkg = mk(
            "chat",
            "id: chat\nname: Chat\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             routes: [{ path: /, type: http }]\n\
             abi: 2\n\
             requires:\n  llm: { interface: llm.chat.v1 }\n\
             \x20\x20self: { interface: self.v1, rights: [read] }\n",
        );
        let provider_inst =
            install::launch_auto_start_grains(&db, &broker, &provider_pkg, &data_dir, "owner")
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();
        let chat_inst =
            install::launch_auto_start_grains(&db, &broker, &chat_pkg, &data_dir, "owner")
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();
        broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: chat_inst.clone(),
                object_id: provider_inst.clone(),
                rights: Vec::new(),
                parent_id: None,
                logical: Some("llm".into()),
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: Some("llm.chat.v1".into()),
            })
            .unwrap();

        let sup = Rc::new(Supervisor::new(
            db.clone(),
            broker.clone(),
            data_dir.clone(),
            workspace_root(),
            SupervisorSnapshot::new(),
            "http".into(),
            "localhost:0".into(),
        ));
        let resolver = SupervisorRequiresResolver { sup };

        // The handshake push is the platform-synth bootstrap ONLY:
        // `self` rides it; the provider-backed `llm` binding does not.
        let binds = resolver
            .resolve_for(&chat_inst, &PrincipalKey::anonymous(), &[])
            .await
            .expect("resolve_for");
        let logicals: Vec<String> = binds.iter().map(|b| b.logical.clone()).collect();
        assert!(
            logicals.iter().any(|l| l == "self"),
            "the self bootstrap rides the handshake; got {logicals:?}"
        );
        assert!(
            !logicals.iter().any(|l| l == "llm"),
            "provider bindings are pulled, not pushed; got {logicals:?}"
        );

        // The pull's source of truth: the same broker state projects the
        // llm binding as a Self.held() slot with a vendable inline cap.
        let anchor = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: chat_inst.clone(),
                object_id: chat_inst.clone(),
                rights: Vec::new(),
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let sessions = Rc::new(darude_platformd_lib::rpc::session_pool::SessionPool::new(
            data_dir.clone(),
        ));
        let self_impl = darude_platformd_lib::rpc::self_cap::SelfImpl {
            db: db.clone(),
            broker: broker.clone(),
            sessions,
            starter: Rc::new(darude_platformd_lib::rpc::lazy_provider::NoopStarter),
            subject_id: chat_inst.clone(),
            principal: PrincipalKey::anonymous(),
            authority_cap_id: anchor,
            session_id: "test".into(),
            rights: Vec::new(),
            synth: None,
        };
        let sc: darude_wire::self_v1_capnp::self_::Client = capnp_rpc::new_client(self_impl);
        let resp = sc.held_request().send().promise.await.unwrap();
        let r = resp.get().unwrap();
        let slots = r.get_slots().unwrap();
        let llm_slot = slots
            .iter()
            .find(|s| s.get_name().unwrap().to_str().unwrap() == "llm")
            .expect("llm slot declared");
        let bindings = llm_slot.get_bindings().unwrap();
        assert_eq!(bindings.len(), 1, "the launch binding fills the slot");
        assert!(
            bindings.get(0).has_cap(),
            "the slot binding vends inline — what pull_from_self wires"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    });
}
