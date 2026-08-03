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
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("darude.app.yaml"),
            r#"
id: hod-stack
name: HOD
version: 0.0.0
default_grain: chat
grains:
  - id: provider
    auto_start: true
    runtime: { type: image, image: darude.local/t, command: ["/bin/true"] }
    api: llm.chat.v1
  - id: chat
    auto_start: true
    runtime: { type: image, image: darude.local/t, command: ["/bin/true"] }
    routes: [{ path: /, type: http }]
    requires:
      llm: { interface: llm.chat.v1, from: provider }
"#,
        )
        .unwrap();

        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pkg = install::install_app(&db, &tmp, &tmp).unwrap();
        let launched =
            install::launch_auto_start_grains(&db, &broker, &pkg, &data_dir, "owner")
                .await
                .unwrap();
        let chat_inst = launched
            .iter()
            .find(|l| l.grain_id == "chat")
            .unwrap()
            .instance
            .instance_id
            .clone();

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
