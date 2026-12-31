use super::launch::*;
use super::*;
use crate::manifest::{GrainConfig, HibernatePolicy, Manifest, RuntimeSpec};
use crate::snapshot::SupervisorSnapshot;
use darude_broker::{Broker, Db};
use std::collections::BTreeMap;

// ---- image OCI spec derivation --------------------------------

fn bind_to<'a>(spec: &'a OciGrainSpec, dest: &str) -> Option<&'a OciBind> {
    spec.binds.iter().find(|b| b.destination == dest)
}

fn ispec(command: &[&str]) -> OciGrainSpec {
    ispec_egress(command, false)
}

fn ispec_egress(command: &[&str], proxied_egress: bool) -> OciGrainSpec {
    gvisor_oci_spec_image(
        PathBuf::from("/cache/images/sha256-abc/rootfs"),
        &command.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        &[("DARUDE_PLATFORM_SOCKET".into(), "/darude/run/platform.sock".into())],
        std::path::Path::new("/data/run"),
        std::path::Path::new("/data/state"),
        proxied_egress,
        &[],
        &[],
    )
    .unwrap()
}

#[test]
fn image_spec_binds_only_run_and_state() {
    let spec = ispec(&["opencode", "serve"]);
    // The image *is* the rootfs: no host /usr, no workspace, no
    // /darude/bin staging of argv[0] (it runs verbatim).
    assert!(bind_to(&spec, "/usr").is_none(), "image carries its own /usr");
    assert!(bind_to(&spec, "/darude/workspace").is_none(), "no workspace bind");
    assert!(bind_to(&spec, "/darude/bin/opencode").is_none(), "no argv0 staging");
    assert_eq!(spec.command, vec!["opencode".to_string(), "serve".to_string()]);
    // Only run + state are bound, both writable.
    assert!(!bind_to(&spec, "/darude/run").unwrap().readonly);
    assert!(!bind_to(&spec, "/darude/state").unwrap().readonly);
    assert_eq!(spec.rootfs, PathBuf::from("/cache/images/sha256-abc/rootfs"));
}

#[test]
fn image_spec_root_is_overlay_writable() {
    // The shared image rootfs is never mutated: the OCI root is writable
    // via a runsc overlay, so root_readonly is false.
    let spec = ispec(&["opencode"]);
    assert!(!spec.root_readonly, "image root is overlay-writable");
    let cfg = darude_sandbox::build_oci_config(&spec);
    assert_eq!(cfg["root"]["readonly"], serde_json::json!(false));
}

#[test]
fn image_spec_points_home_and_caches_at_state() {
    // Persistent caches/config land in the bound state dir so they survive
    // the ephemeral root overlay across restarts.
    let spec = ispec(&["opencode"]);
    let get = |k: &str| spec.env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());
    assert_eq!(get("HOME").as_deref(), Some("/darude/state"));
    assert_eq!(get("XDG_CACHE_HOME").as_deref(), Some("/darude/state/cache"));
    assert!(get("PATH").is_some(), "a PATH is defaulted for bare argv0");
    assert_eq!(spec.cwd, "/darude/state");
}

#[test]
fn image_spec_keeps_manifest_env_over_defaults() {
    // A manifest-supplied HOME/PATH wins over the defaults.
    let spec = gvisor_oci_spec_image(
        PathBuf::from("/r"),
        &["app".into()],
        &[("HOME".into(), "/work".into()), ("PATH".into(), "/opt/bin".into())],
        std::path::Path::new("/run"),
        std::path::Path::new("/state"),
        false,
        &[],
        &[],
    )
    .unwrap();
    let get = |k: &str| spec.env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());
    assert_eq!(get("HOME").as_deref(), Some("/work"));
    assert_eq!(get("PATH").as_deref(), Some("/opt/bin"));
}

#[test]
fn image_spec_egress_binds_and_rewrites_bridge() {
    // The spawn path wraps argv as [<bridge host path>, --listen, …, --,
    // <image cmd>…]. The image spec binds the host bridge into the image
    // and rewrites argv[0] to the in-sandbox path; the inner command is
    // left as an image path.
    let spec = ispec_egress(
        &[
            "/ws/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge",
            "--listen",
            "127.0.0.1:3128",
            "--uds",
            "/darude/run/egress.sock",
            "--",
            "opencode",
            "serve",
        ],
        true,
    );
    let bridge = bind_to(&spec, "/darude/bin/darude-egress-bridge").expect("bridge bound");
    assert!(bridge.readonly);
    assert_eq!(
        bridge.source,
        PathBuf::from(
            "/ws/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge"
        )
    );
    assert_eq!(spec.command[0], "/darude/bin/darude-egress-bridge");
    // The inner image command survives untouched.
    assert_eq!(
        &spec.command[spec.command.len() - 2..],
        &["opencode".to_string(), "serve".to_string()]
    );
    // No host /etc bind: the image carries its own CA trust store.
    assert!(bind_to(&spec, "/etc/ssl").is_none());
}

#[test]
fn image_spec_carries_volume_binds() {
    // The mount plane (docs/fs-caps.md): resolved volume binds ride the
    // spec next to run/state, readonly per the grant's rights.
    let spec = gvisor_oci_spec_image(
        PathBuf::from("/r"),
        &["app".into()],
        &[],
        std::path::Path::new("/run"),
        std::path::Path::new("/state"),
        false,
        &[],
        &[
            OciBind {
                source: PathBuf::from("/data/volumes/vol-1"),
                destination: "/media".into(),
                readonly: true,
            },
            OciBind {
                source: PathBuf::from("/data/volumes/vol-2"),
                destination: "/downloads".into(),
                readonly: false,
            },
        ],
    )
    .unwrap();
    let media = bind_to(&spec, "/media").expect("media bound");
    assert!(media.readonly);
    assert_eq!(media.source, PathBuf::from("/data/volumes/vol-1"));
    assert!(!bind_to(&spec, "/downloads").unwrap().readonly);
    // The OCI config renders them with the matching option.
    let cfg = darude_sandbox::build_oci_config(&spec);
    let mounts = cfg["mounts"].as_array().unwrap();
    let m = mounts.iter().find(|m| m["destination"] == "/media").unwrap();
    assert!(m["options"].as_array().unwrap().iter().any(|o| o == "ro"));
}

#[test]
fn image_spec_rejects_empty_command() {
    let err = gvisor_oci_spec_image(
        PathBuf::from("/r"),
        &[],
        &[],
        std::path::Path::new("/run"),
        std::path::Path::new("/state"),
        false,
        &[],
        &[],
    )
    .unwrap_err();
    assert!(err.contains("explicit command"), "got: {err}");
}

// ---- image source transport + digest verification -----------------

