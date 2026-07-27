use darude_runtime::now_millis;
use std::sync::Arc;
// Supervisor — owns the lifecycle of app subprocesses. Direct port of
// packages/platformd/src/supervisor.ts (less the inline BootstrapApi
// definition, which moved to rpc/bootstrap.rs in slice 5).
//
// For each installed instance:
//   - prepare the run dir (cap.sock + optional http.sock live here)
//   - start the cap.sock listener BEFORE spawning, so the child
//     never sees an empty socket on first connect
//   - spawn bwrap with the manifest's egress policy
//   - readiness signals: handshake-driven for RPC apps, http.sock
//     appearance for HTTP-only apps (collab-notes, wave)
//
// Lives on the same LocalSet as the rest of the RPC layer.

use anyhow::{anyhow, Context, Result};
use darude_broker::{Broker, Db};
use rusqlite::params;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::egress::EgressPolicy;
use crate::manifest::{
    grain_command, grain_egress, grain_egress_allow, grain_has_http, grain_needs_rpc,
    parse as parse_manifest, GrainConfig, Manifest,
};
use crate::rpc::{InstanceStarter, SessionPool};
use darude_sandbox::{
    build_bwrap_argv, build_oci_config, resolve, resolve_from_host_path, runsc_global_flags,
    OciBind, OciGrainSpec, OciResourceLimits, Packaging, Runtime, SandboxSpec, TrustClass,
};
use std::future::Future;
use std::pin::Pin;

/// Time we give a hibernating grain to handle SIGTERM before
/// escalating to SIGKILL. Grains that trap SIGTERM and flush state
/// finish well within this window; grains that ignore it (or are
/// genuinely wedged) get force-killed and the platform moves on.
const HIBERNATE_GRACE: Duration = Duration::from_secs(10);

/// Idle threshold applied to grains that declare no `hibernate:`
/// policy of their own (override with DARUDE_HIBERNATE_IDLE_SECS).
/// One hour: long enough that an interactively-used grain never
/// notices, short enough that a catalog of per-user grains doesn't
/// hold a small host's RAM overnight.
const DEFAULT_HIBERNATE_IDLE_SECS: u64 = 3600;

/// A boot that dies sooner than this counts as a crash, not a normal
/// stop — the grain never got far enough to be useful.
const CRASH_LOOP_MIN_UPTIME: Duration = Duration::from_secs(15);
/// Consecutive short-lived boots before the backoff engages.
const CRASH_LOOP_THRESHOLD: u32 = 3;
/// How long a crash-looping grain is refused a restart. Long enough to
/// stop the hammering (each cycle can re-stage a multi-GB image), short
/// enough that a fixed grain recovers on the next click.
const CRASH_LOOP_COOLDOWN: Duration = Duration::from_secs(60);

/// How long begin_maintenance waits for a quiesced grain to reach
/// Stopped. Covers the SIGTERM grace plus the hibernation sweep's
/// SIGKILL escalation (sweep interval 10s + HIBERNATE_GRACE) with
/// margin; a grain still alive past this is genuinely wedged and the
/// backup/restore fails rather than packing a live state dir.
const QUIESCE_STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// Loopback port the egress bridge listens on inside a proxied-egress
/// grain's netns; the grain's HTTP(S)_PROXY env vars point here. Each
/// grain has its own netns, so the port never collides across grains.
const EGRESS_PROXY_PORT: u16 = 3128;

#[derive(Debug, Clone)]
pub struct AppInstanceRow {
    pub id: String,
    pub package_id: String,
    pub name: String,
    pub state_path: String,
    pub route_path: String,
    pub status: String,
    pub created_at: i64,
    pub route_host: Option<String>,
    /// Which grain template within the package this instance runs.
    /// Legacy rows backfill to "main" (migration 0010).
    pub grain_id: String,
}

impl AppInstanceRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            package_id: r.get("package_id")?,
            name: r.get("name")?,
            state_path: r.get("state_path")?,
            route_path: r.get("route_path")?,
            status: r.get("status")?,
            created_at: r.get("created_at")?,
            route_host: r.get("route_host")?,
            grain_id: r.get("grain_id")?,
        })
    }
}

pub struct Supervisor {
    db: Db,
    broker: Arc<Broker>,
    /// Per-(grain, principal, rights) connection cache for the
    /// SessionBootstrap link. Held by Rc so caretakers minted by
    /// offer_cap can stash a reference for restart-safe resolution.
    sessions: Rc<SessionPool>,
    data_dir: PathBuf,
    workspace_root: PathBuf,
    /// Public-facing host:port the shell answers on, e.g.
    /// "localhost:7777" or "darude.example.com". Used to construct
    /// the DARUDE_GRAIN_HOST env an instance sees, so apps that
    /// generate self-referential URLs (Wave's reference.conf,
    /// anything with a `public_address` setting) can match what
    /// the browser actually hit.
    public_host: String,
    public_scheme: String,
    state: RefCell<HashMap<String, Rc<InstanceState>>>,
    /// Read-only mirror that lives in axum-land (Send+Sync). The
    /// supervisor pushes here on every transition; HTTP handlers
    /// read from it.
    pub snapshot: crate::snapshot::SupervisorSnapshot,
    /// Instance ids currently running as state-template builds
    /// (state_templates.rs). start_instance consults this to force egress
    /// off and grant a longer readiness budget — the build is an ordinary
    /// boot denied its instance inputs, never a code path of its own, and
    /// the app never learns it is a build (no DARUDE_TEMPLATE_BUILD env).
    template_builds: RefCell<std::collections::HashSet<String>>,
    /// Instance ids quiesced for state-dir maintenance (backup pack /
    /// restore swap). While held the grain stays stopped: start_instance
    /// refuses (fail-fast — the command loop must never block on a
    /// hold) and ensure_running waits for release, so a wake request
    /// arriving mid-backup resumes cleanly after the hold clears
    /// instead of racing the tar.
    maintenance_holds: RefCell<std::collections::HashSet<String>>,
    /// Notified whenever a maintenance hold is released; ensure_running
    /// waiters re-check the hold set on each notification.
    maintenance_released: Notify,
    /// Sender into the main command loop, installed after the channel
    /// exists (set_cmd_tx). Platform-served caps that launch instances
    /// (FactoryImpl) push StartInstance/OfferCap through it — the same
    /// door the HTTP handlers use.
    cmd_tx: RefCell<Option<tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>>>,
    /// Idle threshold (seconds) applied to grains whose manifest
    /// declares no `hibernate:` policy. Hibernation is the platform
    /// default, not an opt-in: wake-on-HTTP and wake-on-call make it
    /// invisible apart from wake latency, so a grain must say
    /// `idle_secs: 0` to stay resident, not the reverse. Seeded from
    /// DARUDE_HIBERNATE_IDLE_SECS (default 1 hour); Cell so tests can
    /// shrink it.
    default_hibernate_idle_secs: std::cell::Cell<u64>,
}

/// What begin_maintenance observed while quiescing — the HTTP layer
/// uses it to decide whether to restart after the pack/swap and
/// whether the packed state was cleanly flushed.
#[derive(Debug, Clone, Copy)]
pub struct QuiesceInfo {
    /// The grain was up (Ready or Starting) when the quiesce began, so
    /// the caller should wake it again after releasing the hold.
    pub was_running: bool,
    /// Whether the quiesce stop ended in a clean exit (the entrypoint
    /// saw SIGTERM and flushed — same signal state-template sealing
    /// requires). None if the grain wasn't running to begin with.
    /// A false here means the packed bytes are a crash-consistent
    /// snapshot, not a clean shutdown.
    pub clean_exit: Option<bool>,
}

/// How to deliver a graceful SIGTERM to a `runsc`-launched grain. Raw
/// `kill(SIGTERM)` to the recorded pid (the `runsc run` monitor) does NOT
/// reach the grain's pid-1 entrypoint: runsc either dies signalled or exits
/// its OCI generic-error code, and the entrypoint's SIGTERM trap / datastore
/// flush never runs — so the grain exits uncleanly and a state-template seal
/// is refused. The OCI `kill` subcommand (`runsc <global-flags> kill <id>
/// SIGTERM`) delivers the signal to pid 1 inside the sandbox, letting the
/// entrypoint trap it, flush, and exit 0 (which `runsc run` then mirrors).
#[derive(Clone)]
pub struct RunscStop {
    pub runsc: String,
    pub global_flags: Vec<String>,
    pub container: String,
}

pub struct InstanceState {
    pub row: AppInstanceRow,
    pub manifest: Manifest,
    /// The specific grain template this instance runs (resolved
    /// from `manifest` by `row.grain_id` at start). All per-grain
    /// config — runtime, provides, hibernate — comes from here.
    pub grain: GrainConfig,
    pub app_dir_rel: String,
    pub run_dir: PathBuf,
    pub http_socket_path: Option<PathBuf>,
    pub egress: bool,
    pub status: RefCell<InstanceStatus>,
    /// Notified on every status transition. UI / readiness waits on this.
    pub status_change: Notify,
    /// Last time this instance saw a cross-grain method routed
    /// through ensure_running. The hibernation sweep uses this to
    /// decide which Ready instances to SIGTERM. Bumped in
    /// ensure_running on every call, fast-path included.
    pub last_seen_at: RefCell<std::time::Instant>,
    /// PID of the most-recent child process. Used by the hibernation
    /// sweep to send SIGTERM. None before first spawn.
    pub pid: RefCell<Option<u32>>,
    /// When the hibernation sweep SIGTERM'd this instance, the
    /// deadline by which we'll escalate to SIGKILL if it hasn't
    /// exited. None when not in a shutdown window. Cleared by the
    /// reap task when the child exits.
    pub kill_deadline: RefCell<Option<std::time::Instant>>,
    /// Count of in-flight cross-grain calls targeting this instance.
    /// SupervisorStarter::note_call_start increments; the returned
    /// CallGuard's Drop decrements. The hibernation sweep skips any
    /// instance with a nonzero count so long-running streams (e.g.
    /// agent_stream) don't get their provider killed mid-call.
    pub active_calls: RefCell<u32>,
    /// Set when the sweep escalated a SIGTERM to SIGKILL. A state-
    /// template build reads this after the stop: a force-killed grain's
    /// datastore is not cleanly shut down, so its state is not sealable.
    pub sigkilled: std::cell::Cell<bool>,
    /// Graceful stops signal the sandbox's *inner* process (bwrap's
    /// direct child — the grain entrypoint, pid 1 in its pidns) rather
    /// than the recorded bwrap pid. bwrap does not forward signals: a
    /// SIGTERM to the monitor just tears the pidns down, SIGKILLing the
    /// grain — its traps/cleanup never run. True for the plain Bwrap
    /// runtime; runsc grains use `runsc_stop` instead, and the remaining
    /// runtimes keep the legacy direct signal. (Cell: the runtime is
    /// resolved after this state is registered.)
    pub signal_inner: std::cell::Cell<bool>,
    /// For `runsc`-launched grains, how to deliver a graceful SIGTERM via the
    /// OCI `kill` subcommand (see `RunscStop`). Set by `build_gvisor_command`;
    /// `None` for every other runtime, which keep the direct-`kill` path.
    pub runsc_stop: RefCell<Option<RunscStop>>,
    /// Exit status from the reap task. A state-template build requires
    /// a successful exit (the entrypoint handled SIGTERM and flushed) —
    /// death by signal means the state was not cleanly shut down.
    pub last_exit: RefCell<Option<std::process::ExitStatus>>,
    /// Consecutive boots that died within CRASH_LOOP_MIN_UPTIME. Drives
    /// the restart backoff in start_instance; any longer-lived boot
    /// resets it to 0.
    pub crash_strikes: std::cell::Cell<u32>,
    /// When the most recent short-lived boot exited (cooldown clock).
    pub last_crash_at: std::cell::Cell<Option<std::time::Instant>>,
    /// Per-grain log sink (data/instances/<id>/log): the child's
    /// stdout/stderr tails plus supervisor lifecycle markers, served
    /// to the shell by /api/instances/:id/log. Opened append at each
    /// start so the file reads as one continuous story across
    /// restarts.
    pub log: Rc<crate::grain_log::GrainLog>,
    /// When this InstanceState was created (the spawn attempt), for
    /// the "ready after N s" marker.
    pub started_at: std::time::Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStatus {
    Stopped,
    Starting,
    Ready,
    Stopping,
}

impl Supervisor {
    pub fn new(
        db: Db,
        broker: Arc<Broker>,
        data_dir: PathBuf,
        workspace_root: PathBuf,
        snapshot: crate::snapshot::SupervisorSnapshot,
        public_scheme: String,
        public_host: String,
    ) -> Self {
        let sessions = Rc::new(SessionPool::with_broker(data_dir.clone(), broker.clone()));
        Self {
            db,
            broker,
            sessions,
            data_dir,
            workspace_root,
            public_scheme,
            public_host,
            state: RefCell::new(HashMap::new()),
            snapshot,
            template_builds: RefCell::new(std::collections::HashSet::new()),
            maintenance_holds: RefCell::new(std::collections::HashSet::new()),
            maintenance_released: Notify::new(),
            cmd_tx: RefCell::new(None),
            default_hibernate_idle_secs: std::cell::Cell::new(
                std::env::var("DARUDE_HIBERNATE_IDLE_SECS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(DEFAULT_HIBERNATE_IDLE_SECS),
            ),
        }
    }

    /// The effective hibernate idle threshold for a grain, in seconds:
    /// the manifest's `hibernate.idle_secs` when declared, else the
    /// platform default. 0 — from either source — means "never
    /// hibernate", the explicit manifest-level opt-out.
    pub fn hibernate_idle_secs(&self, grain: &GrainConfig) -> u64 {
        grain
            .hibernate
            .as_ref()
            .map(|p| p.idle_secs)
            .unwrap_or_else(|| self.default_hibernate_idle_secs.get())
    }

    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    /// Install the command-loop sender (main.rs, right after the
    /// channel is created). Until then platform caps that need the
    /// loop degrade gracefully (spawned instances start on first use
    /// via ensure_running instead of eagerly).
    pub fn set_cmd_tx(&self, tx: tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>) {
        *self.cmd_tx.borrow_mut() = Some(tx);
    }

    pub fn cmd_tx(&self) -> Option<tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>> {
        self.cmd_tx.borrow().clone()
    }

    /// Mark / unmark an instance id as a state-template build (see the
    /// `template_builds` field). Called only by state_templates.rs.
    pub fn register_template_build(&self, instance_id: &str) {
        self.template_builds.borrow_mut().insert(instance_id.to_string());
    }

    pub fn unregister_template_build(&self, instance_id: &str) {
        self.template_builds.borrow_mut().remove(instance_id);
    }

    pub fn maintenance_held(&self, instance_id: &str) -> bool {
        self.maintenance_holds.borrow().contains(instance_id)
    }

    /// Quiesce a grain for state-dir maintenance (backup pack / restore
    /// swap): take the maintenance hold, then stop the grain through the
    /// graceful hibernation path and await Stopped. On success the hold
    /// is left in place — the caller packs/swaps the state dir and then
    /// releases via end_maintenance. On failure the hold is released
    /// here. One hold per instance: a concurrent backup/restore of the
    /// same grain fails fast rather than queueing.
    pub async fn begin_maintenance(&self, instance_id: &str) -> Result<QuiesceInfo> {
        if !self.maintenance_holds.borrow_mut().insert(instance_id.to_string()) {
            return Err(anyhow!(
                "a backup/restore is already in progress for {instance_id}"
            ));
        }
        match self.quiesce_stopped(instance_id).await {
            Ok(info) => Ok(info),
            Err(e) => {
                self.end_maintenance(instance_id);
                Err(e)
            }
        }
    }

    /// Release a maintenance hold and wake any ensure_running callers
    /// parked on it.
    pub fn end_maintenance(&self, instance_id: &str) {
        self.maintenance_holds.borrow_mut().remove(instance_id);
        self.maintenance_released.notify_waiters();
    }

    /// The stop half of begin_maintenance, factored out so the hold
    /// can be released on any error path.
    async fn quiesce_stopped(&self, instance_id: &str) -> Result<QuiesceInfo> {
        // Never started this boot (hibernated across a platformd
        // restart, or never launched): no process, state dir already
        // quiescent. The hold alone is enough.
        if self.status(instance_id).is_none() {
            return Ok(QuiesceInfo { was_running: false, clean_exit: None });
        }
        let was_running = matches!(
            self.status(instance_id),
            Some(InstanceStatus::Ready | InstanceStatus::Starting)
        );
        // Mid-start: let the boot reach Ready (or die) before stopping.
        // stop_instance on a Starting instance with no pid yet would
        // flip it to Stopped while the spawn continues underneath, and
        // the tar would race the grain's first writes.
        if matches!(self.status(instance_id), Some(InstanceStatus::Starting)) {
            self.await_status(instance_id, QUIESCE_STOP_TIMEOUT, |s| {
                matches!(s, InstanceStatus::Ready | InstanceStatus::Stopped)
            })
            .await;
        }
        self.stop_instance(instance_id).await;
        let stopped = self
            .await_status(instance_id, QUIESCE_STOP_TIMEOUT, |s| {
                matches!(s, InstanceStatus::Stopped)
            })
            .await;
        if !stopped {
            return Err(anyhow!(
                "instance {instance_id} did not stop within {QUIESCE_STOP_TIMEOUT:?}"
            ));
        }
        let clean_exit = if was_running {
            Some(!self.was_sigkilled(instance_id) && self.last_exit_success(instance_id) == Some(true))
        } else {
            None
        };
        Ok(QuiesceInfo { was_running, clean_exit })
    }

    /// Await a status condition on an instance, bounded by `timeout`.
    /// Returns whether the predicate was satisfied. Used by the
    /// state-template build to wait for Ready and then Stopped.
    pub async fn await_status(
        &self,
        instance_id: &str,
        timeout: Duration,
        pred: impl Fn(InstanceStatus) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let Some(s) = self.state.borrow().get(instance_id).cloned() else {
                return false;
            };
            if pred(*s.status.borrow()) {
                return true;
            }
            let notified = s.status_change.notified();
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }

    /// Current status of an instance, or None if it isn't in the map.
    /// Used by the state-template build to tell Ready from Stopped after
    /// a combined await (Ready-or-Stopped fails fast on an early exit).
    pub fn status(&self, instance_id: &str) -> Option<InstanceStatus> {
        self.state
            .borrow()
            .get(instance_id)
            .map(|s| *s.status.borrow())
    }

    /// Whether the sweep had to SIGKILL this instance (SIGTERM ignored).
    pub fn was_sigkilled(&self, instance_id: &str) -> bool {
        self.state
            .borrow()
            .get(instance_id)
            .map(|s| s.sigkilled.get())
            .unwrap_or(false)
    }

    /// Whether the instance's last child exit was a clean success
    /// (exit 0 — the entrypoint handled SIGTERM and flushed). None if
    /// unknown / never exited. State-template builds require Some(true).
    pub fn last_exit_success(&self, instance_id: &str) -> Option<bool> {
        self.state
            .borrow()
            .get(instance_id)
            .and_then(|s| s.last_exit.borrow().map(|e| e.success()))
    }

    /// Drop a (stopped) instance from the in-memory map + the read
    /// snapshot. Used by the state-template build to retire its
    /// synthetic instance — there is no DB row to tombstone.
    pub fn discard_instance_state(&self, instance_id: &str) {
        self.sessions.evict_grain(instance_id);
        self.state.borrow_mut().remove(instance_id);
        self.snapshot.remove(instance_id);
    }

    pub fn db(&self) -> Db {
        self.db.clone()
    }
    pub fn broker(&self) -> Arc<Broker> {
        self.broker.clone()
    }
    pub fn sessions(&self) -> Rc<SessionPool> {
        self.sessions.clone()
    }
    /// An `InstanceStarter` backed by this supervisor — wakes a hibernated
    /// grain via `ensure_running`. The fire/restore paths take one of these;
    /// exposed so an out-of-crate integration test can drive a real
    /// restore-to-a-grain delivery.
    pub fn starter(self: &Rc<Self>) -> Rc<dyn InstanceStarter> {
        Rc::new(SupervisorStarter { sup: self.clone() })
    }

    /// Install the SupervisorRequiresResolver on the SessionPool.
    /// Called once at startup, after the supervisor is wrapped in
    /// `Rc` (the resolver needs `Rc<Self>`).
    pub fn install_requires_resolver(self: &Rc<Self>) {
        self.sessions
            .set_requires_resolver(Rc::new(SupervisorRequiresResolver {
                sup: self.clone(),
            }));
        self.sessions
            .set_restored_resolver(Rc::new(SupervisorRestoredResolver {
                sup: self.clone(),
            }));
        // Platform-channel rights: the grain's full owner vocabulary,
        // so rights-gated factories construct their complete surface.
        let sup = self.clone();
        self.sessions.set_platform_rights(Rc::new(move |grain_id: &str| {
            sup.state
                .borrow()
                .get(grain_id)
                .and_then(|s| {
                    s.manifest
                        .grain(&s.row.grain_id)
                        .map(crate::manifest::grain_owner_roles)
                })
                .unwrap_or_default()
        }));
    }

    /// Open the grain's platform channel and validate its exports
    /// against the manifest: every declared export (`api:` + hooks)
    /// must be present, or the grain is not ready. Extra exports are
    /// tolerated (warned) — the contract is "declared ⊆ exported".
    pub async fn open_platform_channel(self: &Rc<Self>, instance_id: &str) -> Result<()> {
        let starter: Rc<dyn InstanceStarter> = Rc::new(SupervisorStarter { sup: self.clone() });
        let entry = self
            .sessions
            .get_or_open_platform_assume_running(instance_id, &starter)
            .await?;
        let declared: Vec<String> = self
            .state
            .borrow()
            .get(instance_id)
            .and_then(|s| s.manifest.grain(&s.row.grain_id).map(|g| g.exports()))
            .unwrap_or_default();
        for want in &declared {
            if entry.get(want).is_none() {
                anyhow::bail!(
                    "grain {instance_id} declares `{want}` (manifest api/hooks) but its                      platform handshake did not export it — declared and exported                      surfaces must match"
                );
            }
        }
        let extras: Vec<&str> = entry
            .interface_names()
            .filter(|n| !declared.iter().any(|d| d == n))
            .collect();
        if !extras.is_empty() {
            tracing::warn!(
                instance = %instance_id, ?extras,
                "platform handshake exported interfaces the manifest doesn't declare"
            );
        }
        Ok(())
    }

    fn push_snapshot(&self, instance_id: &str) {
        // State-template builds boot a synthetic, throwaway instance
        // (state_templates.rs) that is stopped and discarded once the
        // template is sealed. It must never surface in /api/instances —
        // otherwise the shell flashes a "state-template build (...)" row
        // that appears, vanishes on discard, then reappears as the real
        // grain. The supervisor's own state machine works off the
        // in-memory `state` map, not the snapshot, so skipping the
        // upsert here is invisible to the build itself.
        if self.template_builds.borrow().contains(instance_id) {
            return;
        }
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            // The http-route rights gate (HttpRoute::require), flattened so
            // the proxy's per-request check reads the snapshot, not the DB.
            let http_require: Vec<String> = s
                .manifest
                .grain(&s.row.grain_id)
                .or_else(|| Some(s.manifest.primary_grain()))
                .map(|g| {
                    g.routes
                        .iter()
                        .filter(|r| r.kind == "http")
                        .flat_map(|r| r.require.iter().cloned())
                        .collect()
                })
                .unwrap_or_default();
            self.snapshot.upsert(crate::snapshot::SnapshotEntry {
                instance_id: s.row.id.clone(),
                app_id: s.manifest.id.clone(),
                name: s.row.name.clone(),
                status: *s.status.borrow(),
                route_host: s.row.route_host.clone(),
                http_socket: s.http_socket_path.clone(),
                owner_id: None, // filled in elsewhere from instance_owners
                http_require,
                service_worker: s.grain.service_worker.clone(),
            });
        }
    }

