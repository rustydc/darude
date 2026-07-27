// bubblewrap argv builder — Rust port of packages/platformd/src/sandbox.ts.
//
// Single function `build_bwrap_argv(spec) -> Vec<String>`. Same flags,
// same egress→netns mapping, same /usr bind + symlink dance. The TS
// file is the canonical reference; keep this file in lockstep.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub command: Vec<String>,
    pub workspace_root: PathBuf,
    pub app_dir: String, // relative to workspace
    pub state_dir: PathBuf,
    pub run_dir: PathBuf,
    /// Does the grain have any outbound network authority? Controls
    /// whether host TLS roots / resolver config are bind-mounted in.
    /// Independent of `unshare_net`: a proxied-egress grain has
    /// `egress: true` AND `unshare_net: true` — it reaches the network
    /// only through the platform forward proxy on its bind-mounted UDS,
    /// from inside an otherwise-empty network namespace.
    pub egress: bool,
    /// Put the grain in a fresh, empty network namespace (lo only, no
    /// route out). The supervisor sets this for every grain — compose
    /// included: rootless podman runs inside the empty netns and
    /// slirp4netns does container networking in userspace against it,
    /// so container traffic is confined exactly like the grain's own.
    /// A no-egress grain and a proxied-egress grain are identical at
    /// the bwrap layer — both empty — the difference is purely whether
    /// platformd runs a proxy and injects the bridge. (The field stays
    /// so tests can pin both shapes; nothing sets it false in
    /// production anymore.)
    pub unshare_net: bool,
    pub env: Vec<(String, String)>,
    pub extra_readonly_binds: Vec<PathBuf>,
    /// Compose grains run podman-compose inside the sandbox. When set,
    /// expose the container config (/etc/containers — policy.json +
    /// registries.conf) and the cgroup hierarchy podman needs to detect
    /// cgroup mode. Both read-only: the grain never writes host config
    /// or host cgroups. Storage/runroot are relocated into the writable
    /// /darude dirs by the compose-runner (see its storage.conf), so no
    /// host container store is exposed.
    pub compose: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox: empty command")]
    EmptyCommand,
    #[error("sandbox: cannot resolve command binary {0:?} on host PATH")]
    UnresolvedBinary(String),
}

