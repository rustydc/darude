// Real-sandboxed-grain smoke for durable held caps (docs/durable-held-caps.md).
//
// Boots a REAL sandboxed grain (durable-smoke-grain, the Sink) under the
// supervisor, then drives the full DeliverNow path against it:
//
//   1. launch + await Ready, confirm the grain booted (boot.log: 1 line);
//   2. register a sub-object SturdyRef on it + an `immediate` saved cap;
//   3. force-hibernate it (SIGTERM via the sweep) and await Stopped;
//   4. fire_durable -> restore_for_fire WAKES the hibernated grain
//      (boot.log: 2 lines), restorable.restore rebuilds the Trigger, and the
//      coalesced payload is delivered (notified.txt: the payload text).
//
// This is the one path the in-process component tests can't model: a real
// process that is SIGTERM'd and then re-launched by the restore, talking to
// the platform over its registered v2 connection across the sandbox boundary.
//
// Isolation is selectable via DARUDE_SMOKE_ISOLATION: `hostkernel` (crun) and
// `gvisor` (runsc, default) both pass — the grain binds the short in-sandbox
// the host-bound /darude/run/platform.sock and registers across the boundary.
// (Keep `data_dir` short: a unix socket path is capped at ~108 bytes (SUN_LEN),
// and the 36-char instance uuid in the dialed path eats most of it.)
//
// Gated on DARUDE_SMOKE_GRAIN=1 so a normal `cargo test` run skips it (it needs
// runsc/crun + skopeo + umoci and spawns real processes). The grain is the
// sibling test bin (glibc), packed with its ldd closure by
// scripts/pack-app-image.sh into the archive the manifest references.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use darude_broker::{Broker, Db, GrantParams};
use darude_platformd_lib::install;
use darude_platformd_lib::snapshot::SupervisorSnapshot;
use darude_platformd_lib::supervisor::{InstanceStatus, Supervisor};

/// The isolation tier to launch the grain under (DARUDE_SMOKE_ISOLATION,
/// default `gvisor` = runsc; `hostkernel` selects crun).
fn smoke_isolation() -> String {
    std::env::var("DARUDE_SMOKE_ISOLATION").unwrap_or_else(|_| "gvisor".into())
}

/// Run only when explicitly asked. For a gVisor run, also require runsc.
fn should_run() -> bool {
    if std::env::var("DARUDE_SMOKE_GRAIN").as_deref() != Ok("1") {
        eprintln!("durable_gvisor_smoke: set DARUDE_SMOKE_GRAIN=1 to run; skipping");
        return false;
    }
    // Packing the grain image needs the daemonless OCI toolchain.
    for tool in ["skopeo", "umoci"] {
        let ok = std::process::Command::new(tool)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("durable_gvisor_smoke: {tool} not found; skipping");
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
            eprintln!("durable_gvisor_smoke: runsc not found; skipping");
        }
        return ok;
    }
    true
}

/// Repo root — the directory `{{workspace}}` resolves to. CARGO_MANIFEST_DIR
/// is <repo>/platformd-rs/crates/platformd.
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root above crates/platformd")
        .to_path_buf()
}

/// Count newline-terminated lines in a state file (0 if absent).
fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path).map(|s| s.lines().count()).unwrap_or(0)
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