    pub async fn row_by_id(&self, instance_id: &str) -> Option<AppInstanceRow> {
        self.db.with(|c| {
            c.query_row(
                "SELECT * FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                params![instance_id],
                AppInstanceRow::from_row,
            )
            .ok()
        })
    }

    pub fn http_socket(&self, instance_id: &str) -> Option<PathBuf> {
        self.state
            .borrow()
            .get(instance_id)
            .and_then(|s| s.http_socket_path.clone())
    }

    pub fn route_host(&self, instance_id: &str) -> Option<String> {
        self.state
            .borrow()
            .get(instance_id)
            .and_then(|s| s.row.route_host.clone())
    }

    pub fn route_host_to_instance(&self, host: &str) -> Option<String> {
        for (id, s) in self.state.borrow().iter() {
            if s.row.route_host.as_deref() == Some(host) {
                return Some(id.clone());
            }
        }
        None
    }

    /// Boot every installed instance, providers first.
    pub async fn start_all(self: &Rc<Self>) -> Result<()> {
        let rows: Vec<AppInstanceRow> = self.db.with(|c| -> Result<Vec<AppInstanceRow>> {
            let mut stmt = c.prepare(
                "SELECT * FROM app_instances WHERE deleted_at IS NULL ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map([], AppInstanceRow::from_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })?;
        let ordered = topological_order(&self.db, &rows)?;
        for row in ordered {
            if let Err(e) = self.start_instance(row.clone()).await {
                tracing::error!(
                    instance = %row.name,
                    "supervisor: failed to start: {e:#}"
                );
                self.fail_start(&row.id, &format!("{e:#}"));
            }
        }
        Ok(())
    }

    pub async fn start_instance(self: &Rc<Self>, row: AppInstanceRow) -> Result<()> {
        // Fail fast, never block: the command loop runs StartInstance
        // inline, and the Resume command that releases a hold flows
        // through that same loop — waiting here would deadlock it.
        // Wake-on-call paths that can afford to wait go through
        // ensure_running, which parks on the hold instead.
        if self.maintenance_held(&row.id) {
            return Err(anyhow!(
                "instance {} is quiesced for backup/restore; try again when it finishes",
                row.id
            ));
        }
        if let Some(existing) = self.state.borrow().get(&row.id) {
            match *existing.status.borrow() {
                InstanceStatus::Ready | InstanceStatus::Starting => return Ok(()),
                _ => {}
            }
            // Crash-loop backoff. A grain that dies seconds into every boot
            // (workspace: ttyd exits, and ttyd IS the foreground process)
            // would otherwise be restarted instantly and forever — the
            // shell's wake page re-requests it the moment the reap marks it
            // Stopped, so each cycle re-runs skopeo/umoci on a ~1GB image.
            // After CRASH_LOOP_THRESHOLD consecutive short-lived boots,
            // refuse to start until the cooldown elapses; a boot that
            // survives longer than CRASH_LOOP_MIN_UPTIME clears the count
            // (see mark_short_boot in the reap task).
            let strikes = existing.crash_strikes.get();
            if strikes >= CRASH_LOOP_THRESHOLD {
                if let Some(since) = existing.last_crash_at.get().map(|t| t.elapsed()) {
                    if since < CRASH_LOOP_COOLDOWN {
                        let wait = CRASH_LOOP_COOLDOWN - since;
                        return Err(anyhow!(
                            "instance {} is crash-looping ({strikes} short-lived boots); \
                             cooling down for another {}s — see the grain log for the cause",
                            row.id,
                            wait.as_secs() + 1
                        ));
                    }
                    // Cooldown served: allow one probe boot.
                    existing.crash_strikes.set(0);
                }
            }
        }

        let manifest = self.load_manifest(&row)?;
        // Resolve which grain template this instance runs.
        let grain = manifest
            .grain(&row.grain_id)
            .ok_or_else(|| {
                anyhow!(
                    "instance {} references grain `{}` not in package manifest {}",
                    row.id,
                    row.grain_id,
                    manifest.id
                )
            })?
            .clone();
        let app_dir_rel = self.locate_app_dir(&row)?;
        let run_dir = self.data_dir.join("instances").join(&row.id).join("run");
        std::fs::create_dir_all(&run_dir)?;
        let http_socket_path = if grain_has_http(&grain) {
            Some(run_dir.join("http.sock"))
        } else {
            None
        };
        if let Some(p) = &http_socket_path {
            let _ = std::fs::remove_file(p);
        }
        // State-template builds are ordinary boots denied their instance
        // inputs (docs/grain-templates.md): egress is forced off (and the
        // synthetic build id has no grant rows, so requires resolve to
        // nothing) — the build can only do package-generic init.
        let is_template_build = self.template_builds.borrow().contains(&row.id);
        let egress = grain_egress(&grain) && !is_template_build;
        // The per-grain egress UDS: bound on the host by the forward
        // proxy (below), bind-mounted into the grain's run dir, reached
        // from inside the netns via the injected egress bridge.
        let egress_sock = run_dir.join("egress.sock");
        let _ = std::fs::remove_file(&egress_sock);
        // Clear any stale session.sock from a previous boot of this instance
        // id. The grain removes-and-rebinds it itself on start (serve_sessions),
        // but if the launch fails *before* the grain runs — e.g. a stale runsc
        // container refuses to start — a leftover socket would make the
        // readiness sweep below falsely mark the dead grain "ready", and the
        // next caretaker resolve would dial a socket with nothing behind it
        // ("open session for grain … failed"). Clearing it keeps readiness honest.
        let _ = std::fs::remove_file(run_dir.join("session.sock"));

        let state = Rc::new(InstanceState {
            row: row.clone(),
            manifest: manifest.clone(),
            grain: grain.clone(),
            app_dir_rel: app_dir_rel.clone(),
            run_dir: run_dir.clone(),
            http_socket_path: http_socket_path.clone(),
            egress,
            status: RefCell::new(InstanceStatus::Starting),
            status_change: Notify::new(),
            last_seen_at: RefCell::new(std::time::Instant::now()),
            pid: RefCell::new(None),
            kill_deadline: RefCell::new(None),
            active_calls: RefCell::new(0),
            sigkilled: std::cell::Cell::new(false),
            // Resolved after the runtime is picked (below); plain-bwrap
            // grains get inner-process signalling for graceful stops.
            signal_inner: std::cell::Cell::new(false),
            runsc_stop: RefCell::new(None),
            last_exit: RefCell::new(None),
            crash_strikes: std::cell::Cell::new(0),
            last_crash_at: std::cell::Cell::new(None),
            log: Rc::new(crate::grain_log::GrainLog::open(
                &self.data_dir.join("instances").join(&row.id),
                self.snapshot.bus().cloned().map(|b| (b, row.id.clone())),
            )),
            started_at: std::time::Instant::now(),
        });
        self.state.borrow_mut().insert(row.id.clone(), state.clone());
        self.push_snapshot(&row.id);

        // 1. env + argv.
        // Compose grains run their container engine (rootless podman)
        // inside the sandbox; that needs a range-mapped userns, which a
        // nested bwrap userns can't provide. So we spawn them as
        // `podman unshare -- bwrap …` (podman owns the userns; bwrap
        // still does mount/pid confinement) — see the spawn below.
        let is_compose = matches!(grain.runtime, crate::manifest::RuntimeSpec::Compose { .. });
        let is_image = matches!(grain.runtime, crate::manifest::RuntimeSpec::Image { .. });
        // Egress shape — two cases, no compose carve-out:
        //   - no egress      → empty netns, no proxy
        //   - egress         → empty netns; the grain reaches the network
        //     ONLY through the per-grain forward proxy on its
        //     bind-mounted UDS.
        // Compose grains take the same proxied path as everything else:
        // rootless podman runs INSIDE the grain's empty netns (slirp4netns
        // does container networking in userspace against that netns, so
        // container traffic has no route out either), the egress bridge
        // listens on the grain-netns loopback as usual, and containers
        // reach it through slirp's gateway with allow_host_loopback=true
        // (the compose-runner pins that in containers.conf and exports
        // the container-visible proxy address for compose-file
        // interpolation). Same allowlist, same SSRF filter, same audit
        // stream as any process grain.
        let proxied_egress = egress;
        let unshare_net = true;

        // Isolation = (trust class × packaging) → concrete runtime
        // (docs/isolation-tiers.md). The admin owns the *trust class* (default
        // gVisor; HostKernel by digest-keyed grant); the author owns the
        // *packaging* (binary/image = single container, compose = multi); the
        // platform combines them here. Nothing an app author controls picks
        // the class, and nothing the admin controls picks the packaging.
        //
        // Rollout gate — flipped: the default trust class is Gvisor,
        // governed by the digest-keyed grant whitelist. Only an explicit
        // DARUDE_DEFAULT_ISOLATION=bwrap|hostkernel opts the platform back
        // into the legacy everything-host-kernel behavior (dev fast path,
        // hosts where runsc can't run).
        let packaging = if is_compose {
            Packaging::Compose
        } else if is_image {
            // A `runtime: image` grain ships its own OCI image as the rootfs;
            // it routes to the same direct-bundle runtime as Binary (Runsc
            // under gVisor), never the compose path.
            Packaging::Image
        } else {
            // A `command` grain is a single host binary staged into a minimal
            // rootfs over the bound host `/usr`.
            Packaging::Binary
        };
        let class = if darude_sandbox::gvisor_default(
            std::env::var("DARUDE_DEFAULT_ISOLATION").ok().as_deref(),
        ) {
            let digest = self.broker.content_digest_for_package(&row.package_id)?;
            let granted = self.broker.privileged_tier_for_digest(digest.as_deref())?;
            TrustClass::from_grant(granted.as_deref())
        } else {
            // Legacy opt-out: every grain runs host-kernel (bwrap / podman).
            TrustClass::HostKernel
        };
        let runtime = resolve(class, packaging);
        state.signal_inner.set(matches!(runtime, Runtime::Bwrap));
        // Compose grains bind state/run at their real host paths (see the
        // sandbox builder) so podman's recorded paths are consistent
        // across the podman-unshare/bwrap boundary, and podman rejects
        // relative storage/runtime paths — so resolve them to absolute
        // (DARUDE_DATA_DIR is often relative). Process grains keep the
        // originals + the /darude/* convention.
        let absolutize = |p: &std::path::Path| -> PathBuf {
            std::fs::canonicalize(p).unwrap_or_else(|_| {
                std::env::current_dir()
                    .map(|c| c.join(p))
                    .unwrap_or_else(|_| p.to_path_buf())
            })
        };
        let state_dir_spec = if is_compose {
            absolutize(std::path::Path::new(&row.state_path))
        } else {
            PathBuf::from(&row.state_path)
        };
        let run_dir_spec = if is_compose { absolutize(&run_dir) } else { run_dir.clone() };
        let (state_base, run_base) = if is_compose {
            (
                state_dir_spec.to_string_lossy().into_owned(),
                run_dir_spec.to_string_lossy().into_owned(),
            )
        } else {
            ("/darude/state".to_string(), "/darude/run".to_string())
        };
        let mut env: Vec<(String, String)> = vec![
            // Per-session inbound listener. The grain creates this
            // listener and
            // platformd dials per-session for inbound calls. Set
            // unconditionally so grains can opt in without supervisor
            // knowing whether they will.
            ("DARUDE_SESSION_SOCKET".into(), format!("{run_base}/session.sock")),
            ("DARUDE_STATE_DIR".into(), state_base.clone()),
            ("DARUDE_INSTANCE_ID".into(), row.id.clone()),
        ];
        if is_compose {
            // Compose grains bind state at its real host path, so the
            // /darude/state default bwrap sets for HOME would point at a
            // dir that doesn't exist inside the sandbox; podman lstats
            // HOME ("cannot resolve /darude/state: no such file") and
            // dies. Pin HOME + a runtime dir at the real bind paths.
            env.push(("HOME".into(), state_base.clone()));
            env.push(("XDG_RUNTIME_DIR".into(), run_base.clone()));
        }
        if http_socket_path.is_some() {
            env.push(("DARUDE_HTTP_SOCKET".into(), format!("{run_base}/http.sock")));
        }
        // Inject the grain's public-facing host so apps can match
        // their self-referential URLs to what the browser will see.
        // Wave reads this in start.sh to rewrite reference.conf's
        // http_frontend_public_address; without it Wave's
        // server.config fallback is "localhost:9898" (its internal
        // Jetty bind) and the browser ends up trying to fetch from
        // the wrong host.
        if let Some(host) = &row.route_host {
            let grain_host = format!("{}.{}", host, self.public_host);
            env.push(("DARUDE_GRAIN_HOST".into(), grain_host.clone()));
            env.push((
                "DARUDE_GRAIN_URL".into(),
                format!("{}://{grain_host}", self.public_scheme),
            ));
        }
        // Owner identity deliberately does NOT reach the grain's
        // environment. Grains are owner-agnostic: per-request identity
        // arrives as proxy headers, per-session identity as the
        // handshake Principal, and rights come from the grant. The
        // owner is a control-plane fact (instance_owners) the platform
        // uses (grain lists, open_owner_session) — never the app.

        // No DARUDE_TEMPLATE_BUILD env: a template build is an ordinary
        // boot (docs/grain-templates.md). The platform still
        // withholds the build's instance inputs — egress is forced off
        // above and the synthetic id has no grant rows — but the app runs
        // ONE flow and never branches on "am I a build?". `is_template_build`
        // stays a platform-only fact (egress off, longer readiness budget).

        // Proxied-egress grains: point standard proxy env vars at the
        // in-netns bridge listener (127.0.0.1:<EGRESS_PROXY_PORT>).
        // reqwest, the OpenAI/Anthropic SDKs, curl, etc. all honor these.
        // The grain does no DNS of its own — the proxy resolves — so
        // there's nothing to leak by a name→IP mismatch.
        if proxied_egress {
            let proxy = format!("http://127.0.0.1:{EGRESS_PROXY_PORT}");
            for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "ALL_PROXY", "all_proxy"] {
                env.push((k.to_string(), proxy.clone()));
            }
            // Loopback never leaves the grain's netns, and grains do run
            // loopback services proxy-honoring clients must reach
            // directly — the workspace's git shim (git clones from
            // 127.0.0.1:9419) and ttyd. Without this, git/curl route
            // those through the egress proxy, whose SSRF guard refuses
            // loopback targets (403).
            for k in ["NO_PROXY", "no_proxy"] {
                env.push((k.to_string(), "localhost,127.0.0.1,::1".to_string()));
            }
        }

        // Substitute {{workspace}} → real workspace path in the
        // manifest's command. The Rust apps' manifests use this
        // placeholder so the manifest is checked in without an
        // absolute host path baked in.
        let workspace_str = self.workspace_root.to_string_lossy().into_owned();
        let raw_command = grain_command(&grain);
        let mut command: Vec<String> = raw_command
            .into_iter()
            .map(|s| s.replace("{{workspace}}", &workspace_str))
            .collect();

        // Proxied-egress grains are launched under the egress bridge:
        // `darude-egress-bridge --listen 127.0.0.1:PORT --uds … -- <cmd>`.
        // The bridge becomes the sandbox entrypoint; the sandbox builder
        // binds its host path into /darude/bin. The inner grain command
        // is rewritten to reference the workspace under its in-sandbox
        // mount (/darude/workspace) since the builder only binds argv[0].
        // The grain runs under `darude-egress-bridge` (as PID 1) when it needs
        // proxied egress and/or platform-supplied HTTP ingress. Egress applies
        // to any grain with egress (compose included — the bridge sits
        // in the grain netns; containers reach it via slirp's
        // host-loopback gateway). Ingress applies to image
        // grains with http routes: a foreign app serves HTTP on a TCP port
        // instead of binding $DARUDE_HTTP_SOCKET, so the bridge binds the
        // socket and forwards to the app's port. (Binary/native grains bind
        // http.sock themselves, so they never need the ingress side.)
        // Ingress bridging is for a *foreign* app that serves HTTP on a TCP
        // port (declared via `runtime.port`) rather than binding
        // `$DARUDE_HTTP_SOCKET` itself. A native darude grain imaged for
        // packaging still binds http.sock on its own (it speaks the grain ABI),
        // so it declares no port and is NOT bridged — only the socket env is
        // injected, as for any http grain.
        let image_ingress = is_image && grain.runtime.image_port().is_some();
        if proxied_egress || image_ingress {
            // One static (musl) bridge for every grain. A static binary runs
            // over the bound host /usr (binary/bwrap grains) and inside a
            // foreign image rootfs alike, so packaging no longer selects a
            // bridge — there's a single artifact, built by
            // scripts/build-egress-bridge-static.sh.
            let bridge_host = std::env::var("DARUDE_EGRESS_BRIDGE_STATIC").unwrap_or_else(|_| {
                format!(
                    "{workspace_str}/platformd-rs/target/\
                     x86_64-unknown-linux-musl/release/darude-egress-bridge"
                )
            });
            if !std::path::Path::new(&bridge_host).exists() {
                return Err(anyhow!(
                    "instance {}: grain bridge not found at {bridge_host} — build it with \
                     scripts/build-egress-bridge-static.sh (or set DARUDE_EGRESS_BRIDGE_STATIC)",
                    row.id
                ));
            }
            let inner: Vec<String> = command
                .into_iter()
                .map(|c| match c.strip_prefix(&workspace_str) {
                    Some(rest) => format!("/darude/workspace{rest}"),
                    None => c,
                })
                .collect();
            let mut wrapped = vec![bridge_host];
            if proxied_egress {
                wrapped.extend([
                    "--listen".to_string(),
                    format!("127.0.0.1:{EGRESS_PROXY_PORT}"),
                    "--uds".to_string(),
                    format!("{run_base}/egress.sock"),
                ]);
            }
            if image_ingress {
                let port = grain.runtime.image_port().expect("checked above");
                wrapped.extend([
                    "--http-sock".to_string(),
                    format!("{run_base}/http.sock"),
                    "--http-to".to_string(),
                    format!("127.0.0.1:{port}"),
                ]);
            }
            wrapped.push("--".to_string());
            wrapped.extend(inner);
            command = wrapped;
        }

        // Start the per-grain forward proxy before the grain comes up.
        // Bind the UDS synchronously (so the bridge never races a
        // not-yet-bound socket), then hand the listener to the proxy task.
        if proxied_egress {
            match tokio::net::UnixListener::bind(&egress_sock) {
                Ok(listener) => {
                    crate::egress::start(
                        listener,
                        Arc::new(EgressPolicy::new(grain_egress_allow(&grain))),
                        self.broker.clone(),
                        row.id.clone(),
                    );
                }
                Err(e) => {
                    return Err(anyhow!(
                        "instance {}: failed to bind egress proxy socket {}: {e}",
                        row.id,
                        egress_sock.display()
                    ));
                }
            }
        }

        tracing::info!(
            instance = %manifest.id,
            id = %&row.id[..8],
            egress,
            ?runtime,
            "supervisor: starting"
        );

        // Launcher per concrete runtime. Runsc is the default
        // single-container tier; Bwrap (host-kernel binary), Crun
        // (host-kernel image), and PodmanCrun (host-kernel compose) run
        // digest-granted packages (or everything, under the legacy
        // DARUDE_DEFAULT_ISOLATION=bwrap opt-out). PodmanRunsc (compose
        // under gVisor) is a valid cell of the resolver but not yet wired —
        // refuse loudly rather than run wrong.
        let build_bwrap = |compose: bool| -> Result<Vec<String>> {
            build_bwrap_argv(&SandboxSpec {
                command: command.clone(),
                workspace_root: self.workspace_root.clone(),
                app_dir: app_dir_rel.clone(),
                state_dir: state_dir_spec.clone(),
                run_dir: run_dir_spec.clone(),
                egress,
                unshare_net,
                env: env.clone(),
                extra_readonly_binds: grain.runtime.binds().iter().map(PathBuf::from).collect(),
                compose,
            })
            .map_err(Into::into)
        };
        // A local image archive (runtime.archive) resolved under the app dir —
        // the egress-free source for stage_image_rootfs.
        let image_archive_abs = grain
            .runtime
            .image_archive()
            .map(|rel| self.workspace_root.join(&app_dir_rel).join(rel));
        let mut cmd = match runtime {
            // gVisor, single container — staged binary rootfs (over host /usr)
            // or an unpacked image rootfs, then runsc.
            Runtime::Runsc => self.build_gvisor_command(
                &row,
                &command,
                &env,
                &run_dir_spec,
                &state_dir_spec,
                &app_dir_rel,
                &grain.runtime.binds().iter().map(PathBuf::from).collect::<Vec<_>>(),
                proxied_egress || image_ingress,
                grain.runtime.image(),
                image_archive_abs.as_deref(),
                &grain.caps,
            ).await?,
            // Host-kernel single binary: exec bwrap directly; it --clearenv's,
            // so the supervisor's host env doesn't reach the grain.
            Runtime::Bwrap => {
                let mut c = tokio::process::Command::new("bwrap");
                c.args(&build_bwrap(false)?);
                c
            }
            // Host-kernel compose: wrap in `podman unshare` so podman owns a
            // range-mapped rootless userns (the nested bwrap still does
            // mount/pid confinement). bwrap doesn't --clearenv in that mode —
            // the inner podman must inherit podman-unshare's rootless markers
            // — so we clear the env here and hand the wrapper only what it
            // needs (HOME, PATH to find bwrap/podman, a runtime dir). The
            // grain's own vars are pinned by bwrap --setenv.
            Runtime::PodmanCrun => {
                let mut c = tokio::process::Command::new("podman");
                c.arg("unshare").arg("--").arg("bwrap").args(&build_bwrap(true)?);
                c.env_clear()
                    .env("HOME", &state_base)
                    .env("PATH", "/usr/bin:/bin")
                    .env("XDG_RUNTIME_DIR", &run_base);
                c
            }
            // Host-kernel single image — crun on an OCI bundle (the (HostKernel,
            // Image) cell). Same image ABI as the gVisor path; the difference is
            // the runtime (crun, real kernel) and that the rootfs is a writable
            // per-instance clone rather than a gVisor overlay over the cache.
            Runtime::Crun => self.build_crun_command(
                &row,
                &command,
                &env,
                &run_dir_spec,
                &state_dir_spec,
                &grain.runtime.binds().iter().map(PathBuf::from).collect::<Vec<_>>(),
                proxied_egress || image_ingress,
                grain.runtime.image(),
                image_archive_abs.as_deref(),
                &grain.caps,
            ).await?,
            Runtime::PodmanRunsc => {
                return Err(anyhow!(
                    "instance {}: compose under gVisor (podman --runtime=runsc) is not yet wired",
                    row.id
                ));
            }
        };
        let spawn_what = match runtime {
            Runtime::Runsc => "spawn runsc",
            Runtime::Crun => "spawn crun",
            Runtime::PodmanCrun => "spawn podman unshare",
            Runtime::Bwrap => "spawn bwrap",
            Runtime::PodmanRunsc => unreachable!("refused above"),
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| spawn_what)?;
        // Record the pid so the hibernation sweep can SIGTERM it.
        *state.pid.borrow_mut() = child.id();
        state.log.marker(&format!(
            "starting ({}, pid {})",
            spawn_what.trim_start_matches("spawn "),
            child.id().map_or_else(|| "?".into(), |p| p.to_string()),
        ));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Some(s) = stdout {
            tail_lines(s, state.log.clone(), "out", format!("[{}]", manifest.id));
        }
        if let Some(s) = stderr {
            tail_lines(s, state.log.clone(), "err", format!("[{}]", manifest.id));
        }

        // 3. readiness — grain-authoritative (docs/grain-templates.md).
        //    A grain is ready once *every* surface it declares is up:
        //    - RPC grains: session.sock appears. That is the grain's
        //      handshake listener, which it binds LAST, after first-boot
        //      provisioning — so "ready" means "provisioned."
        //    - HTTP grains: http.sock appears. For image grains the ingress
        //      bridge binds it only once the app's TCP port answers
        //      (egress-bridge serve_ingress), so it tracks real HTTP
        //      readiness; native grains bind it themselves.
        //    - Hybrid grains (RPC *and* HTTP — e.g. rustpad: a capnp bridge
        //      sidecar plus an HTTP server behind the ingress bridge) must
        //      satisfy BOTH. The two sockets are bound by independent
        //      processes with no ordering guarantee: serve_sessions binds
        //      session.sock the moment the bridge starts (the factory dials
        //      the app lazily, per session), while http.sock waits on the
        //      app's port. Gating on session.sock alone marks the grain
        //      Ready before http.sock exists, and the HTTP proxy then fails
        //      its post-wake sock.exists() check with "socket missing after
        //      wake". Requiring both never fires earlier than session.sock
        //      did before, so the provisioning guarantee is preserved.
        //    - Neither: optimistic ready once spawned (rare).
        let sup = self.clone();
        let id = row.id.clone();
        let manifest_id = manifest.id.clone();
        let http_sock = http_socket_path.clone();
        let session_sock = run_dir.join("session.sock");
        let needs_rpc = grain_needs_rpc(&grain);
        // Template builds get a longer readiness budget: an app's first
        // boot runs its full init (initdb, migrations, doc/repo creation)
        // before binding session.sock, precisely so "ready" means "init
        // done" for the seal — which can exceed the normal 30s (grist).
        // A template-less grain whose first boot is legitimately slow can
        // widen its own budget via manifest `ready_secs:` (mealie's
        // migration chain runs ~35s before the bridge binds session.sock).
        let ready_deadline = if is_template_build {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(grain.ready_secs.unwrap_or(30))
        };
        // The pid THIS watcher is watching. A relaunch overwrites the
        // instance's pid (and stop/reap clears it), which is how a stale
        // watcher from a previous incarnation knows to retire instead of
        // marking a successor's grain ready.
        let watch_pid = *state.pid.borrow();
        tokio::task::spawn_local(async move {
            let deadline = tokio::time::Instant::now() + ready_deadline;
            let mut past_gate = false;
            loop {
                // Retire if our child is gone or superseded: the reap task
                // owns the Stopped transition, and a newer launch owns the
                // fresh watcher. Without this check a long-lived watcher
                // could mark a NEW incarnation ready off the OLD sockets.
                let current_pid =
                    sup.state.borrow().get(&id).and_then(|s| *s.pid.borrow());
                if current_pid != watch_pid || watch_pid.is_none() {
                    return;
                }
                // RPC surface up (or none required), AND HTTP surface up (or
                // none declared). A grain with neither is ready immediately.
                let rpc_ready = !needs_rpc || session_sock.exists();
                let http_ready = http_sock.as_ref().map_or(true, |s| s.exists());
                if rpc_ready && http_ready {
                    // RPC grains: readiness IS the platform channel —
                    // requires + restored delivered, exports returned and
                    // validated against the manifest (api + hooks). A
                    // failed handshake retries until the deadline (the
                    // listener can be up a beat before the factory's
                    // dependencies are).
                    if needs_rpc {
                        if let Err(e) = sup.open_platform_channel(&id).await {
                            tracing::warn!(instance = %manifest_id, "platform channel: {e:#}");
                            sup.sessions.evict_grain(&id);
                            if tokio::time::Instant::now() >= deadline {
                                if let Some(s) = sup.state.borrow().get(&id).cloned() {
                                    s.log.marker(&format!(
                                        "readiness failed: platform channel: {e:#}"
                                    ));
                                }
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            continue;
                        }
                    }
                    sup.mark_ready(&id);
                    return;
                }
                // Missing the gate is an alert, not a verdict. The old
                // behavior returned here, which left a slow-but-healthy
                // boot wedged at `starting` FOREVER: the process keeps
                // running, the sockets appear seconds later, and nothing
                // ever promotes the instance — ensure_running blocks on a
                // ready that can't come, wake-on-demand 503s, offer replay
                // skips the grain. Seen live: a cold-cache gVisor wake
                // bound session.sock 4s after a 120s gate. So keep
                // watching while the child is alive; mark_ready's
                // "ready after N.Ns" marker records the lateness.
                if !past_gate && tokio::time::Instant::now() >= deadline {
                    past_gate = true;
                    tracing::warn!(
                        instance = %manifest_id,
                        "supervisor: readiness gate ({ready_deadline:?}) passed; still waiting (process alive)"
                    );
                    if let Some(s) = sup.state.borrow().get(&id).cloned() {
                        s.log.marker(&format!(
                            "readiness gate ({ready_deadline:?}) passed; still waiting (process alive)"
                        ));
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        // 4. reap.
        let sup = self.clone();
        let id = row.id.clone();
        let manifest_id = manifest.id.clone();
        tokio::task::spawn_local(async move {
            let exit = match child.wait().await {
                Ok(status) => {
                    tracing::info!(instance = %manifest_id, ?status, "supervisor: child exited");
                    Some(status)
                }
                Err(e) => {
                    tracing::warn!("supervisor: wait failed: {e}");
                    None
                }
            };
            if let Some(s) = sup.state.borrow().get(&id).cloned() {
                match exit {
                    Some(status) => s.log.marker(&format!("exited: {status}")),
                    None => s.log.marker("exited: unknown (wait failed)"),
                }
            }
            // Evict any cached SessionPool entries — the hooks they
            // hold reference the now-dead RpcSystem driver task, and
            // the next caretaker resolve must open a fresh session.
            sup.sessions.evict_grain(&id);
            if let Some(s) = sup.state.borrow().get(&id).cloned() {
                // Crash-loop accounting: a boot that died young is a
                // strike; anything longer-lived clears the count (a normal
                // hibernation or a healthy grain's eventual stop).
                if s.started_at.elapsed() < CRASH_LOOP_MIN_UPTIME
                    && exit.map(|st| !st.success()).unwrap_or(true)
                {
                    s.crash_strikes.set(s.crash_strikes.get() + 1);
                    s.last_crash_at.set(Some(std::time::Instant::now()));
                    if s.crash_strikes.get() == CRASH_LOOP_THRESHOLD {
                        s.log.marker(&format!(
                            "crash loop detected ({} short-lived boots); pausing restarts for {}s",
                            CRASH_LOOP_THRESHOLD,
                            CRASH_LOOP_COOLDOWN.as_secs()
                        ));
                    }
                } else {
                    s.crash_strikes.set(0);
                }
                *s.last_exit.borrow_mut() = exit;
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                *s.pid.borrow_mut() = None;
                *s.kill_deadline.borrow_mut() = None;
                s.status_change.notify_waiters();
                // Mirror Stopped into the read snapshot so /api/instances
                // reflects a hibernated/stopped grain (start_instance and
                // mark_ready are the only other writers).
                sup.push_snapshot(&id);
            }
        });

        Ok(())
    }

    /// Build the `runsc` command for a grain's gVisor sandbox (the untrusted
    /// tier). Stages a readonly rootfs that mirrors a grain's bwrap view —
    /// the host `/usr` bound read-only behind the merged-usr symlinks (so
    /// interpreters and shared libs resolve), the workspace bound read-only at
    /// `/darude/workspace`, the state/run dirs bound writable — then writes
    /// the OCI bundle via `darude_sandbox::build_oci_config` and returns the
    /// `runsc run` Command. The grain ABI is identical to bwrap (same
    /// `/darude/run/session.sock` listener, same `/darude/workspace` layout,
    /// same cwd), so a grain's `command` runs unmodified — single binary or
    /// multi-arg (`[java, -cp, dist, Main]`, `[/bin/bash, ./start.sh]`).
    /// Proven in `crates/gvisor-session-spike` and `scripts/e2e-gvisor-rs.sh`.
    ///
    /// Proxied egress works the same as under bwrap: the supervisor binds the
    /// per-grain forward-proxy UDS in the run dir (already bound at
    /// `/darude/run`) and wraps the command in `darude-egress-bridge`, which
    /// listens on `127.0.0.1` (gVisor's netstack `lo`, up under
    /// `--network=none`) and splices to the host UDS through `--host-uds=all`.
    /// The grain's `HTTP(S)_PROXY` points at the bridge. (docs/isolation-tiers.md)
    #[allow(clippy::too_many_arguments)]
    async fn build_gvisor_command(
        &self,
        row: &AppInstanceRow,
        command: &[String],
        env: &[(String, String)],
        run_dir: &std::path::Path,
        state_dir: &std::path::Path,
        app_dir_rel: &str,
        extra_readonly_binds: &[PathBuf],
        // The command is wrapped by `darude-egress-bridge` (argv[0] is the
        // bridge host path) — true for proxied egress and/or image ingress.
        // Binary grains only get this for egress, so it coincides with their
        // proxied-egress flag.
        bridged: bool,
        image: Option<&str>,
        image_archive: Option<&std::path::Path>,
        caps: &[String],
    ) -> Result<tokio::process::Command> {
        // The bundle (config.json + the overlay upper) lives under the
        // instance run dir; the rootfs depends on the packaging.
        let bundle = run_dir.join("oci-bundle");
        let _ = std::fs::remove_dir_all(&bundle);
        std::fs::create_dir_all(&bundle)?;

        // Packaging fork:
        //  - Image: the unpacked image *is* the rootfs (its own /usr +
        //    toolchain), shared read-only across instances and made writable
        //    by a runsc overlay. Nothing of the host filesystem is bound in.
        //  - Binary: an (almost) empty readonly rootfs carrying only the
        //    merged-usr symlinks; host /usr + workspace + the grain binary
        //    arrive as bind mounts (mirroring bwrap).
        let (mut spec, overlay) = if let Some(image) = image {
            // Staging (skopeo/umoci) is blocking; offload it so the
            // single-threaded supervisor runtime stays responsive while a
            // big image stages on first launch.
            let rootfs = {
                let data_dir = self.data_dir.clone();
                let image = image.to_string();
                let archive = image_archive.map(|p| p.to_path_buf());
                tokio::task::spawn_blocking(move || {
                    Self::stage_image_rootfs(&data_dir, &image, archive.as_deref())
                })
                .await
                .with_context(|| format!("instance {}: stage image rootfs task", row.id))?
                .with_context(|| format!("instance {}: stage image rootfs", row.id))?
            };
            let spec = gvisor_oci_spec_image(
                rootfs,
                command,
                env,
                run_dir,
                state_dir,
                extra_readonly_binds,
                bridged,
                caps,
            )
            .map_err(|e| anyhow!("instance {}: {e}", row.id))?;
            let overlay =
                std::env::var("DARUDE_RUNSC_OVERLAY").unwrap_or_else(|_| "root:memory".into());
            (spec, overlay)
        } else {
            let rootfs = bundle.join("rootfs");
            stage_usr_rootfs(&rootfs)
                .with_context(|| format!("instance {}: stage gVisor rootfs", row.id))?;
            let spec = gvisor_oci_spec(
                rootfs,
                command,
                env,
                &self.workspace_root,
                run_dir,
                state_dir,
                app_dir_rel,
                extra_readonly_binds,
                // Binary grains are only bridged for egress, so `bridged`
                // coincides with the proxied-egress flag the binary spec wants
                // (it binds the host trust store for the bridge's TLS).
                bridged,
            )
            .map_err(|e| anyhow!("instance {}: {e}", row.id))?;
            (spec, "none".to_string())
        };

        // Resolve to an absolute path: we env_clear() the launcher below, which
        // drops PATH, so a bare program name (the default) wouldn't resolve.
        let runsc = std::env::var("DARUDE_RUNSC").unwrap_or_else(|_| "runsc".into());
        let runsc = if runsc.starts_with('/') {
            runsc
        } else {
            resolve_from_host_path(&runsc).unwrap_or(runsc)
        };
        let state_root = self.data_dir.join("runsc").to_string_lossy().into_owned();
        let platform = std::env::var("DARUDE_RUNSC_PLATFORM").unwrap_or_else(|_| "systrap".into());
        // Rootless unless we're root: runsc must remap into an unprivileged
        // userns whenever platformd is non-root (otherwise it reaches for the
        // newuidmap setuid helper and fails). Default off for root (today's
        // behavior), on for non-root; `DARUDE_RUNSC_ROOTLESS` overrides either
        // way. So an escape lands as the unprivileged host uid, not root.
        let rootless = match std::env::var("DARUDE_RUNSC_ROOTLESS") {
            Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
            Err(_) => unsafe { libc::geteuid() != 0 },
        };
        // Cgroup enforcement: the mem/pid/cpu caps in the OCI spec only bite if
        // runsc can place the sandbox in a writable cgroup. Auto-detect a
        // delegated cgroup-v2 subtree; when there is one, nest the grain's
        // cgroup under it (so rootless enforcement works) and enforce; when
        // there isn't, --ignore-cgroups so the launch degrades to limit-less
        // rather than hard-failing (legacy v1 hosts, rootless w/o delegation).
        // `DARUDE_RUNSC_IGNORE_CGROUPS` (1/0) forces either way.
        let detected = cgroup2_enforceable(
            std::path::Path::new("/sys/fs/cgroup"),
            &std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default(),
        );
        let (ignore_cgroups, cgroup_base) = match std::env::var("DARUDE_RUNSC_IGNORE_CGROUPS")
            .ok()
            .as_deref()
        {
            Some("1") | Some("true") => (true, None),
            Some("0") | Some("false") => (false, detected),
            _ => (detected.is_none(), detected),
        };
        // See the crun path: app id, not the sandbox implementation.
        spec.hostname = Some(sanitize_hostname(&row.name));
        spec.cgroups_path = cgroup_base
            .filter(|_| !ignore_cgroups)
            .map(|b| format!("{}/grain-{}", b.trim_end_matches('/'), row.id));
        tracing::info!(
            instance = %row.id, %platform, rootless, ignore_cgroups,
            cgroups_path = ?spec.cgroups_path, "gvisor: runsc launch"
        );

        let mut cfg = build_oci_config(&spec);
        // Multi-uid grains: a grain that declares CAP_SETUID does so to drop a
        // bundled server to a *second* uid (the manifest's self-service caps are
        // exactly the privilege-drop set — e.g. Postgres at uid 999). Under
        // rootless runsc the default single-uid map leaves that second uid
        // unmapped, so the gofer can't `chown` host-backed state to it and
        // `initdb` fails with EACCES. Give these grains a range-mapped userns
        // (via /etc/subuid delegation + newuidmap, which runsc honors from the
        // spec) instead of the `--rootless` single-uid map. Root platformd needs
        // none of this — its gofer is real root and can reown freely — so this
        // only applies on the rootless (non-root) path.
        let mut flag_rootless = rootless;
        let needs_uid_range = rootless && caps.iter().any(|c| c == "CAP_SETUID");
        if needs_uid_range {
            let uid = unsafe { libc::geteuid() };
            let gid = unsafe { libc::getegid() };
            let name = username_for_uid(uid);
            let (sub_uid_base, sub_uid_count) = resolve_subid_range(
                "/etc/subuid", "DARUDE_SUBUID_BASE", "DARUDE_SUBUID_COUNT", uid, name.as_deref(),
            )
            .ok_or_else(|| {
                anyhow!(
                    "instance {}: grain declares CAP_SETUID (drops to a second uid) but no \
                     /etc/subuid range is delegated to uid {uid}. Add `<user>:100000:65536` to \
                     /etc/subuid and /etc/subgid and install the uidmap package (newuidmap/\
                     newgidmap), or run platformd as root.",
                    row.id
                )
            })?;
            let (sub_gid_base, sub_gid_count) = resolve_subid_range(
                "/etc/subgid", "DARUDE_SUBGID_BASE", "DARUDE_SUBGID_COUNT", gid, name.as_deref(),
            )
            .unwrap_or((sub_uid_base, sub_uid_count));
            apply_range_userns(
                &mut cfg, uid, gid, sub_uid_base, sub_uid_count, sub_gid_base, sub_gid_count,
            );
            // runsc honors the spec's range userns via newuidmap; the --rootless
            // flag would override it back to a single-uid map.
            flag_rootless = false;
            tracing::info!(
                instance = %row.id, uid, sub_uid_base, sub_uid_count,
                "gvisor: range-mapped userns (multi-uid grain)"
            );
        }
        std::fs::write(bundle.join("config.json"), serde_json::to_string_pretty(&cfg)?)?;

        let global_flags = runsc_global_flags(&state_root, &platform, ignore_cgroups, flag_rootless, &overlay);
        let cid = format!("grain-{}", row.id);

        // Record how to graceful-stop this grain via the OCI `kill` subcommand.
        // A raw SIGTERM to the recorded `runsc run` pid does NOT reach pid 1
        // inside the sandbox (verified: runsc dies signalled / exits its
        // generic-error code, and the entrypoint's trap never runs), so the
        // grain exits uncleanly and a state-template seal is refused. `runsc
        // kill <id> SIGTERM` delivers to pid 1, so the entrypoint flushes and
        // exits 0. Set before the spawn so a stop racing startup still finds it.
        if let Some(s) = self.state.borrow().get(&row.id) {
            *s.runsc_stop.borrow_mut() = Some(RunscStop {
                runsc: runsc.clone(),
                global_flags: global_flags.clone(),
                container: cid.clone(),
            });
        }

        // Reap any stale container of the same id left behind by a previous
        // boot. runsc keeps per-container metadata under --root; if an earlier
        // run of this instance was torn down without `runsc delete` (a crash,
        // a host restart, a hibernate/SIGKILL), `runsc run grain-<id>` aborts
        // with "cannot lock container metadata file: container already exists"
        // and the grain enters a relaunch loop. A force-delete is a no-op when
        // there's nothing to remove, so run it unconditionally before launch.
        let mut reap = tokio::process::Command::new(&runsc);
        reap.args(&global_flags)
            .arg("delete")
            .arg("--force")
            .arg(&cid)
            .env_clear();
        match reap.output().await {
            // Success means a stale container actually existed and was cleared.
            Ok(out) if out.status.success() => {
                tracing::info!(instance = %row.id, %cid, "gvisor: reaped stale container before relaunch");
            }
            // The common case: nothing to delete. runsc exits non-zero; debug only.
            Ok(out) => {
                tracing::debug!(
                    instance = %row.id, %cid, code = ?out.status.code(),
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "gvisor: stale-container reap (no-op if none existed)"
                );
            }
            Err(e) => {
                tracing::warn!(instance = %row.id, "gvisor: stale-container reap could not spawn runsc: {e}");
            }
        }

        let mut c = tokio::process::Command::new(&runsc);
        c.args(global_flags);
        c.arg("run")
            .arg(format!("--bundle={}", bundle.display()))
            .arg(&cid);
        // runsc doesn't --clearenv the guest the way bwrap does; the guest's
        // env is exactly the OCI spec's process.env. Clear the host env on
        // the runsc process itself for hygiene — but keep PATH: when a grain
        // gets a range-mapped userns (multi-uid grains, e.g. mealie/Postgres),
        // runsc execs the `newuidmap`/`newgidmap` setuid helpers to write the
        // map, and with an empty PATH it can't find them ("newuidmap failed:
        // executable file not found in $PATH"), so the launch dies and the
        // grain never becomes ready. PATH lives on runsc's own process, not
        // the guest's (the guest env is the OCI spec's), so this can't leak in.
        c.env_clear();
        c.env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
            }),
        );
        Ok(c)
    }

    /// Build the `crun` command for a **host-kernel image** grain (the
    /// `(HostKernel, Image)` cell). Same image ABI as the gVisor path — the
    /// staged-and-verified image rootfs, `gvisor_oci_spec_image`'s bundle, the
    /// unified grain bridge for egress/ingress — but run by `crun` on the real
    /// host kernel (no gVisor sentry, ~bwrap speed), which is why this is the
    /// host-kernel-by-grant tier rather than the fail-safe default.
    ///
    /// Two crun-vs-runsc differences:
    ///   - **Writable root by clone, not overlay.** runsc gives each instance a
    ///     gVisor overlay over the shared cache; crun has no such flag, so we
    ///     reflink-or-copy (`clone_dir`) the cached rootfs into a per-instance
    ///     bundle rootfs. The shared cache stays pristine; on a reflink fs the
    ///     clone is ~free, on ext4 it's a byte copy (cheap for scratch/static
    ///     images).
    ///   - **Isolation via the OCI spec, not runsc flags.** The empty network
    ///     namespace comes from the spec's `network` namespace (crun brings
    ///     `lo` up automatically), and the per-instance session/http/egress
    ///     sockets are real bind-mounted files — no `--host-uds`. When platformd
    ///     is non-root, a single-uid user namespace maps container root → the
    ///     host uid (rootless, no newuidmap helper), mirroring runsc `--rootless`.
    #[allow(clippy::too_many_arguments)]
    async fn build_crun_command(
        &self,
        row: &AppInstanceRow,
        command: &[String],
        env: &[(String, String)],
        run_dir: &std::path::Path,
        state_dir: &std::path::Path,
        extra_readonly_binds: &[PathBuf],
        bridged: bool,
        image: Option<&str>,
        image_archive: Option<&std::path::Path>,
        caps: &[String],
    ) -> Result<tokio::process::Command> {
        let image = image.ok_or_else(|| {
            anyhow!("instance {}: crun runtime requires an image package", row.id)
        })?;
        let bundle = run_dir.join("oci-bundle");
        let _ = std::fs::remove_dir_all(&bundle);
        std::fs::create_dir_all(&bundle)?;

        // Per-instance writable rootfs: reflink-or-copy the shared, digest-
        // verified cache into the bundle so crun has a writable root without
        // mutating (or overlay-mounting) the cache. The staging (skopeo/umoci)
        // and the clone are blocking syscalls/subprocesses; run them on the
        // blocking pool so the single-threaded supervisor runtime keeps
        // serving other grains (and the readiness timer) while a big image
        // stages on first launch.
        let cached = {
            let data_dir = self.data_dir.clone();
            let image = image.to_string();
            let archive = image_archive.map(|p| p.to_path_buf());
            tokio::task::spawn_blocking(move || {
                Self::stage_image_rootfs(&data_dir, &image, archive.as_deref())
            })
            .await
            .with_context(|| format!("instance {}: stage image rootfs task", row.id))?
            .with_context(|| format!("instance {}: stage image rootfs", row.id))?
        };
        let rootfs = bundle.join("rootfs");
        tracing::info!(instance = %row.id, "crun: cloning image rootfs into per-instance bundle");
        {
            let cached = cached.clone();
            let rootfs = rootfs.clone();
            tokio::task::spawn_blocking(move || crate::state_templates::clone_dir(&cached, &rootfs))
                .await
                .with_context(|| format!("instance {}: clone image rootfs task", row.id))?
                .with_context(|| format!("instance {}: clone image rootfs", row.id))?;
        }

        let mut spec = gvisor_oci_spec_image(rootfs, command, env, run_dir, state_dir, extra_readonly_binds, bridged, caps)
            .map_err(|e| anyhow!("instance {}: {e}", row.id))?;

        // Resource caps: enforced only where crun can place a cgroup. Mirror the
        // runsc detection; without a writable delegated cgroup-v2 subtree, run
        // crun with its cgroup manager disabled (limit-less, like the bwrap
        // binary tier) rather than hard-failing.
        let detected = cgroup2_enforceable(
            std::path::Path::new("/sys/fs/cgroup"),
            &std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default(),
        );
        let enforce = match std::env::var("DARUDE_RUNSC_IGNORE_CGROUPS").ok().as_deref() {
            Some("1") | Some("true") => None,
            Some("0") | Some("false") => detected.clone(),
            _ => detected.clone(),
        };
        // Hostname = the app id, so a shell prompt inside the grain reads
        // `root@workspace` instead of leaking the sandbox implementation
        // (`root@runsc`).
        spec.hostname = Some(sanitize_hostname(&row.name));
        spec.cgroups_path = enforce
            .as_ref()
            .map(|b| format!("{}/grain-{}", b.trim_end_matches('/'), row.id));

        // Rootless: when platformd is non-root, crun needs a user namespace +
        // single-uid map (container root → our uid) to create the other
        // namespaces and mounts. Same trigger/override as runsc.
        let rootless = match std::env::var("DARUDE_RUNSC_ROOTLESS") {
            Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
            Err(_) => unsafe { libc::geteuid() != 0 },
        };
        let mut cfg = build_oci_config(&spec);
        if rootless {
            let uid = unsafe { libc::geteuid() };
            let gid = unsafe { libc::getegid() };
            apply_rootless_userns(&mut cfg, uid, gid);
        }
        std::fs::write(bundle.join("config.json"), serde_json::to_string_pretty(&cfg)?)?;

        let crun = std::env::var("DARUDE_CRUN").unwrap_or_else(|_| "crun".into());
        let crun = if crun.starts_with('/') {
            crun
        } else {
            resolve_from_host_path(&crun).unwrap_or(crun)
        };
        let state_root = self.data_dir.join("crun").to_string_lossy().into_owned();
        let _ = std::fs::create_dir_all(&state_root); // crun --root + its runtime dir
        tracing::info!(
            instance = %row.id, rootless, enforce_cgroups = enforce.is_some(),
            cgroups_path = ?spec.cgroups_path, "crun: launch"
        );
        // Reap any stale container of the same id — the crun twin of the
        // runsc reap above. crun keeps container state under --root; a
        // previous run torn down without `crun delete` (crash, SIGKILL
        // escalation, host restart) makes `crun run grain-<id>` abort with
        // "container `grain-<id>` already exists" and the grain can never
        // wake again. Force-delete is a no-op when nothing exists.
        {
            let mut reap = tokio::process::Command::new(&crun);
            reap.arg(format!("--root={state_root}"))
                .arg("delete")
                .arg("--force")
                .arg(format!("grain-{}", row.id))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &state_root)
                .env("XDG_RUNTIME_DIR", &state_root);
            match reap.output().await {
                Ok(out) if out.status.success() => {
                    tracing::info!(instance = %row.id, "crun: reaped stale container before relaunch");
                }
                Ok(out) => {
                    tracing::debug!(
                        instance = %row.id, code = ?out.status.code(),
                        stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                        "crun: stale-container reap (no-op if none existed)"
                    );
                }
                Err(e) => {
                    tracing::warn!(instance = %row.id, "crun: stale-container reap: {e}");
                }
            }
        }
        let mut c = tokio::process::Command::new(&crun);
        c.arg(format!("--root={state_root}"));
        if enforce.is_none() {
            // No enforceable cgroup → don't let crun try to create one.
            c.arg("--cgroup-manager=disabled");
        }
        c.arg("run")
            .arg(format!("--bundle={}", bundle.display()))
            .arg(format!("grain-{}", row.id));
        // The grain's own env is the OCI spec's process.env; crun's *own*
        // process just needs enough to operate rootless (a writable runtime
        // dir + HOME for its state, PATH to find helpers). Clear the rest.
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &state_root)
            .env("XDG_RUNTIME_DIR", &state_root);
        Ok(c)
    }

    /// Stage an OCI image to a flat rootfs, cached by digest and shared
    /// read-only by every instance of that image (a runsc overlay gives each
    /// instance a writable upper, so the cached tree is never mutated).
    /// Rootless and daemonless: `skopeo` copies the image into an oci-layout
    /// dir, the staged manifest digest is **verified** against the pinned
    /// `@sha256:` (fail-closed), then `umoci` unpacks it to a rootfs. The
    /// cache lives at `<data>/runsc/images/<digest>/rootfs`; a present
    /// `rootfs` is a hit.
    ///
    /// The source is `archive` when set — a local OCI archive/layout that
    /// ships with the app, so the control plane makes **no** outbound
    /// connection (the preferred, egress-free path). When `archive` is
    /// `None` the platform falls back to a registry pull of `image`, which is
    /// off by default (it gives the control plane ambient egress, outside the
    /// per-grain proxy) and enabled with `DARUDE_ALLOW_REGISTRY_PULL=1`.
    /// Mediating that pull through the forward proxy is a follow-up.
    fn stage_image_rootfs(
        data_dir: &std::path::Path,
        image: &str,
        archive: Option<&std::path::Path>,
    ) -> Result<PathBuf> {
        // The pin (`repo@sha256:…`), if any. Pinned refs cache-hit without
        // staging and are verified on stage. An *un-pinned* ref is allowed only
        // with a local archive (a first-party grain whose binary — hence image
        // digest — changes every build, so a checked-in manifest can't carry a
        // pin): the digest is discovered from the staged archive and used as
        // the cache key. A registry pull still requires a pin.
        let pin = image.rsplit_once('@').map(|(_, d)| d);
        let images_dir = data_dir.join("runsc").join("images");
        let cache_for = |digest: &str| -> PathBuf {
            let safe: String = digest
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            images_dir.join(safe).join("rootfs")
        };

        // Fast path: pinned and already unpacked.
        if let Some(pin) = pin {
            let rootfs = cache_for(pin);
            if rootfs.exists() {
                return Ok(rootfs);
            }
        }
        std::fs::create_dir_all(&images_dir)?;
        let tmp = images_dir.join(format!(".staging-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        // Best-effort cleanup of the temp dir on any early return.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(tmp.clone());

        let skopeo = std::env::var("DARUDE_SKOPEO").unwrap_or_else(|_| "skopeo".into());
        let umoci = std::env::var("DARUDE_UMOCI").unwrap_or_else(|_| "umoci".into());
        let oci_layout = tmp.join("oci");

        let src = match archive {
            Some(p) => {
                if !p.exists() {
                    return Err(anyhow!(
                        "instance image archive not found: {} (runtime.archive)",
                        p.display()
                    ));
                }
                oci_copy_source(p)
            }
            None => {
                let allow = std::env::var("DARUDE_ALLOW_REGISTRY_PULL")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
                if pin.is_none() {
                    return Err(anyhow!(
                        "image `{image}` is un-pinned and has no local archive — \
                         an un-pinned ref needs a runtime.archive (a registry pull requires a digest pin)"
                    ));
                }
                if !allow {
                    return Err(anyhow!(
                        "image `{image}` has no local archive and registry pull is disabled — \
                         ship the bytes via runtime.archive, or set DARUDE_ALLOW_REGISTRY_PULL=1 \
                         (note: a pull gives the control plane ambient egress, unproxied)"
                    ));
                }
                format!("docker://{image}")
            }
        };

        tracing::info!(%image, %src, "stage image: skopeo copy (this can take a while on first launch)");
        let st = std::process::Command::new(&skopeo)
            .arg("copy")
            .arg(&src)
            .arg(format!("oci:{}:img", oci_layout.display()))
            .status()
            .with_context(|| format!("running `{skopeo} copy {src}` (is skopeo installed?)"))?;
        if !st.success() {
            return Err(anyhow!("skopeo copy of {src} failed ({st})"));
        }
        tracing::info!(%image, "stage image: skopeo copy done");

        // The staged image's actual manifest digest. With a pin, verify against
        // it (fail-closed) — so we run exactly the named bytes, the identity an
        // admin grants a tier against. Without a pin (local first-party
        // archive), *discover* it: it's the true content digest, just not
        // declared, and the source is local bytes we produced.
        let got = read_oci_index_digest(&oci_layout)
            .with_context(|| "reading staged OCI index digest")?;
        if let Some(pin) = pin {
            if got != pin {
                return Err(anyhow!(
                    "image digest mismatch: manifest pins `{pin}` but the staged image is `{got}` \
                     (source: {src})"
                ));
            }
        }

        // Dedupe by the (verified or discovered) digest — re-staging the same
        // bytes reuses the unpacked rootfs.
        let rootfs = cache_for(&got);
        if rootfs.exists() {
            return Ok(rootfs);
        }

        tracing::info!(%image, digest = %got, "stage image: umoci unpack");
        let st = std::process::Command::new(&umoci)
            .arg("unpack")
            .arg("--rootless")
            .arg("--image")
            .arg(format!("{}:img", oci_layout.display()))
            .arg(tmp.join("unpacked"))
            .status()
            .with_context(|| format!("running `{umoci} unpack` (is umoci installed?)"))?;
        if !st.success() {
            return Err(anyhow!("umoci unpack of {image} failed ({st})"));
        }
        if let Some(parent) = rootfs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(tmp.join("unpacked").join("rootfs"), &rootfs)
            .with_context(|| "moving unpacked image rootfs into the cache")?;
        tracing::info!(%image, digest = %got, rootfs = %rootfs.display(), "stage image: rootfs cached");
        Ok(rootfs)
    }

    /// User-initiated stop: SIGTERM the running child so the reap task
    /// transitions it to Stopped, and mark Stopping so the UI reflects
    /// it immediately. The hibernation sweep's SIGKILL escalation
    /// covers a child that ignores SIGTERM. Idempotent — a grain with
    /// no live pid is just marked Stopped. Unlike delete, the instance
    /// stays installed and can be restarted.
    /// Record a failed start: append the failure to the grain log (so the
    /// shell's wake page shows WHY instead of "(no log output yet)"
    /// forever) and, if the instance never spawned, transition it back to
    /// Stopped — a pre-spawn failure otherwise leaves it parked at
    /// Starting, where ensure_running waiters hang on it, the sweep
    /// ignores it, and the single-flight guard blocks every retry until a
    /// manual stop. With a live pid the reap task owns the state machine,
    /// so only the pid-less case is transitioned here.
    pub fn fail_start(&self, instance_id: &str, msg: &str) {
        if let Some(s) = self.state.borrow().get(instance_id) {
            s.log.marker(&format!("start failed: {msg}"));
            let pidless = s.pid.borrow().is_none();
            if pidless && matches!(*s.status.borrow(), InstanceStatus::Starting) {
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                s.status_change.notify_waiters();
            }
        }
        self.push_snapshot(instance_id);
    }

    pub async fn stop_instance(&self, instance_id: &str) {
        let Some(s) = self.state.borrow().get(instance_id).cloned() else {
            return;
        };
        // Copy pid out before any await — don't hold the Ref across
        // sigterm_grain's subprocess wait (the reap task borrow_muts pid).
        let pid_opt = *s.pid.borrow();
        if let Some(pid) = pid_opt {
            *s.status.borrow_mut() = InstanceStatus::Stopping;
            *s.kill_deadline.borrow_mut() = Some(std::time::Instant::now() + HIBERNATE_GRACE);
            s.status_change.notify_waiters();
            sigterm_grain(&s, pid).await;
        } else {
            *s.status.borrow_mut() = InstanceStatus::Stopped;
            s.status_change.notify_waiters();
        }
        self.push_snapshot(instance_id);
    }

    /// Delete a grain **and the subtree it roots**: the sibling grains
    /// a multi-grain package launched with it (`install.rs` parents each
    /// cluster grain under the sibling that consumes it) plus anything
    /// it spawned.
    ///
    /// Deleting only the named grain left the plumbing behind, and for a
    /// package whose helpers have no HTTP route that plumbing was
    /// unreachable: the agent package's router/providers/tools are
    /// routeless, so once "Agent (chat)" was gone the shell could
    /// neither open them nor offer a delete for them — they just
    /// accumulated as orphan roots. Cascading is also what `parent_id`
    /// already means everywhere else: whoever can reach a grain can
    /// reach everything below it (`owners::check_app_access_full`), so
    /// the caller's manager check on the root already covers every
    /// descendant.
    ///
    /// Deepest-first, so a failure part-way through never leaves a live
    /// grain pointing at a tombstoned parent.
    pub fn delete_instance(&self, instance_id: &str) -> Result<()> {
        for id in self.subtree_deepest_first(instance_id)? {
            self.delete_one(&id)?;
        }
        Ok(())
    }

    /// `instance_id` plus every live descendant, deepest-first. The root
    /// is always included even if it is already tombstoned (delete is
    /// idempotent). Cycle-guarded: `parent_id` is platform-written and
    /// should be acyclic, but a bad row must not hang a delete.
    fn subtree_deepest_first(&self, instance_id: &str) -> Result<Vec<String>> {
        let links = self.db.with(|c| -> Result<Vec<(String, Option<String>)>> {
            let mut stmt =
                c.prepare("SELECT id, parent_id FROM app_instances WHERE deleted_at IS NULL")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for (id, parent) in links {
            if let Some(p) = parent {
                children.entry(p).or_default().push(id);
            }
        }
        // Breadth-first from the root, then reversed: parents always
        // precede their children in `order`, so the reverse is a valid
        // deepest-first ordering.
        let mut order = vec![instance_id.to_string()];
        let mut seen: HashSet<String> = HashSet::from([instance_id.to_string()]);
        let mut i = 0;
        while i < order.len() {
            for child in children.get(&order[i]).cloned().unwrap_or_default() {
                if seen.insert(child.clone()) {
                    order.push(child);
                }
            }
            i += 1;
        }
        order.reverse();
        Ok(order)
    }

    /// One grain: tombstone its identity, purge its data. Kills
    /// the process, drops it from the supervisor + snapshot, severs
    /// every capability into or out of it (transitive — grantees and
    /// share-link redemptions lose access), physically purges its
    /// on-disk state (including any provider's grain-private API key),
    /// then flips `deleted_at` instead of
    /// removing the row. The tombstone (plus the kept objects/owner
    /// rows and severed-not-deleted caps) keeps the append-only audit
    /// + capability history resolving the grain's name. The data is
    /// gone, so this is not reversible — a tombstone for history, not
    /// a restore point.
    fn delete_one(&self, instance_id: &str) -> Result<()> {
        // 1. Kill now — the data is about to be purged, no graceful
        //    drain. The reap task spawned in start_instance still owns
        //    the child handle and reaps the OS process; it finds no
        //    state below and skips the status update.
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            if let Some(pid) = *s.pid.borrow() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        self.sessions.evict_grain(instance_id);
        self.state.borrow_mut().remove(instance_id);
        self.snapshot.remove(instance_id);

        // 2. Sever every cap touching this instance — as object
        //    (grantees' access) and as subject (its own outgoing
        //    grants). Transitive sever takes descendants with it.
        //    Severed-not-deleted keeps the audit chain legible.
        if let Ok(caps) = self.broker.list_capabilities() {
            for c in caps {
                if c.revoked_at.is_some() {
                    continue;
                }
                if c.object_id == instance_id || c.subject_id == instance_id {
                    let _ = self.broker.sever(&c.id, "instance deleted");
                }
            }
        }

        // 3. Purge the data (the state dir holds the grain's persistent
        //    bytes, including any provider's grain-private API key) and
        //    tombstone the identity. The objects row + instance_owners
        //    stay so the grain's name still resolves in audit/capability
        //    history.
        let now = crate::auth::wall_clock_millis();
        self.db.with(|c| -> Result<()> {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "UPDATE app_instances SET deleted_at = ?1 WHERE id = ?2",
                params![now, instance_id],
            )?;
            tx.commit()?;
            Ok(())
        })?;

        // 4. On-disk state (instances/<id>/{state,run}).
        let dir = self.data_dir.join("instances").join(instance_id);
        if dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                tracing::warn!("delete instance {instance_id}: rm state dir: {e}");
            }
        }
        Ok(())
    }

    /// Idempotent "make sure this grain is up." Returns immediately
    /// if Ready, awaits the readiness Notify if Starting, otherwise
    /// kicks off start_instance and waits. The wake-on-call path:
    /// caretakers call this before forwarding so a hibernated/never-
    /// started provider transparently comes up.
    pub async fn ensure_running(self: &Rc<Self>, instance_id: &str) -> Result<()> {
        // Every call is a "use" — bump last_seen even on the fast
        // path so the hibernation sweep doesn't kill an instance
        // that's actively in use. Bump BEFORE the status check to
        // close the race where the sweep reads last_seen and
        // SIGTERMs between our check and our first real call.
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            *s.last_seen_at.borrow_mut() = std::time::Instant::now();
        }
        // Maintenance hold (backup pack / restore swap in progress):
        // the state dir must not be booted from mid-copy. Park until
        // the hold releases, then proceed to a normal wake. Subscribe
        // before the check so a release between check and await still
        // resolves us.
        loop {
            let waited = self.maintenance_released.notified();
            tokio::pin!(waited);
            if !self.maintenance_holds.borrow().contains(instance_id) {
                break;
            }
            waited.await;
        }
        // Fast path: already running.
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            if matches!(*s.status.borrow(), InstanceStatus::Ready) {
                return Ok(());
            }
        }
        // Wake-during-terminate: if the hibernation sweep just
        // SIGTERM'd this instance, the old process is still alive
        // (and the cap.sock listener is still bound). Starting a new
        // bwrap right now would race the old one. Wait for the
        // reaper to mark Stopped, THEN proceed to the cold-start
        // path below.
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            loop {
                let waited = s.status_change.notified();
                tokio::pin!(waited);
                if !matches!(*s.status.borrow(), InstanceStatus::Stopping) {
                    break;
                }
                waited.await;
            }
        }
        // Slow path: state present but not Ready, OR no state at all.
        // For the "state present, Starting" case we just wait on the
        // existing notify. For "state present, Stopped" we restart
        // by calling start_instance again. For "no state" we load
        // the row from the DB and start cold.
        let needs_start = match self.state.borrow().get(instance_id).cloned() {
            Some(s) => match *s.status.borrow() {
                InstanceStatus::Starting => false, // someone else is starting it
                InstanceStatus::Ready => false,    // already checked above; race
                InstanceStatus::Stopped => true,
                InstanceStatus::Stopping => {
                    // Shouldn't happen — the loop above just drained
                    // this state. If it does, conservatively wait.
                    false
                }
            },
            None => true,
        };
        if needs_start {
            let row = self
                .row_by_id(instance_id)
                .await
                .ok_or_else(|| anyhow!("ensure_running: no such instance {instance_id}"))?;
            self.start_instance(row).await?;
        }
        // Now wait for Ready.
        let state = self
            .state
            .borrow()
            .get(instance_id)
            .cloned()
            .ok_or_else(|| anyhow!("ensure_running: state missing after start for {instance_id}"))?;
        loop {
            // Subscribe BEFORE reading status to avoid a missed-notify
            // race: if the grain transitions to Ready between our read
            // and the .await, the next notify still resolves us.
            let waited = state.status_change.notified();
            tokio::pin!(waited);
            match *state.status.borrow() {
                InstanceStatus::Ready => return Ok(()),
                InstanceStatus::Stopped => {
                    return Err(anyhow!(
                        "ensure_running: instance {instance_id} stopped before becoming ready"
                    ));
                }
                _ => {}
            }
            waited.await;
        }
    }

    /// Background sweep: every `check_interval`, walk every Ready
    /// instance and SIGTERM the ones idle longer than their effective
    /// hibernate threshold (manifest `idle_secs`, else the platform
    /// default — see hibernate_idle_secs). Also walks Stopping instances
    /// to escalate to SIGKILL if SIGTERM was ignored past the grace
    /// period. The reap task in start_instance catches the exit and
    /// transitions the state machine to Stopped; the next
    /// ensure_running call wakes it back up.
    ///
    /// Designed to be spawned once from main on the LocalSet. Loops
    /// forever; returns Future is never completed except by panic.
    /// User sessions idle this long are dropped from the pool (they
    /// re-open on next use). Generous: eviction is bookkeeping, not
    /// hibernation — the grain itself stays governed by its own
    /// hibernate policy.
    const USER_SESSION_MAX_IDLE: Duration = Duration::from_secs(15 * 60);

    pub async fn hibernation_sweep_loop(self: Rc<Self>, check_interval: Duration) {
        loop {
            tokio::time::sleep(check_interval).await;
            self.hibernation_sweep_once(std::time::Instant::now()).await;
        }
    }

    /// One sweep iteration. Extracted so tests can drive it without
    /// running the timer loop. `pub` so out-of-crate integration tests
    /// (the durable-held-caps gVisor smoke) can force a hibernation.
    pub async fn hibernation_sweep_once(&self, now: std::time::Instant) {
        // Ride the same clock: drop idle user sessions (identity-only
        // views since the handshake split; platform channels exempt).
        // A grain that's actively working — in-flight calls, or any
        // activity inside the idle window — keeps its sessions: caps
        // vended INTO a session (e.g. a detached subagent's `done`
        // Trigger param) die with it, so we don't cut them out from
        // under a grain mid-task.
        let dropped = self
            .sessions
            .evict_idle_user_sessions_unless(Self::USER_SESSION_MAX_IDLE, |gid| {
                self.state.borrow().get(gid).is_some_and(|s| {
                    *s.active_calls.borrow() > 0
                        || now.duration_since(*s.last_seen_at.borrow())
                            < Self::USER_SESSION_MAX_IDLE
                })
            });
        if dropped > 0 {
            tracing::debug!(dropped, "session pool: evicted idle user sessions");
        }
        // Snapshot states up front to avoid holding the borrow
        // across the kill syscall (and to dodge mutation during
        // iteration).
        let snapshot: Vec<Rc<InstanceState>> = self
            .state
            .borrow()
            .values()
            .cloned()
            .collect();
        for s in snapshot {
            // Escalation path: Stopping + deadline expired + still
            // alive → SIGKILL. Done first so a wedged SIGTERM gets
            // force-cleared every tick.
            if matches!(*s.status.borrow(), InstanceStatus::Stopping) {
                // Copy out of the RefCells before doing anything
                // that might want to borrow_mut later in the block —
                // `if let` extends temporary lifetimes through the
                // braces, so inline `*s.foo.borrow()` would hold a
                // Ref open across the borrow_mut on line 587 and
                // panic.
                let deadline_opt = *s.kill_deadline.borrow();
                let pid_opt = *s.pid.borrow();
                if let (Some(deadline), Some(pid)) = (deadline_opt, pid_opt) {
                    if now >= deadline {
                        tracing::warn!(
                            pid,
                            instance = %s.manifest.id,
                            id = %&s.row.id[..8],
                            "hibernation: SIGKILL (SIGTERM ignored past grace)"
                        );
                        // SAFETY: kill(2) on a known pid is safe;
                        // failure (process already exited) is
                        // benign. Don't clear pid here — the reap
                        // task is authoritative for that.
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                        // A force-killed grain's state is not cleanly
                        // shut down — state-template builds check this
                        // and refuse to seal.
                        s.sigkilled.set(true);
                        s.log.marker("SIGKILL (SIGTERM ignored past grace)");
                        // Bump the deadline so we don't spam SIGKILL
                        // every tick if the kernel takes a moment.
                        *s.kill_deadline.borrow_mut() =
                            Some(now + Duration::from_secs(5));
                    }
                }
                continue;
            }

            // No policy → the platform default applies; only an
            // explicit `idle_secs: 0` keeps a grain resident forever.
            let idle_limit = self.hibernate_idle_secs(&s.grain);
            if idle_limit == 0 {
                continue;
            }
            if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < Duration::from_secs(idle_limit) {
                continue;
            }
            // Active calls hold the instance: don't kill a provider
            // mid-stream. ensure_running's bump catches call entry;
            // the guard's Drop catches normal exit. This check
            // catches the long-in-flight middle.
            if *s.active_calls.borrow() > 0 {
                continue;
            }
            let Some(pid) = *s.pid.borrow() else {
                continue;
            };
            tracing::info!(
                instance = %s.manifest.id,
                id = %&s.row.id[..8],
                idle_secs = idle.as_secs(),
                "hibernation: SIGTERM"
            );
            // Mark Stopping + record the SIGKILL deadline before
            // signalling. The reap task moves Stopping → Stopped
            // when the child exits; the sweep loop above force-
            // kills if SIGTERM is still pending after HIBERNATE_GRACE.
            *s.status.borrow_mut() = InstanceStatus::Stopping;
            *s.kill_deadline.borrow_mut() = Some(now + HIBERNATE_GRACE);
            s.status_change.notify_waiters();
            sigterm_grain(&s, pid).await;
        }
    }

    /// Background sweep: fire scheduled triggers as they come due. The
    /// clock twin of `hibernation_sweep_loop`. It sleeps until the next
    /// `fire_at`, then fires due rows. `wake` is poked by a broker
    /// listener whenever a row is inserted (on another thread, via the
    /// HTTP handler or the grain-facing Schedule cap), so a
    /// just-scheduled trigger fires on time instead of waiting out a
    /// sleep computed before it existed. `BACKSTOP` bounds the sleep so
    /// the loop re-reads the table periodically even if a wake is ever
    /// missed (belt-and-braces against wall-clock adjustments).
    ///
    /// Designed to be spawned once from main on the LocalSet.
    pub async fn schedule_sweep_loop(self: Rc<Self>, wake: Arc<tokio::sync::Notify>) {
        const FLOOR: Duration = Duration::from_millis(250);
        const BACKSTOP: Duration = Duration::from_secs(60);
        loop {
            let now = now_millis();
            let sleep = match self.broker.next_scheduled_trigger_at() {
                Ok(Some(next)) => {
                    let delta = (next - now).max(0) as u64;
                    Duration::from_millis(delta).clamp(FLOOR, BACKSTOP)
                }
                Ok(None) => BACKSTOP,
                Err(e) => {
                    tracing::warn!("schedule sweep: next_scheduled_trigger_at: {e}");
                    BACKSTOP
                }
            };
            // Wake on the sooner of: the computed sleep elapsing, or a
            // new row being inserted. A wake just re-reads the table on
            // the next loop iteration (recomputing the sleep), so an
            // insert of an imminent trigger fires it right away.
            tokio::select! {
                _ = tokio::time::sleep(sleep) => {}
                _ = wake.notified() => {}
            }
            self.schedule_sweep_once().await;
        }
    }

    /// Fire every scheduled trigger due as of now. One-shots and dead
    /// rows are deleted; repeating rows re-arm. Extracted so tests can
    /// drive it without the timer loop.
    pub(crate) async fn schedule_sweep_once(self: &Rc<Self>) {
        let now = now_millis();
        let due = match self.broker.due_scheduled_triggers(now) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("schedule sweep: due query: {e}");
                return;
            }
        };
        if due.is_empty() {
            return;
        }
        let starter: Rc<dyn crate::rpc::lazy_provider::InstanceStarter> =
            Rc::new(SupervisorStarter { sup: self.clone() });
        for row in due {
            // A durable-cap drain (debounce/digest Defer) delivers the
            // COALESCED pending, not the row's stale payload — route it
            // through drain_durable. Everything else is an ordinary
            // scheduled call.
            let fired = if row.method.as_deref()
                == Some(crate::rpc::triggers::DURABLE_DRAIN_METHOD)
            {
                crate::rpc::triggers::drain_durable(
                    &row.owner_subject,
                    &row.token,
                    &self.db,
                    &self.broker,
                    self.sessions.clone(),
                    starter.clone(),
                )
                .await
            } else {
                let payload = decode_trigger_payload(row.payload.as_deref());
                crate::rpc::triggers::invoke_saved(
                    &row.token,
                    row.method.as_deref(),
                    &payload,
                    &self.db,
                    &self.broker,
                    self.sessions.clone(),
                    starter.clone(),
                )
                .await
            };
            let alive = matches!(fired, Ok(true));
            if !alive {
                // Dead token (unknown / severed / target gone) — drop
                // the row so we don't retry a doomed delivery forever.
                if let Err(e) = self.broker.delete_scheduled_trigger(&row.id, None) {
                    tracing::warn!(id = %row.id, "schedule sweep: prune dead row: {e}");
                }
                continue;
            }
            match row.repeat_ms {
                // Repeating: advance fire_at by one period from the
                // scheduled time (not `now`) so drift doesn't accumulate.
                Some(period) if period > 0 => {
                    let next = row.fire_at + period;
                    if let Err(e) = self.broker.rearm_scheduled_trigger(&row.id, next) {
                        tracing::warn!(id = %row.id, "schedule sweep: rearm: {e}");
                    }
                }
                // One-shot: done, remove it.
                _ => {
                    if let Err(e) = self.broker.delete_scheduled_trigger(&row.id, None) {
                        tracing::warn!(id = %row.id, "schedule sweep: delete one-shot: {e}");
                    }
                }
            }
        }
    }