pub fn build_bwrap_argv(spec: &SandboxSpec) -> Result<Vec<String>, SandboxError> {
    if spec.command.is_empty() {
        return Err(SandboxError::EmptyCommand);
    }
    let mut args: Vec<String> = Vec::new();
    let mut push = |v: &str| args.push(v.to_string());

    push("--die-with-parent");
    push("--new-session");
    // Compose grains nest bwrap inside `podman unshare`, which already
    // owns a range-mapped rootless user namespace (so multi-uid
    // containers work). bwrap must NOT create its own user namespace —
    // a nested userns is single-uid and would break podman's rootless
    // setup — so we skip --unshare-user/--uid/--gid for them and rely
    // on the outer podman userns. Process grains keep the caller→0 map:
    // without it, on Ubuntu 24.04's 6.8 kernel the netlink layer refuses
    // RTM_NEWLINK even with CAP_NET_ADMIN set, because the cap-check
    // inside the netns's userns only permits the op for the userns
    // owner-uid (0). Same trick rootless containers all use; on the host
    // the app still runs as the calling uid, so attack surface is same.
    if !spec.compose {
        push("--unshare-user");
        push("--uid");
        push("0");
        push("--gid");
        push("0");
    }
    push("--unshare-pid");
    push("--unshare-ipc");
    push("--unshare-uts");
    push("--unshare-cgroup-try");

    if spec.unshare_net {
        push("--unshare-net");
        // CAP_NET_ADMIN inside the new userns so the grain (or the
        // injected egress bridge, for proxied-egress grains) can bring
        // up `lo` before anything binds 127.0.0.1. The cap is scoped to
        // the netns we just unshared (owned by our userns), so it grants
        // no authority over the host's networking.
        push("--cap-add");
        push("CAP_NET_ADMIN");
    }

    push("--ro-bind");
    push("/usr");
    push("/usr");
    for (link, target) in [
        ("usr/lib", "/lib"),
        ("usr/lib64", "/lib64"),
        ("usr/bin", "/bin"),
        ("usr/sbin", "/sbin"),
    ] {
        push("--symlink");
        push(link);
        push(target);
    }

    let mut command = spec.command.clone();
    let mut first = command[0].clone();
    if !first.starts_with('/') {
        let resolved =
            resolve_from_host_path(&first).ok_or(SandboxError::UnresolvedBinary(first.clone()))?;
        first = resolved.clone();
        command[0] = resolved;
    }
    if first.starts_with('/') && !first.starts_with("/usr/") {
        let basename = Path::new(&first)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| first.clone());
        let bin_target = format!("/darude/bin/{basename}");
        push("--ro-bind");
        push(&first);
        push(&bin_target);
        command[0] = bin_target;
    }

    if spec.egress {
        for p in [
            "/etc/resolv.conf",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/pki",
            "/etc/hosts",
            "/etc/nsswitch.conf",
        ] {
            push("--ro-bind-try");
            push(p);
            push(p);
        }
    }

    for (flag, target) in [
        ("--proc", "/proc"),
        ("--dev", "/dev"),
        ("--tmpfs", "/tmp"),
        ("--tmpfs", "/run"),
        ("--tmpfs", "/var/tmp"),
    ] {
        push(flag);
        push(target);
    }

    push("--ro-bind");
    push(&spec.workspace_root.to_string_lossy());
    push("/darude/workspace");
    // Compose grains bind state/run at their REAL host paths (not the
    // /darude/* convention). podman records absolute storage/runtime
    // paths, and `podman unshare` (outer) vs the inner podman would see
    // different paths under a remap → "database configuration mismatch".
    // Same path in and out keeps podman consistent. The grain only ever
    // sees its own dir, so the leaked path name is benign.
    let (state_target, run_target) = if spec.compose {
        (
            spec.state_dir.to_string_lossy().into_owned(),
            spec.run_dir.to_string_lossy().into_owned(),
        )
    } else {
        ("/darude/state".to_string(), "/darude/run".to_string())
    };
    push("--bind");
    push(&spec.state_dir.to_string_lossy());
    push(&state_target);
    push("--bind");
    push(&spec.run_dir.to_string_lossy());
    push(&run_target);
    push("--chdir");
    push(&format!("/darude/workspace/{}", spec.app_dir));

    for p in &spec.extra_readonly_binds {
        if !p.starts_with("/") {
            continue;
        }
        let s = p.to_string_lossy();
        push("--ro-bind-try");
        push(&s);
        push(&s);
    }

    if spec.compose {
        // podman (the compose-runner's child) reads its signature policy
        // + registry config from /etc/containers and queries the cgroup
        // hierarchy to detect cgroup mode. Read-only — the grain writes
        // neither. (Container creation later needs a writable, delegated
        // cgroup subtree; that's a separate step.)
        for p in ["/etc/containers", "/sys/fs/cgroup"] {
            push("--ro-bind-try");
            push(p);
            push(p);
        }
    }

    // Compose grains skip --clearenv: `podman unshare` (the outer
    // wrapper) exports rootless markers (_CONTAINERS_*) that the inner
    // podman must inherit to reuse the userns instead of nesting. The
    // supervisor gives that wrapper a clean env, and the --setenv lines
    // below still pin the grain's own vars, so nothing host-side leaks.
    if !spec.compose {
        push("--clearenv");
    }
    let mut have_path = false;
    let mut have_home = false;
    let mut have_node_path = false;
    for (k, v) in &spec.env {
        push("--setenv");
        push(k);
        push(v);
        match k.as_str() {
            "PATH" => have_path = true,
            "HOME" => have_home = true,
            "NODE_PATH" => have_node_path = true,
            _ => {}
        }
    }
    if !have_path {
        push("--setenv");
        push("PATH");
        push("/darude/bin:/usr/bin:/bin");
    }
    if !have_home {
        push("--setenv");
        push("HOME");
        push("/darude/state");
    }
    if !have_node_path {
        push("--setenv");
        push("NODE_PATH");
        push(&format!(
            "/darude/workspace/node_modules:/darude/workspace/{}/node_modules",
            spec.app_dir
        ));
    }

    push("--");
    for c in &command {
        args.push(c.clone());
    }
    Ok(args)
}

