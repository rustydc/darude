// platformd entrypoint. Slice 4: HTTP shell + auth + sessions wired up.
// Listens on DARUDE_PORT (default 7777) and serves the shell + auth
// routes. RPC bridge, supervisor, and subdomain routing land in later
// slices per SLICES.md.

// The modules live in lib.rs (so integration tests can also reach
// them); the binary just re-uses them via the lib crate.
use darude_platformd_lib::{http, install, manifest, rpc, snapshot, state, supervisor, users};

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
    let providers = rpc::ProvidersRegistry::new();

    let supervisor = Rc::new(supervisor::Supervisor::new(
        db.clone(),
        broker.clone(),
        providers.clone(),
        data_dir.clone(),
        workspace_root.clone(),
        snapshot.clone(),
    ));

    // First-run seed: if no admin and no instances, install the three
    // default apps so e2e-mvp can find them. This mirrors what the TS
    // platformd's seedSharedInfrastructure does.
    if let Err(e) = maybe_seed_defaults(&db, &broker, &data_dir, &workspace_root) {
        tracing::warn!("seed: {e}");
    }

    // Start everything that's installed.
    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = sup.start_all().await {
                tracing::error!("supervisor: start_all: {e}");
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
    });

    let addr: SocketAddr = format!("{bind_host}:{port}").parse()?;
    http::serve(app_state, addr).await
}

/// Idempotent: if no admin yet, install + provision the three default
/// apps so e2e-mvp can find them after the operator runs /setup.
fn maybe_seed_defaults(
    db: &Db,
    broker: &Broker,
    data_dir: &std::path::Path,
    workspace_root: &std::path::Path,
) -> Result<()> {
    let already: i64 = db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE name IN ('llm-openai-provider','llm-enforcer','basic-chat')",
            [],
            |r| r.get(0),
        )
    })?;
    if already >= 3 {
        return Ok(());
    }
    // Install from the platformd-rs Rust app crates (each has its
    // own darude.app.yaml whose runtime command points at the Rust
    // release binary).
    let apps = [
        "platformd-rs/crates/apps/llm-openai-provider",
        "platformd-rs/crates/apps/llm-enforcer",
        "platformd-rs/crates/apps/basic-chat",
    ];
    let mut instance_ids: std::collections::HashMap<String, String> = Default::default();
    for app_rel in apps {
        let app_dir = workspace_root.join(app_rel);
        let pkg = install::install_app(db, workspace_root, &app_dir)?;
        let inst = install::create_instance(db, &pkg, data_dir, Some(&pkg.manifest.id))?;
        instance_ids.insert(pkg.manifest.id.clone(), inst.instance_id);
    }
    // Wire: enforcer→provider, chat→enforcer.
    let provider = instance_ids.get("llm-openai-provider").cloned().unwrap();
    let enforcer = instance_ids.get("llm-enforcer").cloned().unwrap();
    let chat = instance_ids.get("basic-chat").cloned().unwrap();
    use darude_broker::GrantParams;
    broker.grant_capability(&GrantParams {
        subject_id: enforcer.clone(),
        object_id: provider.clone(),
        interface: "llm.chat.v1".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    broker.grant_capability(&GrantParams {
        subject_id: chat.clone(),
        object_id: enforcer.clone(),
        interface: "llm.chat.v1".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("llm".into()),
        display_tag: None,
    })?;
    // Provider also needs egress — the sandbox uses this to decide
    // whether to --unshare-net.
    broker.grant_capability(&GrantParams {
        subject_id: provider.clone(),
        object_id: "platform.egress".into(),
        interface: "egress".into(),
        rights: vec![],
        parent_id: None,
        logical: Some("net".into()),
        display_tag: None,
    })?;
    // Forward platform-level env into the provider's per-instance
    // secrets so the bwrap'd child sees it. supervisor::start_instance
    // reads these via read_instance_secrets and injects into the
    // child's --setenv. Two cases (mirror of seed.ts):
    //   - DARUDE_FAKE_OPENAI=1   → fake mode for e2e tests
    //   - OPENAI_API_KEY=...     → real provider mode
    if std::env::var("DARUDE_FAKE_OPENAI").as_deref() == Ok("1") {
        install::set_instance_secret(db, &provider, "DARUDE_FAKE_OPENAI", "env", b"1")?;
    }
    if let Ok(k) = std::env::var("OPENAI_API_KEY") {
        if !k.is_empty() {
            install::set_instance_secret(db, &provider, "OPENAI_API_KEY", "env", k.as_bytes())?;
        }
    }
    // The platform-egress sentinel object.
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT OR IGNORE INTO objects (id, type, name, metadata_json, created_at)
             VALUES ('platform.egress', 'platform_resource', 'platform.egress', '{}', ?1)",
            rusqlite::params![now_millis()],
        )?;
        Ok(())
    })?;
    let _ = users::list_users; // keep unused-warning suppressed; will be used by /api/users
    let _ = manifest::manifest_egress; // ditto
    tracing::info!("seed: installed default apps (provider, enforcer, chat)");
    Ok(())
}

fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
