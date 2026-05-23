// platformd entrypoint. Boots SQLite, seeds shared infra (provider +
// enforcer), starts the supervisor on a LocalSet, and serves HTTP.
// Per-user chat grains are auto-provisioned at user-creation time
// (see owners::provision_user_chat).

use darude_platformd_lib::{http, install, rpc, snapshot, state, supervisor};

use anyhow::Result;
use darude_broker::{Broker, Db, GrantParams};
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
    let providers = rpc::ProvidersRegistry::new();

    let supervisor = Rc::new(supervisor::Supervisor::new(
        db.clone(),
        broker.clone(),
        providers.clone(),
        data_dir.clone(),
        workspace_root.clone(),
        snapshot.clone(),
        public_scheme.clone(),
        public_host.clone(),
    ));

    // First-run seed: provider + enforcer. Per-user chat grains land
    // at user creation (see http::route_setup_post / route_users_post).
    let enforcer_id = match maybe_seed_defaults(&db, &broker, &data_dir, &workspace_root) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!("seed: {e}");
            None
        }
    };
    // Cache the enforcer's id so /setup and /api/users can wire each
    // new user's chat into it. We pull it from disk if seeding was a
    // no-op (e.g. on restart).
    let enforcer_id = match enforcer_id {
        Some(id) => Some(id),
        None => db.with(|c| {
            c.query_row(
                "SELECT id FROM app_instances WHERE name = 'llm-enforcer' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
        }),
    };

    // Command channel: HTTP handlers ask for "please start the
    // instance I just installed" without holding a direct ref to the
    // !Send supervisor.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<state::SupervisorCmd>();

    // Supervisor task: starts everything already installed, then
    // listens on the channel for new-instance starts.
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
                    state::SupervisorCmd::OfferCap {
                        target,
                        source,
                        interface,
                        label,
                        parent_id,
                        respond,
                    } => {
                        // The offer needs ProvidersRegistry (!Send),
                        // so we must run it here on the LocalSet.
                        let db = sup.db();
                        let broker = sup.broker();
                        let providers = sup.providers();
                        let result = rpc::offer_cap(
                            rpc::OfferParams {
                                target,
                                source,
                                interface,
                                label,
                                parent_id,
                            },
                            &db,
                            &broker,
                            &providers,
                        )
                        .await
                        .map_err(|e| e.to_string());
                        let _ = respond.send(result);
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
        enforcer_instance_id: enforcer_id,
        supervisor_tx: Some(tx),
    });

    let addr: SocketAddr = format!("{bind_host}:{port}").parse()?;
    http::serve(app_state, addr).await
}

/// Returns the enforcer's new instance id if we just seeded it, or
/// None if seeding was already done. The caller looks the id up from
/// disk in the None branch.
fn maybe_seed_defaults(
    db: &Db,
    broker: &Broker,
    data_dir: &std::path::Path,
    workspace_root: &std::path::Path,
) -> Result<Option<String>> {
    let already: i64 = db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE name IN ('llm-openai-provider','llm-enforcer')",
            [],
            |r| r.get(0),
        )
    })?;
    if already >= 2 {
        return Ok(None);
    }
    // The provider is C++ — agent() needs capnp's SchemaLoader +
    // DynamicCapability for runtime tool dispatch, which capnp-rust
    // 0.20 doesn't expose. The wire stays plain capnp-rpc, so it
    // connects to platformd over cap.sock the same as any Rust grain.
    let provider_pkg = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/cpp/llm-openai-provider"),
    )?;
    let provider_inst = install::create_instance(db, &provider_pkg, data_dir, Some("llm-openai-provider"))?;

    let enforcer_pkg = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/llm-enforcer"),
    )?;
    let enforcer_inst = install::create_instance(db, &enforcer_pkg, data_dir, Some("llm-enforcer"))?;

    // enforcer → provider
    broker.grant_capability(&GrantParams {
        subject_id: enforcer_inst.instance_id.clone(),
        object_id: provider_inst.instance_id.clone(),
        interface: "llm.chat.v1".into(),
        rights: vec!["complete".into()],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    // provider → egress
    broker.grant_capability(&GrantParams {
        subject_id: provider_inst.instance_id.clone(),
        object_id: "platform.egress".into(),
        interface: "egress".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("net".into()),
        display_tag: None,
    })?;
    // Forward platform env → provider secrets so bwrap'd child sees
    // OPENAI_API_KEY / DARUDE_FAKE_OPENAI.
    if std::env::var("DARUDE_FAKE_OPENAI").as_deref() == Ok("1") {
        install::set_instance_secret(db, &provider_inst.instance_id, "DARUDE_FAKE_OPENAI", "env", b"1")?;
    }
    if let Ok(k) = std::env::var("OPENAI_API_KEY") {
        if !k.is_empty() {
            install::set_instance_secret(
                db,
                &provider_inst.instance_id,
                "OPENAI_API_KEY",
                "env",
                k.as_bytes(),
            )?;
        }
    }
    // platform-egress sentinel object.
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT OR IGNORE INTO objects (id, type, name, metadata_json, created_at)
             VALUES ('platform.egress', 'platform_resource', 'platform.egress', '{}', ?1)",
            rusqlite::params![now_millis()],
        )?;
        Ok(())
    })?;
    // Also install basic-chat as a *package* so it shows up in the
    // shell's apps list ready to launch. We don't create an instance
    // — users do that via POST /api/apps/:id/launch. This is the
    // "users land empty" model: the platform comes with a catalog of
    // installable apps; users explicitly pick what to run.
    let _ = install::install_app(
        db,
        workspace_root,
        &workspace_root.join("platformd-rs/crates/apps/basic-chat"),
    );

    tracing::info!("seed: installed shared infrastructure (provider + enforcer) + basic-chat package");
    Ok(Some(enforcer_inst.instance_id))
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