    fn mark_ready(self: &Rc<Self>, instance_id: &str) {
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            *s.status.borrow_mut() = InstanceStatus::Ready;
            s.status_change.notify_waiters();
            s.log
                .marker(&format!("ready after {:.1}s", s.started_at.elapsed().as_secs_f64()));
            tracing::info!(instance = %s.manifest.id, "supervisor: ready");
        }
        self.push_snapshot(instance_id);
        // Re-deliver any "powerbox:" auto-offer broker grants targeting
        // this instance. The launch handler creates the rows once; this
        // path keeps the receiver's in-memory stash honoured across
        // restarts/hibernation/platformd reboots. Spawned because
        // mark_ready is sync but the replay does capnp calls.
        let sup = self.clone();
        let id = instance_id.to_string();
        tokio::task::spawn_local(async move {
            // The platform channel is already open (readiness gates on
            // it), so the grain's requires are provisioned before any
            // HTTP request or user session lands.
            let starter: std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter> =
                std::rc::Rc::new(SupervisorStarter { sup: sup.clone() });
            if let Err(e) = crate::rpc::offer::replay_auto_offers_for_target(
                &id,
                &sup.db,
                &sup.broker,
                sup.sessions.clone(),
                starter.clone(),
            )
            .await
            {
                tracing::warn!(target = %id, "replay auto-offers: {e}");
            }
            // Piggyback drain: this grain is the target of any `piggyback`
            // durable caps. It's waking anyway, so deliver anything pending
            // now — "store-and-forward for free," zero extra wakes
            // (docs/durable-held-caps.md).
            sup.drain_piggyback_for_target(&id, &starter).await;
        });
    }

    /// Deliver any pending `piggyback` durable notifications owed to
    /// `target_grain`, which is waking naturally. Best-effort: a dead saved
    /// cap is GC'd by `drain_durable`; a failed delivery is logged.
    async fn drain_piggyback_for_target(
        self: &Rc<Self>,
        target_grain: &str,
        starter: &Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
    ) {
        let owed = match self.broker.pending_piggyback_for_target(target_grain) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(target = %target_grain, "piggyback drain query: {e}");
                return;
            }
        };
        for (holder, token) in owed {
            if let Err(e) = crate::rpc::triggers::drain_durable(
                &holder,
                &token,
                &self.db,
                &self.broker,
                self.sessions.clone(),
                starter.clone(),
            )
            .await
            {
                tracing::warn!(target = %target_grain, "piggyback drain: {e}");
            }
        }
    }

    fn load_manifest(&self, row: &AppInstanceRow) -> Result<Manifest> {
        self.manifest_for_package(&row.package_id)
            .with_context(|| format!("read manifest for {}", row.name))
    }

    /// The package's real manifest, re-read from disk (the DB's
    /// manifest_json is a summary; the source of truth is the yaml
    /// under the package's source_url). Public for state_templates.rs,
    /// which needs the grain list before any instance row exists.
    pub fn manifest_for_package(&self, package_id: &str) -> Result<Manifest> {
        let source_url: String = self.db.with(|c| {
            c.query_row(
                "SELECT source_url FROM app_packages WHERE id = ?1",
                params![package_id],
                |r| r.get(0),
            )
        })?;
        let path = source_url
            .strip_prefix("file://")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("unrecognized source_url {source_url}"))?;
        let manifest_yaml = std::fs::read_to_string(path.join("darude.app.yaml"))
            .with_context(|| format!("read manifest for package {package_id}"))?;
        parse_manifest(&manifest_yaml)
    }

    fn locate_app_dir(&self, row: &AppInstanceRow) -> Result<String> {
        // Pull source_url from the package row; strip workspace prefix.
        let source_url: String = self.db.with(|c| {
            c.query_row(
                "SELECT source_url FROM app_packages WHERE id = ?1",
                params![row.package_id],
                |r| r.get(0),
            )
        })?;
        let path = source_url
            .strip_prefix("file://")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("unrecognized source_url {source_url}"))?;
        let rel = pathdiff::diff_paths(&path, &self.workspace_root)
            .ok_or_else(|| anyhow!("app dir {} not under workspace", path.display()))?;
        Ok(rel.to_string_lossy().into_owned())
    }
}