#[test]
fn oci_copy_source_picks_transport_by_kind() {
    let dir = std::env::temp_dir().join(format!("darude-oci-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // A directory is an OCI layout (oci:); a file is an archive (oci-archive:).
    assert_eq!(oci_copy_source(&dir), format!("oci:{}", dir.display()));
    let file = dir.join("img.tar");
    std::fs::write(&file, b"x").unwrap();
    assert_eq!(oci_copy_source(&file), format!("oci-archive:{}", file.display()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_oci_index_digest_reads_manifest_digest() {
    let dir = std::env::temp_dir().join(format!("darude-idx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("index.json"),
        r#"{"schemaVersion":2,"manifests":[{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:abc123","size":349}]}"#,
    )
    .unwrap();
    assert_eq!(read_oci_index_digest(&dir).unwrap(), "sha256:abc123");
    // Missing index → error.
    let empty = std::env::temp_dir().join(format!("darude-idx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&empty).unwrap();
    assert!(read_oci_index_digest(&empty).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&empty);
}

#[test]
fn rootless_userns_adds_single_uid_map() {
    // crun host-kernel image launch, rootless: a user namespace + a 1-wide
    // container-root→host-uid map, added on top of the base spec's
    // namespaces (which already has pid/net/ipc/uts/mount).
    let spec = ispec(&["/bin/true"]);
    let mut cfg = darude_sandbox::build_oci_config(&spec);
    apply_rootless_userns(&mut cfg, 1000, 1000);
    let ns: Vec<&str> = cfg["linux"]["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap())
        .collect();
    assert!(ns.contains(&"user"), "user ns added: {ns:?}");
    assert!(ns.contains(&"network"), "network ns retained (empty netns)");
    assert_eq!(cfg["linux"]["uidMappings"][0]["hostID"], 1000);
    assert_eq!(cfg["linux"]["uidMappings"][0]["containerID"], 0);
    assert_eq!(cfg["linux"]["uidMappings"][0]["size"], 1);
    assert_eq!(cfg["linux"]["gidMappings"][0]["hostID"], 1000);
    // Idempotent: a second apply doesn't duplicate the user ns.
    apply_rootless_userns(&mut cfg, 1000, 1000);
    let users = cfg["linux"]["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["type"].as_str() == Some("user"))
        .count();
    assert_eq!(users, 1, "user ns not duplicated");
}

fn devpts_options(cfg: &serde_json::Value) -> Vec<String> {
    cfg["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"].as_str() == Some("devpts"))
        .expect("base spec mounts devpts")["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn rootless_userns_drops_devpts_gid_the_single_uid_map_cannot_satisfy() {
    // Under a 1-wide gid map, gid 5 does not exist in the user namespace,
    // and mounting devpts with `gid=5` fails EINVAL — the grain dies at
    // launch. The single-uid path strips the option (as `crun spec
    // --rootless` does); the rest of the stanza survives.
    let spec = ispec(&["/bin/true"]);
    let mut cfg = darude_sandbox::build_oci_config(&spec);
    assert!(
        devpts_options(&cfg).iter().any(|o| o == "gid=5"),
        "base spec carries the standard gid=5: {:?}",
        devpts_options(&cfg)
    );
    apply_rootless_userns(&mut cfg, 1000, 1000);
    let opts = devpts_options(&cfg);
    assert!(!opts.iter().any(|o| o.starts_with("gid=")), "gid dropped: {opts:?}");
    for keep in ["newinstance", "ptmxmode=0666", "mode=0620"] {
        assert!(opts.iter().any(|o| o == keep), "{keep} retained: {opts:?}");
    }
    // The range-mapped path maps gid 5 onto a real sub-gid, so it keeps it.
    let mut ranged = darude_sandbox::build_oci_config(&spec);
    apply_range_userns(&mut ranged, 1000, 1000, 100_000, 65_536, 200_000, 65_536);
    assert!(devpts_options(&ranged).iter().any(|o| o == "gid=5"));
}

#[test]
fn range_userns_maps_second_uid_into_subid_range() {
    // Multi-uid grain (CAP_SETUID): container-root → host uid (size 1) plus
    // container 1.. → the delegated sub-id range, so a drop-uid like 999
    // lands on a real host sub-uid the gofer can chown.
    let spec = ispec(&["/bin/true"]);
    let mut cfg = darude_sandbox::build_oci_config(&spec);
    apply_range_userns(&mut cfg, 1000, 1000, 100_000, 65_536, 200_000, 65_536);
    let ns: Vec<&str> = cfg["linux"]["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap())
        .collect();
    assert!(ns.contains(&"user"), "user ns added: {ns:?}");
    let um = cfg["linux"]["uidMappings"].as_array().unwrap();
    assert_eq!(um.len(), 2, "root map + sub-uid range");
    assert_eq!(um[0]["containerID"], 0);
    assert_eq!(um[0]["hostID"], 1000);
    assert_eq!(um[0]["size"], 1);
    assert_eq!(um[1]["containerID"], 1);
    assert_eq!(um[1]["hostID"], 100_000);
    assert_eq!(um[1]["size"], 65_536);
    // container uid 999 resolves to host 100_000 + (999 - 1) = 100_998.
    assert_eq!(cfg["linux"]["gidMappings"][1]["hostID"], 200_000);
}

#[test]
fn subid_range_parses_by_name_or_uid_and_env_override() {
    let dir = std::env::temp_dir().join(format!("darude-subid-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("subuid");
    std::fs::write(&f, "ubuntu:100000:65536\n1000:500000:1000\n").unwrap();
    let p = f.to_string_lossy();
    // Match by name.
    assert_eq!(
        resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 1234, Some("ubuntu")),
        Some((100_000, 65_536))
    );
    // Match by uid string when the name doesn't match.
    assert_eq!(
        resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 1000, Some("nobody")),
        Some((500_000, 1000))
    );
    // No match → None.
    assert_eq!(
        resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 4242, Some("ghost")),
        None
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---- cgroup-v2 enforcement detection ------------------------------

/// Build a synthetic /sys/fs/cgroup tree: `root_ctrls` at the unified root
/// (None → not a cgroup2 mount), and our own subtree at `rel` exposing
/// `sub_ctrls`. Returns the temp sysfs root.
fn fake_cgroupfs(root_ctrls: Option<&str>, rel: &str, sub_ctrls: Option<&str>) -> PathBuf {
    let root = std::env::temp_dir().join(format!("darude-cg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    if let Some(c) = root_ctrls {
        std::fs::write(root.join("cgroup.controllers"), c).unwrap();
    }
    let dir = root.join(rel.trim_start_matches('/'));
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(c) = sub_ctrls {
        std::fs::write(dir.join("cgroup.controllers"), c).unwrap();
    }
    root
}

#[test]
fn cgroup2_enforceable_accepts_delegated_subtree() {
    let root = fake_cgroupfs(
        Some("cpuset cpu memory pids"),
        "/user.slice/platformd.scope",
        Some("memory pids cpu"),
    );
    let got =
        cgroup2_enforceable(&root, "0::/user.slice/platformd.scope\n1:name=systemd:/legacy\n");
    // Returns our subtree path; the supervisor nests grain-<id> under it.
    assert_eq!(got.as_deref(), Some("/user.slice/platformd.scope"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cgroup2_enforceable_rejects_v1_and_undelegated() {
    // No unified root cgroup.controllers → legacy/hybrid v1 → None.
    let root = fake_cgroupfs(None, "/some/path", Some("memory pids"));
    assert!(cgroup2_enforceable(&root, "0::/some/path\n").is_none());
    let _ = std::fs::remove_dir_all(&root);

    // cgroup2, but the controllers we cap aren't delegated into our
    // subtree → can't enforce mem/pids → None.
    let root = fake_cgroupfs(Some("memory pids"), "/u/p", Some("cpuset"));
    assert!(cgroup2_enforceable(&root, "0::/u/p\n").is_none());
    let _ = std::fs::remove_dir_all(&root);

    // cgroup2 root present but our subtree dir doesn't exist (no
    // cgroup.controllers to read) → None.
    let root = fake_cgroupfs(Some("memory pids"), "/exists", Some("memory pids"));
    assert!(cgroup2_enforceable(&root, "0::/does/not/exist\n").is_none());
    let _ = std::fs::remove_dir_all(&root);
}

fn dummy_grain(hibernate: Option<HibernatePolicy>) -> GrainConfig {
    GrainConfig {
        id: "main".into(),
        name: None,
        runtime: RuntimeSpec::Image {
            image: "darude.local/t".into(),
            archive: None,
            command: vec!["/bin/true".into()],
            port: None,
        },
        routes: vec![],
        api: None,
        exports: vec![],
        hooks: Default::default(),
        requires: BTreeMap::new(),
        rights: vec![],
        hibernate,
        service_worker: None,
        device_access: false,
        template: None,
        caps: vec![],
        ready_secs: None,
        embodied: false,
        egress_provider: false,
    }
}

fn dummy_manifest(hibernate: Option<HibernatePolicy>) -> Manifest {
    Manifest {
        id: "test-app".into(),
        name: "Test".into(),
        version: "0.0.0".into(),
        hidden: false,
        icon: None,
        grain: dummy_grain(hibernate),
    }
}

fn dummy_state(
    id: &str,
    status: InstanceStatus,
    last_seen_secs_ago: u64,
    pid: Option<u32>,
    hibernate: Option<HibernatePolicy>,
) -> Rc<InstanceState> {
    let now = std::time::Instant::now();
    let last_seen =
        now.checked_sub(std::time::Duration::from_secs(last_seen_secs_ago)).unwrap_or(now);
    Rc::new(InstanceState {
        row: AppInstanceRow {
            id: id.into(),
            package_id: "pkg".into(),
            name: id.into(),
            state_path: "/tmp".into(),
            route_path: "/x/".into(),
            status: "ready".into(),
            created_at: 0,
            route_host: None,
            grain_id: "main".into(),
            release_id: None,
        },
        manifest: dummy_manifest(hibernate.clone()),
        grain: dummy_grain(hibernate),
        app_dir_rel: ".".into(),
        run_dir: "/tmp".into(),
        http_socket_path: None,
        egress: false,
        status: RefCell::new(status),
        status_change: Notify::new(),
        last_seen_at: RefCell::new(last_seen),
        pid: RefCell::new(pid),
        kill_deadline: RefCell::new(None),
        active_calls: RefCell::new(0),
        sigkilled: std::cell::Cell::new(false),
        runsc_stop: RefCell::new(None),
        teardown: RefCell::new(None),
        last_exit: RefCell::new(None),
        crash_strikes: std::cell::Cell::new(0),
        last_crash_at: std::cell::Cell::new(None),
        log: Rc::new(crate::grain_log::GrainLog::open(
            &std::env::temp_dir().join(format!("darude-suptest-{}", uuid::Uuid::new_v4())),
            None,
        )),
        started_at: std::time::Instant::now(),
        fuse_bridges: RefCell::new(Vec::new()),
        egress_proxy: RefCell::new(None),
        udp_listeners: RefCell::default(),
    })
}

fn fresh_supervisor() -> Rc<Supervisor> {
    let db = Db::memory().unwrap();
    let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
    Rc::new(Supervisor::new(
        db,
        broker,
        "/tmp/darude-test".into(),
        "/tmp".into(),
        SupervisorSnapshot::new(),
        "http".into(),
        "localhost".into(),
    ))
}

/// The hibernation sweep targets the right instances:
/// - Ready + idle + hibernate-policy + alive pid → SIGTERM (and
///   transition to Stopping).
/// - Anything Stopped/Starting → leave alone.
/// - No hibernate policy → the platform default threshold applies
///   (an instance inside it is left alone).
/// - Within idle threshold → leave alone.
///
/// We test by running a single sweep iteration and inspecting
/// status transitions; the SIGTERM target is fork()ed in-test
/// so we don't kill anything we care about.
#[test]
fn hibernation_sweep_only_signals_eligible_instances() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();

        // 1. Eligible: Ready, idle 120s, policy idle_secs=60,
        //    alive pid (we fork a "sleep" so SIGTERM has a real
        //    target and doesn't trigger a stray-kill warning).
        let mut sleeper = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = sleeper.id();
        sup.state.borrow_mut().insert(
            "should-hibernate".into(),
            dummy_state(
                "should-hibernate",
                InstanceStatus::Ready,
                120,
                pid,
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );

        // 2. Ineligible: Ready but recent.
        sup.state.borrow_mut().insert(
            "recent".into(),
            dummy_state(
                "recent",
                InstanceStatus::Ready,
                5,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );

        // 3. Ineligible: no policy → the platform default (1h)
        //    applies, and 120s idle is well inside it.
        sup.state.borrow_mut().insert(
            "no-policy".into(),
            dummy_state("no-policy", InstanceStatus::Ready, 120, Some(99999), None),
        );

        // 4. Ineligible: idle + policy but not Ready.
        sup.state.borrow_mut().insert(
            "stopping".into(),
            dummy_state(
                "stopping",
                InstanceStatus::Stopping,
                120,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );

        // Run a single sweep iteration manually. We can't call
        // hibernation_sweep_loop directly (it loops); inline its
        // body once.
        let now = std::time::Instant::now();
        let snapshot: Vec<Rc<InstanceState>> = sup.state.borrow().values().cloned().collect();
        for s in snapshot {
            let idle_limit = sup.hibernate_idle_secs(&s.grain);
            if idle_limit == 0 {
                continue;
            }
            if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < std::time::Duration::from_secs(idle_limit) {
                continue;
            }
            let Some(pid) = *s.pid.borrow() else {
                continue;
            };
            *s.status.borrow_mut() = InstanceStatus::Stopping;
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }

        // Only the eligible instance transitions.
        assert!(matches!(
            *sup.state.borrow()["should-hibernate"].status.borrow(),
            InstanceStatus::Stopping
        ));
        assert!(matches!(*sup.state.borrow()["recent"].status.borrow(), InstanceStatus::Ready));
        assert!(matches!(*sup.state.borrow()["no-policy"].status.borrow(), InstanceStatus::Ready));
        assert!(matches!(
            *sup.state.borrow()["stopping"].status.borrow(),
            InstanceStatus::Stopping
        ));

        // Reap the sleeper so we don't leak a zombie.
        let _ = sleeper.wait().await;
    });
}

/// A transport grain (egress_provider) carrying a running grain's
/// egress is never hibernated, however idle it looks: traffic through it
/// rides its data socket, not cross-grain calls, so last_seen_at can't
/// see it. Hibernating it cut HA and the music server off mid-use. A
/// transport whose consumers are all stopped idles out as usual, and so
/// does an ordinary grain. Drives the real hibernation_sweep_once.
#[test]
fn hibernation_keeps_a_transport_up_while_a_consumer_runs() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        let db = sup.broker.db();
        let u = crate::users::create_user(&db, "owner", "O", "hunter2hunter2", true).unwrap();
        // Route `consumer` through `tailnet`, and `parked` through `tailnet-2`.
        for (consumer, provider) in [("consumer", "tailnet"), ("parked", "tailnet-2")] {
            crate::owners::set_owner(&sup.broker, provider, &u.id, &["owner".to_string()]).unwrap();
            let root =
                crate::users::ensure_transport_egress_root(&sup.broker, &db, &u.id, provider)
                    .unwrap();
            sup.broker
                .attenuate_egress_cap(&root, consumer, &darude_broker::EgressScope::Any, None)
                .unwrap();
        }
        let idle = Some(HibernatePolicy { idle_secs: 60 });
        let mut sleepers = Vec::new();
        let mut spawn = || {
            let c = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
            let pid = c.id();
            sleepers.push(c);
            pid
        };
        let transport = |id: &str, pid| {
            let st = dummy_state(id, InstanceStatus::Ready, 300, pid, idle.clone());
            let mut st = Rc::try_unwrap(st).ok().unwrap();
            st.grain.egress_provider = true;
            Rc::new(st)
        };
        let busy_t = transport("tailnet", spawn());
        let lone_t = transport("tailnet-2", spawn());
        let plain = dummy_state("plain", InstanceStatus::Ready, 300, spawn(), idle.clone());
        // `consumer` is running (and recently busy); `parked` hibernated.
        let consumer = dummy_state("consumer", InstanceStatus::Ready, 0, Some(99999), idle.clone());
        let parked = dummy_state("parked", InstanceStatus::Stopped, 300, None, idle.clone());
        for st in [busy_t, lone_t, plain, consumer, parked] {
            sup.state.borrow_mut().insert(st.row.id.clone(), st);
        }

        sup.hibernation_sweep_once(std::time::Instant::now()).await;

        let status = |id: &str| *sup.state.borrow()[id].status.borrow();
        assert_eq!(status("tailnet"), InstanceStatus::Ready, "carries a running consumer");
        assert_eq!(status("tailnet-2"), InstanceStatus::Stopping, "its only consumer is stopped");
        assert_eq!(status("plain"), InstanceStatus::Stopping, "ordinary idle grain");
        assert_eq!(status("consumer"), InstanceStatus::Ready, "recently active");

        for mut c in sleepers {
            let _ = c.kill().await;
        }
    });
}

/// An instance with active in-flight calls must NOT be
/// hibernated, even if its last_seen_at predates the idle
/// threshold (long-running streams scenario). The sweep checks
/// active_calls > 0 and skips.
#[test]
fn hibernation_sweep_skips_busy_instances() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();

        // Both instances are idle-and-overdue. The "busy" one
        // has active_calls=1; the "free" one has active_calls=0.
        let busy = dummy_state(
            "busy",
            InstanceStatus::Ready,
            300,
            Some(99999),
            Some(HibernatePolicy { idle_secs: 60 }),
        );
        *busy.active_calls.borrow_mut() = 1;
        let free = dummy_state(
            "free",
            InstanceStatus::Ready,
            300,
            Some(99999),
            Some(HibernatePolicy { idle_secs: 60 }),
        );
        sup.state.borrow_mut().insert("busy".into(), busy);
        sup.state.borrow_mut().insert("free".into(), free);

        // Inline one sweep iteration (same body as the loop).
        // We don't actually SIGTERM (pid 99999 is bogus) — we
        // only want to observe the status transition.
        let now = std::time::Instant::now();
        let snapshot: Vec<Rc<InstanceState>> = sup.state.borrow().values().cloned().collect();
        for s in snapshot {
            let idle_limit = sup.hibernate_idle_secs(&s.grain);
            if idle_limit == 0 || !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < std::time::Duration::from_secs(idle_limit) {
                continue;
            }
            if *s.active_calls.borrow() > 0 {
                continue;
            }
            if s.pid.borrow().is_none() {
                continue;
            }
            *s.status.borrow_mut() = InstanceStatus::Stopping;
        }

        // Busy instance kept Ready; free one transitioned.
        assert!(matches!(*sup.state.borrow()["busy"].status.borrow(), InstanceStatus::Ready));
        assert!(matches!(*sup.state.borrow()["free"].status.borrow(), InstanceStatus::Stopping));
    });
}

/// Hibernation is the platform default: a grain with NO
/// `hibernate:` policy falls under the platform-wide idle
/// threshold, and only an explicit `idle_secs: 0` opts a grain
/// out. (Shrinks the default so the test doesn't idle for an
/// hour.)
#[test]
fn hibernation_default_applies_without_policy() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        sup.default_hibernate_idle_secs.set(60);

        // Both idle 120s > the 60s default. "defaulted" has no
        // policy; "opted-out" says idle_secs: 0 explicitly.
        sup.state.borrow_mut().insert(
            "defaulted".into(),
            dummy_state("defaulted", InstanceStatus::Ready, 120, Some(99999), None),
        );
        sup.state.borrow_mut().insert(
            "opted-out".into(),
            dummy_state(
                "opted-out",
                InstanceStatus::Ready,
                120,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 0 }),
            ),
        );

        // Inline one sweep iteration (same body as the loop),
        // stopping short of the actual SIGTERM (pid is bogus).
        let now = std::time::Instant::now();
        let snapshot: Vec<Rc<InstanceState>> = sup.state.borrow().values().cloned().collect();
        for s in snapshot {
            let idle_limit = sup.hibernate_idle_secs(&s.grain);
            if idle_limit == 0 || !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < std::time::Duration::from_secs(idle_limit) {
                continue;
            }
            if *s.active_calls.borrow() > 0 {
                continue;
            }
            if s.pid.borrow().is_none() {
                continue;
            }
            *s.status.borrow_mut() = InstanceStatus::Stopping;
        }

        assert!(matches!(
            *sup.state.borrow()["defaulted"].status.borrow(),
            InstanceStatus::Stopping
        ));
        assert!(matches!(*sup.state.borrow()["opted-out"].status.borrow(), InstanceStatus::Ready));
    });
}

/// SupervisorStarter::note_call_start increments active_calls;
/// dropping the guard decrements AND bumps last_seen_at. Both
/// invariants matter — the count protects mid-call, the bump
/// protects right-after-call.
#[test]
fn call_guard_increments_and_bumps_on_drop() {
    use crate::rpc::InstanceStarter;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        sup.state.borrow_mut().insert(
            "tracked".into(),
            dummy_state(
                "tracked",
                InstanceStatus::Ready,
                1000,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );
        let starter = SupervisorStarter { sup: sup.clone() };
        let before = *sup.state.borrow()["tracked"].last_seen_at.borrow();

        let guard = starter.note_call_start("tracked");
        assert_eq!(*sup.state.borrow()["tracked"].active_calls.borrow(), 1);
        drop(guard);
        assert_eq!(*sup.state.borrow()["tracked"].active_calls.borrow(), 0);

        let after = *sup.state.borrow()["tracked"].last_seen_at.borrow();
        assert!(after > before, "Drop should bump last_seen_at");
    });
}

/// SIGTERM-then-SIGKILL escalation: a grain that ignores SIGTERM
/// gets force-killed after HIBERNATE_GRACE elapses. We use a
/// shell that traps SIGTERM as a no-op + sleeps; without
/// escalation it would survive the sweep indefinitely.
#[test]
fn hibernation_sweep_sigkills_after_grace() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();

        // Spawn a process that explicitly SIG_IGNs SIGTERM at
        // the kernel level (so it'll survive until SIGKILL).
        // `sh -c 'trap "" TERM; sleep'` is unreliable because
        // the shell foreground-waits on sleep, which doesn't
        // share the trap. Python's signal.SIG_IGN is sticky
        // and applies to the whole process.
        let mut sigterm_ignorer = tokio::process::Command::new("python3")
            .arg("-c")
            .arg("import signal, sys, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); sys.stdout.write('READY\\n'); sys.stdout.flush(); time.sleep(30)")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = sigterm_ignorer.id();
        // Wait for the child to confirm the SIGTERM handler is installed
        // — it prints READY *after* signal.SIG_IGN — instead of a fixed
        // sleep that races Python startup on a cold/loaded CI runner (the
        // race would let SIGTERM land while the default terminate action
        // is still in effect, killing the process and flaking the test).
        {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let stdout = sigterm_ignorer.stdout.take().unwrap();
            let mut lines = BufReader::new(stdout).lines();
            let ready = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                lines.next_line(),
            )
            .await;
            assert!(
                matches!(&ready, Ok(Ok(Some(l))) if l == "READY"),
                "python helper didn't signal readiness: {ready:?}"
            );
        }
        sup.state.borrow_mut().insert(
            "wedged".into(),
            dummy_state(
                "wedged",
                InstanceStatus::Ready,
                300,
                pid,
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );

        // Tick 1: eligible → SIGTERM + record kill_deadline.
        let t0 = std::time::Instant::now();
        sup.hibernation_sweep_once(t0).await;
        assert!(matches!(
            *sup.state.borrow()["wedged"].status.borrow(),
            InstanceStatus::Stopping
        ));
        assert!(
            sup.state.borrow()["wedged"].kill_deadline.borrow().is_some(),
            "kill_deadline should be set after SIGTERM"
        );

        // The process is still alive — SIGTERM was trapped to
        // /dev/null. Give the kernel a beat to deliver the
        // signal (and have it be ignored) before we check.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            sigterm_ignorer.try_wait().unwrap().is_none(),
            "process should have survived SIGTERM"
        );

        // Tick 2 BEFORE grace elapsed → no SIGKILL yet.
        sup.hibernation_sweep_once(t0 + std::time::Duration::from_secs(1)).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            sigterm_ignorer.try_wait().unwrap().is_none(),
            "process should still be alive before grace expires"
        );

        // Tick 3 PAST grace → SIGKILL.
        sup.hibernation_sweep_once(t0 + HIBERNATE_GRACE + std::time::Duration::from_secs(1)).await;
        // The kernel takes a moment to deliver the kill.
        for _ in 0..50 {
            if sigterm_ignorer.try_wait().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let status = sigterm_ignorer.try_wait().unwrap();
        assert!(
            status.is_some(),
            "SIGKILL should have terminated the wedged process"
        );

        // Simulate the reap path: a real reap task would do this
        // after observing the exit. We do it manually to confirm
        // the state machine settles.
        {
            let s = sup.state.borrow()["wedged"].clone();
            *s.status.borrow_mut() = InstanceStatus::Stopped;
            *s.pid.borrow_mut() = None;
            *s.kill_deadline.borrow_mut() = None;
        }
    });
}

