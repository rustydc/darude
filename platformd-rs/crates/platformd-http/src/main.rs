// platformd entrypoint. Boots SQLite, seeds the app catalog, starts
// the supervisor on a LocalSet, and serves HTTP. Users land with an
// empty shelf and instantiate apps from the catalog's factories.

use darude_platformd_http::http;
use darude_platformd_lib::{events, install, rpc, snapshot, state, state_templates, supervisor};

use anyhow::Result;
use darude_broker::{Broker, Db};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

fn main() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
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

    // Membrane export tripwire (fail-closed). platformd is the capnp client
    // on every grain connection, so this fires if a raw, non-caretaker cap
    // is ever about to be handed to a grain — the silent-leak failure mode
    // the broker membrane exists to prevent. Installed only here (the
    // platform process), never in grains. The export is refused at the wire
    // (a broken cap is substituted); this hook only logs the event so the
    // missed wrapping site is loud and located. See
    // `capnp_rpc::set_membrane_auditor`.
    capnp_rpc::set_membrane_auditor(|ev| {
        // Capture the stack at the export site. The leaked cap is a raw,
        // foreign import, so it carries no interface/caretaker id we can name
        // — but the backtrace does: it runs while the offending future (a
        // caretaker forward, an offer/handshake delivery, a returned-cap
        // write, …) is being polled, so its frames point straight at the
        // missed wrapping site that the brand+ptr alone can't. force_capture
        // ignores RUST_BACKTRACE so this is always actionable in prod logs.
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(
            target: "darude::membrane",
            brand = ev.brand,
            ptr = ev.ptr,
            %backtrace,
            "MEMBRANE LEAK BLOCKED: a raw (non-caretaker) capability was about \
             to be exported into app space — refused at the wire (the grain \
             receives a broken cap). This is a missed wrapping site; see \
             generic_caretaker.rs. The backtrace above locates the export."
        );
    });

    // Subcommand: build a grain's state template at PACKAGE-BUILD time and
    // export it into the package (fetch.sh runs this). Reuses the real
    // supervisor boot-provision-seal path under gVisor, so the sealed state is
    // identical to a live boot — just produced once, by the builder, not lazily
    // at deployment launch. Everything else here is the normal server.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("build-state-template") {
        return build_state_template_cli(&argv[2..]).await;
    }

    let data_dir = std::env::var("DARUDE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"));
    let workspace_root = std::env::var("DARUDE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());
    let bind_host = std::env::var("DARUDE_BIND_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("DARUDE_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(7777);
    let public_scheme = std::env::var("DARUDE_PUBLIC_SCHEME").unwrap_or_else(|_| "http".into());
    let public_host =
        std::env::var("DARUDE_SHELL_HOST").unwrap_or_else(|_| format!("localhost:{port}"));
    // Audit retention in days; 0 disables pruning. Rows older than this
    // are swept hourly.
    let audit_retention_days: i64 = std::env::var("DARUDE_AUDIT_RETENTION_DAYS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);

    tracing::info!(data_dir = %data_dir.display(), "platformd: opening control db");
    let db = Db::open(&data_dir)?;
    let broker = Arc::new(Broker::new(db.clone())?);
    // State templates are package-build artifacts now (cloned at instance
    // create), so there is no runtime build to sweep here.
    // Rehydrate the wire schema registry from grain-claimed interface
    // schemas persisted in prior sessions, so a grain's interfaces are
    // introspectable/offerable right after boot — without contacting the
    // grain first. (First-wins keeps built-ins authoritative; the list
    // is newest-first, so among duplicate claims the newest bytes win.)
    match broker.list_interface_claims() {
        Ok(rows) => {
            for (name, id, bytes) in rows {
                darude_wire::register_schema(&name, id, bytes);
            }
        }
        Err(e) => tracing::warn!("rehydrate interface schemas: {e}"),
    }
    let server_salt = state::load_or_create_salt(&data_dir)?;
    // The shell's live-update bus: snapshot mutations, grain-log
    // writes and broker events all poke it; /api/events fans it out.
    let events_bus = events::EventBus::new();
    let snapshot = snapshot::SupervisorSnapshot::with_bus(events_bus.clone());
    {
        // Membrane movement (mints, severs, audit rows) → live tabs.
        use darude_broker::BrokerEvent;
        let bus = events_bus.clone();
        broker.on_event(move |e| match e {
            BrokerEvent::Sever { .. } => {
                bus.send(events::BusEvent::Instances);
                bus.send(events::BusEvent::Membrane);
            }
            BrokerEvent::Mint { .. } | BrokerEvent::Audit { .. } => {
                bus.send(events::BusEvent::Membrane)
            }
            // Ledger movement (new/pending domain, approve/block, mode
            // flip) → the egress views and the owner's approval card.
            BrokerEvent::EgressChanged { .. } => bus.send(events::BusEvent::Egress),
            _ => {}
        });
    }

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
    // Say up front whether grain memory/pid/CPU caps will bind on this
    // host; a silent "advisory" is the failure mode this guards against.
    supervisor::log_cgroup_enforcement_at_boot();

    // First-run seed: install the provider singleton + register the
    // enforcer and basic-chat as available packages. Users launch
    // whatever they want from the shell; no auto-wiring.
    if let Err(e) = maybe_seed_defaults(&db, &broker, &data_dir, &workspace_root) {
        tracing::warn!("seed: {e}");
    }
    // Before anything can start: undo half-done updates, then settle which
    // release every app is on and every grain runs.
    supervisor.recover_interrupted_updates().await?;
    darude_platformd_lib::releases::adopt_all(&db, &broker, &workspace_root, &data_dir)?;
    darude_platformd_lib::submissions::recover(&db, &data_dir)?;

    // Command channel: HTTP handlers ask for "please start the
    // instance I just installed" without holding a direct ref to the
    // !Send supervisor.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<state::SupervisorCmd>();
    // Platform-served caps that launch instances (factory.v1) push
    // through the same command loop as the HTTP handlers.
    supervisor.set_cmd_tx(tx.clone());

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

    // Egress wake-on-dial: a connection routed through a transport grain
    // that isn't running (hibernated, crashed, stopped) starts it rather
    // than failing. Installed here, on the LocalSet every proxy runs on.
    {
        let sup = supervisor.clone();
        darude_platformd_lib::egress::set_transport_waker(std::rc::Rc::new(move |id: String| {
            let sup = sup.clone();
            Box::pin(async move {
                match sup.ensure_running(&id).await {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!(transport = %id, "egress: could not wake transport: {e}");
                        false
                    }
                }
            })
        }));
    }

    // Schedule sweep: fire scheduled triggers as they come due. Sleeps
    // until the next fire_at; the clock half of the trigger system. A
    // Notify lets schedule_trigger inserts (which happen on other
    // threads, via the HTTP handler or the grain-facing Schedule cap)
    // wake the sweep immediately instead of waiting for the next poll.
    {
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        // Bridge the broker's ScheduledTriggerAdded event to the Notify.
        // on_event listeners are Send + Sync; Notify is too.
        let wake_for_listener = wake.clone();
        broker.on_event(move |ev| {
            if matches!(ev, darude_broker::BrokerEvent::ScheduledTriggerAdded { .. }) {
                wake_for_listener.notify_one();
            }
        });
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            sup.schedule_sweep_loop(wake).await;
        });
    }

    // Volume-watch sweep (docs/fs-caps.md): re-arm persisted fs.v1
    // watches, then watch data/volumes/ host-side (inotify poke +
    // signature-poll backstop) and fire changed subtrees through the
    // durable trigger path. inotify gives ~sub-second latency where it
    // works; the 10s backstop covers the gaps (unsupported fs, exhausted
    // watch limit) and keeps the scan cost trivial.
    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            sup.volume_watch_sweep_loop(std::time::Duration::from_secs(10)).await;
        });
    }

    // Audit flush + retention. The broker buffers audit rows in memory;
    // drain them to SQLite in one batched transaction every 250ms (the
    // hot path no longer writes through per call), and prune rows past
    // the retention window hourly.
    {
        let broker = broker.clone();
        tokio::task::spawn_local(async move {
            let flush_every = std::time::Duration::from_millis(250);
            let prune_every = std::time::Duration::from_secs(3600);
            let mut since_prune = std::time::Duration::ZERO;
            loop {
                tokio::time::sleep(flush_every).await;
                if let Err(e) = broker.flush_audit() {
                    tracing::warn!("audit flush: {e}");
                }
                since_prune += flush_every;
                if audit_retention_days > 0 && since_prune >= prune_every {
                    since_prune = std::time::Duration::ZERO;
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    let cutoff = now_ms - audit_retention_days * 24 * 60 * 60 * 1000;
                    match broker.prune_audit_older_than(cutoff) {
                        Ok(n) if n > 0 => tracing::info!("audit retention: pruned {n} rows"),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("audit prune: {e}"),
                    }
                }
            }
        });
    }

    // Pre-update copies of grain data outlive the update for a while so it
    // can be undone; clear them once that window has passed.
    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            loop {
                if let Err(e) = sup.prune_update_snapshots().await {
                    tracing::warn!("prune update snapshots: {e:#}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
            }
        });
    }

    // Flush buffered audit on a clean shutdown so a graceful stop loses
    // nothing (docker stop sends SIGTERM and waits before SIGKILL).
    {
        let broker = broker.clone();
        tokio::task::spawn_local(async move {
            shutdown_signal().await;
            if let Err(e) = broker.flush_audit() {
                tracing::warn!("audit flush on shutdown: {e}");
            }
            std::process::exit(0);
        });
    }

    {
        let sup = supervisor.clone();
        tokio::task::spawn_local(async move {
            // Boot every installed grain in its own task: the command loop
            // below carries every wake (HTTP, shell, wake-on-call), and
            // running it only after the whole serial boot finished left
            // grains late in the order unreachable for a minute or more
            // after a restart. start_all seeds the snapshot first, so each
            // grain is routable (as Stopped) at once and a request to it
            // wakes it immediately; start_instance's single-flight makes
            // the boot's own later start of it a no-op.
            {
                let sup = sup.clone();
                tokio::task::spawn_local(async move {
                    if let Err(e) = sup.start_all().await {
                        tracing::error!("supervisor: start_all: {e}");
                    }
                });
            }
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    state::SupervisorCmd::StartInstance(instance_id) => {
                        // Starts must not be processed inline: a single slow
                        // start (a first-launch image stage runs skopeo+umoci,
                        // minutes for a big archive — or wedged entirely) would
                        // serialize EVERY later wake behind it, and the whole
                        // platform's wake-on-HTTP rides this channel — grains
                        // then "don't wake" with nothing in the log. Spawn each
                        // start; per-instance single-flight is start_instance's
                        // own status machine, so concurrent duplicate starts of
                        // one instance stay safe.
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            match sup.row_by_id(&instance_id).await {
                                Some(row) => {
                                    if let Err(e) = sup.start_current(row).await {
                                        // {e:#} — the full context chain; the
                                        // outermost context alone ("stage image
                                        // rootfs") hides the actual cause
                                        // (missing archive, ENOSPC, …).
                                        tracing::error!(%instance_id, "start_instance: {e:#}");
                                        // Mirror it into the grain log so the
                                        // shell's wake page shows the failure
                                        // instead of "(no log output yet)".
                                        sup.fail_start(&instance_id, &format!("{e:#}"));
                                    }
                                }
                                None => {
                                    tracing::warn!(%instance_id, "supervisor: no such instance");
                                }
                            }
                        });
                    }
                    state::SupervisorCmd::SetUdp { instance_id, slot, grant, respond } => {
                        let _ = respond.send(
                            sup.set_udp(&instance_id, &slot, grant).map_err(|e| e.to_string()),
                        );
                    }
                    state::SupervisorCmd::StopInstance(instance_id) => {
                        sup.stop_instance(&instance_id).await;
                    }
                    state::SupervisorCmd::DeleteInstance { instance_id, respond } => {
                        let r = sup.delete_instance(&instance_id).map_err(|e| e.to_string());
                        let _ = respond.send(r);
                    }
                    state::SupervisorCmd::OfferCap {
                        target,
                        source,
                        interface,
                        slot,
                        label,
                        parent_id,
                        offerer_username,
                        rights,
                        respond,
                    } => {
                        // SessionPool is !Send so the offer has to
                        // run on the LocalSet alongside it.
                        let db = sup.db();
                        let broker = sup.broker();
                        let sessions = sup.sessions();
                        let starter: std::rc::Rc<dyn rpc::InstanceStarter> =
                            std::rc::Rc::new(supervisor::SupervisorStarter { sup: sup.clone() });
                        let result = rpc::offer_cap(
                            rpc::OfferParams {
                                target,
                                source,
                                interface,
                                slot,
                                label,
                                parent_id,
                                offerer_username,
                                rights,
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
                    state::SupervisorCmd::SlotTargetGrant { cap_id, target } => {
                        // Fire-and-forget: the row is the durable
                        // delivery; routing + the slotBound push only
                        // make it land live. Detached so a slow wake
                        // never blocks the command loop.
                        let db = sup.db();
                        let broker = sup.broker();
                        let sessions = sup.sessions();
                        let starter: std::rc::Rc<dyn rpc::InstanceStarter> =
                            std::rc::Rc::new(supervisor::SupervisorStarter { sup: sup.clone() });
                        tokio::task::spawn_local(async move {
                            if let Err(e) = rpc::offer::slot_target_grant(
                                &cap_id, &target, &db, &broker, sessions, starter,
                            )
                            .await
                            {
                                tracing::warn!(target = %target, "slot-target grant: {e}");
                            }
                        });
                    }
                    state::SupervisorCmd::AttachObserver {
                        cap_id,
                        observer_instance,
                        capture,
                        gate,
                        respond,
                    } => {
                        // SessionPool is !Send, so resolving/validating the
                        // observer runs on the LocalSet.
                        let broker = sup.broker();
                        let sessions = sup.sessions();
                        let starter: std::rc::Rc<dyn rpc::InstanceStarter> =
                            std::rc::Rc::new(supervisor::SupervisorStarter { sup: sup.clone() });
                        let result: Result<(), String> = async {
                            // Validate the grain actually exports observer.v1
                            // before minting a token that couldn't restore.
                            let session = sessions
                                .get_or_open_platform(&observer_instance, &starter)
                                .await
                                .map_err(|e| format!("open observer {observer_instance}: {e}"))?;
                            if session.get("observer.v1").is_none() {
                                return Err(format!(
                                    "{observer_instance} does not export observer.v1"
                                ));
                            }
                            // Mint a durable ref chained under the grant, so
                            // severing the grant severs the observation too.
                            let token = broker
                                .mint_sturdy_ref(
                                    &observer_instance,
                                    "observer.v1",
                                    None,
                                    &observer_instance,
                                    Some(&cap_id),
                                )
                                .map_err(|e| e.to_string())?;
                            broker
                                .set_observer_config(&cap_id, &token, capture, gate)
                                .map_err(|e| e.to_string())?;
                            Ok(())
                        }
                        .await;
                        let _ = respond.send(result);
                    }
                    state::SupervisorCmd::EvictSessions { instance_id, revoked_binding } => {
                        // Push the slotRevoked diff FIRST (the send
                        // queues on the registered connection before
                        // eviction touches anything), then evict —
                        // cached sessions ran their factory against
                        // the old rows and must lapse; the next use
                        // re-opens LAZILY over the v2 registration.
                        if let Some((slot, label)) = revoked_binding {
                            sup.sessions().push_slot_revoked(&instance_id, &slot, &label);
                        }
                        sup.sessions().evict_grain(&instance_id);
                    }
                    state::SupervisorCmd::QuiesceInstance { instance_id, respond } => {
                        // Spawned: the quiesce awaits a graceful stop
                        // (seconds), and other commands must keep
                        // flowing while a hold is active.
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let r = sup
                                .begin_maintenance(&instance_id)
                                .await
                                .map_err(|e| e.to_string());
                            let _ = respond.send(r);
                        });
                    }
                    state::SupervisorCmd::ResumeInstance { instance_id, restart } => {
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            sup.end_maintenance(&instance_id);
                            if restart {
                                if let Err(e) = sup.ensure_running(&instance_id).await {
                                    tracing::warn!(%instance_id, "post-maintenance restart: {e}");
                                }
                            }
                        });
                    }
                    state::SupervisorCmd::UpdateInstance { instance_id, release_id, respond } => {
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let r = sup.update_instance(&instance_id, &release_id).await;
                            let _ = respond.send(r.map_err(|e| format!("{e:#}")));
                        });
                    }
                    state::SupervisorCmd::RollbackInstance { instance_id, respond } => {
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let r = sup.rollback_instance(&instance_id).await;
                            let _ = respond.send(r.map_err(|e| format!("{e:#}")));
                        });
                    }
                    state::SupervisorCmd::EnsureRunning { instance_id, respond } => {
                        // Spawn so a slow wake doesn't block the
                        // command loop — concurrent HTTP requests
                        // can each trigger a wake. ensure_running is
                        // idempotent, so racing wakes for the same
                        // instance coalesce on its readiness Notify.
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let r =
                                sup.ensure_running(&instance_id).await.map_err(|e| e.to_string());
                            let _ = respond.send(r);
                        });
                    }
                    state::SupervisorCmd::ListMethods { grain_id, respond } => {
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            // Pure schema work — read the grain's provided
                            // interfaces from the (rehydrated) registry. No
                            // need to open a session: introspecting a
                            // grain's API doesn't require waking it.
                            let r = (|| {
                                let m =
                                    rpc::offer::read_manifest_for_instance(&sup.db(), &grain_id)?;
                                let grain = &m.grain;
                                let provides = grain.exports();
                                rpc::console::list_methods(&provides)
                            })()
                            .map_err(|e: anyhow::Error| e.to_string());
                            let _ = respond.send(r);
                        });
                    }
                    state::SupervisorCmd::InvokeMethod {
                        grain_id,
                        interface,
                        method,
                        params,
                        principal,
                        rights,
                        authority_cap_id,
                        user_id,
                        respond,
                    } => {
                        let sup = sup.clone();
                        tokio::task::spawn_local(async move {
                            let starter: std::rc::Rc<dyn rpc::InstanceStarter> =
                                std::rc::Rc::new(supervisor::SupervisorStarter {
                                    sup: sup.clone(),
                                });
                            let r = rpc::console::invoke_method(
                                &grain_id,
                                &interface,
                                &method,
                                &params,
                                principal,
                                rights,
                                authority_cap_id,
                                &user_id,
                                sup.db(),
                                sup.broker(),
                                sup.sessions(),
                                starter,
                            )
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
        supervisor_tx: Some(tx),
        events: events_bus,
    });

    let addr: SocketAddr = format!("{bind_host}:{port}").parse()?;
    http::serve(app_state, addr).await
}

