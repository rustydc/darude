// Migration step 4 (docs/self-discovery.md): the handshake's `requires`
// resolution is answered OVER the discovery walk. This proves the live
// SupervisorRequiresResolver — now sourcing its enumeration from
// rpc::discovery::enumerate_held — still binds a grain's declared requires
// to live caps end to end (a real install + wire + resolve, no sandbox).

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
        // Two single-grain packages wired at launch (grant_bindings —
        // the requiresBindings path), the only wiring left since
        // multi-grain packages were retired.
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
             api: llm.chat.v1\n",
        );
        let chat_pkg = mk(
            "chat",
            "id: chat\nname: Chat\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             routes: [{ path: /, type: http }]\n\
             requires:\n  llm: { interface: llm.chat.v1 }\n",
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
        let bindings: std::collections::BTreeMap<String, String> =
            [("llm".to_string(), provider_inst.clone())].into();
        install::grant_bindings(&db, &broker, &chat_inst, &chat_pkg.manifest, &bindings, None)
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

        // The requires resolution (now discovery-sourced) binds the chat's
        // declared `llm` require to a live cap.
        let binds = resolver
            .resolve_for(&chat_inst, &PrincipalKey::anonymous(), &[])
            .await
            .expect("resolve_for");
        assert!(
            binds.iter().any(|b| b.logical == "llm"),
            "llm require resolved over discovery; got {:?}",
            binds.iter().map(|b| b.logical.clone()).collect::<Vec<_>>()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    });
}