#[test]
fn durable_gvisor_smoke() {
    if !should_run() {
        return;
    }
    // Surface platform-side warnings (deliver/restore/session) to stderr.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_test_writer()
        .try_init();
    // Isolation: default hostkernel (bwrap). For a gVisor run, set the
    // rootless/cgroup-less flags this kind of environment needs.
    let isolation = smoke_isolation();
    std::env::set_var("DARUDE_DEFAULT_ISOLATION", &isolation);
    if isolation == "gvisor" {
        std::env::set_var("DARUDE_RUNSC_ROOTLESS", "1");
        std::env::set_var("DARUDE_RUNSC_IGNORE_CGROUPS", "1");
        if std::env::var("DARUDE_RUNSC_PLATFORM").is_err() {
            std::env::set_var("DARUDE_RUNSC_PLATFORM", "systrap");
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let ws = workspace_root();
        // The data dir must be SHORT: the platform binds
        // <data_dir>/instances/<uuid-36>/run/platform.sock, and a unix socket
        // path is capped at ~108 bytes (SUN_LEN). The 36-char instance uuid +
        // "/instances//run/platform.sock" already eats ~65, so keep the base
        // tiny. (Production data dirs like /var/lib/darude stay well under.)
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

        // The grain binary (cargo built it as a sibling bin; CARGO_BIN_EXE
        // gives the exact debug/release path), packed into a `FROM scratch`
        // OCI archive — the same packaging every grain uses.
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_durable-smoke-grain"));

        // Minimal flat manifest: a single image grain, hibernating after 1s
        // idle, serving restorable.v1 from its factory. install_app resolves
        // `archive:` relative to the app dir, so stage both under the
        // workspace target dir.
        let app_dir = ws
            .join("platformd-rs")
            .join("target")
            .join(format!("gsmoke-app-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&app_dir).unwrap();
        let pack = std::process::Command::new("bash")
            .arg(ws.join("scripts/pack-app-image.sh"))
            // pack-app-image (not pack-oci): CARGO_BIN_EXE builds are
            // glibc-dynamic, so the image needs the ldd closure + ELF
            // interpreter, not a FROM-scratch single file.
            .arg("--bin")
            .arg(format!("{}:/durable-smoke-grain", bin.display()))
            .arg("--name")
            .arg("darude.local/durable-smoke")
            .arg("--out")
            .arg(app_dir.join("img.tar"))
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
        let inst = install::create_instance(&db, &pkg, &data_dir, Some("smoke"), "main", None)
            .await
            .expect("create_instance");
        let id = inst.instance_id.clone();
        let boot_log = inst.state_dir.join("boot.log");
        let notified = inst.state_dir.join("notified.txt");

        // Launch + wait for Ready.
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

        // A sub-object SturdyRef on the grain (objectId set => restore path) +
        // an `immediate` saved cap so fire_durable delivers synchronously.
        let parent = broker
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
        let token =
            broker.mint_sturdy_ref(&id, "trigger.v1", Some(&obj_b64), &id, Some(&parent)).unwrap();
        broker.record_saved_cap("source", &token, "immediate", None, "").unwrap();

        // Force hibernation: idle past idle_secs, then sweep -> SIGTERM.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        supervisor.hibernation_sweep_once(Instant::now()).await;
        assert!(
            supervisor
                .await_status(&id, Duration::from_secs(20), |s| matches!(
                    s,
                    InstanceStatus::Stopped
                ))
                .await,
            "grain never hibernated (status={:?})",
            supervisor.status(&id)
        );
        supervisor.sessions().evict_grain(&id);
        assert_eq!(line_count(&boot_log), 1, "hibernation should not relaunch the grain");

        // Fire: restore_for_fire must WAKE the hibernated grain and deliver.
        let payload = {
            use darude_wire::trigger_v1_capnp::trigger;
            // Durable pending/scheduled format: root = TriggerParams { payloads }.
            let mut msg = capnp::message::Builder::new_default();
            let params = msg.init_root::<trigger::trigger_params::Builder>();
            params.init_payloads(1).get(0).set_text("hello-durable");
            capnp::serialize::write_message_to_words(&msg)
        };
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
                as i64;
        let delivered = darude_platformd_lib::rpc::triggers::fire_durable(
            "source",
            &token,
            &payload,
            now,
            Some(&parent),
            &db,
            &broker,
            supervisor.sessions(),
            supervisor.starter(),
        )
        .await
        .expect("fire_durable");
        assert!(delivered, "fire_durable should report delivered");

        // The wake re-launched the process (2nd boot) and delivered the payload.
        assert!(
            poll_until(Duration::from_secs(30), || {
                std::fs::read_to_string(&notified)
                    .map(|s| s.contains("hello-durable"))
                    .unwrap_or(false)
            })
            .await,
            "notification never reached the woken grain (boot_log lines={}, notified={:?})",
            line_count(&boot_log),
            std::fs::read_to_string(&notified).ok()
        );
        assert!(
            line_count(&boot_log) >= 2,
            "expected the grain to be re-launched by the wake (boot_log lines={})",
            line_count(&boot_log)
        );

        // Best-effort cleanup.
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&app_dir);
    });
}
