// OCI sandbox spec builder for grain launches.
//
// Every grain ships as an OCI image (`runtime: image`) and runs as an OCI
// bundle — `runsc` on the gVisor tier, `crun` on the admin-granted host-kernel
// tier. This crate builds the `config.json` both launchers consume and the
// runsc global flags that realize the isolation model. See
// docs/isolation-tiers.md.

use std::path::{Path, PathBuf};

/// Resolve a bare program name to an absolute host path via `$PATH`,
/// canonicalizing symlinks. Used for the launcher binaries (`runsc`, `crun`):
/// the supervisor `env_clear()`s their environment, which drops `PATH`, so a
/// bare name would not resolve at spawn time.
pub fn resolve_from_host_path(name: &str) -> Option<String> {
    let path = std::env::var("PATH").ok()?;
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        if candidate.exists() {
            let real = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            return Some(real.to_string_lossy().into_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The OCI bundle both launchers run.
//
// A grain is one OCI image. `runsc` (gVisor — an intercepting userspace
// kernel, the fail-safe default) and `crun` (the host kernel, admin-granted)
// are both OCI runtimes: they run a bundle (config.json + a rootfs), not a
// bare argv, so one `build_oci_config` serves both. The grain ABI is identical
// across tiers — same `/darude/run/platform.sock` dial-in, same bootstrap — so
// the supervisor maps the same grain facts onto either launcher.
//
// The shape: the image's rootfs (writable via a runsc overlay or a crun
// reflink clone), the state/run dirs bind-mounted writable (the run dir is
// where `platform.sock`/`http.sock` land), no network (proxied egress rides
// the bind-mounted proxy UDS in that run dir, reached via `--host-uds`), and
// OCI resource limits (load-bearing once grains are hostile).
// ---------------------------------------------------------------------------

/// One bind mount in the grain's OCI sandbox: the writable state/run dirs
/// (the run dir also carries the egress-proxy UDS) and the readonly
/// egress-bridge bind.
#[derive(Debug, Clone)]
pub struct OciBind {
    pub source: PathBuf,
    pub destination: String,
    pub readonly: bool,
}

/// Per-grain resource caps. Optional, but the whole point of the untrusted
/// tier — a hostile grain will fork-bomb / eat memory / spin CPU, so these
/// stop being optional once grains aren't first-party. They land in the OCI
/// spec's `linux.resources`; enforcement needs a cgroup-v2 host.
#[derive(Debug, Clone, Default)]
pub struct OciResourceLimits {
    pub memory_bytes: Option<i64>,
    pub pids: Option<i64>,
    /// CPU bandwidth: `cpu_quota_us` microseconds per `cpu_period_us`.
    pub cpu_quota_us: Option<i64>,
    pub cpu_period_us: Option<u64>,
}

/// Inputs to the OCI bundle for one grain. Launcher-shaped
/// (rootfs/binds/limits); the supervisor derives one from the grain's
/// manifest facts and hands it to whichever runtime [`resolve`] picked.
#[derive(Debug, Clone)]
pub struct OciGrainSpec {
    /// Root filesystem: the unpacked image's own rootfs, shared read-only
    /// across instances and made writable by a runsc overlay (gVisor) or a
    /// per-instance reflink clone (crun) rather than by mutating the shared
    /// dir.
    pub rootfs: PathBuf,
    /// Whether the OCI `root` is marked readonly. `false` for an image
    /// rootfs that relies on a runsc overlay for in-image writes (see
    /// `runsc_global_flags`' `overlay`).
    pub root_readonly: bool,
    /// argv inside the sandbox, e.g. `["/llm-fake"]` — a path in the image.
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Writable bind mounts — at minimum the state and run dirs; the run
    /// dir carries the host-bound `platform.sock` the grain dials, and any
    /// sockets the grain itself binds host-visible (`http.sock`) — both
    /// directions ride the `--host-uds` channel (see `runsc_global_flags`).
    pub binds: Vec<OciBind>,
    pub cwd: String,
    /// The container's hostname — what a shell prompt inside the grain
    /// shows. None keeps the historical "runsc" (which leaked the
    /// sandbox implementation into every terminal prompt).
    pub hostname: Option<String>,
    pub limits: OciResourceLimits,
    /// OCI `cgroupsPath` — where runsc places the sandbox's cgroup. `None`
    /// leaves it to runsc's default (only usable when not `--ignore-cgroups`
    /// and the default location is writable). The supervisor sets it to nest
    /// the grain under platformd's *delegated* cgroup-v2 subtree so rootless
    /// enforcement works (a child of a cgroup we may write).
    pub cgroups_path: Option<String>,
    /// Extra Linux capabilities for the grain process (OCI
    /// bounding/effective/permitted). Empty by default — a grain that needs to
    /// drop privilege internally (e.g. miniflux's bundled PostgreSQL, which
    /// refuses euid 0) declares `CAP_SETUID`/`CAP_SETGID` in its manifest. Under
    /// gVisor the sandbox is the boundary, so these only act within it.
    pub caps: Vec<String>,
}

/// The syscall filter for the OCI spec — the half of bubblewrap's
/// isolation that was lost when `runtime: command` collapsed into the OCI
/// shape. `crun` applies no default profile of its own: without this, a
/// grain on the host-kernel tier faces the full host syscall surface with
/// only capability drops in the way. (Under gVisor it is belt-and-braces:
/// the sentry is already the boundary.)
///
/// **This is a DENY list, not the runc/Docker allowlist, and that is a
/// deliberate weaker choice.** The allowlist profile (~350 permitted
/// syscalls, everything else refused) is strictly stronger, but it only
/// stays correct if it is validated against every workload that ships:
/// an OpenJDK 8 grain, a bundled PostgreSQL, CPU tensorflow, ttyd's PTY
/// handling. Getting one entry wrong there fails at runtime, in one app,
/// often under load. A deny list of syscalls that are unambiguously
/// dangerous and essentially never used by an application is short enough
/// to review by eye and very unlikely to break anything.
///
/// The honest framing: this closes the "no filter at all" gap and raises
/// the cost of a kernel-surface attack; it does not match runc's default.
/// Moving to an allowlist is worth doing once the catalog can be
/// exercised against it end to end.
///
/// `ptrace` and `process_vm_readv`/`writev` are deliberately NOT denied —
/// Docker's own default has permitted them since 19.03, and the workspace
/// grain is a developer environment where debuggers are the point. They
/// are contained by the PID namespace and `noNewPrivileges`.
fn seccomp_profile() -> serde_json::Value {
    use serde_json::json;
    // EPERM rather than killing the process: a grain that probes one of
    // these gets a clean error it can handle, and the failure shows up in
    // its logs rather than as an unexplained death.
    const DENIED: &[&str] = &[
        // Load or unload kernel code.
        "init_module",
        "finit_module",
        "delete_module",
        "create_module",
        "query_module",
        // Replace the running kernel.
        "kexec_load",
        "kexec_file_load",
        // Kernel-side programmable tracing/filtering.
        "bpf",
        "perf_event_open",
        // Kernel keyring — a shared namespace across containers.
        "add_key",
        "request_key",
        "keyctl",
        // Open a file from a raw handle, bypassing path resolution: the
        // "shocker" escape when combined with a leaked host fd.
        "open_by_handle_at",
        // Join another process's namespaces.
        "setns",
        // Reshape the mount table (also gated by CAP_SYS_ADMIN; denied
        // here so a granted capability doesn't silently re-open it).
        "mount",
        "umount2",
        "pivot_root",
        "move_mount",
        "open_tree",
        "fsopen",
        "fsconfig",
        "fsmount",
        "fspick",
        // Host-wide state a container has no business touching.
        "reboot",
        "swapon",
        "swapoff",
        "settimeofday",
        "clock_settime",
        "clock_adjtime",
        "adjtimex",
        // A common exploit primitive (userspace page-fault handling used
        // to widen use-after-free races).
        "userfaultfd",
        // Obsolete or legacy interfaces with poor hardening histories.
        "nfsservctl",
        "uselib",
        "ustat",
        "sysfs",
        "_sysctl",
        "vm86",
        "vm86old",
    ];
    json!({
        "defaultAction": "SCMP_ACT_ALLOW",
        // Listing architectures the host may not have is harmless; a
        // missing one simply never matches.
        "architectures": [
            "SCMP_ARCH_X86_64", "SCMP_ARCH_X86", "SCMP_ARCH_X32",
            "SCMP_ARCH_AARCH64", "SCMP_ARCH_ARM"
        ],
        "syscalls": [{
            "names": DENIED,
            "action": "SCMP_ACT_ERRNO",
            "errnoRet": 1, // EPERM
        }],
    })
}

/// Build the OCI runtime spec (`config.json`) for a grain's gVisor sandbox.
/// Pure: returns the JSON value; the caller writes it into the bundle dir.
/// The fixed parts (mounts for /proc,/dev,/sys; the namespace set; hostname)
/// match what `runsc spec` emits, so runsc accepts it as-is.
pub fn build_oci_config(spec: &OciGrainSpec) -> serde_json::Value {
    use serde_json::json;

    let env: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();

    // /proc,/dev,/sys as runsc's default template, then the grain's binds.
    let mut mounts = vec![
        json!({ "destination": "/proc", "type": "proc", "source": "proc" }),
        json!({ "destination": "/dev", "type": "tmpfs", "source": "tmpfs" }),
        // PTYs. gVisor's sentry synthesizes /dev/ptmx + /dev/pts itself,
        // but crun (host-kernel tier) gives the grain exactly what the
        // spec asks for — and a bare /dev tmpfs has no ptmx, so every
        // openpty() fails ENOENT. Observed live: ttyd in the workspace
        // grain died with "pty_spawn: 2 (No such file or directory)"
        // (then SIGSEGV'd on its own error path), taking the grain with
        // it. This is the standard OCI devpts stanza; harmless under
        // runsc, load-bearing under crun. Any grain that allocates a
        // terminal (ttyd, a shell, a PTY-backed process) needs it.
        json!({
            "destination": "/dev/pts", "type": "devpts", "source": "devpts",
            "options": [
                "nosuid", "noexec", "newinstance",
                "ptmxmode=0666", "mode=0620", "gid=5"
            ]
        }),
        json!({
            "destination": "/sys", "type": "sysfs", "source": "sysfs",
            "options": ["nosuid", "noexec", "nodev", "ro"]
        }),
    ];
    for b in &spec.binds {
        let mut opts = vec!["bind".to_string()];
        opts.push(if b.readonly { "ro" } else { "rw" }.to_string());
        mounts.push(json!({
            "destination": b.destination,
            "type": "bind",
            "source": b.source.to_string_lossy(),
            "options": opts,
        }));
    }

    // Least privilege: a grain that binds a UDS and serves RPC needs no
    // Linux capabilities. Drop them all (runsc's template grants a few). A
    // grain MAY opt back into a narrow set via `spec.caps` (manifest `caps:`)
    // when it must drop privilege internally — e.g. miniflux's bundled
    // PostgreSQL refuses euid 0, so the grain takes CAP_SETUID/CAP_SETGID to
    // `setpriv` down. Under gVisor the sandbox is the boundary, so a granted cap
    // only acts within it. `inheritable` stays empty regardless — a cap here is
    // for THIS process, not anything it execs across a uid change.
    let empty_caps = json!([]);
    let granted_caps = if spec.caps.is_empty() { empty_caps.clone() } else { json!(spec.caps) };

    let mut resources = serde_json::Map::new();
    if let Some(m) = spec.limits.memory_bytes {
        resources.insert("memory".into(), json!({ "limit": m }));
    }
    if let Some(p) = spec.limits.pids {
        resources.insert("pids".into(), json!({ "limit": p }));
    }
    if spec.limits.cpu_quota_us.is_some() || spec.limits.cpu_period_us.is_some() {
        let mut cpu = serde_json::Map::new();
        if let Some(q) = spec.limits.cpu_quota_us {
            cpu.insert("quota".into(), json!(q));
        }
        if let Some(p) = spec.limits.cpu_period_us {
            cpu.insert("period".into(), json!(p));
        }
        resources.insert("cpu".into(), json!(cpu));
    }

    let mut linux = json!({
        "namespaces": [
            { "type": "pid" }, { "type": "network" }, { "type": "ipc" },
            { "type": "uts" }, { "type": "mount" }
        ],
        // Hide the kernel-info side channels a hostile grain could read and
        // make the sensitive /proc control surfaces read-only. Under gVisor
        // the sentry already synthesizes a restricted /proc so these are
        // belt-and-suspenders; under crun (the host-kernel tier) they are the
        // real defense against a grain reading /proc/kcore or writing
        // /proc/sysrq-trigger. This is the standard runc/crun default set.
        "maskedPaths": [
            "/proc/acpi", "/proc/asound", "/proc/kcore", "/proc/keys",
            "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats",
            "/proc/sched_debug", "/proc/scsi", "/sys/firmware",
            "/sys/devices/virtual/powercap"
        ],
        "readonlyPaths": [
            "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys",
            "/proc/sysrq-trigger"
        ],
        "seccomp": seccomp_profile()
    });
    if !resources.is_empty() {
        linux["resources"] = json!(resources);
    }

    let mut cfg = json!({
        "ociVersion": "1.0.0",
        "process": {
            "user": { "uid": 0, "gid": 0 },
            "args": spec.command,
            "env": env,
            "cwd": spec.cwd,
            "terminal": false,
            // A grain never needs to gain privilege via a setuid/setgid binary
            // or file capabilities. Forbidding it closes the main in-sandbox
            // escalation path on the crun tier (no-op under gVisor). Grains
            // that must drop TO a lower uid (miniflux's Postgres) do so via
            // CAP_SETUID, which is unaffected by noNewPrivileges.
            "noNewPrivileges": true,
            "capabilities": {
                "bounding": granted_caps, "effective": granted_caps,
                "inheritable": empty_caps, "permitted": granted_caps
            },
            "rlimits": [
                { "type": "RLIMIT_NOFILE", "hard": 1024, "soft": 1024 }
            ]
        },
        "root": { "path": spec.rootfs.to_string_lossy(), "readonly": spec.root_readonly },
        "hostname": spec.hostname.as_deref().unwrap_or("grain"),
        "mounts": mounts,
        "linux": linux,
    });
    // Where runsc puts the sandbox's cgroup. Set only when the supervisor has
    // a writable (delegated) cgroup-v2 subtree to nest under; otherwise omit
    // and let runsc default (it runs --ignore-cgroups in that case anyway).
    if let Some(p) = &spec.cgroups_path {
        cfg["cgroupsPath"] = json!(p);
    }
    cfg
}

/// The **trust class** — the isolation axis, the *admin's* choice. The
/// fail-safe default is `Gvisor` (userspace kernel); an admin opts a package
/// into `HostKernel` (shared kernel) by granting it, keyed on content digest.
/// See `docs/isolation-tiers.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustClass {
    Gvisor,
    HostKernel,
}

impl TrustClass {
    /// Map a stored privileged-isolation grant to a trust class. Any
    /// host-kernel grant means `HostKernel` — `"host-kernel"`, or the legacy
    /// `"bwrap"`/`"compose"` values that predate the class/packaging split
    /// (both just meant "host kernel"; they still parse so old grant rows
    /// keep working). Absent or unknown means the default `Gvisor` (fail
    /// safe).
    pub fn from_grant(granted: Option<&str>) -> TrustClass {
        match granted {
            Some("host-kernel") | Some("bwrap") | Some("compose") => TrustClass::HostKernel,
            _ => TrustClass::Gvisor,
        }
    }
}

/// Interpret `DARUDE_DEFAULT_ISOLATION` (the rollout gate). The default
/// trust class is **gVisor**; only an explicit host-kernel value —
/// `"bwrap"`, `"hostkernel"`, or `"host-kernel"` — opts the whole platform
/// back into the legacy everything-host-kernel behavior (dev fast path,
/// hosts where runsc can't run). Unset, `"gvisor"`, or anything
/// unrecognized all mean gVisor: ambiguity never resolves to the weaker
/// sandbox. See `docs/isolation-tiers.md`.
pub fn gvisor_default(env_value: Option<&str>) -> bool {
    !matches!(
        env_value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("bwrap") | Some("hostkernel") | Some("host-kernel")
    )
}

/// The concrete launcher, derived from the trust class by [`resolve`]. Every
/// grain ships as one OCI image and runs as one OCI bundle, so the only axis
/// left is which runtime executes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    /// Host-kernel — `crun` on the bundle (admin-granted, ~bwrap speed).
    Crun,
    /// gVisor — `runsc` on the bundle (the fail-safe default).
    Runsc,
}

/// Resolve the concrete runtime from the trust class (the admin's choice).
/// **Total** — both classes map to a wired runtime. Nothing an app author
/// controls picks the trust class; packaging is no longer an axis, since
/// `runtime: image` is the only packaging the platform has.
pub fn resolve(class: TrustClass) -> Runtime {
    match class {
        TrustClass::HostKernel => Runtime::Crun,
        TrustClass::Gvisor => Runtime::Runsc,
    }
}

/// runsc global flags (before the subcommand) that realize the grain
/// isolation model. `--host-uds=all` is the crux: it lets the sandbox
/// *open* the host-bound `platform.sock` (Darude grains dial in to
/// register) and *create* host-visible sockets of its own (`http.sock`).
/// `--network=none` is the empty-netns analogue.
///
/// `overlay` is the `--overlay2` medium. A `Binary` grain passes `"none"`:
/// its rootfs is empty + readonly and every write target is a bound dir, so
/// no overlay is needed. An `Image` grain passes e.g. `"root:memory"`: the
/// image rootfs is shared read-only across instances, so a per-instance
/// overlay gives the guest a writable root without mutating (or copying) the
/// shared image — persistent state still goes to the bound state dir.
///
/// `platform` is host policy: `systrap` is fully unprivileged (no
/// `/dev/kvm`); `kvm` is faster where available. `ignore_cgroups` tolerates
/// hosts without a full cgroup-v2 hierarchy — a real host with cgroup-v2
/// (where the resource limits are enforced) should pass `false`.
///
/// `rootless` runs runsc under an unprivileged user namespace (the invoking
/// uid maps to root *inside* the sandbox via a single-uid `/proc/self/uid_map`
/// — no `/etc/subuid` ranges, no `newuidmap` helper), so a gofer/sentry escape
/// lands as the unprivileged host uid rather than root. Required whenever
/// platformd itself runs non-root; the supervisor derives it from the
/// effective uid (overridable via `DARUDE_RUNSC_ROOTLESS`). Note rootless
/// can't write the host cgroup root, so it pairs with `ignore_cgroups` until a
/// delegated cgroup-v2 subtree is wired (docs/isolation-tiers.md).
///
/// Exception — multi-uid grains: a grain that drops a bundled server to a
/// *second* uid (declares `CAP_SETUID`, e.g. Postgres at 999) can't use the
/// single-uid map — the gofer couldn't `chown` host-backed state to the unmapped
/// drop-uid. For those the supervisor injects a *range*-mapped userns into the
/// OCI spec (`apply_range_userns`, via `/etc/subuid` + `newuidmap`) and passes
/// `rootless = false` here so runsc honors the spec map instead of forcing
/// single-uid.
pub fn runsc_global_flags(
    state_root: &str,
    platform: &str,
    ignore_cgroups: bool,
    rootless: bool,
    overlay: &str,
) -> Vec<String> {
    let mut f = vec![
        format!("--root={state_root}"),
        format!("--platform={platform}"),
        "--network=none".to_string(),
        "--host-uds=all".to_string(),
        format!("--overlay2={overlay}"),
    ];
    if ignore_cgroups {
        f.push("--ignore-cgroups".to_string());
    }
    if rootless {
        f.push("--rootless".to_string());
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_oci() -> OciGrainSpec {
        OciGrainSpec {
            hostname: None,
            rootfs: PathBuf::from("/bundle/rootfs"),
            root_readonly: true,
            command: vec!["/darude/bin/llm-fake".into()],
            env: vec![("DARUDE_PLATFORM_SOCKET".into(), "/darude/run/platform.sock".into())],
            binds: vec![
                OciBind {
                    source: "/state".into(),
                    destination: "/darude/state".into(),
                    readonly: false,
                },
                OciBind {
                    source: "/run".into(),
                    destination: "/darude/run".into(),
                    readonly: false,
                },
            ],
            cwd: "/".into(),
            limits: OciResourceLimits::default(),
            cgroups_path: None,
            caps: vec![],
        }
    }

    #[test]
    fn oci_config_cgroups_path_set_only_when_present() {
        // Default: no cgroupsPath (runsc default / --ignore-cgroups path).
        let c = build_oci_config(&base_oci());
        assert!(c.get("cgroupsPath").is_none());
        // Set: nests the grain under platformd's delegated subtree.
        let mut s = base_oci();
        s.cgroups_path = Some("/user.slice/platformd.scope/grain-abc".into());
        let c = build_oci_config(&s);
        assert_eq!(c["cgroupsPath"], serde_json::json!("/user.slice/platformd.scope/grain-abc"));
    }

    #[test]
    fn oci_config_caps_empty_by_default_opt_in_via_spec() {
        // Default: every capability set is empty (least privilege).
        let c = build_oci_config(&base_oci());
        let caps = &c["process"]["capabilities"];
        for set in ["bounding", "effective", "permitted", "inheritable"] {
            assert_eq!(caps[set], serde_json::json!([]), "{set} should be empty by default");
        }
        // Opt-in: a grain that must drop privilege (miniflux's Postgres) takes
        // CAP_SETUID/SETGID into bounding/effective/permitted — but NOT
        // inheritable (the cap is for this process, not what it execs).
        let mut s = base_oci();
        s.caps = vec!["CAP_SETUID".into(), "CAP_SETGID".into()];
        let c = build_oci_config(&s);
        let caps = &c["process"]["capabilities"];
        for set in ["bounding", "effective", "permitted"] {
            assert_eq!(
                caps[set],
                serde_json::json!(["CAP_SETUID", "CAP_SETGID"]),
                "{set} should carry the opt-in caps"
            );
        }
        assert_eq!(caps["inheritable"], serde_json::json!([]), "inheritable stays empty");
    }

    #[test]
    fn oci_config_has_darude_grain_shape() {
        let c = build_oci_config(&base_oci());
        // Readonly rootfs, no terminal, the grain argv + env.
        assert_eq!(c["root"]["readonly"], serde_json::json!(true));
        assert_eq!(c["root"]["path"], serde_json::json!("/bundle/rootfs"));
        assert_eq!(c["process"]["terminal"], serde_json::json!(false));
        assert_eq!(c["process"]["args"], serde_json::json!(["/darude/bin/llm-fake"]));
        let env = c["process"]["env"].as_array().unwrap();
        assert!(env.iter().any(|e| e == "DARUDE_PLATFORM_SOCKET=/darude/run/platform.sock"));
        // Least privilege: all capability sets empty.
        for set in ["bounding", "effective", "inheritable", "permitted"] {
            assert_eq!(c["process"]["capabilities"][set], serde_json::json!([]));
        }
    }

    #[test]
    fn oci_config_hardens_crun_tier() {
        // no_new_privileges + masked/readonly /proc paths harden the
        // host-kernel (crun) tier; a no-op under gVisor but load-bearing there.
        let c = build_oci_config(&base_oci());
        assert_eq!(c["process"]["noNewPrivileges"], serde_json::json!(true));
        let masked = c["linux"]["maskedPaths"].as_array().unwrap();
        assert!(masked.iter().any(|p| p == "/proc/kcore"));
        assert!(masked.iter().any(|p| p == "/sys/firmware"));
        let ro = c["linux"]["readonlyPaths"].as_array().unwrap();
        assert!(ro.iter().any(|p| p == "/proc/sys"));
        assert!(ro.iter().any(|p| p == "/proc/sysrq-trigger"));
    }

    #[test]
    fn oci_config_carries_a_seccomp_filter() {
        // crun applies no default profile, so without this a host-kernel
        // grain faces the whole syscall surface with only cap drops in
        // the way.
        let c = build_oci_config(&base_oci());
        let sc = &c["linux"]["seccomp"];
        assert_eq!(sc["defaultAction"], serde_json::json!("SCMP_ACT_ALLOW"));
        let denied = sc["syscalls"][0]["names"].as_array().unwrap();
        let has = |n: &str| denied.iter().any(|s| s == n);
        // Load kernel code, replace the kernel, program the kernel.
        assert!(has("init_module") && has("finit_module") && has("delete_module"));
        assert!(has("kexec_load"));
        assert!(has("bpf") && has("perf_event_open"));
        // Escape primitives: raw file handles, namespace joining, remounts.
        assert!(has("open_by_handle_at"));
        assert!(has("setns") && has("pivot_root") && has("mount"));
        assert!(has("userfaultfd"));
        // Host-wide state.
        assert!(has("reboot") && has("swapon") && has("settimeofday"));
        // EPERM, not SIGKILL: a probe gets a handleable error that shows
        // up in the grain's own logs.
        assert_eq!(sc["syscalls"][0]["action"], serde_json::json!("SCMP_ACT_ERRNO"));
        assert_eq!(sc["syscalls"][0]["errnoRet"], serde_json::json!(1));
        // Deliberately permitted — Docker's default has allowed these
        // since 19.03, and the workspace grain is a dev environment where
        // debuggers are the point.
        assert!(!has("ptrace"), "ptrace must stay permitted");
        assert!(!has("process_vm_readv"), "process_vm_readv must stay permitted");
    }

    #[test]
    fn oci_config_binds_run_dir_writable() {
        // The run dir (where platform.sock/http.sock land) must be a
        // writable bind — that's the socket channel between host and grain.
        let c = build_oci_config(&base_oci());
        let mounts = c["mounts"].as_array().unwrap();
        let run = mounts
            .iter()
            .find(|m| m["destination"] == serde_json::json!("/darude/run"))
            .expect("run dir bind present");
        assert_eq!(run["type"], serde_json::json!("bind"));
        assert_eq!(run["source"], serde_json::json!("/run"));
        let opts = run["options"].as_array().unwrap();
        assert!(opts.iter().any(|o| o == "rw"));
    }

    #[test]
    fn oci_resource_limits_emitted_only_when_set() {
        // Default: no resources key at all.
        let c = build_oci_config(&base_oci());
        assert!(c["linux"].get("resources").is_none());
        // Set: memory + pids + cpu land under linux.resources.
        let mut s = base_oci();
        s.limits = OciResourceLimits {
            memory_bytes: Some(256 * 1024 * 1024),
            pids: Some(128),
            cpu_quota_us: Some(50_000),
            cpu_period_us: Some(100_000),
        };
        let c = build_oci_config(&s);
        assert_eq!(c["linux"]["resources"]["memory"]["limit"], serde_json::json!(268435456));
        assert_eq!(c["linux"]["resources"]["pids"]["limit"], serde_json::json!(128));
        assert_eq!(c["linux"]["resources"]["cpu"]["quota"], serde_json::json!(50000));
        assert_eq!(c["linux"]["resources"]["cpu"]["period"], serde_json::json!(100000));
    }

    #[test]
    fn trust_class_defaults_to_gvisor() {
        // No grant → gVisor (fail-safe default).
        assert_eq!(TrustClass::from_grant(None), TrustClass::Gvisor);
        // Unknown grant string also → gVisor, never silently host-kernel.
        assert_eq!(TrustClass::from_grant(Some("nonsense")), TrustClass::Gvisor);
        // Host-kernel grant (and the legacy bwrap/compose aliases) → HostKernel.
        assert_eq!(TrustClass::from_grant(Some("host-kernel")), TrustClass::HostKernel);
        assert_eq!(TrustClass::from_grant(Some("bwrap")), TrustClass::HostKernel);
        assert_eq!(TrustClass::from_grant(Some("compose")), TrustClass::HostKernel);
    }

    #[test]
    fn isolation_gate_defaults_to_gvisor() {
        // Unset → gVisor: the flipped rollout default.
        assert!(gvisor_default(None));
        // Explicit gvisor, and anything unrecognized, also → gVisor —
        // ambiguity never resolves to the weaker sandbox.
        assert!(gvisor_default(Some("gvisor")));
        assert!(gvisor_default(Some("GVISOR")));
        assert!(gvisor_default(Some("nonsense")));
        assert!(gvisor_default(Some("")));
        // Only an explicit host-kernel value opts back into legacy bwrap.
        assert!(!gvisor_default(Some("bwrap")));
        assert!(!gvisor_default(Some("hostkernel")));
        assert!(!gvisor_default(Some("host-kernel")));
        assert!(!gvisor_default(Some("Bwrap")));
        assert!(!gvisor_default(Some(" bwrap ")));
    }

    #[test]
    fn resolve_is_total_over_trust_classes() {
        use TrustClass::*;
        // The only axis left: the admin's trust class. Both cells are wired.
        assert_eq!(resolve(HostKernel), Runtime::Crun);
        assert_eq!(resolve(Gvisor), Runtime::Runsc);
    }

    #[test]
    fn runsc_flags_realize_the_isolation_model() {
        // No network, the host-uds channel, pass-through writes; and the
        // platform/ignore-cgroups/rootless host knobs.
        let f = runsc_global_flags("/var/run/runsc", "systrap", true, true, "none");
        assert!(f.iter().any(|a| a == "--network=none"));
        assert!(f.iter().any(|a| a == "--host-uds=all"));
        assert!(f.iter().any(|a| a == "--overlay2=none"));
        assert!(f.iter().any(|a| a == "--platform=systrap"));
        assert!(f.iter().any(|a| a == "--ignore-cgroups"));
        assert!(f.iter().any(|a| a == "--rootless"));
        // A real cgroup-v2 host running as root omits both knobs (limits
        // enforced, no userns remap needed). An image grain passes an overlay
        // medium so its shared read-only rootfs gets a writable upper.
        let f = runsc_global_flags("/var/run/runsc", "kvm", false, false, "root:memory");
        assert!(!f.iter().any(|a| a == "--ignore-cgroups"));
        assert!(!f.iter().any(|a| a == "--rootless"));
        assert!(f.iter().any(|a| a == "--platform=kvm"));
        assert!(f.iter().any(|a| a == "--overlay2=root:memory"));
    }
}