/// Wake-during-terminate: a caller invoking ensure_running
/// while the sweep has SIGTERM'd but the reap hasn't fired
/// yet must NOT spawn a new bwrap on top of the old one. The
/// fix: ensure_running blocks until status leaves Stopping,
/// THEN proceeds to start cleanly.
#[test]
fn ensure_running_during_stopping_waits_for_stopped() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        sup.state.borrow_mut().insert(
            "in-shutdown".into(),
            dummy_state(
                "in-shutdown",
                InstanceStatus::Stopping,
                0,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );

        // ensure_running on a Stopping instance should block on
        // the status_change Notify. Drive it in a spawned task
        // so we can assert it hasn't completed yet.
        let sup_clone = sup.clone();
        let ensure_task = tokio::task::spawn_local(async move {
            // This will fail at the load-row-from-DB step (no
            // row exists in this test setup) — that's fine.
            // We're checking that it BLOCKED on Stopping first
            // rather than calling start_instance prematurely.
            let _ = sup_clone.ensure_running("in-shutdown").await;
        });

        // Yield a few times to let the task park on the notify.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !ensure_task.is_finished(),
            "ensure_running should be parked while status==Stopping"
        );

        // Externally transition Stopping → Stopped + notify, the
        // way a real reaper would.
        {
            let s = sup.state.borrow()["in-shutdown"].clone();
            *s.status.borrow_mut() = InstanceStatus::Stopped;
            *s.pid.borrow_mut() = None;
            *s.kill_deadline.borrow_mut() = None;
            s.status_change.notify_waiters();
        }

        // Now the task should advance past the Stopping wait
        // and attempt the (test-doomed) start. Either way it
        // completes promptly rather than hanging.
        tokio::time::timeout(std::time::Duration::from_secs(2), ensure_task)
            .await
            .expect("ensure_running should make progress once Stopped")
            .unwrap();
    });
}