/// Graceful-stop signal for a grain. Neither bwrap nor `runsc run` forwards a
/// SIGTERM aimed at the monitor process to the grain's pid-1 entrypoint, so a
/// raw kill tears the sandbox down before any trap/cleanup runs — and the grain
/// exits uncleanly (which fails a state-template seal). Two runtime-specific
/// remedies:
///   - **runsc** (`runsc_stop` set): use the OCI `kill` subcommand, which
///     delivers the signal to pid 1 inside the sandbox; the entrypoint flushes
///     and exits 0, mirrored by `runsc run`. Verified end-to-end against a real
///     grist grain (raw SIGTERM → 143/255, never cleans up; `runsc kill` → 0).
///   - **plain bwrap** (`signal_inner` set): signal bwrap's direct child (the
///     entrypoint, pid 1 in its pidns); bwrap then follows it out.
/// Both fall back to the recorded pid if the runtime-specific path can't run.
/// The sweep's SIGKILL escalation still targets the recorded pid — hard
/// teardown is exactly what it's for.
async fn sigterm_grain(s: &InstanceState, pid: u32) {
    s.log.marker("SIGTERM (graceful stop)");
    // runsc grains: deliver SIGTERM to pid 1 inside the sandbox via the OCI
    // `kill` subcommand. A raw kill(SIGTERM) to the recorded `runsc run` pid
    // never reaches the entrypoint, so its trap/flush never runs and the grain
    // exits uncleanly (failing a state-template seal). The sweep's SIGKILL
    // escalation still targets the recorded pid directly — hard teardown wants
    // exactly that. Fall back to the direct signal if `runsc kill` can't spawn.
    //
    // Copy the stop descriptor out of the RefCell before the await: holding a
    // Ref across `.output().await` would collide with a concurrent
    // borrow_mut (e.g. a relaunch's runsc_stop write) on the single-threaded
    // runtime.
    let stop = s.runsc_stop.borrow().clone();
    if let Some(stop) = stop {
        let out = tokio::process::Command::new(&stop.runsc)
            .args(&stop.global_flags)
            .arg("kill")
            .arg(&stop.container)
            .arg("SIGTERM")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => return,
            Ok(o) => {
                tracing::warn!(
                    container = %stop.container,
                    "graceful stop: `runsc kill` failed ({}): {} — falling back to direct SIGTERM",
                    o.status,
                    String::from_utf8_lossy(&o.stderr).trim(),
                );
            }
            Err(e) => {
                tracing::warn!(
                    container = %stop.container,
                    "graceful stop: could not spawn `runsc kill`: {e} — falling back to direct SIGTERM",
                );
            }
        }
    }
    let target = if s.signal_inner.get() {
        inner_child_pid(pid).unwrap_or(pid)
    } else {
        pid
    };
    // SAFETY: kill(2) on a known pid; a benign failure (already exited)
    // is fine — the reap task is authoritative.
    unsafe {
        if libc::kill(target as libc::pid_t, libc::SIGTERM) != 0 {
            let err = std::io::Error::last_os_error();
            tracing::warn!(pid = target, "graceful stop: SIGTERM failed: {err}");
        }
    }
}

