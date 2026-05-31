// platformd entrypoint. Boots SQLite, seeds shared infra (provider +
// enforcer), starts the supervisor on a LocalSet, and serves HTTP.
// Per-user chat grains are auto-provisioned at user-creation time
// (see owners::provision_user_chat).

use darude_platformd_lib::{http, install, rpc, snapshot, state, supervisor};

use anyhow::Result;
use darude_broker::{Broker, Db};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

fn main() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, run())
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let data_dir = std::env::var("DARUDE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"));
    let workspace_root = std::env::var("DARUDE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());
    let bind_host = std::env::var("DARUDE_BIND_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("DARUDE_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7777);
    let public_scheme =
        std::env::var("DARUDE_PUBLIC_SCHEME").unwrap_or_else(|_| "http".into());
    let public_host =
        std::env::var("DARUDE_SHELL_HOST").unwrap_or_else(|_| format!("localhost:{port}"));
    let trust_proxy = std::env::var("DARUDE_TRUST_PROXY")
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    tracing::info!(data_dir = %data_dir.display(), "platformd: opening control db");
    let db = Db::open(&data_dir)?;
    let broker = Arc::new(Broker::new(db.clone())?);
    let server_salt = state::load_or_create_salt(&data_dir)?;
    let snapshot = snapshot::SupervisorSnapshot::new();

    let supervisor = Rc::new(supervisor::Supervisor::new(
        db.clone(),
        broker.clone(),
        data_dir.clone(),
        workspace_root.clone(),
        snapshot.clone(),
        public_scheme.clone(),
        public_host.clone(),
    ));
    supervisor.install_requires_resolver();

    // First-run seed: install the provider singleton + register the
    // enforcer and basic-chat as available packages. Users launch
    // whatever they want from the shell; no auto-wiring.
    if let Err(e) = maybe_seed_defaults(&db, &broker, &data_dir, &workspace_root) {
        tracing::warn!("seed: {e}");
    }

    // Command channel: HTTP handlers ask for "please start the
    // instance I just installed" without holding a direct ref to the
    // !Send supervisor.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<state::SupervisorCmd>();

    // Supervisor task: starts everything already installed, then
    // listens on the channel for new-instance starts.
    // Hibernation sweep: SIGTERMs Ready+idle instances per
    // manifest.hibernate.idle_secs. Runs forever on the LocalSet.
    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            sup.hibernation_sweep_loop(std::time::Duration::from_secs(10)).await;
        });
    }

    // Schedule sweep: fire scheduled triggers as they come due. Sleeps
    // until the next fire_at; the clock half of the trigger system.
    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            sup.schedule_sweep_loop().await;
        });
    }

    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = sup.start_all().await {
                tracing::error!("supervisor: start_all: {e}");
            }
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    state::SupervisorCmd::StartInstance(instance_id) => {
                        // Pull the row out of the DB and hand it to
                        // start_instance.
                        let row = sup.row_by_id(&instance_id).await;
                        match row {
                            Some(row) => {
                                if let Err(e) = sup.start_instance(row).await {
                                    tracing::error!(%instance_id, "start_instance: {e}");
                                }
                            }
                            None => {
                                tracing::warn!(%instance_id, "supervisor: no such instance");
                            }
                        }
                    }
                    state::SupervisorCmd::StopInstance(instance_id) => {
                        sup.stop_instance(&instance_id);
                    }
                    state::SupervisorCmd::DeleteInstance {
                        instance_id,
                        respond,
                    } => {
                        let r = sup.delete_instance(&instance_id).map_err(|e| e.to_string());
                        let _ = respond.send(r);
                    }
                    state::SupervisorCmd::OfferCap {
                        target,
                        source,
                        interface,
                        label,
                        parent_id,
                        offerer_username,
                        respond,
                    } => {
                        // SessionPool is !Send so the offer has to
                        // run on the LocalSet alongside it.
                        let db = sup.db();
                        let broker = sup.broker();
                        let sessions = sup.sessions();
                        let starter: std::rc::Rc<dyn rpc::InstanceStarter> =
                            std::rc::Rc::new(supervisor::SupervisorStarter {
                                sup: sup.clone(),
                            });
                        let result = rpc::offer_cap(
                            rpc::OfferParams {
                                target,
                                source,
                                interface,
                                label,
                                parent_id,
                                offerer_username,
                            },
                            &db,
                            &broker,
                            sessions,
                            starter,
                        )
                        .await
                        .map_err(|e| e.to_string());
                        let _ = respond.send(result);
                    }
                    state::SupervisorCmd::EnsureRunning {
                        instance_id,
                        respond,
                    } => {
                        // Spawn so a slow wake doesn't block the
                        // command loop — concurrent HTTP requests
                        // can each trigger a wake. ensure_running is
                        // idempotent, so racing wakes for the same
                        // instance coalesce on its readiness Notify.
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let r = sup
                                .ensure_running(&instance_id)
                                .await
                                .map_err(|e| e.to_string());
                            let _ = respond.send(r);
                        });
                    }
                }
            }
        });
    }

    let app_state = state::AppState::new(state::AppStateInner {
        db,
        broker,
        snapshot,
        data_dir,
        workspace_root,
        server_salt,
        public_host,
        public_scheme,
        trust_proxy,
        supervisor_tx: Some(tx),
    });

    let addr: SocketAddr = format!("{bind_host}:{port}").parse()?;
    http::serve(app_state, addr).await
}