/// ensure_running's last_seen bump is what defeats premature
/// hibernation: a call should reset the idle clock even on the
/// fast path (already-Ready).
#[test]
fn ensure_running_bumps_last_seen_on_fast_path() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        sup.state.borrow_mut().insert(
            "live".into(),
            dummy_state(
                "live",
                InstanceStatus::Ready,
                1000,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            ),
        );
        let before = *sup.state.borrow()["live"].last_seen_at.borrow();
        sup.ensure_running("live").await.unwrap();
        let after = *sup.state.borrow()["live"].last_seen_at.borrow();
        assert!(after > before, "ensure_running should bump last_seen_at on fast path");
    });
}

/// The schedule sweep prunes dead rows and leaves not-yet-due rows
/// alone. A scheduled token with no resolvable grain delivers as
/// "dead" (deliver -> Ok(false)), so a due row is dropped; a future
/// row stays. We don't stand up a real trigger.v1 grain here — the
/// happy-path fire is covered by the deliver/restore_for_fire layer.
#[test]
fn schedule_sweep_prunes_dead_and_keeps_future() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();

        // Empty table: sweep is a clean no-op.
        sup.schedule_sweep_once().await;
        assert!(sup.broker.next_scheduled_trigger_at().unwrap().is_none());

        // A due one-shot whose token resolves to no grain → pruned.
        sup.broker.schedule_trigger("dead-token", None, None, 1, None, "owner", None).unwrap();
        // A far-future row → untouched by this sweep.
        let future = now_millis() + 60_000;
        sup.broker
            .schedule_trigger("later-token", None, None, future, None, "owner", None)
            .unwrap();

        sup.schedule_sweep_once().await;

        // Only the future row remains.
        let remaining = sup.broker.due_scheduled_triggers(future).unwrap();
        assert_eq!(remaining.len(), 1, "dead due row should be pruned");
        assert_eq!(remaining[0].token, "later-token");
    });
}