/// The sandboxed entrypoint under a bwrap monitor, via procfs: descend
/// through first-children while they are still `bwrap` (the monitor's
/// child is bwrap's own pid-1 init, which ignores SIGTERM as any
/// handler-less pid 1 does) and return the first non-bwrap descendant —
/// the grain entrypoint. Bounded depth; None if the tree is already
/// tearing down.
fn inner_child_pid(pid: u32) -> Option<u32> {
    let first_child = |p: u32| -> Option<u32> {
        let s = std::fs::read_to_string(format!("/proc/{p}/task/{p}/children")).ok()?;
        s.split_whitespace().next()?.parse().ok()
    };
    let comm = |p: u32| -> String {
        std::fs::read_to_string(format!("/proc/{p}/comm"))
            .map(|c| c.trim().to_string())
            .unwrap_or_default()
    };
    let mut p = first_child(pid)?;
    for _ in 0..4 {
        if comm(p) != "bwrap" {
            return Some(p);
        }
        p = first_child(p)?;
    }
    None
}

/// Derive the OCI grain spec for the gVisor launcher — the bwrap-parity
/// rules, separated from the file-staging + `runsc` Command building so they
/// can be unit-tested. Resolves argv[0] (a bare name via `$PATH`, an absolute
/// path as-is), assembles the bind set so the grain's view matches bwrap's
/// (`/usr` ro behind the merged-usr symlinks, the workspace ro at
/// `/darude/workspace`, the run/state dirs writable, the grain binary at
/// `/darude/bin/<name>` unless it's already under the bound `/usr`, the
/// manifest's extra `binds` ro at their real path), sets the app-dir cwd, and
/// fills the PATH/HOME/NODE_PATH env defaults. Pure but for `$PATH` lookup and
/// the bind-source existence check.
#[allow(clippy::too_many_arguments)]
fn gvisor_oci_spec(
    rootfs: PathBuf,
    command: &[String],
    env: &[(String, String)],
    workspace_root: &std::path::Path,
    run_dir: &std::path::Path,
    state_dir: &std::path::Path,
    app_dir_rel: &str,
    extra_readonly_binds: &[PathBuf],
    proxied_egress: bool,
) -> std::result::Result<OciGrainSpec, String> {
    if command.is_empty() {
        return Err("empty command".into());
    }
    // Resolve argv[0] to an absolute host path, mirroring bwrap: a bare name
    // (e.g. collab-notes' `java`) is looked up on $PATH; an absolute path is
    // used as-is (a `{{workspace}}/...`-substituted release binary, /bin/bash,
    // …).
    let mut argv = command.to_vec();
    let bin = if argv[0].starts_with('/') {
        argv[0].clone()
    } else {
        let resolved = resolve_from_host_path(&argv[0])
            .ok_or_else(|| format!("gVisor tier can't resolve command `{}` on $PATH", argv[0]))?;
        argv[0] = resolved.clone();
        resolved
    };

    // Binds mirror bwrap: host /usr read-only (libs + interpreters), the
    // workspace read-only at /darude/workspace, the state/run dirs writable.
    // The run dir is where the grain binds session.sock, which the host dials
    // via --host-uds.
    let mut binds = vec![
        OciBind { source: "/usr".into(), destination: "/usr".into(), readonly: true },
        OciBind {
            source: workspace_root.to_path_buf(),
            destination: "/darude/workspace".into(),
            readonly: true,
        },
        OciBind { source: run_dir.to_path_buf(), destination: "/darude/run".into(), readonly: false },
        OciBind {
            source: state_dir.to_path_buf(),
            destination: "/darude/state".into(),
            readonly: false,
        },
    ];

    // argv[0]: an executable under /usr (e.g. /usr/bin/node, or a
    // canonicalized /usr/lib/jvm/.../java) is already reachable via the /usr
    // bind; anything else (a workspace-staged release binary, /opt/node,
    // /bin/bash, …) is bound read-only at /darude/bin/<name> and argv[0]
    // rewritten — exactly bwrap's rule, so the grain never sees a host path.
    if !bin.starts_with("/usr/") {
        let name = std::path::Path::new(&bin)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| format!("bad grain binary path {bin}"))?;
        let in_bin = format!("/darude/bin/{name}");
        binds.push(OciBind { source: PathBuf::from(&bin), destination: in_bin.clone(), readonly: true });
        argv[0] = in_bin;
    }

    // Manifest `binds` (extra host paths the grain declares it needs) — bound
    // read-only at their real path, skipping any that don't exist (bwrap uses
    // --ro-bind-try; an OCI bind of a missing source fails the launch).
    let ro_bind_try = |binds: &mut Vec<OciBind>, p: &std::path::Path| {
        if p.is_absolute() && p.exists() {
            binds.push(OciBind {
                source: p.to_path_buf(),
                destination: p.to_string_lossy().into_owned(),
                readonly: true,
            });
        }
    };
    for p in extra_readonly_binds {
        ro_bind_try(&mut binds, p);
    }

    // Proxied-egress grains tunnel HTTPS end-to-end through the local proxy
    // (HTTP CONNECT), so the grain still does TLS itself and needs the host
    // trust store + resolver config — the same /etc paths bwrap binds for an
    // egress grain. (These live under /etc, not the bound /usr.)
    if proxied_egress {
        for p in [
            "/etc/resolv.conf",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/pki",
            "/etc/hosts",
            "/etc/nsswitch.conf",
        ] {
            ro_bind_try(&mut binds, std::path::Path::new(p));
        }
    }

    // Env defaults mirror bwrap's: PATH/HOME so the grain's interpreter and
    // tooling resolve, NODE_PATH so a grain that shells out to `node` (e.g.
    // nodered's start.sh) finds the workspace's modules.
    let mut env = env.to_vec();
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push(("PATH".into(), "/darude/bin:/usr/bin:/bin".into()));
    }
    if !env.iter().any(|(k, _)| k == "HOME") {
        env.push(("HOME".into(), "/darude/state".into()));
    }
    if !env.iter().any(|(k, _)| k == "NODE_PATH") {
        env.push((
            "NODE_PATH".into(),
            format!("/darude/workspace/node_modules:/darude/workspace/{app_dir_rel}/node_modules"),
        ));
    }

    Ok(OciGrainSpec {
        hostname: None,
        rootfs,
        // Binary grains write only to the bound state/run dirs; the staged
        // rootfs stays readonly (no overlay).
        root_readonly: true,
        command: argv,
        env,
        binds,
        // Same cwd as bwrap (--chdir): the grain's app dir under the
        // workspace, so a command's relative paths (`-cp dist`, `./start.sh`)
        // resolve.
        cwd: format!("/darude/workspace/{app_dir_rel}"),
        limits: OciResourceLimits {
            memory_bytes: Some(512 * 1024 * 1024),
            pids: Some(512),
            ..Default::default()
        },
        // Filled by the caller once the cgroup decision is made (it needs the
        // instance id + runtime cgroup probe).
        cgroups_path: None,
        // Binary grains run least-privilege with no caps; the manifest `caps:`
        // opt-in is wired for image grains (the one that needs it bundles its
        // own server — see gvisor_oci_spec_image).
        caps: vec![],
    })
}

/// Build the OCI spec for an **image** grain (the `Image` packaging shape).
/// The unpacked image *is* the rootfs (its own `/usr` + toolchain), so —
/// unlike `gvisor_oci_spec` — nothing of the host is bound in: no host `/usr`,
/// no workspace, no `$PATH` resolution or `/darude/bin` rewrite of argv[0]
/// (the binary lives in the image and runs verbatim). Only the platform's run
/// and state dirs are bound writable: the run dir carries `session.sock` /
/// `http.sock` (the grain ABI), and the state dir is the grain's persistent
/// private storage and `HOME`, so an app's caches/config survive restarts even
/// though the image root is overlay-ephemeral. Pure but for the bind-source
/// existence check.
fn gvisor_oci_spec_image(
    rootfs: PathBuf,
    command: &[String],
    env: &[(String, String)],
    run_dir: &std::path::Path,
    state_dir: &std::path::Path,
    extra_readonly_binds: &[PathBuf],
    bridged: bool,
    caps: &[String],
) -> std::result::Result<OciGrainSpec, String> {
    if command.is_empty() {
        return Err(
            "image runtime requires an explicit command (image CMD/Entrypoint is not read yet)"
                .into(),
        );
    }

    let mut binds = vec![
        OciBind { source: run_dir.to_path_buf(), destination: "/darude/run".into(), readonly: false },
        OciBind {
            source: state_dir.to_path_buf(),
            destination: "/darude/state".into(),
            readonly: false,
        },
    ];

    // A bridged image grain (proxied egress and/or http ingress) is launched
    // under the static bridge: the spawn path has already wrapped argv as
    // `[<bridge-host-path>, <bridge flags…>, --, <image cmd>…]`. The bridge is
    // a host binary, so bind it into the image at /darude/bin and rewrite
    // argv[0] to that in-sandbox path; the *inner* command (after `--`) stays
    // an image path, run by the bridge via the image's own PATH. (An unbridged
    // image runs its argv verbatim — argv[0] lives in the image, nothing of
    // the host is bound.)
    let mut argv = command.to_vec();
    if bridged {
        let in_bin = "/darude/bin/darude-egress-bridge";
        binds.push(OciBind {
            source: PathBuf::from(&argv[0]),
            destination: in_bin.to_string(),
            readonly: true,
        });
        argv[0] = in_bin.to_string();
    }
    // Manifest `binds` (extra host paths) — read-only at their real path,
    // skipping any missing (an OCI bind of a nonexistent source fails launch).
    for p in extra_readonly_binds {
        if p.is_absolute() && p.exists() {
            binds.push(OciBind {
                source: p.to_path_buf(),
                destination: p.to_string_lossy().into_owned(),
                readonly: true,
            });
        }
    }

    // The image provides its own PATH/toolchain, so don't impose the
    // binary-grain defaults. Just ensure HOME + the XDG caches resolve to the
    // persistent state dir (installs/config survive the ephemeral root
    // overlay), and default a conventional PATH only if the manifest set none
    // (OCI needs one to resolve a bare argv[0] like `opencode`).
    let mut env = env.to_vec();
    let ensure = |env: &mut Vec<(String, String)>, k: &str, v: &str| {
        if !env.iter().any(|(ek, _)| ek == k) {
            env.push((k.to_string(), v.to_string()));
        }
    };
    ensure(&mut env, "HOME", "/darude/state");
    ensure(&mut env, "XDG_CACHE_HOME", "/darude/state/cache");
    ensure(&mut env, "XDG_DATA_HOME", "/darude/state/data");
    ensure(&mut env, "XDG_CONFIG_HOME", "/darude/state/config");
    ensure(
        &mut env,
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );

    Ok(OciGrainSpec {
        hostname: None,
        rootfs,
        // The shared image rootfs stays pristine; a runsc overlay backs in-image
        // writes (see `runsc_global_flags`' `overlay`).
        root_readonly: false,
        command: argv,
        env,
        binds,
        // Run from the grain's persistent state (also HOME); the image's own
        // WORKDIR isn't read yet.
        cwd: "/darude/state".into(),
        limits: OciResourceLimits {
            // Heavier than a binary grain: an image bundles a dev toolchain
            // (compilers, language servers) that builds and runs code.
            memory_bytes: Some(2 * 1024 * 1024 * 1024),
            pids: Some(2048),
            ..Default::default()
        },
        cgroups_path: None,
        caps: caps.to_vec(),
    })
}