/// Returns the enforcer's new instance id if we just seeded it, or
/// None if seeding was already done. The caller looks the id up from
/// First-run seed. Pure catalog: install the three known packages so
/// they show up in /api/apps. No instances created, no grants minted,
/// no platform-owned resources — admin launches whatever they want
/// (typically: provider first with the API key as a secret, then
/// users launch their own chat bound to it).
fn maybe_seed_defaults(
    db: &Db,
    _broker: &Broker,
    _data_dir: &std::path::Path,
    workspace_root: &std::path::Path,
) -> Result<()> {
    let already: i64 = db.with(|c| {
        c.query_row("SELECT COUNT(*) FROM app_packages", [], |r| r.get(0))
    })?;
    if already > 0 {
        // Catalog seeded; re-running install_app would create
        // duplicate package rows.
        return Ok(());
    }
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/llm-openai-provider"),
    );
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/llm-enforcer"),
    );
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/llm-fake"),
    );
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/basic-chat"),
    );
    // Apache Wave 0.4 grain (Java + Rust sidecar via start.sh).
    // Requires the wave JAR + bridge JAR to be fetched/built on the
    // host before a user can actually launch it — see apps/wave's
    // start.sh for the preflight bail-out if they're missing.
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("apps/wave"),
    );
    // Rustpad — real-time collaborative code editor, vendored from
    // upstream. Same shape as wave: apps/rustpad/fetch.sh builds
    // the server + frontend on the host before a user can launch
    // (start.sh bails with a clear message if the artifacts are
    // missing).
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("apps/rustpad"),
    );
    // Immich — self-hosted photos as a single compose grain. Launchable
    // from the shell; actually running it needs a host with a rootless
    // container engine (see the manifest + crates/compose-runner).
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/immich"),
    );
    // The agent — the provider+enforcer+chat trio plus the three tool
    // grains (web search/fetch, code exec) as one multi-grain package.
    // Launching it brings up the whole wired cluster and auto-offers
    // the tools into the chat (see launch_auto_start_grains + the
    // launch handler's offer_to pass); no powerbox step. This is the
    // top-level chat app users launch; the building-block packages
    // above are hidden from the shell's Apps tab.
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/agent"),
    );
    // Agent tool grains, also installed standalone (hidden) so the
    // agent's command paths resolve and advanced users can offer them
    // to other grains via the powerbox.
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/web-fetch"),
    );
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/web-search"),
    );
    // code-exec — Monty Python sandbox. A normal workspace member now
    // (the whole workspace pins rustc 1.95 for Monty), so its binary is
    // in the shared target dir.
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/code-exec"),
    );
    tracing::info!(
        "seed: catalog populated (agent + provider + enforcer + llm-fake + \
         basic-chat + web-fetch + web-search + code-exec + wave + rustpad + \
         immich packages)"
    );
    Ok(())
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
