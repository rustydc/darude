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
    pub egress: bool,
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
    push("--unshare-user");
    // Map the calling user to root *inside* the new user namespace.
    // Without this, bwrap maps uid 1000 → uid 1000 (or whatever the
    // caller is), and on Ubuntu 24.04's 6.8 kernel the netlink layer
    // refuses RTM_NEWLINK even when CAP_NET_ADMIN is explicitly set on
    // the calling task — the cap-check inside the netns's userns only
    // permits the operation for the userns's owner-uid (0). Mapping
    // to 0 inside is the same trick rootless containers (sandstorm,
    // firejail, podman --userns) all use; on the host the app still
    // runs as the calling uid, so attack surface is unchanged.
    push("--uid");
    push("0");
    push("--gid");
    push("0");
    push("--unshare-pid");
    push("--unshare-ipc");
    push("--unshare-uts");
    push("--unshare-cgroup-try");

    if !spec.egress {
        push("--unshare-net");
        // CAP_NET_ADMIN inside the new userns so start.sh can bring up
        // `lo` before socat binds 127.0.0.1. The cap is scoped to the
        // netns we just unshared (owned by our userns), so it grants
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
    push("--bind");
    push(&spec.state_dir.to_string_lossy());
    push("/darude/state");
    push("--bind");
    push(&spec.run_dir.to_string_lossy());
    push("/darude/run");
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

    push("--clearenv");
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
            env: vec![("FOO".into(), "bar".into())],
            extra_readonly_binds: vec![],
            compose: false,
        }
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
    fn unshares_net_when_egress_false() {
        let argv = build_bwrap_argv(&base_spec()).unwrap();
        assert!(argv.iter().any(|a| a == "--unshare-net"));
    }

    #[test]
    fn keeps_net_when_egress_true() {
        let mut s = base_spec();
        s.egress = true;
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