/// A maintenance hold (backup/restore quiesce) parks wake-on-call
/// and fails start_instance fast, and both resume once released.
#[test]
fn maintenance_hold_parks_wakes_until_released() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        sup.state
            .borrow_mut()
            .insert("held".into(), dummy_state("held", InstanceStatus::Stopped, 0, None, None));

        // Already Stopped: quiesce resolves without a stop cycle.
        let info = sup.begin_maintenance("held").await.unwrap();
        assert!(!info.was_running);
        assert_eq!(info.clean_exit, None);
        assert!(sup.maintenance_held("held"));

        // One hold per instance — a concurrent backup fails fast.
        assert!(sup.begin_maintenance("held").await.is_err());
        assert!(sup.maintenance_held("held"), "failed re-hold must not clear the first");

        // start_instance refuses instead of blocking (the command
        // loop runs it inline; blocking there would deadlock the
        // Resume that releases the hold).
        let row = sup.state.borrow()["held"].row.clone();
        let e = sup.start_instance(row).await.unwrap_err().to_string();
        assert!(e.contains("quiesced"), "unexpected error: {e}");

        // ensure_running parks on the hold...
        let sup_clone = sup.clone();
        let wake = tokio::task::spawn_local(async move {
            // Completes (with a no-DB-row error) only after release.
            let _ = sup_clone.ensure_running("held").await;
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!wake.is_finished(), "wake should be parked while held");

        // ...and resumes promptly once released.
        sup.end_maintenance("held");
        assert!(!sup.maintenance_held("held"));
        tokio::time::timeout(std::time::Duration::from_secs(2), wake)
            .await
            .expect("wake should resume after release")
            .unwrap();
    });
}