/// Add a single-uid user namespace to a crun OCI spec for rootless launch:
/// a `user` namespace plus a 1-wide map of container root → the host uid/gid.
/// One identity needs no `/etc/subuid` range or `newuidmap` helper, so an
/// unprivileged platformd can run crun directly (mirrors runsc `--rootless`).
fn apply_rootless_userns(cfg: &mut serde_json::Value, uid: u32, gid: u32) {
    if let Some(ns) = cfg["linux"]["namespaces"].as_array_mut() {
        if !ns.iter().any(|n| n.get("type").and_then(|t| t.as_str()) == Some("user")) {
            ns.push(serde_json::json!({ "type": "user" }));
        }
    }
    cfg["linux"]["uidMappings"] =
        serde_json::json!([{ "containerID": 0, "hostID": uid, "size": 1 }]);
    cfg["linux"]["gidMappings"] =
        serde_json::json!([{ "containerID": 0, "hostID": gid, "size": 1 }]);
}

/// Add a **range-mapped** user namespace to an OCI spec for a rootless grain
/// that drops to a *second* uid inside the sandbox (a bundled server which
/// refuses to run as root — e.g. Outline/miniflux's PostgreSQL drops to uid
/// 999). The single-uid `apply_rootless_userns` maps only container-root → the
/// host uid, so any other container uid is unmapped: the gofer cannot `chown` a
/// host-backed state file to it, and Postgres' `initdb`/server (which require
/// the data dir to be *owned* by the running uid) fail with EACCES. This maps
/// container-root → the host uid (size 1) **plus** container ids `1..=count` →
/// the host's delegated sub-id range, so container uid 999 lands on a real
/// (unprivileged) host sub-uid the gofer can reown. Container-root still maps to
/// the platform uid, so at-rest state owned by container-root stays readable by
/// platformd (the grain normalizes the drop-uid files back to root on clean
/// shutdown). Mirrors how compose grains get multi-uid via podman's
/// range-mapped userns; requires `/etc/subuid`+`/etc/subgid` delegation and the
/// `newuidmap`/`newgidmap` setuid helpers (which runsc invokes).
fn apply_range_userns(
    cfg: &mut serde_json::Value,
    uid: u32,
    gid: u32,
    sub_uid_base: u32,
    sub_uid_count: u32,
    sub_gid_base: u32,
    sub_gid_count: u32,
) {
    if let Some(ns) = cfg["linux"]["namespaces"].as_array_mut() {
        if !ns.iter().any(|n| n.get("type").and_then(|t| t.as_str()) == Some("user")) {
            ns.push(serde_json::json!({ "type": "user" }));
        }
    }
    cfg["linux"]["uidMappings"] = serde_json::json!([
        { "containerID": 0, "hostID": uid, "size": 1 },
        { "containerID": 1, "hostID": sub_uid_base, "size": sub_uid_count },
    ]);
    cfg["linux"]["gidMappings"] = serde_json::json!([
        { "containerID": 0, "hostID": gid, "size": 1 },
        { "containerID": 1, "hostID": sub_gid_base, "size": sub_gid_count },
    ]);
}

/// Look up the login name for a uid via `/etc/passwd` (no libc/unsafe). Used to
/// match a `/etc/subuid` line, which may be keyed by name or by uid.
fn username_for_uid(uid: u32) -> Option<String> {
    let id = uid.to_string();
    for line in std::fs::read_to_string("/etc/passwd").ok()?.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 3 && f[2] == id {
            return Some(f[0].to_string());
        }
    }
    None
}

/// Resolve the contiguous sub-id range delegated to a uid/gid from
/// `/etc/subuid` or `/etc/subgid` (the same files `newuidmap`/`newgidmap`
/// authorize against). Lines are `name-or-id:base:count`. Env overrides win for
/// hosts that delegate ranges differently: `DARUDE_SUBUID_BASE`+
/// `DARUDE_SUBUID_COUNT` (and the `_SUBGID_` pair). Returns `(base, count)`.
fn resolve_subid_range(
    path: &str,
    env_base: &str,
    env_count: &str,
    id: u32,
    name: Option<&str>,
) -> Option<(u32, u32)> {
    if let (Ok(b), Ok(c)) = (std::env::var(env_base), std::env::var(env_count)) {
        if let (Ok(b), Ok(c)) = (b.parse::<u32>(), c.parse::<u32>()) {
            return Some((b, c));
        }
    }
    let id_s = id.to_string();
    for line in std::fs::read_to_string(path).ok()?.lines() {
        let mut it = line.split(':');
        let who = it.next()?;
        let base: u32 = it.next()?.parse().ok()?;
        let count: u32 = it.next()?.parse().ok()?;
        if who == id_s || Some(who) == name {
            return Some((base, count));
        }
    }
    None
}

/// The skopeo source string for a local image: an OCI layout *directory* is
/// `oci:<path>`, a *file* (a `.tar` archive) is `oci-archive:<path>`. Both are
/// copied into a fresh layout we can verify + unpack.
fn oci_copy_source(path: &std::path::Path) -> String {
    if path.is_dir() {
        format!("oci:{}", path.display())
    } else {
        format!("oci-archive:{}", path.display())
    }
}

/// Read the image manifest digest from a staged OCI layout's `index.json`.
/// That digest is exactly what `repo@sha256:<digest>` names, so comparing it
/// to the manifest pin verifies we run the named bytes. Errors if the index is
/// missing/malformed or carries no manifest.
fn read_oci_index_digest(layout_dir: &std::path::Path) -> Result<String> {
    let index = layout_dir.join("index.json");
    let bytes = std::fs::read(&index)
        .with_context(|| format!("read {}", index.display()))?;
    let v: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {}", index.display()))?;
    v.get("manifests")
        .and_then(|m| m.get(0))
        .and_then(|m| m.get("digest"))
        .and_then(|d| d.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("no manifest digest in {}", index.display()))
}

/// Decide whether the gVisor tier can *enforce* the OCI resource limits, and
/// under which cgroup-v2 subtree. Enforcement needs a unified cgroup-v2
/// hierarchy that has *delegated* a writable subtree to platformd — a systemd
/// slice with `Delegate=yes`, or platformd as root on a complete cgroup2 host.
/// Returns that subtree's absolute path (the grain's cgroup nests under it);
/// `None` means "no writable cgroup" → the supervisor passes `--ignore-cgroups`
/// so a limit-less launch degrades gracefully instead of hard-failing (legacy
/// v1 hosts, or rootless without delegation). Reads `proc_self_cgroup` (the
/// contents of `/proc/self/cgroup`) and the files under `sysfs_cgroup`.
/// A manifest id reduced to a legal hostname label (RFC 1123): lowercase
/// alnum + dashes, no leading/trailing dash, <= 63 chars. Empty input
/// (or an id with nothing usable) falls back to "grain".
fn sanitize_hostname(app_id: &str) -> String {
    let mut out: String = app_id
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() { c } else { '-' }
        })
        .collect();
    out.truncate(63);
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() { "grain".into() } else { trimmed }
}

fn cgroup2_enforceable(sysfs_cgroup: &std::path::Path, proc_self_cgroup: &str) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    // A cgroup-v2 unified root carries cgroup.controllers; a v1/hybrid mount
    // (per-controller dirs) does not — we only target the unified hierarchy.
    if !sysfs_cgroup.join("cgroup.controllers").exists() {
        return None;
    }
    // Our own cgroup is the unified ("0::<path>") line of /proc/self/cgroup.
    let rel = proc_self_cgroup.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    let dir = sysfs_cgroup.join(rel.trim_start_matches('/'));
    // The controllers we cap (memory, pids) must be delegated into our subtree
    // — a delegated parent lists them in our cgroup.controllers.
    let ctrls = std::fs::read_to_string(dir.join("cgroup.controllers")).ok()?;
    let has = |c: &str| ctrls.split_whitespace().any(|x| x == c);
    if !has("memory") || !has("pids") {
        return None;
    }
    // And the subtree must be writable, so runsc can create the grain's child
    // cgroup. access(W_OK) reflects the delegation for platformd's (non-root)
    // uid; as root it's always writable, which is the correct answer there.
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    if unsafe { libc::access(c.as_ptr(), libc::W_OK) } != 0 {
        return None;
    }
    // Listed + writable is necessary but NOT sufficient: the controllers must
    // be enableable for children via cgroup.subtree_control, and the kernel's
    // no-internal-process rule forbids exactly that in the environment that
    // passes every check above — a privileged Docker container's root cgroup
    // (the stock deploy), which already hosts processes. There runsc dies at
    // launch writing subtree_control ("operation not supported") and crun's
    // child cgroup never grows a memory.max. Probe what the runtime will do:
    // enabled already, or enableable now, else honestly not enforceable (the
    // caller then launches limit-less, matching the bwrap tier).
    let sub = dir.join("cgroup.subtree_control");
    let enabled = std::fs::read_to_string(&sub).unwrap_or_default();
    let on = |c: &str| enabled.split_whitespace().any(|x| x == c);
    if !(on("memory") && on("pids")) && std::fs::write(&sub, "+memory +pids").is_err() {
        return None;
    }
    Some(if rel.starts_with('/') { rel.to_string() } else { format!("/{rel}") })
}

/// Stage the readonly rootfs skeleton for a gVisor grain: an (almost) empty
/// directory carrying only the merged-usr symlinks (`lib`/`lib64`/`bin`/`sbin`
/// → `usr/…`) and the `/usr` mount point. The host `/usr` is bound over that
/// mount point read-only by the OCI config, so every shared library, dynamic
/// loader, and interpreter resolves through the symlinks — the same layout
/// bwrap gives a grain (`--ro-bind /usr /usr` + the four symlinks), so a
/// grain's `command` runs unmodified. runsc creates the remaining bind-mount
/// points (`/darude/*`, `/proc`, `/dev`) itself.
fn stage_usr_rootfs(rootfs: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    std::fs::create_dir_all(rootfs.join("usr"))?;
    for (link, target) in [
        ("lib", "usr/lib"),
        ("lib64", "usr/lib64"),
        ("bin", "usr/bin"),
        ("sbin", "usr/sbin"),
    ] {
        let link_path = rootfs.join(link);
        // symlink_metadata, not exists(): the link points into the (empty)
        // /usr mount point, so exists() follows the dangling link and reports
        // false, making a re-stage fail with EEXIST.
        if std::fs::symlink_metadata(&link_path).is_err() {
            symlink(target, &link_path)
                .with_context(|| format!("symlink {} → {target}", link_path.display()))?;
        }
    }
    Ok(())
}

