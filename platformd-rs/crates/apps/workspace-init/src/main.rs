// workspace-init — image entrypoint for a workspace/devcontainer grain.
//
// Wires the two drop-ins onto an otherwise-normal devcontainer image:
//
//   1. git connection — receive the per-repo `forgejo.v1` cap the
//      platform pushes via `requires: repo` through the session
//      handshake. This is the ONLY way a cap reaches a process in an
//      image grain: image-packaging swaps the rootfs, not the session
//      ABI, so something native (this) must run serve_sessions to receive
//      it (cf. basic-chat taking its `llm` cap the same way).
//
//   2. localhost git remote — serve that cap as git smart-HTTP (reusing
//      the forgejo-git-shim core) so the human's unmodified `git` clones
//      and pushes through the cap, with no git credentials in the
//      container. The cap is late-bound: the server 503s until the
//      handshake lands, then starts working.
//
//   3. terminal UI — launch ttyd; the platform bridges
//      `$DARUDE_HTTP_SOCKET` to its port (manifest `port`).

use anyhow::{anyhow, Result};
use darude_forgejo_git_shim::{forgejo_v1, serve, SharedCap};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionFactory, SessionProvides};
use std::cell::RefCell;
use std::rc::Rc;

// Where the in-container git server listens. The shell clones from
// http://127.0.0.1:9419/repo.git (path ignored — one cap, one repo).
const GIT_LISTEN: &str = "127.0.0.1:9419";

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
        let cap: SharedCap = Rc::new(RefCell::new(None));

        // (1) Receive forgejo.v1 from `requires: repo`.
        let cap_for_factory = cap.clone();
        let factory: SessionFactory = Rc::new(move |sctx: SessionContext| {
            let cap = cap_for_factory.clone();
            Box::pin(async move {
                let mut requires = sctx.requires;
                if let Some(repo) = requires.take::<forgejo_v1::Client>("repo") {
                    *cap.borrow_mut() = Some(repo);
                    tracing::info!("workspace-init: bound forgejo.v1 (repo)");
                }
                Ok(SessionProvides::new())
            })
        });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("workspace-init: serve_sessions ended: {e}");
            }
        });

        // (2) Serve the cap as a localhost git remote.
        let listener = tokio::net::TcpListener::bind(GIT_LISTEN)
            .await
            .map_err(|e| anyhow!("bind {GIT_LISTEN}: {e}"))?;
        tracing::info!(listen = GIT_LISTEN, "workspace-init: git smart-HTTP ready");
        tokio::task::spawn_local(async move {
            if let Err(e) = serve(listener, cap).await {
                tracing::warn!("workspace-init: git server ended: {e}");
            }
        });

        // (3) Launch ttyd as the grain UI. The platform bridges
        // $DARUDE_HTTP_SOCKET -> 127.0.0.1:<port> (manifest `port`).
        let port = std::env::var("WORKSPACE_TTYD_PORT").unwrap_or_else(|_| "7681".into());
        let mut child = tokio::process::Command::new("ttyd")
            .args(["-W", "-p", &port, "-i", "0.0.0.0", "bash"])
            .spawn()
            .map_err(|e| anyhow!("spawn ttyd (is it baked into the image?): {e}"))?;
        tracing::info!(
            %port,
            "workspace-init: launched ttyd; shell can `git clone http://{GIT_LISTEN}/repo.git`"
        );

        // ttyd is the foreground process; when it exits, the grain is done.
        let status = child.wait().await?;
        Err(anyhow!("ttyd exited: {status}"))
    })
}