/// begin_maintenance on a running grain SIGTERMs it and resolves
/// once the reaper marks it Stopped, reporting was_running so the
/// caller restarts it after the pack.
#[test]
fn begin_maintenance_stops_running_grain_first() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let sup = fresh_supervisor();
        // A real (fork'd) SIGTERM target, as in the sweep test.
        let mut sleeper = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = sleeper.id();
        sup.state
            .borrow_mut()
            .insert("live".into(), dummy_state("live", InstanceStatus::Ready, 0, pid, None));

        let sup_clone = sup.clone();
        let quiesce =
            tokio::task::spawn_local(async move { sup_clone.begin_maintenance("live").await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        // The stop was initiated and the quiesce is waiting on the
        // reaper's Stopped transition.
        assert!(matches!(sup.status("live"), Some(InstanceStatus::Stopping)));
        assert!(!quiesce.is_finished());

        // Play the reaper: the child exited after the SIGTERM.
        let _ = sleeper.wait().await;
        {
            let s = sup.state.borrow()["live"].clone();
            *s.status.borrow_mut() = InstanceStatus::Stopped;
            *s.pid.borrow_mut() = None;
            s.status_change.notify_waiters();
        }

        let info = tokio::time::timeout(std::time::Duration::from_secs(2), quiesce)
            .await
            .expect("quiesce should resolve once Stopped")
            .unwrap()
            .unwrap();
        assert!(info.was_running, "grain was Ready at quiesce time");
        // No recorded exit status in this harness → not provably clean.
        assert_eq!(info.clean_exit, Some(false));
        assert!(sup.maintenance_held("live"), "hold persists until end_maintenance");
        sup.end_maintenance("live");
    });
}

/// An instance row with an optional parent link — a stand-in for a
/// package's cluster grain or a spawned subagent. Creates the
/// package row `app_instances.package_id` references on first use.
fn seed_instance(db: &Db, id: &str, parent: Option<&str>) {
    db.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
             VALUES ('pkg','','','','{}',0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', ?1, 1)",
            params![id],
        )
        .unwrap();
        c.execute(
            "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at, parent_id)
             VALUES (?1, 'pkg', ?1, '', '', 'running', 1, ?2)",
            params![id, parent],
        )
        .unwrap();
    });
}