/// Decode a scheduled trigger's stored payload (a serialized
/// TriggerValue message) into the neutral `Value` the deliver path
/// builds from. A missing or unreadable payload fires as `Null` rather
/// than skipping the trigger — the schedule is the contract, the
/// payload is best-effort.
fn decode_trigger_payload(bytes: Option<&[u8]>) -> darude_runtime::introspect::Value {
    let Some(bytes) = bytes else {
        return darude_runtime::introspect::Value::Null;
    };
    let reader = match capnp::serialize::read_message(
        bytes,
        capnp::message::ReaderOptions::new(),
    ) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("schedule: payload decode (read_message): {e}");
            return darude_runtime::introspect::Value::Null;
        }
    };
    let root = match reader.get_root::<darude_wire::trigger_v1_capnp::trigger_value::Reader>() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("schedule: payload decode (get_root): {e}");
            return darude_runtime::introspect::Value::Null;
        }
    };
    darude_runtime::trigger::read_trigger_value(root)
        .unwrap_or(darude_runtime::introspect::Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{GrainConfig, HibernatePolicy, Manifest, RuntimeSpec};
    use crate::snapshot::SupervisorSnapshot;
    use darude_broker::{Broker, Db};
    use std::collections::BTreeMap;

    #[test]
    fn stage_usr_rootfs_lays_merged_usr_symlinks() {
        let dir = std::env::temp_dir().join(format!("darude-stage-{}", uuid::Uuid::new_v4()));
        let rootfs = dir.join("rootfs");
        stage_usr_rootfs(&rootfs).unwrap();
        // The /usr mount point exists (host /usr binds over it) and is a real
        // directory, not a symlink.
        assert!(rootfs.join("usr").is_dir(), "usr mount point staged");
        // The four merged-usr links point into usr/ so libs/interpreters
        // resolve through the bound /usr.
        for (link, target) in [("lib", "usr/lib"), ("lib64", "usr/lib64"), ("bin", "usr/bin"), ("sbin", "usr/sbin")] {
            let meta = std::fs::symlink_metadata(rootfs.join(link)).unwrap();
            assert!(meta.file_type().is_symlink(), "{link} is a symlink");
            assert_eq!(std::fs::read_link(rootfs.join(link)).unwrap(), std::path::Path::new(target));
        }
        // Idempotent: a second call over the same rootfs is fine.
        stage_usr_rootfs(&rootfs).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- gVisor OCI spec derivation (bwrap parity) --------------------

    fn gspec(command: &[&str], binds: &[&str]) -> OciGrainSpec {
        gspec_egress(command, binds, false)
    }

    fn gspec_egress(command: &[&str], binds: &[&str], egress: bool) -> OciGrainSpec {
        gvisor_oci_spec(
            PathBuf::from("/bundle/rootfs"),
            &command.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &[("DARUDE_SESSION_SOCKET".into(), "/darude/run/session.sock".into())],
            std::path::Path::new("/ws"),
            std::path::Path::new("/data/run"),
            std::path::Path::new("/data/state"),
            "apps/demo",
            &binds.iter().map(PathBuf::from).collect::<Vec<_>>(),
            egress,
        )
        .unwrap()
    }

    fn bind_to<'a>(spec: &'a OciGrainSpec, dest: &str) -> Option<&'a OciBind> {
        spec.binds.iter().find(|b| b.destination == dest)
    }

    #[test]
    fn gvisor_spec_mirrors_bwrap_view() {
        // A workspace-staged release binary (the catalog's common shape).
        let spec = gspec(&["/ws/platformd-rs/target/release/llm-fake"], &[]);
        // /usr ro + workspace ro + run/state writable, the bwrap layout.
        assert!(bind_to(&spec, "/usr").unwrap().readonly);
        let ws = bind_to(&spec, "/darude/workspace").unwrap();
        assert_eq!(ws.source, PathBuf::from("/ws"));
        assert!(ws.readonly);
        assert!(!bind_to(&spec, "/darude/run").unwrap().readonly);
        assert!(!bind_to(&spec, "/darude/state").unwrap().readonly);
        // The grain binary (not under /usr) is bound at /darude/bin/<name> and
        // argv[0] rewritten so the grain never sees a host path.
        let staged = bind_to(&spec, "/darude/bin/llm-fake").unwrap();
        assert_eq!(staged.source, PathBuf::from("/ws/platformd-rs/target/release/llm-fake"));
        assert!(staged.readonly);
        assert_eq!(spec.command, vec!["/darude/bin/llm-fake".to_string()]);
        // cwd is the app dir under the workspace (bwrap's --chdir).
        assert_eq!(spec.cwd, "/darude/workspace/apps/demo");
        // Untrusted-tier resource caps are always present.
        assert_eq!(spec.limits.memory_bytes, Some(512 * 1024 * 1024));
        assert_eq!(spec.limits.pids, Some(512));
    }

    #[test]
    fn gvisor_spec_keeps_usr_argv0_unbound() {
        // An interpreter under the bound /usr (e.g. /usr/bin/node) needs no
        // separate bind and argv[0] is left intact.
        let spec = gspec(&["/usr/bin/node", "dist/server.js"], &[]);
        assert!(bind_to(&spec, "/darude/bin/node").is_none(), "no redundant bind for /usr argv0");
        assert_eq!(spec.command, vec!["/usr/bin/node".to_string(), "dist/server.js".to_string()]);
        // NODE_PATH default points at the workspace module dirs.
        let np = spec.env.iter().find(|(k, _)| k == "NODE_PATH").unwrap();
        assert_eq!(np.1, "/darude/workspace/node_modules:/darude/workspace/apps/demo/node_modules");
    }

    #[test]
    fn gvisor_spec_resolves_bare_argv0_on_path() {
        // collab-notes' `[java, -cp, dist, Main]` shape: a bare command name
        // resolves on $PATH (use /bin/sh which is on every host's PATH), the
        // rest of argv is preserved, and cwd makes `-cp dist` resolvable.
        let spec = gvisor_oci_spec(
            PathBuf::from("/bundle/rootfs"),
            &["sh".into(), "-c".into(), "true".into()],
            &[],
            std::path::Path::new("/ws"),
            std::path::Path::new("/data/run"),
            std::path::Path::new("/data/state"),
            "apps/demo",
            &[],
            false,
        )
        .unwrap();
        // argv[0] became an absolute, existing path (canonicalized, so `sh`
        // may resolve through its symlink to e.g. dash — that's fine); the
        // trailing args are untouched.
        assert!(spec.command[0].starts_with('/'), "argv0 resolved to abs path: {}", spec.command[0]);
        assert!(std::path::Path::new(&spec.command[0]).is_file(), "argv0 is a real binary");
        assert_eq!(&spec.command[1..], &["-c".to_string(), "true".to_string()]);
    }

    #[test]
    fn gvisor_spec_binds_existing_manifest_binds_only() {
        // Manifest binds that exist are mounted ro at their real path; a
        // missing one is skipped (an OCI bind of a missing source would fail
        // the whole launch — bwrap uses --ro-bind-try for the same reason).
        let spec = gspec(&["/usr/bin/node", "x.js"], &["/etc", "/no/such/path/xyz"]);
        let etc = bind_to(&spec, "/etc").expect("existing manifest bind mounted");
        assert!(etc.readonly);
        assert!(bind_to(&spec, "/no/such/path/xyz").is_none(), "missing bind skipped");
    }

    #[test]
    fn gvisor_spec_egress_binds_host_trust_store() {
        // A proxied-egress grain tunnels HTTPS through the local proxy and
        // verifies TLS itself, so the host cert store (under /etc, not the
        // bound /usr) comes along — only the paths that exist on this host.
        let plain = gspec_egress(&["/usr/bin/node", "x.js"], &[], false);
        assert!(bind_to(&plain, "/etc/ssl").is_none(), "no egress → no /etc/ssl bind");
        let eg = gspec_egress(&["/usr/bin/node", "x.js"], &[], true);
        // /etc/ssl exists on essentially every host; assert it's bound ro.
        if std::path::Path::new("/etc/ssl").exists() {
            assert!(bind_to(&eg, "/etc/ssl").unwrap().readonly, "host trust store bound ro");
        }
        // Every /etc/* egress bind that landed corresponds to a real host
        // path (the existence filter ran); a missing one is never fabricated.
        for b in eg.binds.iter().filter(|b| b.destination.starts_with("/etc/")) {
            assert!(std::path::Path::new(&b.source).exists(), "fabricated bind {}", b.destination);
        }
    }

    #[test]
    fn gvisor_spec_rejects_empty_command() {
        let err = gvisor_oci_spec(
            PathBuf::from("/r"),
            &[],
            &[],
            std::path::Path::new("/ws"),
            std::path::Path::new("/run"),
            std::path::Path::new("/state"),
            "apps/demo",
            &[],
            false,
        )
        .unwrap_err();
        assert!(err.contains("empty command"), "got: {err}");
    }

    // ---- gVisor OCI spec derivation (image packaging) -----------------

    fn ispec(command: &[&str], binds: &[&str]) -> OciGrainSpec {
        ispec_egress(command, binds, false)
    }

    fn ispec_egress(command: &[&str], binds: &[&str], proxied_egress: bool) -> OciGrainSpec {
        gvisor_oci_spec_image(
            PathBuf::from("/cache/images/sha256-abc/rootfs"),
            &command.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &[("DARUDE_SESSION_SOCKET".into(), "/darude/run/session.sock".into())],
            std::path::Path::new("/data/run"),
            std::path::Path::new("/data/state"),
            &binds.iter().map(PathBuf::from).collect::<Vec<_>>(),
            proxied_egress,
            &[],
        )
        .unwrap()
    }

    #[test]
    fn image_spec_binds_only_run_and_state() {
        let spec = ispec(&["opencode", "serve"], &[]);
        // The image *is* the rootfs: no host /usr, no workspace, no
        // /darude/bin staging of argv[0] (it runs verbatim).
        assert!(bind_to(&spec, "/usr").is_none(), "image carries its own /usr");
        assert!(bind_to(&spec, "/darude/workspace").is_none(), "no workspace bind");
        assert!(bind_to(&spec, "/darude/bin/opencode").is_none(), "no argv0 staging");
        assert_eq!(spec.command, vec!["opencode".to_string(), "serve".to_string()]);
        // Only run + state are bound, both writable.
        assert!(!bind_to(&spec, "/darude/run").unwrap().readonly);
        assert!(!bind_to(&spec, "/darude/state").unwrap().readonly);
        assert_eq!(spec.rootfs, PathBuf::from("/cache/images/sha256-abc/rootfs"));
    }

    #[test]
    fn image_spec_root_is_overlay_writable() {
        // The shared image rootfs is never mutated: the OCI root is writable
        // via a runsc overlay, so root_readonly is false (a binary grain's is
        // true).
        let spec = ispec(&["opencode"], &[]);
        assert!(!spec.root_readonly, "image root is overlay-writable");
        let cfg = darude_sandbox::build_oci_config(&spec);
        assert_eq!(cfg["root"]["readonly"], serde_json::json!(false));
    }

    #[test]
    fn image_spec_points_home_and_caches_at_state() {
        // Persistent caches/config land in the bound state dir so they survive
        // the ephemeral root overlay across restarts.
        let spec = ispec(&["opencode"], &[]);
        let get = |k: &str| spec.env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());
        assert_eq!(get("HOME").as_deref(), Some("/darude/state"));
        assert_eq!(get("XDG_CACHE_HOME").as_deref(), Some("/darude/state/cache"));
        assert!(get("PATH").is_some(), "a PATH is defaulted for bare argv0");
        assert_eq!(spec.cwd, "/darude/state");
    }

    #[test]
    fn image_spec_keeps_manifest_env_over_defaults() {
        // A manifest-supplied HOME/PATH wins over the defaults.
        let spec = gvisor_oci_spec_image(
            PathBuf::from("/r"),
            &["app".into()],
            &[("HOME".into(), "/work".into()), ("PATH".into(), "/opt/bin".into())],
            std::path::Path::new("/run"),
            std::path::Path::new("/state"),
            &[],
            false,
            &[],
        )
        .unwrap();
        let get = |k: &str| spec.env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone());
        assert_eq!(get("HOME").as_deref(), Some("/work"));
        assert_eq!(get("PATH").as_deref(), Some("/opt/bin"));
    }

    #[test]
    fn image_spec_egress_binds_and_rewrites_bridge() {
        // The spawn path wraps argv as [<bridge host path>, --listen, …, --,
        // <image cmd>…]. The image spec binds the host bridge into the image
        // and rewrites argv[0] to the in-sandbox path; the inner command is
        // left as an image path.
        let spec = ispec_egress(
            &[
                "/ws/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge",
                "--listen",
                "127.0.0.1:3128",
                "--uds",
                "/darude/run/egress.sock",
                "--",
                "opencode",
                "serve",
            ],
            &[],
            true,
        );
        let bridge = bind_to(&spec, "/darude/bin/darude-egress-bridge").expect("bridge bound");
        assert!(bridge.readonly);
        assert_eq!(
            bridge.source,
            PathBuf::from("/ws/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge")
        );
        assert_eq!(spec.command[0], "/darude/bin/darude-egress-bridge");
        // The inner image command survives untouched.
        assert_eq!(&spec.command[spec.command.len() - 2..], &["opencode".to_string(), "serve".to_string()]);
        // No host /etc bind: the image carries its own CA trust store.
        assert!(bind_to(&spec, "/etc/ssl").is_none());
    }

    #[test]
    fn image_spec_rejects_empty_command() {
        let err = gvisor_oci_spec_image(
            PathBuf::from("/r"),
            &[],
            &[],
            std::path::Path::new("/run"),
            std::path::Path::new("/state"),
            &[],
            false,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("explicit command"), "got: {err}");
    }

    // ---- image source transport + digest verification -----------------

    #[test]
    fn oci_copy_source_picks_transport_by_kind() {
        let dir = std::env::temp_dir().join(format!("darude-oci-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory is an OCI layout (oci:); a file is an archive (oci-archive:).
        assert_eq!(oci_copy_source(&dir), format!("oci:{}", dir.display()));
        let file = dir.join("img.tar");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(oci_copy_source(&file), format!("oci-archive:{}", file.display()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_oci_index_digest_reads_manifest_digest() {
        let dir = std::env::temp_dir().join(format!("darude-idx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.json"),
            r#"{"schemaVersion":2,"manifests":[{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:abc123","size":349}]}"#,
        )
        .unwrap();
        assert_eq!(read_oci_index_digest(&dir).unwrap(), "sha256:abc123");
        // Missing index → error.
        let empty = std::env::temp_dir().join(format!("darude-idx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&empty).unwrap();
        assert!(read_oci_index_digest(&empty).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn rootless_userns_adds_single_uid_map() {
        // crun host-kernel image launch, rootless: a user namespace + a 1-wide
        // container-root→host-uid map, added on top of the base spec's
        // namespaces (which already has pid/net/ipc/uts/mount).
        let spec = ispec(&["/bin/true"], &[]);
        let mut cfg = darude_sandbox::build_oci_config(&spec);
        apply_rootless_userns(&mut cfg, 1000, 1000);
        let ns: Vec<&str> = cfg["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert!(ns.contains(&"user"), "user ns added: {ns:?}");
        assert!(ns.contains(&"network"), "network ns retained (empty netns)");
        assert_eq!(cfg["linux"]["uidMappings"][0]["hostID"], 1000);
        assert_eq!(cfg["linux"]["uidMappings"][0]["containerID"], 0);
        assert_eq!(cfg["linux"]["uidMappings"][0]["size"], 1);
        assert_eq!(cfg["linux"]["gidMappings"][0]["hostID"], 1000);
        // Idempotent: a second apply doesn't duplicate the user ns.
        apply_rootless_userns(&mut cfg, 1000, 1000);
        let users = cfg["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["type"].as_str() == Some("user"))
            .count();
        assert_eq!(users, 1, "user ns not duplicated");
    }

    #[test]
    fn range_userns_maps_second_uid_into_subid_range() {
        // Multi-uid grain (CAP_SETUID): container-root → host uid (size 1) plus
        // container 1.. → the delegated sub-id range, so a drop-uid like 999
        // lands on a real host sub-uid the gofer can chown.
        let spec = ispec(&["/bin/true"], &[]);
        let mut cfg = darude_sandbox::build_oci_config(&spec);
        apply_range_userns(&mut cfg, 1000, 1000, 100_000, 65_536, 200_000, 65_536);
        let ns: Vec<&str> = cfg["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["type"].as_str().unwrap())
            .collect();
        assert!(ns.contains(&"user"), "user ns added: {ns:?}");
        let um = cfg["linux"]["uidMappings"].as_array().unwrap();
        assert_eq!(um.len(), 2, "root map + sub-uid range");
        assert_eq!(um[0]["containerID"], 0);
        assert_eq!(um[0]["hostID"], 1000);
        assert_eq!(um[0]["size"], 1);
        assert_eq!(um[1]["containerID"], 1);
        assert_eq!(um[1]["hostID"], 100_000);
        assert_eq!(um[1]["size"], 65_536);
        // container uid 999 resolves to host 100_000 + (999 - 1) = 100_998.
        assert_eq!(cfg["linux"]["gidMappings"][1]["hostID"], 200_000);
    }

    #[test]
    fn subid_range_parses_by_name_or_uid_and_env_override() {
        let dir = std::env::temp_dir().join(format!("darude-subid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("subuid");
        std::fs::write(&f, "ubuntu:100000:65536\n1000:500000:1000\n").unwrap();
        let p = f.to_string_lossy();
        // Match by name.
        assert_eq!(
            resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 1234, Some("ubuntu")),
            Some((100_000, 65_536))
        );
        // Match by uid string when the name doesn't match.
        assert_eq!(
            resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 1000, Some("nobody")),
            Some((500_000, 1000))
        );
        // No match → None.
        assert_eq!(
            resolve_subid_range(&p, "DARUDE_NOPE_BASE", "DARUDE_NOPE_COUNT", 4242, Some("ghost")),
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- cgroup-v2 enforcement detection ------------------------------

    /// Build a synthetic /sys/fs/cgroup tree: `root_ctrls` at the unified root
    /// (None → not a cgroup2 mount), and our own subtree at `rel` exposing
    /// `sub_ctrls`. Returns the temp sysfs root.
    fn fake_cgroupfs(root_ctrls: Option<&str>, rel: &str, sub_ctrls: Option<&str>) -> PathBuf {
        let root = std::env::temp_dir().join(format!("darude-cg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        if let Some(c) = root_ctrls {
            std::fs::write(root.join("cgroup.controllers"), c).unwrap();
        }
        let dir = root.join(rel.trim_start_matches('/'));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(c) = sub_ctrls {
            std::fs::write(dir.join("cgroup.controllers"), c).unwrap();
        }
        root
    }

    #[test]
    fn cgroup2_enforceable_accepts_delegated_subtree() {
        let root = fake_cgroupfs(Some("cpuset cpu memory pids"), "/user.slice/platformd.scope", Some("memory pids cpu"));
        let got = cgroup2_enforceable(&root, "0::/user.slice/platformd.scope\n1:name=systemd:/legacy\n");
        // Returns our subtree path; the supervisor nests grain-<id> under it.
        assert_eq!(got.as_deref(), Some("/user.slice/platformd.scope"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cgroup2_enforceable_rejects_v1_and_undelegated() {
        // No unified root cgroup.controllers → legacy/hybrid v1 → None.
        let root = fake_cgroupfs(None, "/some/path", Some("memory pids"));
        assert!(cgroup2_enforceable(&root, "0::/some/path\n").is_none());
        let _ = std::fs::remove_dir_all(&root);

        // cgroup2, but the controllers we cap aren't delegated into our
        // subtree → can't enforce mem/pids → None.
        let root = fake_cgroupfs(Some("memory pids"), "/u/p", Some("cpuset"));
        assert!(cgroup2_enforceable(&root, "0::/u/p\n").is_none());
        let _ = std::fs::remove_dir_all(&root);

        // cgroup2 root present but our subtree dir doesn't exist (no
        // cgroup.controllers to read) → None.
        let root = fake_cgroupfs(Some("memory pids"), "/exists", Some("memory pids"));
        assert!(cgroup2_enforceable(&root, "0::/does/not/exist\n").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn dummy_grain(hibernate: Option<HibernatePolicy>) -> GrainConfig {
        GrainConfig {
            id: "main".into(),
            name: None,
            auto_start: true,
            runtime: RuntimeSpec::Command {
                command: vec!["/bin/true".into()],
                binds: vec![],
            },
            routes: vec![],
            api: None,
            hooks: Default::default(),
            requires: BTreeMap::new(),
            rights: vec![],
            hibernate,
            service_worker: None,
            offer_to: None,
            template: None,
            caps: vec![],
            ready_secs: None,
        }
    }

    fn dummy_manifest(hibernate: Option<HibernatePolicy>) -> Manifest {
        Manifest {
            id: "test-app".into(),
            name: "Test".into(),
            version: "0.0.0".into(),
            hidden: false,
            icon: None,
            grains: vec![dummy_grain(hibernate)],
            default_grain: crate::manifest::DEFAULT_GRAIN_ID.into(),
            config: vec![],
        }
    }

    fn dummy_state(
        id: &str,
        status: InstanceStatus,
        last_seen_secs_ago: u64,
        pid: Option<u32>,
        hibernate: Option<HibernatePolicy>,
    ) -> Rc<InstanceState> {
        let now = std::time::Instant::now();
        let last_seen = now
            .checked_sub(std::time::Duration::from_secs(last_seen_secs_ago))
            .unwrap_or(now);
        Rc::new(InstanceState {
            row: AppInstanceRow {
                id: id.into(),
                package_id: "pkg".into(),
                name: id.into(),
                state_path: "/tmp".into(),
                route_path: "/x/".into(),
                status: "ready".into(),
                created_at: 0,
                route_host: None,
                grain_id: "main".into(),
            },
            manifest: dummy_manifest(hibernate.clone()),
            grain: dummy_grain(hibernate),
            app_dir_rel: ".".into(),
            run_dir: "/tmp".into(),
            http_socket_path: None,
            egress: false,
            status: RefCell::new(status),
            status_change: Notify::new(),
            last_seen_at: RefCell::new(last_seen),
            pid: RefCell::new(pid),
            kill_deadline: RefCell::new(None),
            active_calls: RefCell::new(0),
            sigkilled: std::cell::Cell::new(false),
            signal_inner: std::cell::Cell::new(false),
            runsc_stop: RefCell::new(None),
            last_exit: RefCell::new(None),
            crash_strikes: std::cell::Cell::new(0),
            last_crash_at: std::cell::Cell::new(None),
            log: Rc::new(crate::grain_log::GrainLog::open(
                &std::env::temp_dir().join(format!("darude-suptest-{}", uuid::Uuid::new_v4())),
                None,
            )),
            started_at: std::time::Instant::now(),
        })
    }

    fn fresh_supervisor() -> Rc<Supervisor> {
        let db = Db::memory().unwrap();
        let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
        Rc::new(Supervisor::new(
            db,
            broker,
            "/tmp/darude-test".into(),
            "/tmp".into(),
            SupervisorSnapshot::new(),
            "http".into(),
            "localhost".into(),
        ))
    }

    /// The hibernation sweep targets the right instances:
    /// - Ready + idle + hibernate-policy + alive pid → SIGTERM (and
    ///   transition to Stopping).
    /// - Anything Stopped/Starting → leave alone.
    /// - No hibernate policy → the platform default threshold applies
    ///   (an instance inside it is left alone).
    /// - Within idle threshold → leave alone.
    /// We test by running a single sweep iteration and inspecting
    /// status transitions; the SIGTERM target is fork()ed in-test
    /// so we don't kill anything we care about.
    #[test]
    fn hibernation_sweep_only_signals_eligible_instances() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();

            // 1. Eligible: Ready, idle 120s, policy idle_secs=60,
            //    alive pid (we fork a "sleep" so SIGTERM has a real
            //    target and doesn't trigger a stray-kill warning).
            let mut sleeper = tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = sleeper.id();
            sup.state.borrow_mut().insert(
                "should-hibernate".into(),
                dummy_state(
                    "should-hibernate",
                    InstanceStatus::Ready,
                    120,
                    pid,
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );

            // 2. Ineligible: Ready but recent.
            sup.state.borrow_mut().insert(
                "recent".into(),
                dummy_state(
                    "recent",
                    InstanceStatus::Ready,
                    5,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );

            // 3. Ineligible: no policy → the platform default (1h)
            //    applies, and 120s idle is well inside it.
            sup.state.borrow_mut().insert(
                "no-policy".into(),
                dummy_state(
                    "no-policy",
                    InstanceStatus::Ready,
                    120,
                    Some(99999),
                    None,
                ),
            );

            // 4. Ineligible: idle + policy but not Ready.
            sup.state.borrow_mut().insert(
                "stopping".into(),
                dummy_state(
                    "stopping",
                    InstanceStatus::Stopping,
                    120,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );

            // Run a single sweep iteration manually. We can't call
            // hibernation_sweep_loop directly (it loops); inline its
            // body once.
            let now = std::time::Instant::now();
            let snapshot: Vec<Rc<InstanceState>> =
                sup.state.borrow().values().cloned().collect();
            for s in snapshot {
                let idle_limit = sup.hibernate_idle_secs(&s.grain);
                if idle_limit == 0 {
                    continue;
                }
                if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                    continue;
                }
                let idle = now.duration_since(*s.last_seen_at.borrow());
                if idle < std::time::Duration::from_secs(idle_limit) {
                    continue;
                }
                let Some(pid) = *s.pid.borrow() else {
                    continue;
                };
                *s.status.borrow_mut() = InstanceStatus::Stopping;
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }

            // Only the eligible instance transitions.
            assert!(matches!(
                *sup.state.borrow()["should-hibernate"].status.borrow(),
                InstanceStatus::Stopping
            ));
            assert!(matches!(
                *sup.state.borrow()["recent"].status.borrow(),
                InstanceStatus::Ready
            ));
            assert!(matches!(
                *sup.state.borrow()["no-policy"].status.borrow(),
                InstanceStatus::Ready
            ));
            assert!(matches!(
                *sup.state.borrow()["stopping"].status.borrow(),
                InstanceStatus::Stopping
            ));

            // Reap the sleeper so we don't leak a zombie.
            let _ = sleeper.wait().await;
        });
    }

    /// An instance with active in-flight calls must NOT be
    /// hibernated, even if its last_seen_at predates the idle
    /// threshold (long-running streams scenario). The sweep checks
    /// active_calls > 0 and skips.
    #[test]
    fn hibernation_sweep_skips_busy_instances() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();

            // Both instances are idle-and-overdue. The "busy" one
            // has active_calls=1; the "free" one has active_calls=0.
            let busy = dummy_state(
                "busy",
                InstanceStatus::Ready,
                300,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            );
            *busy.active_calls.borrow_mut() = 1;
            let free = dummy_state(
                "free",
                InstanceStatus::Ready,
                300,
                Some(99999),
                Some(HibernatePolicy { idle_secs: 60 }),
            );
            sup.state.borrow_mut().insert("busy".into(), busy);
            sup.state.borrow_mut().insert("free".into(), free);

            // Inline one sweep iteration (same body as the loop).
            // We don't actually SIGTERM (pid 99999 is bogus) — we
            // only want to observe the status transition.
            let now = std::time::Instant::now();
            let snapshot: Vec<Rc<InstanceState>> =
                sup.state.borrow().values().cloned().collect();
            for s in snapshot {
                let idle_limit = sup.hibernate_idle_secs(&s.grain);
                if idle_limit == 0
                    || !matches!(*s.status.borrow(), InstanceStatus::Ready)
                {
                    continue;
                }
                let idle = now.duration_since(*s.last_seen_at.borrow());
                if idle < std::time::Duration::from_secs(idle_limit) {
                    continue;
                }
                if *s.active_calls.borrow() > 0 {
                    continue;
                }
                if s.pid.borrow().is_none() {
                    continue;
                }
                *s.status.borrow_mut() = InstanceStatus::Stopping;
            }

            // Busy instance kept Ready; free one transitioned.
            assert!(matches!(
                *sup.state.borrow()["busy"].status.borrow(),
                InstanceStatus::Ready
            ));
            assert!(matches!(
                *sup.state.borrow()["free"].status.borrow(),
                InstanceStatus::Stopping
            ));
        });
    }

    /// Hibernation is the platform default: a grain with NO
    /// `hibernate:` policy falls under the platform-wide idle
    /// threshold, and only an explicit `idle_secs: 0` opts a grain
    /// out. (Shrinks the default so the test doesn't idle for an
    /// hour.)
    #[test]
    fn hibernation_default_applies_without_policy() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            sup.default_hibernate_idle_secs.set(60);

            // Both idle 120s > the 60s default. "defaulted" has no
            // policy; "opted-out" says idle_secs: 0 explicitly.
            sup.state.borrow_mut().insert(
                "defaulted".into(),
                dummy_state("defaulted", InstanceStatus::Ready, 120, Some(99999), None),
            );
            sup.state.borrow_mut().insert(
                "opted-out".into(),
                dummy_state(
                    "opted-out",
                    InstanceStatus::Ready,
                    120,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 0 }),
                ),
            );

            // Inline one sweep iteration (same body as the loop),
            // stopping short of the actual SIGTERM (pid is bogus).
            let now = std::time::Instant::now();
            let snapshot: Vec<Rc<InstanceState>> =
                sup.state.borrow().values().cloned().collect();
            for s in snapshot {
                let idle_limit = sup.hibernate_idle_secs(&s.grain);
                if idle_limit == 0
                    || !matches!(*s.status.borrow(), InstanceStatus::Ready)
                {
                    continue;
                }
                let idle = now.duration_since(*s.last_seen_at.borrow());
                if idle < std::time::Duration::from_secs(idle_limit) {
                    continue;
                }
                if *s.active_calls.borrow() > 0 {
                    continue;
                }
                if s.pid.borrow().is_none() {
                    continue;
                }
                *s.status.borrow_mut() = InstanceStatus::Stopping;
            }

            assert!(matches!(
                *sup.state.borrow()["defaulted"].status.borrow(),
                InstanceStatus::Stopping
            ));
            assert!(matches!(
                *sup.state.borrow()["opted-out"].status.borrow(),
                InstanceStatus::Ready
            ));
        });
    }

    /// SupervisorStarter::note_call_start increments active_calls;
    /// dropping the guard decrements AND bumps last_seen_at. Both
    /// invariants matter — the count protects mid-call, the bump
    /// protects right-after-call.
    #[test]
    fn call_guard_increments_and_bumps_on_drop() {
        use crate::rpc::InstanceStarter;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            sup.state.borrow_mut().insert(
                "tracked".into(),
                dummy_state(
                    "tracked",
                    InstanceStatus::Ready,
                    1000,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );
            let starter = SupervisorStarter { sup: sup.clone() };
            let before = *sup.state.borrow()["tracked"].last_seen_at.borrow();

            let guard = starter.note_call_start("tracked");
            assert_eq!(*sup.state.borrow()["tracked"].active_calls.borrow(), 1);
            drop(guard);
            assert_eq!(*sup.state.borrow()["tracked"].active_calls.borrow(), 0);

            let after = *sup.state.borrow()["tracked"].last_seen_at.borrow();
            assert!(after > before, "Drop should bump last_seen_at");
        });
    }

    /// SIGTERM-then-SIGKILL escalation: a grain that ignores SIGTERM
    /// gets force-killed after HIBERNATE_GRACE elapses. We use a
    /// shell that traps SIGTERM as a no-op + sleeps; without
    /// escalation it would survive the sweep indefinitely.
    #[test]
    fn hibernation_sweep_sigkills_after_grace() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();

            // Spawn a process that explicitly SIG_IGNs SIGTERM at
            // the kernel level (so it'll survive until SIGKILL).
            // `sh -c 'trap "" TERM; sleep'` is unreliable because
            // the shell foreground-waits on sleep, which doesn't
            // share the trap. Python's signal.SIG_IGN is sticky
            // and applies to the whole process.
            let mut sigterm_ignorer = tokio::process::Command::new("python3")
                .arg("-c")
                .arg("import signal, sys, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); sys.stdout.write('READY\\n'); sys.stdout.flush(); time.sleep(30)")
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let pid = sigterm_ignorer.id();
            // Wait for the child to confirm the SIGTERM handler is installed
            // — it prints READY *after* signal.SIG_IGN — instead of a fixed
            // sleep that races Python startup on a cold/loaded CI runner (the
            // race would let SIGTERM land while the default terminate action
            // is still in effect, killing the process and flaking the test).
            {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let stdout = sigterm_ignorer.stdout.take().unwrap();
                let mut lines = BufReader::new(stdout).lines();
                let ready = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    lines.next_line(),
                )
                .await;
                assert!(
                    matches!(&ready, Ok(Ok(Some(l))) if l == "READY"),
                    "python helper didn't signal readiness: {ready:?}"
                );
            }
            sup.state.borrow_mut().insert(
                "wedged".into(),
                dummy_state(
                    "wedged",
                    InstanceStatus::Ready,
                    300,
                    pid,
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );

            // Tick 1: eligible → SIGTERM + record kill_deadline.
            let t0 = std::time::Instant::now();
            sup.hibernation_sweep_once(t0).await;
            assert!(matches!(
                *sup.state.borrow()["wedged"].status.borrow(),
                InstanceStatus::Stopping
            ));
            assert!(
                sup.state.borrow()["wedged"].kill_deadline.borrow().is_some(),
                "kill_deadline should be set after SIGTERM"
            );

            // The process is still alive — SIGTERM was trapped to
            // /dev/null. Give the kernel a beat to deliver the
            // signal (and have it be ignored) before we check.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                sigterm_ignorer.try_wait().unwrap().is_none(),
                "process should have survived SIGTERM"
            );

            // Tick 2 BEFORE grace elapsed → no SIGKILL yet.
            sup.hibernation_sweep_once(t0 + std::time::Duration::from_secs(1)).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                sigterm_ignorer.try_wait().unwrap().is_none(),
                "process should still be alive before grace expires"
            );

            // Tick 3 PAST grace → SIGKILL.
            sup.hibernation_sweep_once(t0 + HIBERNATE_GRACE + std::time::Duration::from_secs(1)).await;
            // The kernel takes a moment to deliver the kill.
            for _ in 0..50 {
                if sigterm_ignorer.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let status = sigterm_ignorer.try_wait().unwrap();
            assert!(
                status.is_some(),
                "SIGKILL should have terminated the wedged process"
            );

            // Simulate the reap path: a real reap task would do this
            // after observing the exit. We do it manually to confirm
            // the state machine settles.
            {
                let s = sup.state.borrow()["wedged"].clone();
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                *s.pid.borrow_mut() = None;
                *s.kill_deadline.borrow_mut() = None;
            }
        });
    }

    /// Wake-during-terminate: a caller invoking ensure_running
    /// while the sweep has SIGTERM'd but the reap hasn't fired
    /// yet must NOT spawn a new bwrap on top of the old one. The
    /// fix: ensure_running blocks until status leaves Stopping,
    /// THEN proceeds to start cleanly.
    #[test]
    fn ensure_running_during_stopping_waits_for_stopped() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            sup.state.borrow_mut().insert(
                "in-shutdown".into(),
                dummy_state(
                    "in-shutdown",
                    InstanceStatus::Stopping,
                    0,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );

            // ensure_running on a Stopping instance should block on
            // the status_change Notify. Drive it in a spawned task
            // so we can assert it hasn't completed yet.
            let sup_clone = sup.clone();
            let ensure_task = tokio::task::spawn_local(async move {
                // This will fail at the load-row-from-DB step (no
                // row exists in this test setup) — that's fine.
                // We're checking that it BLOCKED on Stopping first
                // rather than calling start_instance prematurely.
                let _ = sup_clone.ensure_running("in-shutdown").await;
            });

            // Yield a few times to let the task park on the notify.
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(
                !ensure_task.is_finished(),
                "ensure_running should be parked while status==Stopping"
            );

            // Externally transition Stopping → Stopped + notify, the
            // way a real reaper would.
            {
                let s = sup.state.borrow()["in-shutdown"].clone();
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                *s.pid.borrow_mut() = None;
                *s.kill_deadline.borrow_mut() = None;
                s.status_change.notify_waiters();
            }

            // Now the task should advance past the Stopping wait
            // and attempt the (test-doomed) start. Either way it
            // completes promptly rather than hanging.
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                ensure_task,
            )
            .await
            .expect("ensure_running should make progress once Stopped")
            .unwrap();
        });
    }

    /// ensure_running's last_seen bump is what defeats premature
    /// hibernation: a call should reset the idle clock even on the
    /// fast path (already-Ready).
    #[test]
    fn ensure_running_bumps_last_seen_on_fast_path() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            sup.state.borrow_mut().insert(
                "live".into(),
                dummy_state(
                    "live",
                    InstanceStatus::Ready,
                    1000,
                    Some(99999),
                    Some(HibernatePolicy { idle_secs: 60 }),
                ),
            );
            let before = *sup.state.borrow()["live"].last_seen_at.borrow();
            sup.ensure_running("live").await.unwrap();
            let after = *sup.state.borrow()["live"].last_seen_at.borrow();
            assert!(
                after > before,
                "ensure_running should bump last_seen_at on fast path"
            );
        });
    }

    /// The schedule sweep prunes dead rows and leaves not-yet-due rows
    /// alone. A scheduled token with no resolvable grain delivers as
    /// "dead" (deliver -> Ok(false)), so a due row is dropped; a future
    /// row stays. We don't stand up a real trigger.v1 grain here — the
    /// happy-path fire is covered by the deliver/restore_for_fire layer.
    #[test]
    fn schedule_sweep_prunes_dead_and_keeps_future() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();

            // Empty table: sweep is a clean no-op.
            sup.schedule_sweep_once().await;
            assert!(sup.broker.next_scheduled_trigger_at().unwrap().is_none());

            // A due one-shot whose token resolves to no grain → pruned.
            sup.broker
                .schedule_trigger("dead-token", None, None, 1, None, "owner", None)
                .unwrap();
            // A far-future row → untouched by this sweep.
            let future = now_millis() + 60_000;
            sup.broker
                .schedule_trigger("later-token", None, None, future, None, "owner", None)
                .unwrap();

            sup.schedule_sweep_once().await;

            // Only the future row remains.
            let remaining = sup.broker.due_scheduled_triggers(future).unwrap();
            assert_eq!(remaining.len(), 1, "dead due row should be pruned");
            assert_eq!(remaining[0].token, "later-token");
        });
    }

    /// A maintenance hold (backup/restore quiesce) parks wake-on-call
    /// and fails start_instance fast, and both resume once released.
    #[test]
    fn maintenance_hold_parks_wakes_until_released() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            sup.state.borrow_mut().insert(
                "held".into(),
                dummy_state("held", InstanceStatus::Stopped, 0, None, None),
            );

            // Already Stopped: quiesce resolves without a stop cycle.
            let info = sup.begin_maintenance("held").await.unwrap();
            assert!(!info.was_running);
            assert_eq!(info.clean_exit, None);
            assert!(sup.maintenance_held("held"));

            // One hold per instance — a concurrent backup fails fast.
            assert!(sup.begin_maintenance("held").await.is_err());
            assert!(sup.maintenance_held("held"), "failed re-hold must not clear the first");

            // start_instance refuses instead of blocking (the command
            // loop runs it inline; blocking there would deadlock the
            // Resume that releases the hold).
            let row = sup.state.borrow()["held"].row.clone();
            let e = sup.start_instance(row).await.unwrap_err().to_string();
            assert!(e.contains("quiesced"), "unexpected error: {e}");

            // ensure_running parks on the hold...
            let sup_clone = sup.clone();
            let wake = tokio::task::spawn_local(async move {
                // Completes (with a no-DB-row error) only after release.
                let _ = sup_clone.ensure_running("held").await;
            });
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(!wake.is_finished(), "wake should be parked while held");

            // ...and resumes promptly once released.
            sup.end_maintenance("held");
            assert!(!sup.maintenance_held("held"));
            tokio::time::timeout(std::time::Duration::from_secs(2), wake)
                .await
                .expect("wake should resume after release")
                .unwrap();
        });
    }

    /// begin_maintenance on a running grain SIGTERMs it and resolves
    /// once the reaper marks it Stopped, reporting was_running so the
    /// caller restarts it after the pack.
    #[test]
    fn begin_maintenance_stops_running_grain_first() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let sup = fresh_supervisor();
            // A real (fork'd) SIGTERM target, as in the sweep test.
            let mut sleeper = tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = sleeper.id();
            sup.state.borrow_mut().insert(
                "live".into(),
                dummy_state("live", InstanceStatus::Ready, 0, pid, None),
            );

            let sup_clone = sup.clone();
            let quiesce = tokio::task::spawn_local(async move {
                sup_clone.begin_maintenance("live").await
            });
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            // The stop was initiated and the quiesce is waiting on the
            // reaper's Stopped transition.
            assert!(matches!(sup.status("live"), Some(InstanceStatus::Stopping)));
            assert!(!quiesce.is_finished());

            // Play the reaper: the child exited after the SIGTERM.
            let _ = sleeper.wait().await;
            {
                let s = sup.state.borrow()["live"].clone();
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                *s.pid.borrow_mut() = None;
                s.status_change.notify_waiters();
            }

            let info = tokio::time::timeout(std::time::Duration::from_secs(2), quiesce)
                .await
                .expect("quiesce should resolve once Stopped")
                .unwrap()
                .unwrap();
            assert!(info.was_running, "grain was Ready at quiesce time");
            // No recorded exit status in this harness → not provably clean.
            assert_eq!(info.clean_exit, Some(false));
            assert!(sup.maintenance_held("live"), "hold persists until end_maintenance");
            sup.end_maintenance("live");
        });
    }

    /// An instance row with an optional parent link — a stand-in for a
    /// package's cluster grain or a spawned subagent. Creates the
    /// package row `app_instances.package_id` references on first use.
    fn seed_instance(db: &Db, id: &str, parent: Option<&str>) {
        db.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                 VALUES ('pkg','','','','{}',0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', ?1, 1)",
                params![id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at, parent_id)
                 VALUES (?1, 'pkg', ?1, '', '', 'running', 1, ?2)",
                params![id, parent],
            )
            .unwrap();
        });
    }

    fn is_deleted(db: &Db, id: &str) -> bool {
        db.with(|c| {
            c.query_row(
                "SELECT deleted_at FROM app_instances WHERE id = ?1",
                params![id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .unwrap()
            .is_some()
        })
    }

    /// Deleting a grain takes the whole subtree it roots — the shape a
    /// multi-grain package launches as (chat → router → providers) and
    /// the shape spawned subagents nest in. Deleting only the named
    /// grain used to strand the routeless helpers: nothing could open
    /// them, so nothing could delete them.
    #[test]
    fn delete_instance_cascades_to_the_subtree() {
        let sup = fresh_supervisor();
        let db = sup.db();
        seed_instance(&db, "chat", None);
        seed_instance(&db, "router", Some("chat"));
        seed_instance(&db, "openai", Some("router"));
        seed_instance(&db, "anthropic", Some("router"));
        // A separate launch of the same app: untouched by the delete.
        seed_instance(&db, "other-chat", None);

        // Deepest-first, so no live grain ever points at a tombstone.
        let order = sup.subtree_deepest_first("chat").unwrap();
        assert_eq!(order.last().unwrap(), "chat");
        assert!(order.iter().position(|i| i == "router") < order.iter().position(|i| i == "chat"));

        sup.delete_instance("chat").unwrap();
        for id in ["chat", "router", "openai", "anthropic"] {
            assert!(is_deleted(&db, id), "{id} should be deleted with its tree");
        }
        assert!(!is_deleted(&db, "other-chat"), "an unrelated root must survive");
    }

    /// A cycle in parent_id (shouldn't happen — the column is
    /// platform-written) must terminate rather than hang the delete.
    #[test]
    fn delete_instance_survives_a_parent_cycle() {
        let sup = fresh_supervisor();
        let db = sup.db();
        seed_instance(&db, "a", None);
        seed_instance(&db, "b", Some("a"));
        db.with(|c| {
            c.execute("UPDATE app_instances SET parent_id = 'b' WHERE id = 'a'", []).unwrap();
        });
        sup.delete_instance("a").unwrap();
        assert!(is_deleted(&db, "a"));
        assert!(is_deleted(&db, "b"));
    }
}

/// `InstanceStarter` impl exposed to the cap.sock layer so caretakers
/// can wake providers on demand without depending on the Supervisor
/// type directly. Lives in supervisor.rs because the impl needs
/// `Rc<Supervisor>` (for `ensure_running`'s `self: &Rc<Self>` shape).
pub struct SupervisorStarter {
    pub sup: Rc<Supervisor>,
}

impl InstanceStarter for SupervisorStarter {
    fn ensure_running<'a>(
        &'a self,
        instance_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        let sup = self.sup.clone();
        let id = instance_id.to_string();
        Box::pin(async move { sup.ensure_running(&id).await })
    }

    fn note_call_start(&self, instance_id: &str) -> Box<dyn crate::rpc::CallGuard> {
        let Some(state) = self.sup.state.borrow().get(instance_id).cloned() else {
            // No state row yet (race between ensure_running setting
            // it up and us getting here). Falling back to a no-op
            // guard is harmless: the worst case is the sweep
            // hibernates an instance that has a brand-new call
            // queued, and the next ensure_running revives it.
            return Box::new(crate::rpc::NoopGuard);
        };
        *state.active_calls.borrow_mut() += 1;
        Box::new(SupervisorCallGuard { state })
    }
}

