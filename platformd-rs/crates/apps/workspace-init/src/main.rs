// workspace-init — image entrypoint for a workspace/devcontainer grain.
//
// Wires the drop-ins onto an otherwise-normal devcontainer image:
//
//   1. git connection(s) — receive the bound `forgejo.v1` caps the
//      platform pushes via `requires: repos` (a `many` require) through
//      the session handshake. The only way caps reach a process in an
//      image grain: image-packaging swaps the rootfs, not the session ABI,
//      so something native (this) runs serve_sessions to receive them.
//
//   2. localhost git remote — serve those caps as git smart-HTTP (reusing
//      the forgejo-git-shim core), routed by `<name>`, so unmodified `git`
//      goes through the right cap with no credentials in the container.
//
//   3. persistent home + pre-clone — HOME is moved onto the bound state
//      dir (the image rootfs is overlay-ephemeral), seeded once from the
//      image's baked home, so the whole ~ survives hibernation. Each repo
//      is cloned into ~/repos/<name>, so the human lands in a ready,
//      durable working tree.
//
//   4. discovery — names come from the binding label (grain-per-repo's
//      forgejo "owner/repo" is a constant dummy, so we don't use it); the
//      set is at GET 127.0.0.1:9419/_darude/repos and in $DARUDE_REPOS.
//
//   5. terminal UI — launch ttyd in the repos dir; the platform bridges
//      $DARUDE_HTTP_SOCKET to its port.

use anyhow::{anyhow, Result};
use darude_forgejo_git_shim::{forgejo_v1, serve, RepoEntry, Repos};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionFactory, SessionProvides};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const GIT_LISTEN: &str = "127.0.0.1:9419";
const GIT_BASE: &str = "http://127.0.0.1:9419";

fn repos_file() -> String {
    std::env::var("DARUDE_REPOS").unwrap_or_else(|_| "/tmp/darude-repos.json".to_string())
}

/// Repos dir: ~/repos, where ~ is the persisted home (see `setup_home`),
/// so clones survive restart/hibernation.
fn repos_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into())).join("repos")
}

/// Move HOME onto the bound (persistent) state dir so the whole home —
/// dotfiles, shell history, ~/.gitconfig, ~/repos, tool caches — survives
/// hibernation, since the image rootfs is overlay-ephemeral. On first boot
/// the persistent home is empty, so seed it from the image's baked home
/// (.bashrc etc.); thereafter the persistent copy shadows the image's,
/// exactly like a named volume over a populated dir. Runs before the async
/// runtime so the env mutation is single-threaded; all child processes
/// (git, ttyd) then inherit the persistent HOME.
fn setup_home() {
    let state = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
    let persist = format!("{state}/home");
    let orig = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    if !Path::new(&persist).exists() {
        if let Err(e) = std::fs::create_dir_all(&persist) {
            tracing::warn!("workspace-init: create {persist}: {e}");
        } else if orig != persist && Path::new(&orig).is_dir() {
            // Seed dotfiles from the image's home (cp -a preserves
            // perms/symlinks/hidden files).
            let _ = std::process::Command::new("cp")
                .args(["-a", &format!("{orig}/."), &persist])
                .status();
        }
    }
    std::env::set_var("HOME", &persist);
}

/// Make a binding label safe as a single URL/path segment (the `<name>`).
fn sanitize(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    let s = s.trim_matches(|c| c == '-' || c == '.').to_string();
    if s.is_empty() {
        "repo".to_string()
    } else {
        s
    }
}

/// Best-effort default branch (cosmetic, for discovery); name is the
/// already-resolved unique label.
async fn repo_entry(name: String, cap: forgejo_v1::Client) -> RepoEntry {
    let mut default_branch = String::new();
    if let Ok(reply) = cap.get_repo_request().send().promise.await {
        if let Ok(repo) = reply.get().and_then(|r| r.get_repo()) {
            if let Some(s) = repo.get_default_branch().ok().and_then(|t| t.to_str().ok()) {
                default_branch = s.to_string();
            }
        }
    }
    let clone_url = format!("{GIT_BASE}/{name}.git");
    RepoEntry { name, default_branch, clone_url, cap }
}

