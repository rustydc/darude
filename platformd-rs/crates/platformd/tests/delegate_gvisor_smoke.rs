// Real-sandboxed-grain smoke for HELD-CAP DELEGATION across a wake + sever
// (docs/durable-held-caps.md, "Held-cap delegation"). The sibling of
// durable_gvisor_smoke: same real durable-smoke-grain, but the saved cap that
// wakes it is one a holder DELEGATED to a recipient — proving a delegated cap
// takes the identical restore-to-a-grain path, and that severing the holder's
// hold cascades to revoke it.
//
//   1. launch durable-smoke-grain + await Ready (boot.log: 1 line);
//   2. a holder ("source") registers a sub-object SturdyRef on the grain +
//      an `immediate` saved cap, then DELEGATES it to "recipient" via
//      Broker::delegate_held — the recipient gets its OWN grant + token;
//   3. force-hibernate the grain (SIGTERM via the sweep) and await Stopped;
//   4. fire_durable on the RECIPIENT's token WAKES the grain (boot.log: 2
//      lines) and delivers the payload (notified.txt) — the delegated cap
//      works across the membrane exactly like a directly-saved one;
//   5. sever the HOLDER's hold; fire_durable on the recipient's token now
//      reports not-delivered (cascade), and the token no longer restores.
//
// Gated on DARUDE_SMOKE_GRAIN=1 (needs runsc/crun + skopeo + umoci), like
// durable_gvisor_smoke. Isolation via DARUDE_SMOKE_ISOLATION (default gvisor).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use darude_broker::{Broker, Db, GrantParams};
use darude_platformd_lib::install;
use darude_platformd_lib::snapshot::SupervisorSnapshot;
use darude_platformd_lib::supervisor::{InstanceStatus, Supervisor};

fn smoke_isolation() -> String {
    std::env::var("DARUDE_SMOKE_ISOLATION").unwrap_or_else(|_| "gvisor".into())
}

fn should_run() -> bool {
    if std::env::var("DARUDE_SMOKE_GRAIN").as_deref() != Ok("1") {
        eprintln!("delegate_gvisor_smoke: set DARUDE_SMOKE_GRAIN=1 to run; skipping");
        return false;
    }
    for tool in ["skopeo", "umoci"] {
        let ok = std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("delegate_gvisor_smoke: {tool} not found; skipping");
            return false;
        }
    }
    if smoke_isolation() == "gvisor" {
        let runsc = std::env::var("DARUDE_RUNSC").unwrap_or_else(|_| "runsc".into());
        let ok = Path::new(&runsc).exists()
            || std::process::Command::new(&runsc)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        if !ok {
            eprintln!("delegate_gvisor_smoke: runsc not found; skipping");
        }
        return ok;
    }
    true
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root above crates/platformd")
        .to_path_buf()
}

fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

