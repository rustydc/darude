// workspace-init — image entrypoint for a workspace/devcontainer grain.
//
// Wires the drop-ins onto an otherwise-normal devcontainer image:
//
//   1. git connection(s) — receive the bound `forgejo.v1` caps the
//      platform pushes via `requires: repos` (a `many` require) through
//      the session handshake. This is the ONLY way caps reach a process
//      in an image grain: image-packaging swaps the rootfs, not the
//      session ABI, so something native (this) runs serve_sessions to
//      receive them (cf. basic-chat / llm-router taking caps the same way).
//
//   2. localhost git remote — serve those caps as git smart-HTTP (reusing
//      the forgejo-git-shim core), routed by "owner/repo" so unmodified
//      `git` clones/pushes through the right cap, with no credentials in
//      the container.
//
//   3. discovery — for each cap, getRepo() gives the canonical name; the
//      set is exposed at GET http://127.0.0.1:9419/_darude/repos AND
//      written to a file (DARUDE_REPOS) so the shell / an agent can find
//      what's bound. DARUDE_GIT_BASE points at the local server.
//
//   4. terminal UI — launch ttyd; the platform bridges $DARUDE_HTTP_SOCKET
//      to its port (manifest `port`).

use anyhow::{anyhow, Result};
use darude_forgejo_git_shim::{forgejo_v1, serve, RepoEntry, Repos};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionFactory, SessionProvides};
use std::rc::Rc;

const GIT_LISTEN: &str = "127.0.0.1:9419";
const GIT_BASE: &str = "http://127.0.0.1:9419";

fn repos_file() -> String {
    std::env::var("DARUDE_REPOS").unwrap_or_else(|_| "/tmp/darude-repos.json".to_string())
}

/// Resolve a bound cap's canonical name + default branch via getRepo(),
/// falling back to the binding `label` if the call fails.
async fn repo_entry(label: String, cap: forgejo_v1::Client) -> RepoEntry {
    let mut name = label;
    let mut default_branch = String::new();
    if let Ok(reply) = cap.get_repo_request().send().promise.await {
        if let Ok(repo) = reply.get().and_then(|r| r.get_repo()) {
            if let Some(s) = repo.get_full_name().ok().and_then(|t| t.to_str().ok()) {
                if !s.is_empty() {
                    name = s.to_string();
                }
            }
            if let Some(s) = repo.get_default_branch().ok().and_then(|t| t.to_str().ok()) {
                default_branch = s.to_string();
            }
        }
    }
    let clone_url = format!("{GIT_BASE}/{name}.git");
    RepoEntry { name, default_branch, clone_url, cap }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let repos = Repos::new();
        let repos_file = repos_file();
        // Pre-write an empty list so `cat $DARUDE_REPOS` works before bind.
        let _ = std::fs::write(&repos_file, repos.discovery_json());

        // (1)+(3) Receive forgejo.v1 caps from `requires: repos`, resolve
        // their names, publish the set + discovery file.
        let repos_for_factory = repos.clone();
        let file_for_factory = repos_file.clone();
        let factory: SessionFactory = Rc::new(move |sctx: SessionContext| {
            let repos = repos_for_factory.clone();
            let file = file_for_factory.clone();
            Box::pin(async move {
                let mut requires = sctx.requires;
                let bound = requires.take_all::<forgejo_v1::Client>("repos");
                if !bound.is_empty() {
                    let mut entries = Vec::with_capacity(bound.len());
                    for (label, cap) in bound {
                        entries.push(repo_entry(label, cap).await);
                    }
                    repos.replace(entries);
                    if let Err(e) = std::fs::write(&file, repos.discovery_json()) {
                        tracing::warn!("workspace-init: write {file}: {e}");
                    }
                    tracing::info!(count = repos.len(), "workspace-init: bound repos");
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
        let repos_for_serve = repos.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = serve(listener, repos_for_serve).await {
                tracing::warn!("workspace-init: git server ended: {e}");
            }
        });

        // (4) Launch ttyd as the grain UI, handing the shell the discovery
        // hints. The platform bridges $DARUDE_HTTP_SOCKET -> 127.0.0.1:<port>.
        let port = std::env::var("WORKSPACE_TTYD_PORT").unwrap_or_else(|_| "7681".into());
        let mut child = tokio::process::Command::new("ttyd")
            .args(["-W", "-p", &port, "-i", "0.0.0.0", "bash"])
            .env("DARUDE_GIT_BASE", GIT_BASE)
            .env("DARUDE_REPOS", &repos_file)
            .spawn()
            .map_err(|e| anyhow!("spawn ttyd (is it baked into the image?): {e}"))?;
        tracing::info!(
            %port,
            "workspace-init: launched ttyd; repos at {GIT_BASE}/_darude/repos (and $DARUDE_REPOS)"
        );

        // ttyd is the foreground process; when it exits, the grain is done.
        let status = child.wait().await?;
        Err(anyhow!("ttyd exited: {status}"))
    })
}
