// remote-host — a workspace.v1 grain over SSH to a machine darude does
// not run (a home server, a router, a VPS). "SSH access as a capability":
// the credential is minted inside the grain and never crosses the
// membrane; delegation is a severable, audited broker grant instead of a
// copied key; and the surface is the *same* workspace.v1 a local
// workspace provides, so workspace-monitor and agents attach unchanged.
// Design + rationale: docs/remote-host.md.
//
// Two jobs, the ha-bridge shape:
//
//   * serve capnp workspace.v1 grain sessions, backed by an SSH
//     transport (crate::ssh) whose bytes ride the per-grain egress
//     proxy's CONNECT tunnel — no new platform machinery, since the
//     proxy's tunnel is already protocol- and port-blind. Rights gate
//     the surface: `control` unlocks launch/exec/writeFile/write/signal/
//     resize, `observe` is a genuine look-don't-touch view.
//
//   * serve the config/enrollment UI on http.sock — where the host,
//     port, and user are set and the grain's public key is shown for
//     enrollment (crate::config_ui). The private key is minted in-grain
//     on first boot and never shown.

mod config;
mod config_ui;
mod connect;
mod fs;
mod ssh;
mod workspace;

use anyhow::Result;
use capnp::capability::FromClientHook;
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::WatchSet;
use darude_runtime::workspace_v1;
use std::rc::Rc;

use crate::ssh::RemoteManager;
use crate::workspace::{exit_hit, WatchScope, Watches, WorkspaceV1Impl, WATCH_POLL_INTERVAL};

/// The grain instance id, used to tag the enrolled public key
/// (`darude:<instance>`) so a host admin can identify this grant. Falls
/// back to a stable-ish default outside a sandbox.
fn instance_id() -> String {
    std::env::var("DARUDE_INSTANCE_ID")
        .or_else(|_| std::env::var("DARUDE_GRAIN_ID"))
        .unwrap_or_else(|_| "remote-host".to_string())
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
        let dir = config::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let instance = instance_id();
        // Mint the identity up front so the enrollment UI can show the
        // public key on first open, before any connection is attempted.
        if let Err(e) = config::load_or_mint_key(&dir) {
            tracing::warn!("remote-host: key init: {e}");
        }

        let proxy = connect::proxy_from_env();
        let mgr = RemoteManager::new(dir.clone(), proxy);
        // Re-adopt detached processes launched before a restart, so a
        // long remote job survives grain hibernation (their pollers
        // re-check the real host state on the next connection).
        mgr.reload_detached();

        // Durable exit-notification registry (Process.watch): persisted
        // rows reload cap-less and are re-armed via Self.restore at each
        // handshake. The poller probes process state; an unknown id
        // (a proc gone since a restart) fires once as `lost`.
        let watches: Watches =
            WatchSet::load("workspace.exited", darude_runtime::watch::default_run_dir());
        {
            let mgr_w = mgr.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, _cursor| {
                    let mgr = mgr_w.clone();
                    async move { Ok(exit_hit(&scope, mgr.state(&scope.process_id))) }
                },
            ));
        }

        // workspace.v1 grain sessions. observe = read-only
        // (list/info/attach/output, readFile/readLines, search/glob,
        // searchOutput, watch); control gates launch/exec/writeFile/write/
        // signal/resize — `owner` implies control (the shell console
        // dispatches an owner's calls under it).
        let mgr_f = mgr.clone();
        let watches_f = watches.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |mut ctx: SessionContext| {
                let mgr = mgr_f.clone();
                let watches = watches_f.clone();
                let principal = ctx.principal.username.clone();
                let allow_control = rights::allows(&ctx.rights, "control");
                Box::pin(async move {
                    // Re-arm persisted watches via Self.restore (the pull-first
                    // re-arm; docs/self-discovery.md).
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                    }
                    // The fs.v1 provider face (docs/fs-caps.md): the same remote
                    // tree, mountable. Rights ride the grant — an fs.v1 share
                    // carries read/write; a workspace grant (observe/control)
                    // opens this face with neither, so its ops fail closed. Both
                    // faces ride one session; a consumer only ever holds one
                    // grant, so only its interface's rights are live.
                    let fs_face: darude_runtime::fs_v1::Client =
                        capnp_rpc::new_client(fs::SftpFsImpl::new(mgr.clone(), &ctx.rights));
                    let ws = WorkspaceV1Impl::new(mgr, principal, allow_control, watches);
                    let cap: workspace_v1::Client = capnp_rpc::new_client(ws);
                    Ok(SessionProvides::new()
                        .add("workspace.v1", cap.into_client_hook())
                        .add("fs.v1", fs_face.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("remote-host: serve_sessions ended: {e}");
            }
        });
        tracing::info!("remote-host: ready");

        // Serve the config UI last, so http.sock readiness implies the
        // capnp side is already up (the provider ordering).
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, dir, instance, mgr).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