/// Clone any not-yet-present repos into the persistent repos dir. Idempotent
/// across restarts: existing trees are left alone (the clone URL is stable).
async fn preclone(dir: &Path, repos: &[(String, String)]) {
    for (name, clone_url) in repos {
        let target = dir.join(name);
        if target.exists() {
            continue;
        }
        match tokio::process::Command::new("git")
            .args(["clone", clone_url, &target.to_string_lossy()])
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .await
        {
            Ok(s) if s.success() => tracing::info!(%name, "workspace-init: cloned"),
            Ok(s) => tracing::warn!(%name, "workspace-init: clone failed: {s}"),
            Err(e) => tracing::warn!(%name, "workspace-init: clone spawn failed: {e}"),
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // Persist HOME on the bound state dir before any async/threads.
    setup_home();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let repos = Repos::new();
        let repos_file = repos_file();
        let repos_dir = repos_dir();
        let _ = std::fs::create_dir_all(&repos_dir);
        // Empty list so `cat $DARUDE_REPOS` works before bind.
        let _ = std::fs::write(&repos_file, repos.discovery_json());

        // (1)+(3)+(4) Receive caps, resolve unique names, publish + pre-clone.
        let repos_f = repos.clone();
        let file_f = repos_file.clone();
        let dir_f = repos_dir.clone();
        let factory: SessionFactory = Rc::new(move |sctx: SessionContext| {
            let (repos, file, dir) = (repos_f.clone(), file_f.clone(), dir_f.clone());
            Box::pin(async move {
                let mut requires = sctx.requires;
                let bound = requires.take_all::<forgejo_v1::Client>("repos");
                if !bound.is_empty() {
                    // Unique names from the binding labels (dedup defensively).
                    let mut seen = HashSet::new();
                    let mut entries = Vec::with_capacity(bound.len());
                    for (label, cap) in bound {
                        let base = sanitize(&label);
                        let mut name = base.clone();
                        let mut n = 2;
                        while !seen.insert(name.clone()) {
                            name = format!("{base}-{n}");
                            n += 1;
                        }
                        entries.push(repo_entry(name, cap).await);
                    }
                    let to_clone: Vec<(String, String)> =
                        entries.iter().map(|e| (e.name.clone(), e.clone_url.clone())).collect();
                    repos.replace(entries);
                    if let Err(e) = std::fs::write(&file, repos.discovery_json()) {
                        tracing::warn!("workspace-init: write {file}: {e}");
                    }
                    tracing::info!(count = repos.len(), "workspace-init: bound repos");
                    // Clone off the handshake path.
                    tokio::task::spawn_local(async move { preclone(&dir, &to_clone).await });
                }
                Ok(SessionProvides::new())
            })
        });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("workspace-init: serve_sessions ended: {e}");
            }
        });

        // (2) Serve the caps as localhost git remotes + discovery endpoint.
        let listener = tokio::net::TcpListener::bind(GIT_LISTEN)
            .await
            .map_err(|e| anyhow!("bind {GIT_LISTEN}: {e}"))?;
        tracing::info!(listen = GIT_LISTEN, "workspace-init: git smart-HTTP + discovery ready");
        let repos_s = repos.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = serve(listener, repos_s).await {
                tracing::warn!("workspace-init: git server ended: {e}");
            }
        });

        // (5) Launch ttyd as the grain UI, opening in the repos dir and
        // handing the shell the discovery hints. The platform bridges
        // $DARUDE_HTTP_SOCKET -> 127.0.0.1:<port>.
        let port = std::env::var("WORKSPACE_TTYD_PORT").unwrap_or_else(|_| "7681".into());
        let mut child = tokio::process::Command::new("ttyd")
            .args(["-W", "-p", &port, "-i", "0.0.0.0", "bash"])
            .current_dir(&repos_dir)
            .env("DARUDE_GIT_BASE", GIT_BASE)
            .env("DARUDE_REPOS", &repos_file)
            .spawn()
            .map_err(|e| anyhow!("spawn ttyd (is it baked into the image?): {e}"))?;
        tracing::info!(
            %port,
            "workspace-init: launched ttyd in {}; repos at {GIT_BASE}/_darude/repos",
            repos_dir.display()
        );

        // ttyd is the foreground process; when it exits, the grain is done.
        let status = child.wait().await?;
        Err(anyhow!("ttyd exited: {status}"))
    })
}