async fn poll_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Serialize a one-poke trigger batch (root = TriggerParams { payloads }),
/// the durable pending/scheduled format fire_durable expects.
fn poke(text: &str) -> Vec<u8> {
    use darude_wire::trigger_v1_capnp::trigger;
    let mut msg = capnp::message::Builder::new_default();
    msg.init_root::<trigger::trigger_params::Builder>()
        .init_payloads(1)
        .get(0)
        .set_text(text);
    capnp::serialize::write_message_to_words(&msg)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[test]
fn delegate_gvisor_smoke() {
    if !should_run() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_test_writer()
        .try_init();
    let isolation = smoke_isolation();
    std::env::set_var("DARUDE_DEFAULT_ISOLATION", &isolation);
    if isolation == "gvisor" {
        std::env::set_var("DARUDE_RUNSC_ROOTLESS", "1");
        std::env::set_var("DARUDE_RUNSC_IGNORE_CGROUPS", "1");
        if std::env::var("DARUDE_RUNSC_PLATFORM").is_err() {
            std::env::set_var("DARUDE_RUNSC_PLATFORM", "systrap");
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let ws = workspace_root();
        // Short data dir: the bound platform.sock path is SUN_LEN-capped.
        let data_dir = std::env::temp_dir()
            .join(format!("dg{}", &uuid::Uuid::new_v4().simple().to_string()[..6]));
        std::fs::create_dir_all(&data_dir).unwrap();

        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let supervisor = Rc::new(Supervisor::new(
            db.clone(),
            broker.clone(),
            data_dir.clone(),
            ws.clone(),
            SupervisorSnapshot::new(),
            "http".into(),
            "localhost:0".into(),
        ));
        supervisor.install_requires_resolver();

        // CARGO_BIN_EXE points at the host-target (glibc) build; the
        // pack-app-image call below carries its ldd closure so it runs in
        // the image. DARUDE_SMOKE_BIN lets a caller supply a prebuilt
        // binary (e.g. static-musl) instead.
        let bin = std::env::var("DARUDE_SMOKE_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_durable-smoke-grain")));
        let app_dir = ws
            .join("platformd-rs")
            .join("target")
            .join(format!("dgsmoke-app-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&app_dir).unwrap();
        let pack = std::process::Command::new("bash")
            .arg(ws.join("scripts/pack-app-image.sh"))
            // pack-app-image (not pack-oci): CARGO_BIN_EXE builds are
            // glibc-dynamic, so the image needs the ldd closure + ELF
            // interpreter, not a FROM-scratch single file.
            .arg("--bin").arg(format!("{}:/durable-smoke-grain", bin.display()))
            .arg("--name").arg("darude.local/durable-smoke")
            .arg("--out").arg(app_dir.join("img.tar"))
            .output()
            .expect("run pack-app-image.sh");
        assert!(
            pack.status.success(),
            "pack-app-image.sh failed: {}",
            String::from_utf8_lossy(&pack.stderr)
        );
        let manifest = "id: durable-smoke\n\
             name: Durable Smoke\n\
             version: 0.1.0\n\
             hidden: true\n\
             runtime:\n  \
               type: image\n  \
               image: darude.local/durable-smoke\n  \
               archive: img.tar\n  \
               command: [\"/durable-smoke-grain\"]\n\
             hooks:\n  \
               restore: true\n\
             hibernate:\n  \
               idle_secs: 1\n\
             permissions:\n  \
               - owner\n"
            .to_string();
        std::fs::write(app_dir.join("darude.app.yaml"), manifest).unwrap();

        let pkg = install::install_app(&db, &ws, &app_dir).expect("install");
        let inst =
            install::create_instance(&db, &pkg, &data_dir, Some("smoke"), "main", None)
                .await
                .expect("create_instance");
        let id = inst.instance_id.clone();
        let boot_log = inst.state_dir.join("boot.log");
        let notified = inst.state_dir.join("notified.txt");

        let row = supervisor.row_by_id(&id).await.expect("row");
        supervisor.start_instance(row).await.expect("start_instance");
        assert!(
            supervisor
                .await_status(&id, Duration::from_secs(60), |s| matches!(s, InstanceStatus::Ready))
                .await,
            "grain never became Ready (status={:?})",
            supervisor.status(&id)
        );
        assert!(
            poll_until(Duration::from_secs(10), || line_count(&boot_log) >= 1).await,
            "grain didn't write its first boot line"
        );
        assert_eq!(line_count(&boot_log), 1, "expected exactly one boot before hibernation");

        // The holder's saved sub-cap on the grain, anchored on its hold.
        let hold = broker
            .grant_capability(&GrantParams {
                subject_id: "source".into(),
                object_id: id.clone(),
                rights: Vec::new(),
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let obj_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"doc-1");
        let token_a = broker
            .mint_sturdy_ref(&id, "trigger.v1", Some(&obj_b64), "source", Some(&hold))
            .unwrap();
        broker.record_saved_cap("source", &token_a, "immediate", None, "").unwrap();

        // Delegate it to "recipient": its own grant + token for the same
        // sub-object, chained under the holder's hold.
        let (recip_grant, token_b) = broker
            .delegate_held("source", &token_a, "recipient", &[])
            .expect("delegate_held");
        // The recipient re-vends it at its handshake (the pickup surface).
        let saved = broker.list_saved_caps("recipient").unwrap();
        assert!(saved.iter().any(|c| c.token == token_b), "recipient must hold the delegated token");

        // Force hibernation.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        supervisor.hibernation_sweep_once(Instant::now()).await;
        assert!(
            supervisor
                .await_status(&id, Duration::from_secs(20), |s| matches!(s, InstanceStatus::Stopped))
                .await,
            "grain never hibernated (status={:?})",
            supervisor.status(&id)
        );
        supervisor.sessions().evict_grain(&id);
        assert_eq!(line_count(&boot_log), 1, "hibernation should not relaunch the grain");

        // Fire the RECIPIENT's token: restore_for_fire must WAKE the grain
        // and deliver — the delegated cap on the same restore path.
        let delivered = darude_platformd_lib::rpc::triggers::fire_durable(
            "recipient",
            &token_b,
            &poke("delegated-wake"),
            now_millis(),
            Some(&recip_grant),
            &db,
            &broker,
            supervisor.sessions(),
            supervisor.starter(),
        )
        .await
        .expect("fire_durable");
        assert!(delivered, "fire_durable on the delegated token should deliver");
        assert!(
            poll_until(Duration::from_secs(30), || {
                std::fs::read_to_string(&notified)
                    .map(|s| s.contains("delegated-wake"))
                    .unwrap_or(false)
            })
            .await,
            "delegated notification never reached the woken grain (boot_log lines={}, notified={:?})",
            line_count(&boot_log),
            std::fs::read_to_string(&notified).ok()
        );
        assert!(
            line_count(&boot_log) >= 2,
            "expected the grain to be re-launched by the wake (boot_log lines={})",
            line_count(&boot_log)
        );

        // Sever the HOLDER's hold -> cascades to the delegate. A fire on
        // the recipient's token now finds it revoked and delivers nothing.
        broker.sever(&hold, "test").unwrap();
        assert!(
            broker.restore_sturdy_ref_privileged(&token_b).unwrap().is_none(),
            "severing the holder's hold must revoke the recipient's token"
        );
        let after = darude_platformd_lib::rpc::triggers::fire_durable(
            "recipient",
            &token_b,
            &poke("post-sever"),
            now_millis(),
            Some(&recip_grant),
            &db,
            &broker,
            supervisor.sessions(),
            supervisor.starter(),
        )
        .await
        .expect("fire_durable after sever");
        assert!(!after, "a severed delegate must not deliver");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&app_dir);
    });
}