fn is_deleted(db: &Db, id: &str) -> bool {
    db.with(|c| {
        c.query_row("SELECT deleted_at FROM app_instances WHERE id = ?1", params![id], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .unwrap()
        .is_some()
    })
}

/// Deleting a grain takes the whole subtree it roots — the shape a
/// multi-grain package launches as (chat → router → providers) and
/// the shape spawned subagents nest in. Deleting only the named
/// grain used to strand the routeless helpers: nothing could open
/// them, so nothing could delete them.
#[test]
fn delete_instance_cascades_to_the_subtree() {
    let sup = fresh_supervisor();
    let db = sup.db();
    seed_instance(&db, "chat", None);
    seed_instance(&db, "router", Some("chat"));
    seed_instance(&db, "openai", Some("router"));
    seed_instance(&db, "anthropic", Some("router"));
    // A separate launch of the same app: untouched by the delete.
    seed_instance(&db, "other-chat", None);

    // Deepest-first, so no live grain ever points at a tombstone.
    let order = sup.subtree_deepest_first("chat").unwrap();
    assert_eq!(order.last().unwrap(), "chat");
    assert!(order.iter().position(|i| i == "router") < order.iter().position(|i| i == "chat"));

    sup.delete_instance("chat").unwrap();
    for id in ["chat", "router", "openai", "anthropic"] {
        assert!(is_deleted(&db, id), "{id} should be deleted with its tree");
    }
    assert!(!is_deleted(&db, "other-chat"), "an unrelated root must survive");
}

/// A cycle in parent_id (shouldn't happen — the column is
/// platform-written) must terminate rather than hang the delete.
#[test]
fn delete_instance_survives_a_parent_cycle() {
    let sup = fresh_supervisor();
    let db = sup.db();
    seed_instance(&db, "a", None);
    seed_instance(&db, "b", Some("a"));
    db.with(|c| {
        c.execute("UPDATE app_instances SET parent_id = 'b' WHERE id = 'a'", []).unwrap();
    });
    sup.delete_instance("a").unwrap();
    assert!(is_deleted(&db, "a"));
    assert!(is_deleted(&db, "b"));
}

#[test]
fn cgroup_decision_honours_the_override_and_the_probe() {
    let found = Some("/sys/fs/cgroup/u.slice/p.scope".to_string());
    // Probed: whatever the host offers.
    let d = cgroup_decision_from(found.clone(), None);
    assert_eq!(d.source, CgroupSource::Probed);
    assert!(!d.ignore_cgroups());
    assert_eq!(d.grain_cgroup("i1").as_deref(), Some("/sys/fs/cgroup/u.slice/p.scope/grain-i1"));
    let d = cgroup_decision_from(None, None);
    assert!(d.ignore_cgroups());
    assert_eq!(d.grain_cgroup("i1"), None);
    // Forced off: ignored even when the host could enforce.
    let d = cgroup_decision_from(found.clone(), Some("1"));
    assert_eq!(d.source, CgroupSource::ForcedOff);
    assert!(d.ignore_cgroups());
    assert_eq!(d.grain_cgroup("i1"), None);
    // Forced on: never --ignore-cgroups, even with nothing detected (the
    // launch is allowed to fail rather than run unlimited).
    let d = cgroup_decision_from(None, Some("0"));
    assert_eq!(d.source, CgroupSource::ForcedOn);
    assert!(!d.ignore_cgroups());
    assert_eq!(d.grain_cgroup("i1"), None);
    let d = cgroup_decision_from(found, Some("false"));
    assert_eq!(d.grain_cgroup("i1").as_deref(), Some("/sys/fs/cgroup/u.slice/p.scope/grain-i1"));
}

#[test]
fn cpu_bandwidth_defaults_to_two_cpus_and_parses_overrides() {
    assert_eq!(cpu_bandwidth(None), (Some(200_000), Some(100_000)));
    assert_eq!(cpu_bandwidth(Some("")), (Some(200_000), Some(100_000)));
    assert_eq!(cpu_bandwidth(Some("0.5")), (Some(50_000), Some(100_000)));
    assert_eq!(cpu_bandwidth(Some(" 4 ")), (Some(400_000), Some(100_000)));
    // Zero = unlimited; garbage = the default, not "unlimited".
    assert_eq!(cpu_bandwidth(Some("0")), (None, None));
    assert_eq!(cpu_bandwidth(Some("lots")), (Some(200_000), Some(100_000)));
    assert_eq!(cpu_bandwidth(Some("-1")), (Some(200_000), Some(100_000)));
    // A sliver still gets a real quota.
    assert_eq!(cpu_bandwidth(Some("0.001")), (Some(1_000), Some(100_000)));
}

// ---- crun stale-state reap ------------------------------------

#[test]
fn a_dead_crun_state_dir_is_cleared_and_a_live_one_kept() {
    let root = std::env::temp_dir().join(format!("darude-crun-{}", uuid::Uuid::new_v4()));
    let dir = root.join("grain-x");
    let make = |pid: u32| {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status"), format!(r#"{{"pid": {pid}}}"#)).unwrap();
    };
    // crun says it's running (or created/paused): never touched.
    make(4194303);
    assert!(!clear_dead_crun_state(&dir, Some("running")));
    assert!(!clear_dead_crun_state(&dir, Some("paused")));
    // crun says stopped (delete failed on its vanished pidfd): cleared.
    assert!(clear_dead_crun_state(&dir, Some("stopped")));
    assert!(!dir.exists());
    // crun can't read it (config.json lost): cleared iff the pid is dead.
    make(std::process::id());
    assert!(!clear_dead_crun_state(&dir, None), "recorded pid is alive");
    make(4194303);
    assert!(clear_dead_crun_state(&dir, None));
    // Nothing there: nothing to do.
    assert!(!clear_dead_crun_state(&dir, None));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_stopped_runsc_containers_files_are_cleared_and_only_its_own() {
    let root = std::env::temp_dir().join(format!("darude-runsc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mine = "grain-fac6c992";
    let other = "grain-fac6c992-2";
    for c in [mine, other] {
        for ext in ["state", "lock"] {
            std::fs::write(root.join(format!("{c}_sandbox:{c}.{ext}")), "").unwrap();
        }
    }
    assert_eq!(clear_runsc_state_files(&root, mine), 2);
    let left: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left.len(), 2, "the other container's files stay: {left:?}");
    assert!(left.iter().all(|n| n.starts_with(&format!("{other}_sandbox:"))));
    assert_eq!(clear_runsc_state_files(&root, mine), 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// Every installed grain is published (as Stopped) before the boot loop
/// reaches it, so routing and /api/instances know it at once and a
/// request can wake it; a grain already launched keeps its live entry.
#[test]
fn seed_snapshot_publishes_unlaunched_grains_as_stopped() {
    let dir = std::env::temp_dir().join(format!("darude-seed-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("darude.app.yaml"),
        "id: chat\nname: Chat\nversion: 0.1.0\nruntime:\n  type: image\n  image: \"darude.local/chat\"\n  archive: img.tar\n  command: [\"/chat\"]\nroutes:\n  - path: /\n    type: http\n",
    )
    .unwrap();
    let sup = fresh_supervisor();
    let row = |id: &str, host: &str| AppInstanceRow {
        id: id.into(),
        package_id: "pkg-chat".into(),
        name: id.into(),
        state_path: "/tmp".into(),
        route_path: "/x/".into(),
        status: "installed".into(),
        created_at: 0,
        route_host: Some(host.into()),
        grain_id: "main".into(),
        release_id: None,
    };
    sup.db
        .with(|c| {
            c.execute(
                "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                 VALUES ('pkg-chat', ?1, '', '', '{}', 0)",
                params![format!("file://{}", dir.display())],
            )
        })
        .unwrap();
    let live = dummy_state("live", InstanceStatus::Ready, 0, None, None);
    sup.state.borrow_mut().insert("live".into(), live);
    sup.seed_snapshot(&[row("tars", "chat-tars"), row("live", "chat-live")]);

    let seeded = sup.snapshot.lookup_route_host("chat-tars").expect("routable before launch");
    assert_eq!(seeded.instance_id, "tars");
    assert!(matches!(seeded.status, InstanceStatus::Stopped));
    assert_eq!(seeded.app_id, "chat");
    assert_eq!(
        seeded.http_socket,
        Some(PathBuf::from("/tmp/darude-test/instances/tars/run/http.sock"))
    );
    // The launched grain is left to push_snapshot, not overwritten.
    assert!(sup.snapshot.lookup_route_host("chat-live").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A runsc "running" record is only trusted while its sandbox pid is a live
/// runsc process: a recycled pid (another program now holds it), a gone pid
/// or an unreadable state file all read as dead.
#[test]
fn runsc_sandbox_alive_rejects_recycled_and_missing_pids() {
    let root = std::env::temp_dir().join(format!("darude-runsc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let record = |cid: &str, pid: u32| {
        std::fs::write(
            root.join(format!("{cid}_sandbox:{cid}.state")),
            format!(r#"{{"id":"{cid}","status":"running","sandbox":{{"pid":{pid}}}}}"#),
        )
        .unwrap();
    };
    // $0 puts "runsc-sandbox" in the shell's cmdline, as a real sandbox has.
    let mut sandbox = std::process::Command::new("sh")
        .args(["-c", "sleep 30; :", "runsc-sandbox"])
        .spawn()
        .unwrap();
    let mut unrelated = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    record("grain-live", sandbox.id());
    record("grain-recycled", unrelated.id());
    // Wait for the shell to exec so /proc shows its final argv.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(runsc_sandbox_alive(&root, "grain-live"));
    assert!(!runsc_sandbox_alive(&root, "grain-recycled"));
    let _ = sandbox.kill();
    let _ = sandbox.wait();
    assert!(!runsc_sandbox_alive(&root, "grain-live"), "pid gone");
    assert!(!runsc_sandbox_alive(&root, "grain-missing"), "no state file");
    std::fs::write(root.join("grain-bad_sandbox:grain-bad.state"), "not json").unwrap();
    assert!(!runsc_sandbox_alive(&root, "grain-bad"));
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    let _ = std::fs::remove_dir_all(&root);
}

/// A grain with data, on the first of two recorded releases. Nothing here
/// boots a sandbox: these cover the journal and the files around it.
fn grain_mid_update(status: &str) -> (Rc<Supervisor>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("darude-upd-{}", uuid::Uuid::new_v4()));
    let dir = root.join("instances/g");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(dir.join("state/data"), "migrated").unwrap();
    let db = Db::memory().unwrap();
    let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
    let yaml = |v: &str, net: &str| {
        format!(
            "id: notes\nname: Notes\nversion: \"{v}\"\nruntime:\n  type: image\n  \
             image: \"darude.local/n\"\n  archive: img.tar\n  command: [\"/n\"]\nrequires:\n  {net}"
        )
    };
    db.with(|c| {
        c.execute_batch(
            "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json,
                                       created_at, origin, current_release_id)
             VALUES ('p', 'file:///nonexistent', '', '', '{}', 0, 'workspace', 'new');",
        )?;
        for (id, y) in [
            ("old", yaml("1", "net: { egress: false }")),
            ("new", yaml("2", "ping: { interface: user-notify.v1 }")),
        ] {
            c.execute(
                "INSERT INTO app_releases (id, package_id, digest, image_digest, manifest_yaml,
                                           version, app_dir, created_at)
                 VALUES (?1, 'p', ?1, 'sha256:' || ?1, ?2, ?1, '/nonexistent', 0)",
                params![id, y],
            )?;
        }
        c.execute(
            "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status,
                                        created_at, release_id)
             VALUES ('g', 'p', 'g', ?1, '/', 'installed', 0, ?2)",
            params![
                dir.join("state").to_string_lossy(),
                if status == "preparing" { "old" } else { "new" }
            ],
        )?;
        c.execute(
            "INSERT INTO instance_updates (id, instance_id, from_release, to_release, status,
                                           started_at, finished_at)
             VALUES ('u', 'g', 'old', 'new', ?1, 1, 1)",
            params![status],
        )
    })
    .unwrap();
    let sup = Rc::new(Supervisor::new(
        db,
        broker,
        root,
        "/tmp".into(),
        SupervisorSnapshot::new(),
        "http".into(),
        "localhost".into(),
    ));
    (sup, dir)
}

fn release_and_status(sup: &Supervisor) -> (String, String) {
    sup.db
        .with(|c| {
            c.query_row(
                "SELECT release_id, (SELECT status FROM instance_updates) FROM app_instances",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .unwrap()
}

fn on_localset(f: impl std::future::Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    tokio::task::LocalSet::new().block_on(&rt, f);
}

/// Whatever point the platform died at, boot ends on the old release with
/// the old data, and doing it twice changes nothing more.
#[test]
fn interrupted_updates_are_undone_from_any_point() {
    on_localset(async {
        // Died after switching: both the data and its copy are in place.
        // Then the same, but having also died between the two renames.
        for state_there in [true, false] {
            let (sup, dir) = grain_mid_update("starting");
            std::fs::create_dir_all(dir.join("state.pre-update")).unwrap();
            std::fs::write(dir.join("state.pre-update/data"), "original").unwrap();
            if !state_there {
                std::fs::rename(dir.join("state"), dir.join("state.pre-rollback")).unwrap();
            }
            for _ in 0..2 {
                sup.recover_interrupted_updates().await.unwrap();
            }
            assert_eq!(std::fs::read_to_string(dir.join("state/data")).unwrap(), "original");
            assert_eq!(release_and_status(&sup), ("old".into(), "interrupted".into()));
            let displaced = dir.join("state.pre-rollback/data");
            assert_eq!(std::fs::read_to_string(displaced).unwrap(), "migrated");
        }
        // Died after both renames, before the database heard about it.
        let (sup, dir) = grain_mid_update("reverting");
        sup.recover_interrupted_updates().await.unwrap();
        assert!(dir.join("state/data").exists());
        assert_eq!(release_and_status(&sup).0, "old");

        // Died while copying: the grain was never touched.
        let (sup, dir) = grain_mid_update("preparing");
        std::fs::create_dir_all(dir.join("state.pre-update.tmp")).unwrap();
        std::fs::create_dir_all(sup.data_dir.join("instances/rehearsal-1/state")).unwrap();
        sup.recover_interrupted_updates().await.unwrap();
        assert!(!dir.join("state.pre-update.tmp").exists());
        assert!(!sup.data_dir.join("instances/rehearsal-1").exists());
        assert_eq!(release_and_status(&sup), ("old".into(), "interrupted".into()));
    });
}

/// An update that would add access waits for the owner even though its app
/// updates itself; one that failed here is not retried behind their back.
#[test]
fn automatic_updates_stop_for_new_access_and_past_failures() {
    let (sup, _) = grain_mid_update("interrupted");
    let set = |sql: &str| sup.db.with(|c| c.execute_batch(sql)).unwrap();
    set("UPDATE app_instances SET release_id = 'old'");
    assert!(update::needs_owner(&sup.db, "g").unwrap(), "asks to send notifications");
    set("UPDATE app_releases SET manifest_yaml =
           (SELECT manifest_yaml FROM app_releases WHERE id = 'old')");
    assert!(!update::needs_owner(&sup.db, "g").unwrap(), "an interrupted try is retried");
    for status in ["rolled_back", "reverted", "rejected"] {
        set(&format!("UPDATE instance_updates SET status = '{status}'"));
        assert!(update::needs_owner(&sup.db, "g").unwrap(), "{status}");
    }
    set("UPDATE instance_updates SET status = 'ok'; UPDATE app_packages SET origin = 'upload'");
    assert!(update::needs_owner(&sup.db, "g").unwrap(), "uploads always wait");
    set("UPDATE app_instances SET release_id = 'new'");
    assert!(!update::needs_owner(&sup.db, "g").unwrap(), "up to date");
}

/// Undo is only offered for an update that took, while its copy exists.
#[test]
fn rollback_needs_a_finished_update_and_its_copy() {
    on_localset(async {
        let (sup, dir) = grain_mid_update("ok");
        assert!(sup.rollback_instance("g").await.unwrap_err().to_string().contains("no update"));
        std::fs::create_dir_all(dir.join("state.pre-update")).unwrap();
        let view = update::describe(&sup.db, &sup.broker, "g", dir.join("state").to_str().unwrap());
        assert_eq!(view.unwrap().unwrap()["rollback"]["version"], "old");
        // Long finished: pruning removes the copy, and with it the offer.
        sup.prune_update_snapshots().await.unwrap();
        assert!(!dir.join("state.pre-update").exists());
        assert!(sup.rollback_instance("g").await.is_err());
        assert_eq!(release_and_status(&sup), ("new".into(), "ok".into()));
    });
}

/// Updating grants what the new manifest declares; a cap its owner revoked
/// is not handed back by going round again.
#[test]
fn updates_grant_new_platform_caps_once() {
    let (sup, _) = grain_mid_update("ok");
    let grain =
        |id: &str| crate::releases::by_id(&sup.db, id).unwrap().unwrap().manifest().unwrap().grain;
    let apply = |a: &str, b: &str| {
        crate::install::apply_platform_caps(&sup.db, &sup.broker, "g", "p", &grain(a), &grain(b))
            .unwrap()
    };
    let live = || sup.broker.list_capabilities_for_subject("g").unwrap();
    apply("old", "new");
    assert_eq!(live().len(), 1);
    assert_eq!(live()[0].display_tag.as_deref(), Some("platform:notify"));
    apply("new", "old");
    apply("old", "new");
    assert_eq!(live().len(), 1, "back and forth mints no duplicates");
    sup.broker.sever(&live()[0].id, "muted").unwrap();
    apply("new", "old");
    apply("old", "new");
    assert!(live().is_empty(), "a muted grain stays muted");
}