/// Resolve when the process receives Ctrl-C (SIGINT) or SIGTERM, so we
/// can flush buffered audit before exiting on a graceful stop.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

/// `platformd build-state-template <app-dir>` — build + export each `template:`
/// grain's sealed state for a package, at build time. Spins up a throwaway
/// platformd (broker + supervisor) in a temp data dir, installs the app, boots
/// each template grain once via the real supervisor path to seal its state, and
/// clones the sealed dir into the package at the manifest's `template` path.
async fn build_state_template_cli(args: &[String]) -> Result<()> {
    let app_dir = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("usage: platformd build-state-template <app-dir>"))?;
    let app_dir_abs = std::fs::canonicalize(app_dir)
        .map_err(|e| anyhow::anyhow!("canonicalize {app_dir}: {e}"))?;
    let workspace_root = std::env::var("DARUDE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());

    let data_dir = std::env::temp_dir()
        .join(format!("darude-tmplbuild-{}", &uuid::Uuid::new_v4().to_string()[..8]));
    std::fs::create_dir_all(&data_dir)?;
    let db = Db::open(&data_dir)?;
    let broker = Arc::new(Broker::new(db.clone())?);
    let snapshot = snapshot::SupervisorSnapshot::new();
    let supervisor = Rc::new(supervisor::Supervisor::new(
        db.clone(),
        broker.clone(),
        data_dir.clone(),
        workspace_root.clone(),
        snapshot,
        "http".into(),
        "localhost".into(),
    ));
    supervisor.install_requires_resolver();

    // The whole build runs inside this closure so the temp data dir is
    // removed on EVERY exit path. A `?` that skipped the cleanup leaked
    // the entire tmplbuild dir — including a fully unpacked image rootfs,
    // gigabytes per FAILED build — into /tmp, which is exactly where a
    // host that has been debugging build failures quietly loses its
    // root volume.
    let result = async {
        let pkg = install::install_app(&db, &workspace_root, &app_dir_abs)?;
        let mut built = 0usize;
        // A package IS one grain; build its template when it declares one.
        {
            let grain = pkg.manifest.grain.clone();
            let Some(tmpl_rel) = grain.template.clone() else {
                return Ok::<usize, anyhow::Error>(built);
            };
            tracing::info!(grain = %grain.id, "build-state-template: building…");
            let sealed = state_templates::build_for_grain(&supervisor, &pkg.package_id, &grain.id)
                .await
                .map_err(|e| anyhow::anyhow!("build template for grain `{}`: {e:#}", grain.id))?;
            let dest = app_dir_abs.join(&tmpl_rel);
            let _ = std::fs::remove_dir_all(&dest);
            state_templates::clone_dir(&sealed, &dest)
                .map_err(|e| anyhow::anyhow!("export template to {}: {e:#}", dest.display()))?;
            println!("build-state-template: grain `{}` -> {}", grain.id, dest.display());
            built += 1;
        }
        Ok::<usize, anyhow::Error>(built)
    }
    .await;
    let _ = std::fs::remove_dir_all(&data_dir);
    let built = result?;
    if built == 0 {
        eprintln!(
            "build-state-template: no grains declare `template:` in {}",
            app_dir_abs.display()
        );
    }
    Ok(())
}