/// Resolve a bare command name (e.g. `java`, `node`) to an absolute host
/// path via `$PATH`, canonicalizing symlinks (so `/usr/bin/java` →
/// `/etc/alternatives/java` → the real JVM path is pinned up front, since
/// `/etc/alternatives` isn't in the sandbox view). Shared by both launchers
/// so a manifest's relative `command[0]` resolves identically under bwrap and
/// gVisor.
pub fn resolve_from_host_path(name: &str) -> Option<String> {
    let path = std::env::var("PATH").ok()?;
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        if candidate.exists() {
            // Resolve symlinks: /usr/bin/java → /etc/alternatives/java →
            // /usr/lib/jvm/.../bin/java; /etc/alternatives isn't in the
            // sandbox namespace, so resolve to the final target up front.
            let real = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            return Some(real.to_string_lossy().into_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// gVisor / runsc launcher (the untrusted-grain isolation tier).
//
// bwrap shares the host kernel; for untrusted, third-party grains we run
// under gVisor/runsc, an intercepting userspace kernel. runsc is an OCI
// runtime: it runs a bundle (config.json + a rootfs), not a bare argv. So
// the analogue of `build_bwrap_argv` here is `build_oci_config`, which emits
// the config.json. The grain ABI is identical across tiers — same
// `/darude/run/session.sock` listener, same bootstrap — so the supervisor
// maps the same grain facts onto either launcher.
//
// The shape mirrors a grain's bwrap view: a readonly rootfs (the grain
// binary + its libs, staged), the state/run dirs bind-mounted writable
// (the run dir is where `session.sock` lands), no network (the empty-netns
// analogue — proxied egress rides the bind-mounted proxy UDS in that run dir,
// reached via `--host-uds`, exactly like a process grain), and OCI resource
// limits (load-bearing once grains are hostile). Proven end-to-end in
// spikes/gvisor-bootstrap.
// ---------------------------------------------------------------------------

/// One bind mount in the grain's OCI sandbox (the writable state/run dirs —
/// the run dir also carries the egress-proxy UDS — and the readonly /usr,
/// workspace, grain binary, and cert binds).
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

/// Inputs to the OCI bundle for one grain — the gVisor-tier counterpart of
/// `SandboxSpec`. Deliberately launcher-shaped (rootfs/binds/limits) rather
/// than reusing the bwrap-shaped `SandboxSpec`; the supervisor derives one
/// or the other from the same grain facts.
#[derive(Debug, Clone)]
pub struct OciGrainSpec {
    /// Root filesystem. For a `Binary` grain this is a staged, near-empty
    /// rootfs (merged-usr symlinks; host `/usr` arrives as a bind) and is
    /// readonly. For an `Image` grain this is the unpacked image's own
    /// rootfs, shared read-only across instances and made writable by a
    /// runsc overlay rather than by mutating the shared dir — so
    /// `root_readonly` is `false` there (the overlay backs the writes).
    pub rootfs: PathBuf,
    /// Whether the OCI `root` is marked readonly. `true` for the staged
    /// binary rootfs (writes go only to the bound state/run dirs); `false`
    /// for an image rootfs that relies on a runsc overlay for in-image
    /// writes (see `runsc_global_flags`' `overlay`).
    pub root_readonly: bool,
    /// argv inside the sandbox, e.g. `["/darude/bin/llm-fake"]`.
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Writable bind mounts — at minimum the state and run dirs; the run
    /// dir is where the grain binds `session.sock`, which the host then
    /// dials (the `--host-uds` channel; see `runsc_global_flags`).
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

/// Build the OCI runtime spec (`config.json`) for a grain's gVisor sandbox.
/// Pure: returns the JSON value; the caller writes it into the bundle dir.
/// The fixed parts (mounts for /proc,/dev,/sys; the namespace set; hostname)
/// match what `runsc spec` emits, so runsc accepts it as-is.
pub fn build_oci_config(spec: &OciGrainSpec) -> serde_json::Value {
    use serde_json::json;

    let env: Vec<String> = spec
        .env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();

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
    let granted_caps = if spec.caps.is_empty() {
        empty_caps.clone()
    } else {
        json!(spec.caps)
    };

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
        ]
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
    /// `"bwrap"`/`"compose"` values that predate this split (those mixed the
    /// class with the packaging; both just meant "host kernel"). Absent or
    /// unknown means the default `Gvisor` (fail safe).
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

/// The **packaging shape** — how a grain ships, the *author's* choice.
/// `Binary` and `Image` are both single-container (one OCI bundle, run
/// directly); they differ only in where the rootfs comes from (the platform
/// stages a minimal one from a binary, or it's an image's rootfs) and take
/// the *same* direct-bundle runtime — never the compose path. `Compose` is
/// multi-container and genuinely needs an orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packaging {
    Binary,
    Image,
    Compose,
}

/// The concrete launcher, derived from (trust class × packaging) by
/// [`resolve`]. Single-container packaging resolves to a direct OCI bundle
/// (`Bwrap`/`Crun`/`Runsc`); multi-container (compose) to an orchestrated
/// podman run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    /// Direct, host-kernel, single static binary — `bwrap` exec (fast path).
    Bwrap,
    /// Direct, host-kernel, single OCI image rootfs — `crun` on a bundle.
    Crun,
    /// Direct, gVisor, single container (binary-staged or image) — `runsc`.
    Runsc,
    /// Orchestrated (compose), host-kernel — `podman` with crun/runc.
    PodmanCrun,
    /// Orchestrated (compose), gVisor — `podman --runtime=runsc`.
    PodmanRunsc,
}

/// Resolve the concrete runtime from the trust class (admin) and packaging
/// (author). **Total** — every cell maps to a runtime; whether a given
/// runtime is *wired* in the supervisor is a separate concern (the dispatch
/// returns a clear error for unimplemented cells). Nothing an app author
/// controls picks the trust class, and nothing the admin controls picks the
/// packaging — the platform combines them here. Note a single `Image` routes
/// to the direct-bundle runtime (`Crun`/`Runsc`), *never* through compose.
pub fn resolve(class: TrustClass, packaging: Packaging) -> Runtime {
    use Packaging::*;
    use TrustClass::*;
    match (class, packaging) {
        (HostKernel, Binary) => Runtime::Bwrap,
        (HostKernel, Image) => Runtime::Crun,
        (HostKernel, Compose) => Runtime::PodmanCrun,
        (Gvisor, Binary) => Runtime::Runsc,
        (Gvisor, Image) => Runtime::Runsc,
        (Gvisor, Compose) => Runtime::PodmanRunsc,
    }
}

/// runsc global flags (before the subcommand) that realize the grain
/// isolation model. `--host-uds=all` is the crux: it lets the sandbox
/// *create* a host-visible `session.sock` the host dials (Darude grains
/// listen). `--network=none` is the empty-netns analogue.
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

    fn base_spec() -> SandboxSpec {
        SandboxSpec {
            command: vec!["/usr/bin/echo".into(), "hi".into()],
            workspace_root: PathBuf::from("/ws"),
            app_dir: "apps/test".into(),
            state_dir: PathBuf::from("/state"),
            run_dir: PathBuf::from("/run"),
            egress: false,
            unshare_net: true,
            env: vec![("FOO".into(), "bar".into())],
            extra_readonly_binds: vec![],
            compose: false,
        }
    }

    #[test]
    fn compose_skips_userns_and_clearenv() {
        // Compose grains nest under `podman unshare`, so bwrap must not
        // create its own userns or wipe podman's rootless markers.
        let base = build_bwrap_argv(&base_spec()).unwrap().join(" ");
        assert!(base.contains("--unshare-user"));
        assert!(base.contains("--clearenv"));
        let mut s = base_spec();
        s.compose = true;
        let joined = build_bwrap_argv(&s).unwrap().join(" ");
        assert!(!joined.contains("--unshare-user"));
        assert!(!joined.contains("--clearenv"));
        // Mount/pid confinement is still in place.
        assert!(joined.contains("--unshare-pid"));
        assert!(joined.contains("--setenv HOME /darude/state"));
    }

    #[test]
    fn compose_binds_containers_and_cgroup_only_when_set() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        assert!(!argv.join(" ").contains("/sys/fs/cgroup"));
        let mut s = base_spec();
        s.compose = true;
        let joined = build_bwrap_argv(&s).unwrap().join(" ");
        assert!(joined.contains("--ro-bind-try /etc/containers /etc/containers"));
        assert!(joined.contains("--ro-bind-try /sys/fs/cgroup /sys/fs/cgroup"));
    }

    #[test]
    fn unshares_net_when_requested() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        assert!(argv.iter().any(|a| a == "--unshare-net"));
    }

    #[test]
    fn proxied_egress_still_unshares_net() {
        // A proxied-egress grain has egress=true but is still in an
        // empty netns (unshare_net=true); it reaches out only via the
        // platform proxy on its bind-mounted UDS.
        let mut s = base_spec();
        s.egress = true;
        s.unshare_net = true;
        let argv = build_bwrap_argv(&s).unwrap();
        assert!(argv.iter().any(|a| a == "--unshare-net"));
    }

    #[test]
    fn compose_egress_is_proxied_not_host() {
        // A compose grain with egress is confined like any proxied
        // grain: empty netns (+ CAP_NET_ADMIN so the injected bridge
        // can bring `lo` up), TLS roots bound for the tools that
        // verify through the proxy's CONNECT tunnel — and NO userns
        // of bwrap's own (podman unshare owns it).
        let mut s = base_spec();
        s.compose = true;
        s.egress = true;
        s.unshare_net = true;
        let joined = build_bwrap_argv(&s).unwrap().join(" ");
        assert!(joined.contains("--unshare-net"));
        assert!(joined.contains("--cap-add CAP_NET_ADMIN"));
        assert!(joined.contains("--ro-bind-try /etc/ssl /etc/ssl"));
        assert!(!joined.contains("--unshare-user"));
    }

    #[test]
    fn binds_workspace_state_run() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        let joined = argv.join(" ");
        assert!(joined.contains("--ro-bind /ws /darude/workspace"));
        assert!(joined.contains("--bind /state /darude/state"));
        assert!(joined.contains("--bind /run /darude/run"));
    }

    #[test]
    fn maps_to_root_in_userns() {
        // bwrap defaults map calling uid → calling uid. We always map
        // to 0 so the kernel's userns-owner cap check passes for
        // operations on resources owned by the new userns (notably
        // `ip link set lo up` after --unshare-net).
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        let joined = argv.join(" ");
        assert!(joined.contains("--unshare-user"));
        assert!(joined.contains("--uid 0"));
        assert!(joined.contains("--gid 0"));
    }

    #[test]
    fn grants_net_admin_only_when_unsharing_net() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        assert!(argv.iter().any(|a| a == "CAP_NET_ADMIN"));

        let mut s = base_spec();
        s.egress = true;
        s.unshare_net = false;
        let argv = build_bwrap_argv(&s).unwrap();
        assert!(!argv.iter().any(|a| a == "CAP_NET_ADMIN"));
    }

    #[test]
    fn clears_env_and_sets_defaults() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        assert!(argv.iter().any(|a| a == "--clearenv"));
        let joined = argv.join(" ");
        assert!(joined.contains("--setenv FOO bar"));
        assert!(joined.contains("--setenv PATH /darude/bin:/usr/bin:/bin"));
        assert!(joined.contains("--setenv HOME /darude/state"));
    }

    // ---- gVisor / OCI bundle ------------------------------------------

    fn base_oci() -> OciGrainSpec {
        OciGrainSpec {
            hostname: None,
            rootfs: PathBuf::from("/bundle/rootfs"),
            root_readonly: true,
            command: vec!["/darude/bin/llm-fake".into()],
            env: vec![("DARUDE_SESSION_SOCKET".into(), "/darude/run/session.sock".into())],
            binds: vec![
                OciBind { source: "/state".into(), destination: "/darude/state".into(), readonly: false },
                OciBind { source: "/run".into(), destination: "/darude/run".into(), readonly: false },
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
        assert!(env.iter().any(|e| e == "DARUDE_SESSION_SOCKET=/darude/run/session.sock"));
        // Least privilege: all capability sets empty.
        for set in ["bounding", "effective", "inheritable", "permitted"] {
            assert_eq!(c["process"]["capabilities"][set], serde_json::json!([]));
        }
    }

    #[test]
    fn oci_config_binds_run_dir_writable() {
        // The run dir (where session.sock lands) must be a writable bind —
        // that's the host-visible socket the platform dials.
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
    fn resolve_single_container_takes_direct_bundle() {
        use Packaging::*;
        use TrustClass::*;
        // Host-kernel: binary → bwrap fast path; a single image → crun on a
        // bundle (NOT compose).
        assert_eq!(resolve(HostKernel, Binary), Runtime::Bwrap);
        assert_eq!(resolve(HostKernel, Image), Runtime::Crun);
        // gVisor: binary and image both → runsc (same direct-bundle runtime,
        // different rootfs source).
        assert_eq!(resolve(Gvisor, Binary), Runtime::Runsc);
        assert_eq!(resolve(Gvisor, Image), Runtime::Runsc);
    }

    #[test]
    fn resolve_compose_is_orchestrated() {
        use Packaging::Compose;
        use TrustClass::*;
        assert_eq!(resolve(HostKernel, Compose), Runtime::PodmanCrun);
        // Ungranted/default compose resolves to podman --runtime=runsc — the
        // intended gVisor-compose runtime (wiring is the supervisor's concern).
        assert_eq!(resolve(Gvisor, Compose), Runtime::PodmanRunsc);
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
