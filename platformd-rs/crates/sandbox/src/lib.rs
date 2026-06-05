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
    /// route out). True for every grain except those that manage their
    /// own host networking (compose grains with egress, where podman
    /// owns the netns). A no-egress grain and a proxied-egress grain are
    /// identical at the bwrap layer — both empty — the difference is
    /// purely whether platformd runs a proxy and injects the bridge.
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

fn resolve_from_host_path(name: &str) -> Option<String> {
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
    fn host_egress_keeps_net() {
        // Only grains that manage their own host networking (compose
        // with egress) skip the netns.
        let mut s = base_spec();
        s.egress = true;
        s.unshare_net = false;
        let argv = build_bwrap_argv(&s).unwrap();
        assert!(!argv.iter().any(|a| a == "--unshare-net"));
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
}