/// First-run + ongoing catalog seed. Walks a static list of known
/// app dirs and installs each that isn't already present (keyed
/// by source_url, the `file://<abs>` path install_app stamps on
/// every row). Existing installations are left alone, so this is
/// safe to re-run on every platformd start — new entries added
/// to the SEED_APPS list show up on the next launch without
/// disturbing whatever the admin already had. Pure catalog: no
/// instances created, no grants minted, no platform-owned
/// resources.
fn maybe_seed_defaults(
    db: &Db,
    _broker: &Broker,
    _data_dir: &std::path::Path,
    workspace_root: &std::path::Path,
) -> Result<()> {
    // Apps to surface in the catalog. Order doesn't matter; the
    // shell sorts by name. New apps land here.
    let seeds: &[&str] = &[
        // Agent + building blocks. The agent package bundles
        // these as sub-grains and auto-offers their caps into the
        // chat; installing them standalone too lets advanced
        // users powerbox them into other grains.
        "platformd-rs/crates/apps/llm-openai-provider",
        "platformd-rs/crates/apps/llm-anthropic-provider",
        "platformd-rs/crates/apps/llm-openrouter-provider",
        "platformd-rs/crates/apps/llm-router",
        "platformd-rs/crates/apps/llm-enforcer",
        "platformd-rs/crates/apps/llm-fake",
        "platformd-rs/crates/apps/basic-chat",
        "platformd-rs/crates/apps/whiteboard",
        "platformd-rs/crates/apps/relay",
        "platformd-rs/crates/apps/jot",
        "platformd-rs/crates/apps/drive",
        "platformd-rs/crates/apps/projects",
        "platformd-rs/crates/apps/calendar",
        // Google Bridge — one account with independently delegated Calendar, Drive and Sheets.
        "platformd-rs/crates/apps/google-bridge",
        // cap-echo — hidden test grain exercising the console's
        // cap-param delegation (echo(llm, prompt) calls chat()
        // through the passed cap).
        "platformd-rs/crates/apps/cap-echo",
        // observer-probe — hidden test grain (observer.v1) the audit e2e
        // attaches to a grant to prove the observing-caretaker fire path
        // (docs/audit.md); records each fired Exercise to state/fires.jsonl.
        "platformd-rs/crates/apps/observer-probe",
        "platformd-rs/crates/apps/web-fetch",
        "platformd-rs/crates/apps/web-search",
        "platformd-rs/crates/apps/code-exec",
        // CapsScript — persistent user-editable scripts whose namespace
        // is the grain's stash (docs/capscript.md): share a cap in, its
        // label is a script global, every call an audited crossing.
        "platformd-rs/crates/apps/capscript",
        // Workspace monitor — a read-only process dashboard across every
        // workspace that offers its workspace.v1 cap into the monitor's
        // `workspaces` slot (`many:`).
        "platformd-rs/crates/apps/workspace-monitor",
        // Home Assistant — bridge to a remote HA instance (base URL +
        // token entered via the grain's own UI; LAN targets need an
        // admin private-egress grant, docs/private-egress.md).
        "platformd-rs/crates/apps/ha-bridge",
        // GitHub repo — bridge to ONE github.com repository, serving
        // the same forgejo.v1 cap as the local forge (owner/repo +
        // fine-grained PAT entered via the grain's own UI; egress
        // pinned to api.github.com + github.com).
        "platformd-rs/crates/apps/github-bridge",
        // Music Server — bridge to a remote RMS (Rusty Music Server)
        // (server URL + optional HTTP credentials entered via the
        // grain's own UI; a LAN server needs a `reach: lan` egress cap).
        "platformd-rs/crates/apps/rms-bridge",
        // Static Site — serves a website from a volume shared into its
        // read-only `site` slot (fs.v1, mounted at /srv/site).
        "platformd-rs/crates/apps/static-site",
        // Apache Wave 0.4 grain. Needs apps/wave/fetch.sh on the
        // host before launch.
        "apps/wave",
        // Rustpad — real-time collaborative code editor.
        "apps/rustpad",
        // HedgeDoc — real-time collaborative markdown editor (the
        // maintained CodiMD successor). apps/hedgedoc/fetch.sh builds
        // the upstream tree on the host.
        "apps/hedgedoc",
        // PhotoPrism — photos as a single-process grain (SQLite +
        // bundled CPU tensorflow). apps/photoprism/fetch.sh downloads
        // the upstream prebuilt package on the host. (The immich
        // compose experiment lives on unseeded at
        // platformd-rs/crates/apps/immich.)
        "apps/photoprism",
        // Memos — markdown notes / micro-blog (apps/memos/fetch.sh
        // pulls the upstream binary).
        "apps/memos",
        // Grist — spreadsheet grain. apps/grist/fetch.sh clones
        // and builds grist-core.
        "apps/grist",
        // Miniflux — self-hosted RSS reader; the catalog's egress
        // demo (feed fetches ride the per-grain forward proxy).
        // apps/miniflux/fetch.sh builds the upstream tree on the host.
        "apps/miniflux",
        // Mealie — self-hosted recipe manager + shared shopping lists
        // (the "shared grocery list" grain). apps/mealie/build.sh stages
        // the upstream image on the host; the bridge holds a Bearer token
        // to the one bundled household. Recipe-import-by-URL is a second
        // egress consumer (Mealie's httpx honors the per-grain proxy).
        "apps/mealie",
        // Node-RED — flow-based automation. apps/nodered/fetch.sh
        // stages the upstream runtime on the host.
        "apps/nodered",
        // Outline — team wiki/knowledge base (bundled Postgres + redis
        // inside the grain). apps/outline/fetch.sh builds the upstream
        // tree on the host.
        "apps/outline",
        // SilverBullet — markdown personal knowledge base, one space
        // per grain. apps/silverbullet/fetch.sh pulls the upstream
        // release binary.
        "apps/silverbullet",
        // Forgejo — self-hosted Git forge (Gitea fork).
        // apps/forgejo/fetch.sh builds the upstream binary on the host.
        "apps/forgejo",
        // Workspace — a devcontainer + ttyd terminal UI with our git
        // connection, bundled with a process-monitor sibling grain (a
        // multi-grain package, like `agent`). apps/workspace/build.sh
        // stages the image on the host (pin its digest in the manifest).
        "apps/workspace",
    ];
    let mut added: Vec<String> = Vec::new();
    for rel in seeds {
        let app_dir = workspace_root.join(rel);
        if !app_dir.join("darude.app.yaml").is_file() {
            // Skip rather than fail: in a sparse checkout (or
            // when an app dir hasn't landed yet on the host)
            // the rest of the catalog should still seed.
            tracing::debug!(app = %rel, "seed: no manifest, skipping");
            continue;
        }
        // Match install_app's source_url shape exactly so we can
        // tell whether THIS dir's package is already in the
        // table.
        let abs = match std::fs::canonicalize(&app_dir) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(app = %rel, "seed: canonicalize: {e}");
                continue;
            }
        };
        let source_url = format!("file://{}", abs.display());
        let exists: i64 = db.with(|c| -> Result<i64> {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM app_packages WHERE source_url = ?1",
                rusqlite::params![source_url],
                |r| r.get(0),
            )?)
        })?;
        if exists > 0 {
            continue;
        }
        match install::install_app(db, workspace_root, &app_dir) {
            Ok(_) => added.push((*rel).to_string()),
            Err(e) => tracing::warn!(app = %rel, "seed: install failed: {e}"),
        }
    }
    if !added.is_empty() {
        tracing::info!(added = ?added, "seed: catalog updated");
    }
    Ok(())
}