/// Per-session requires resolver. Walks the broker's capability
/// rows for `grain_id`, builds a session-bound caretaker for each
/// non-`egress` row, and returns them keyed by logical name. The
/// caretakers route through SessionPool — every call from the
/// grain through one of these caps lands on the right source-grain
/// session for `principal`.
pub struct SupervisorRequiresResolver {
    pub sup: Rc<Supervisor>,
}

impl crate::rpc::session_pool::RequiresResolver for SupervisorRequiresResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        principal: &'a crate::rpc::session_pool::PrincipalKey,
        // The consumer session's own rights are NOT used to dial the
        // provider — each binding is dialed under its GRANT's rights
        // (see below), so an attenuated cap stays attenuated.
        _rights: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::rpc::session_pool::RequiredCap>>> + 'a>>
    {
        Box::pin(async move {
            // Read the consumer's manifest so we know each logical's
            // interface (capabilities table no longer carries that).
            let (manifest, grain_template_id) =
                match crate::rpc::offer::read_manifest_and_grain_for_instance(
                    &self.sup.db,
                    grain_id,
                ) {
                    Ok(v) => v,
                    Err(_) => {
                        // No manifest = no requires we can resolve.
                        return Ok(Vec::new());
                    }
                };
            let grain = manifest
                .grain(&grain_template_id)
                .unwrap_or_else(|| manifest.primary_grain());
            let caps = self
                .sup
                .broker
                .list_capabilities_for_subject(grain_id)?;
            let starter: Rc<dyn InstanceStarter> =
                Rc::new(SupervisorStarter { sup: self.sup.clone() });
            let mut out: Vec<crate::rpc::session_pool::RequiredCap> = Vec::new();
            for cap in caps {
                let Some(logical) = cap.logical.clone() else {
                    continue;
                };
                let Some(req) = grain.requires.get(&logical) else {
                    // Grant for a logical the manifest no longer
                    // declares — orphan, skip.
                    continue;
                };
                let (interface, req_rights) = match req {
                    crate::manifest::Requirement::Egress { .. } => continue,
                    crate::manifest::Requirement::Interface { interface, rights, .. } => {
                        (interface.clone(), rights.clone())
                    }
                };
                // Rights coverage: the grant must hold every right the
                // require declares — never silently hand the grain a
                // downgraded backend. (Platform-synthesized interfaces
                // encode scopes, not rights, in rights_json — skip them.)
                if !crate::rpc::is_platform_synth(&interface) {
                    let granted: Vec<String> =
                        serde_json::from_str(&cap.rights_json).unwrap_or_default();
                    if let Some(missing) =
                        req_rights.iter().find(|r| !granted.iter().any(|g| g == *r))
                    {
                        tracing::warn!(
                            grain = %grain_id, %logical, cap = %cap.id, %missing,
                            "requires grant lacks a declared right; skipping binding"
                        );
                        continue;
                    }
                }
                // Per-binding label: the offer label when the grant
                // carries one (powerbox slot offers, labeled `from:`
                // wiring), else the logical name. `many:` consumers
                // use it to tell bindings apart.
                let label = cap
                    .offer_label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| logical.clone());
                if interface == "spawn.v1" {
                    use darude_wire::spawn_capnp::spawn;
                    use capnp::capability::FromClientHook;
                    let allow_packages =
                        crate::rpc::spawner::parse_spawn_allowlist(&cap.rights_json);
                    let spawn_impl = crate::rpc::spawner::SpawnImpl {
                        db: self.sup.broker.db(),
                        broker: self.sup.broker.clone(),
                        sessions: self.sup.sessions.clone(),
                        starter: starter.clone(),
                        data_dir: self.sup.data_dir.clone(),
                        spawner_instance_id: grain_id.to_string(),
                        authority_cap_id: cap.id.clone(),
                        allow_packages,
                        session_id: "platform-channel".to_string(),
                    };
                    let client: spawn::Client = capnp_rpc::new_client(spawn_impl);
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "schedule.v1" {
                    use darude_wire::schedule_v1_capnp::schedule;
                    use capnp::capability::FromClientHook;
                    let client: schedule::Client =
                        capnp_rpc::new_client(crate::rpc::schedule::ScheduleImpl {
                            broker: self.sup.broker.clone(),
                            holder_instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "saver.v1" {
                    use darude_wire::saver_capnp::saver;
                    use capnp::capability::FromClientHook;
                    let client: saver::Client =
                        capnp_rpc::new_client(crate::rpc::schedule::SaverImpl {
                            broker: self.sup.broker.clone(),
                            holder_instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "deliver.v1" {
                    use darude_wire::schedule_v1_capnp::deliver;
                    use capnp::capability::FromClientHook;
                    let client: deliver::Client =
                        capnp_rpc::new_client(crate::rpc::triggers::DeliverImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            sessions: self.sup.sessions.clone(),
                            starter: starter.clone(),
                            authority_cap_id: cap.id.clone(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "powerbox_request.v1" {
                    use darude_wire::powerbox_request_capnp::powerbox_request;
                    use capnp::capability::FromClientHook;
                    let client: powerbox_request::Client =
                        capnp_rpc::new_client(crate::rpc::powerbox::PowerboxRequestImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                            events: self.sup.snapshot.bus().cloned(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "user-notify.v1" {
                    use darude_wire::user_notify_v1_capnp::user_notify_v1;
                    use capnp::capability::FromClientHook;
                    // A fresh PushCtx per handshake is fine: grain boots
                    // are rare, the VAPID key is one file read, and the
                    // rate limiter is process-global by row id so a
                    // reconnect never refills a budget.
                    let push = std::sync::Arc::new(crate::push::PushCtx::from_parts(
                        &self.sup.data_dir,
                        &self.sup.public_scheme,
                        &self.sup.public_host,
                    ));
                    let client: user_notify_v1::Client =
                        capnp_rpc::new_client(crate::rpc::notify::NotifyImpl {
                            db: self.sup.broker.db(),
                            broker: self.sup.broker.clone(),
                            instance_id: grain_id.to_string(),
                            authority_cap_id: cap.id.clone(),
                            push,
                            limiter: crate::rpc::notify::global_limiter(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                if interface == "shelf.v1" {
                    use darude_wire::shelf_capnp::shelf;
                    use capnp::capability::FromClientHook;
                    // The grant's object_id names WHOSE shelf this is
                    // (the grain's owner at grant time — see
                    // install::grant_shelf_caps). The grant chains
                    // under that user's root cap, so suspension kills
                    // it transitively.
                    let client: shelf::Client =
                        capnp_rpc::new_client(crate::rpc::shelf::ShelfImpl {
                            ctx: crate::rpc::shelf::ShelfCtx {
                                db: self.sup.broker.db(),
                                broker: self.sup.broker.clone(),
                                sessions: self.sup.sessions.clone(),
                                starter: starter.clone(),
                                data_dir: self.sup.data_dir.clone(),
                                cmd_tx: self.sup.cmd_tx(),
                                events: self.sup.snapshot.bus().cloned(),
                                public_scheme: self.sup.public_scheme.clone(),
                                public_host: self.sup.public_host.clone(),
                            },
                            user_id: cap.object_id.clone(),
                            authority_cap_id: cap.id.clone(),
                            session_id: "platform-channel".to_string(),
                        });
                    out.push(crate::rpc::session_pool::RequiredCap {
                        logical,
                        label,
                        hook: client.into_client_hook(),
                    });
                    continue;
                }
                // Source-side principal: a powerbox-offered binding
                // (slot offers carry offerer_username) dials the source
                // grain as the offerer, mirroring offer_cap's behavior
                // on the accept channel. Platform-wired grants (no
                // offerer) keep the session's own principal.
                let source_principal = match cap.offerer_username.as_deref() {
                    Some(u) if !u.is_empty() => crate::rpc::session_pool::PrincipalKey {
                        username: u.to_string(),
                        display_name: crate::rpc::offer::lookup_display_name(&self.sup.db, u)
                            .unwrap_or_default(),
                    },
                    _ => principal.clone(),
                };
                // The provider session is dialed under the GRANT's rights
                // (rights_json on this cap row) — the authority the
                // delegated cap actually carries — NOT the consumer
                // grain's own session rights. Using the latter would let
                // a cap attenuated at grant time (an offered read-only
                // forgejo.v1 in the workspace's `repos` slot) reach the
                // provider with the workspace holder's wider rights,
                // silently un-attenuating it. Mirrors offer_cap, which
                // dials the accept channel with the offer's effective
                // rights. Malformed/empty → no rights (fail-safe deny).
                let grant_rights: Vec<String> =
                    serde_json::from_str(&cap.rights_json).unwrap_or_default();
                let provider = crate::rpc::LazyProvider::direct(
                    cap.object_id.clone(),
                    interface.clone(),
                    starter.clone(),
                    self.sup.sessions.clone(),
                    source_principal,
                    grant_rights,
                );
                if let Some(hook) = crate::rpc::generic_caretaker::mint_caretaker(
                    &self.sup.broker,
                    &cap,
                    &interface,
                    grain_id,
                    "platform-channel",
                    provider,
                ) {
                    out.push(crate::rpc::session_pool::RequiredCap { logical, label, hook });
                }
            }
            Ok(out)
        })
    }
}

/// Re-vends durable held caps at a grain's handshake (Mechanism 2,
/// docs/durable-held-caps.md). For each `saved_caps` row whose holder is
/// this grain, hands back a `DurableTriggerHook` keyed by the saved-cap
/// token: calling it re-derives a live cap from the token and applies the
/// Sink's wakeup policy, so the grain just calls its saved caps again
/// after its own hibernation. Rows whose underlying sturdy_ref is gone
/// (forgotten/severed) are skipped and GC'd.
pub struct SupervisorRestoredResolver {
    pub sup: Rc<Supervisor>,
}

impl crate::rpc::session_pool::RestoredResolver for SupervisorRestoredResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        starter: &'a Rc<dyn InstanceStarter>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::rpc::session_pool::RestoredCap>>> + 'a>>
    {
        Box::pin(async move {
            let saved = self.sup.broker.list_saved_caps(grain_id)?;
            let db = self.sup.broker.db();
            let mut out = Vec::new();
            for row in saved {
                // A saved_cap whose sturdy_ref no longer resolves (the
                // provider forgot it, or a parent grant was severed) is
                // dead — drop the registry row and don't re-vend it.
                let parent_cap_id = match self
                    .sup
                    .broker
                    .restore_sturdy_ref_privileged(&row.token)?
                {
                    Some(sr) => sr.parent_cap_id,
                    None => {
                        let _ = self.sup.broker.delete_saved_cap(grain_id, &row.token);
                        continue;
                    }
                };
                let hook = crate::rpc::triggers::DurableTriggerHook::new(
                    grain_id.to_string(),
                    row.token.clone(),
                    parent_cap_id,
                    db.clone(),
                    self.sup.broker.clone(),
                    self.sup.sessions.clone(),
                    starter.clone(),
                );
                out.push(crate::rpc::session_pool::RestoredCap { token: row.token, hook });
            }
            Ok(out)
        })
    }
}

struct SupervisorCallGuard {
    state: Rc<InstanceState>,
}

impl crate::rpc::CallGuard for SupervisorCallGuard {}

impl Drop for SupervisorCallGuard {
    fn drop(&mut self) {
        let mut count = self.state.active_calls.borrow_mut();
        *count = count.saturating_sub(1);
        // Bump last_seen on call completion too — this is the
        // "natural" timeout-resetter for long-running calls. Without
        // it a 5-minute call could finish, drop the guard, and then
        // hibernate would fire 10s later because last_seen hadn't
        // moved since call entry.
        *self.state.last_seen_at.borrow_mut() = std::time::Instant::now();
    }
}

/// Topological order so providers come up before consumers. For each
/// instance, find the instances it depends on via non-egress capability
/// rows (object_id is another instance).
pub fn topological_order(db: &Db, instances: &[AppInstanceRow]) -> Result<Vec<AppInstanceRow>> {
    use std::collections::HashMap;
    let mut by_id: HashMap<String, AppInstanceRow> = HashMap::new();
    for i in instances {
        by_id.insert(i.id.clone(), i.clone());
    }
    let mut deps: HashMap<String, HashSet<String>> = HashMap::new();
    for i in instances {
        deps.insert(i.id.clone(), HashSet::new());
    }
    let edges: Vec<(String, String)> = db.with(|c| -> Result<Vec<_>> {
        // Walk every bootstrap (parent_id IS NULL) capability row
        // to seed the deps graph. Egress used to live in this
        // table under interface = "egress" and got filtered out
        // here; the migration to drop the interface column also
        // removed that row entirely (egress is sandbox config now,
        // not a broker grant), so a plain subject→object scan is
        // all the topo sort needs.
        let mut stmt = c.prepare(
            "SELECT subject_id, object_id FROM capabilities WHERE parent_id IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })?;
    for (subj, obj) in edges {
        if by_id.contains_key(&obj) && by_id.contains_key(&subj) {
            deps.get_mut(&subj).unwrap().insert(obj);
        }
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut out: Vec<AppInstanceRow> = Vec::new();
    fn visit(
        id: &str,
        deps: &HashMap<String, HashSet<String>>,
        by_id: &HashMap<String, AppInstanceRow>,
        visited: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        out: &mut Vec<AppInstanceRow>,
    ) {
        if visited.contains(id) || visiting.contains(id) {
            return;
        }
        visiting.insert(id.into());
        if let Some(ds) = deps.get(id) {
            for d in ds {
                visit(d, deps, by_id, visited, visiting, out);
            }
        }
        visiting.remove(id);
        visited.insert(id.into());
        if let Some(row) = by_id.get(id) {
            out.push(row.clone());
        }
    }
    let mut visiting = HashSet::new();
    for i in instances {
        visit(&i.id, &deps, &by_id, &mut visited, &mut visiting, &mut out);
    }
    Ok(out)
}

/// Spawn a task that pipes the child process's stdout/stderr into our
/// tracing log, line by line, with the instance's `[<app-id>]` prefix.
/// Tail one of the child's output streams into the grain's own log
/// file (the shell's /api/instances/:id/log source). The old behavior
/// — dumping every grain's output into platformd's combined stream —
/// survives only at debug level, so the service log stays readable.
fn tail_lines<R>(stream: R, log: Rc<crate::grain_log::GrainLog>, tag: &'static str, prefix: String)
where
    R: tokio::io::AsyncRead + Unpin + 'static,
{
    use tokio::io::AsyncBufReadExt;
    tokio::task::spawn_local(async move {
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => return,
                Ok(_) => {
                    let l = line.trim_end_matches(['\n', '\r']);
                    log.line(tag, l);
                    tracing::debug!("{prefix} {l}");
                }
                Err(e) => {
                    tracing::warn!("supervisor: read child stream: {e}");
                    return;
                }
            }
        }
    });
}
