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
//   - spawn the grain's OCI bundle (runsc or crun) with the manifest's
//     egress policy
//   - readiness signals: handshake-driven for RPC apps, http.sock
//     appearance for HTTP-only apps (wave, photoprism, grist, …)
//
// Lives on the same LocalSet as the rest of the RPC layer.
//
// Module map (one file per lifecycle concern; every submodule is an
// `impl Supervisor` extension or helpers thereof):
//   row.rs       — AppInstanceRow + its SQLite mapping
//   launch.rs    — start_instance, the gVisor/crun command builders,
//                  OCI spec/rootfs staging, log tailing
//   sweeps.rs    — hibernation + scheduled-trigger background sweeps
//   resolvers.rs — session-pool glue (starter, the requires
//                  resolvers, call guard)
//   order.rs     — topological boot order
//   (this file)  — the Supervisor struct + core lifecycle: status,
//                  maintenance/quiesce, stop/delete, ensure_running,
//                  mark_ready, manifest/app-dir resolution

use anyhow::{anyhow, bail, Context, Result};
use darude_broker::{Broker, Db};
use rusqlite::params;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;

use crate::manifest::{
    grain_command, grain_egress, grain_egress_allow, grain_has_http, grain_needs_rpc,
    parse as parse_manifest, GrainConfig, Manifest,
};
use crate::rpc::{InstanceStarter, SessionPool};
use darude_sandbox::{
    build_oci_config, resolve, resolve_from_host_path, runsc_global_flags, OciBind, OciGrainSpec,
    OciResourceLimits, Runtime, TrustClass,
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

/// Loopback port for the bridge's SOCKS5 listener (same netns, same
/// UDS behind it). SOCKS5 is what UDP-capable clients speak — torrent
/// clients use its UDP ASSOCIATE for DHT/trackers — and
/// `$DARUDE_SOCKS_PROXY` points here (socks5h: the proxy resolves).
const EGRESS_SOCKS_PORT: u16 = 3129;

pub mod fs_bridge;
mod launch;
mod order;
mod resolvers;
mod row;
mod sweeps;
pub mod update;

/// The read-mirror row for an instance (see `push_snapshot`).
fn snapshot_entry(
    row: &AppInstanceRow,
    manifest: &Manifest,
    grain: &GrainConfig,
    http_socket: Option<PathBuf>,
    status: InstanceStatus,
) -> crate::snapshot::SnapshotEntry {
    // The http-route rights gate (HttpRoute::require), flattened so the
    // proxy's per-request check reads the snapshot, not the DB.
    let http_require: Vec<String> = manifest
        .grain
        .routes
        .iter()
        .filter(|r| r.kind == "http")
        .flat_map(|r| r.require.iter().cloned())
        .collect();
    crate::snapshot::SnapshotEntry {
        instance_id: row.id.clone(),
        app_id: manifest.id.clone(),
        name: row.name.clone(),
        status,
        route_host: row.route_host.clone(),
        http_socket,
        owner_id: None, // filled in elsewhere from instance_owners
        http_require,
        service_worker: grain.service_worker.clone(),
    }
}

#[cfg(test)]
mod tests;

pub use launch::{cgroup_decision, log_cgroup_enforcement_at_boot, CgroupDecision, CgroupSource};
pub use order::topological_order;
pub use resolvers::{SupervisorRequiresResolver, SupervisorStarter};
pub use row::AppInstanceRow;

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
    /// Instances whose ABI v2 platform.sock listener is already bound
    /// (bind once per instance lifetime; relaunches re-dial the same
    /// socket).
    platform_listeners: RefCell<HashMap<String, tokio::task::AbortHandle>>,
    /// Host-side fs.v1 watch registry (docs/fs-caps.md): platform-owned,
    /// polled by a background loop, fired via the durable trigger path.
    /// Threaded into VolumeFsImpl through SynthCtx so watch() can
    /// register; the poll loop is spawned in platformd-http main.
    volume_watch: Rc<crate::rpc::volume_watch::VolumeWatchRegistry>,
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

/// The OCI runtime's `delete --force` for one boot's container. SIGKILL can
/// only be aimed at the launcher (`crun run` / `runsc run`), and the
/// container outlives it: without this, a grain that ignored SIGTERM kept
/// running, and writing its state, after the platform called it Stopped.
#[derive(Clone)]
pub struct Teardown {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Teardown {
    async fn run(&self, instance_id: &str) {
        let out = tokio::process::Command::new(&self.program)
            .args(&self.args)
            .env_clear()
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null())
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => {
                tracing::info!(instance = %instance_id, "removed a force-killed grain's container");
            }
            Ok(o) => tracing::debug!(instance = %instance_id,
                stderr = %String::from_utf8_lossy(&o.stderr).trim(), "container already gone"),
            Err(e) => tracing::warn!(instance = %instance_id, "remove container: {e}"),
        }
    }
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
    /// For `runsc`-launched grains, how to deliver a graceful SIGTERM via the
    /// OCI `kill` subcommand (see `RunscStop`). Set by `build_gvisor_command`;
    /// `None` for every other runtime, which keep the direct-`kill` path.
    pub runsc_stop: RefCell<Option<RunscStop>>,
    /// How to remove this boot's container if its launcher is killed out
    /// from under it (see `Teardown`). Set by both command builders.
    pub teardown: RefCell<Option<Teardown>>,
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
    /// Host-side FUSE bridges for this grain's grain-served fs.v1
    /// `mount:` slots (docs/fs-caps.md). Each handle keeps a mount up;
    /// the reap task clears the vec after the sandbox exits (so the
    /// mount doesn't outlive the consumer or double up on restart).
    pub fuse_bridges: RefCell<Vec<fs_bridge::FsBridgeHandle>>,
    /// This boot's egress forward proxy (the accept loop that owns
    /// `run/egress.sock`). The reap task clears it once the sandbox
    /// exits; without that every restart stranded one listening socket,
    /// until platformd ran out of fds.
    pub egress_proxy: RefCell<Option<AbortOnDrop>>,
    pub udp_listeners: RefCell<HashMap<String, AbortOnDrop>>,
}

/// A spawned task that is aborted when this handle drops — so a task
/// tied to one boot of a grain can't outlive the InstanceState holding
/// it, even on a start path that errors out before the reap task exists.
pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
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
            platform_listeners: RefCell::new(HashMap::new()),
            volume_watch: crate::rpc::volume_watch::VolumeWatchRegistry::new(),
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

    /// The host-side fs.v1 watch registry (docs/fs-caps.md). The
    /// platformd-http main uses it to re-arm persisted watches at boot
    /// and spawn the poll loop.
    pub fn volume_watch(&self) -> Rc<crate::rpc::volume_watch::VolumeWatchRegistry> {
        self.volume_watch.clone()
    }

    /// Install the command-loop sender (main.rs, right after the
    /// channel is created). Until then platform caps that need the
    /// loop degrade gracefully (spawned instances start on first use
    /// via ensure_running instead of eagerly).
    pub fn set_cmd_tx(&self, tx: tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>) {
        *self.cmd_tx.borrow_mut() = Some(tx);
    }

    pub fn cmd_tx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>> {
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
                "a backup, restore or update is already in progress for {instance_id}"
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

    /// Park until no maintenance hold is on the grain. Subscribes before
    /// checking, so a release in between still resolves it.
    async fn wait_until_released(&self, instance_id: &str) {
        loop {
            let waited = self.maintenance_released.notified();
            tokio::pin!(waited);
            waited.as_mut().enable();
            if !self.maintenance_holds.borrow().contains(instance_id) {
                break;
            }
            waited.await;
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
            Some(
                !self.was_sigkilled(instance_id)
                    && self.last_exit_success(instance_id) == Some(true),
            )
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
        self.state.borrow().get(instance_id).map(|s| *s.status.borrow())
    }

    /// Whether the sweep had to SIGKILL this instance (SIGTERM ignored).
    pub fn was_sigkilled(&self, instance_id: &str) -> bool {
        self.state.borrow().get(instance_id).map(|s| s.sigkilled.get()).unwrap_or(false)
    }

    /// Whether the instance's last child exit was a clean success
    /// (exit 0 — the entrypoint handled SIGTERM and flushed). None if
    /// unknown / never exited. State-template builds require Some(true).
    pub fn last_exit_success(&self, instance_id: &str) -> Option<bool> {
        self.state.borrow().get(instance_id).and_then(|s| s.last_exit.borrow().map(|e| e.success()))
    }

    /// Drop a (stopped) instance from the in-memory map + the read
    /// snapshot. Used by the state-template build to retire its
    /// synthetic instance — there is no DB row to tombstone.
    pub fn discard_instance_state(&self, instance_id: &str) {
        if let Some(listener) = self.platform_listeners.borrow_mut().remove(instance_id) {
            listener.abort();
        }
        self.sessions.evict_grain(instance_id);
        if let Some(state) = self.state.borrow_mut().remove(instance_id) {
            state.udp_listeners.borrow_mut().clear();
        }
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
            .set_requires_resolver(Rc::new(SupervisorRequiresResolver { sup: self.clone() }));
        // Platform-channel rights: the grain's full owner vocabulary,
        // so rights-gated factories construct their complete surface.
        let sup = self.clone();
        self.sessions.set_platform_rights(Rc::new(move |grain_id: &str| {
            sup.state
                .borrow()
                .get(grain_id)
                .map(|s| crate::manifest::grain_owner_roles(&s.manifest.grain))
                .unwrap_or_default()
        }));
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
            let status = *s.status.borrow();
            self.snapshot.upsert(snapshot_entry(
                &s.row,
                &s.manifest,
                &s.grain,
                s.http_socket_path.clone(),
                status,
            ));
        }
    }

    /// Publish every installed instance that has not launched yet as
    /// Stopped. The snapshot is what routing, the handoff redeem and
    /// /api/instances read; without this, a grain is unknown to all of them
    /// (404 "no such grain", missing from the shell) until `start_all`
    /// reaches it, which after a platform restart can be over a minute for
    /// a grain late in the boot order. Listed, a request to it wakes it.
    pub fn seed_snapshot(&self, rows: &[AppInstanceRow]) {
        for row in rows {
            if self.state.borrow().contains_key(&row.id)
                || self.template_builds.borrow().contains(&row.id)
            {
                continue;
            }
            let manifest = match self.load_manifest(row) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(instance = %row.name, "snapshot seed: {e:#}");
                    continue;
                }
            };
            let grain = manifest.grain.clone();
            // Where start_instance will bind it (launch.rs).
            let http_socket = grain_has_http(&grain).then(|| {
                self.data_dir.join("instances").join(&row.id).join("run").join("http.sock")
            });
            self.snapshot.upsert(snapshot_entry(
                row,
                &manifest,
                &grain,
                http_socket,
                InstanceStatus::Stopped,
            ));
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
        self.state.borrow().get(instance_id).and_then(|s| s.http_socket_path.clone())
    }

    pub fn route_host(&self, instance_id: &str) -> Option<String> {
        self.state.borrow().get(instance_id).and_then(|s| s.row.route_host.clone())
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
        self.seed_snapshot(&rows);
        let ordered = topological_order(&self.db, &rows)?;
        for row in ordered {
            if let Err(e) = self.start_current(row.clone()).await {
                tracing::error!(
                    instance = %row.name,
                    "supervisor: failed to start: {e:#}"
                );
                self.fail_start(&row.id, &format!("{e:#}"));
            }
        }
        Ok(())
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
                s.udp_listeners.borrow_mut().clear();
                *s.status.borrow_mut() = InstanceStatus::Stopped;
                s.status_change.notify_waiters();
            }
        }
        self.push_snapshot(instance_id);
    }

    pub fn set_udp(&self, id: &str, slot: &str, grant: bool) -> Result<Option<u16>> {
        let port = crate::udp::change(&self.db, id, slot, grant)?;
        if !grant {
            if let Some(s) = self.state.borrow().get(id) {
                s.udp_listeners.borrow_mut().remove(slot);
            }
        }
        Ok(port)
    }

    pub async fn stop_instance(&self, instance_id: &str) {
        let Some(s) = self.state.borrow().get(instance_id).cloned() else {
            return;
        };
        s.udp_listeners.borrow_mut().clear();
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
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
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
    /// rows and severed-not-deleted caps) keeps the append-only audit +
    /// capability history resolving the grain's name. The data is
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
        if let Some(s) = self.state.borrow_mut().remove(instance_id) {
            s.udp_listeners.borrow_mut().clear();
        }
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
        // Maintenance hold (backup pack / restore swap / update in
        // progress): the state dir must not be booted from mid-copy.
        self.wait_until_released(instance_id).await;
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
        // Bind the clone first: an if-let scrutinee's temporaries (the
        // RefCell guard) live for the whole body — across the await.
        let stopping = self.state.borrow().get(instance_id).cloned();
        if let Some(s) = stopping {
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
            self.start_current(row).await?;
        }
        // Now wait for Ready.
        let state = self.state.borrow().get(instance_id).cloned().ok_or_else(|| {
            anyhow!("ensure_running: state missing after start for {instance_id}")
        })?;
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

    fn mark_ready(self: &Rc<Self>, instance_id: &str) {
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            *s.status.borrow_mut() = InstanceStatus::Ready;
            s.status_change.notify_waiters();
            s.log.marker(&format!("ready after {:.1}s", s.started_at.elapsed().as_secs_f64()));
            tracing::info!(instance = %s.manifest.id, "supervisor: ready");
        }
        self.push_snapshot(instance_id);
        // No powerbox re-push here anymore: "powerbox:" grants are
        // durable rows the receiver projects out of Self.held() in its
        // platform-channel factory, which ran before readiness — the
        // stash is already honoured on every wake.
        // A grain that requires self.v1 pulls its wiring from Self in its
        // platform-channel factory. Open that channel now: otherwise a grain
        // nobody calls over RPC (one that only serves HTTP, like a viewer
        // reading live status through its slots) never learns its wiring.
        let pulls_wiring = self.state.borrow().get(instance_id).is_some_and(|s| {
            s.manifest.grain.requires.values().any(|r| {
                matches!(r, crate::manifest::Requirement::Interface { interface, .. }
                    if interface == "self.v1")
            })
        });
        let sup = self.clone();
        let id = instance_id.to_string();
        tokio::task::spawn_local(async move {
            let starter: std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter> =
                std::rc::Rc::new(SupervisorStarter { sup: sup.clone() });
            // Piggyback drain: this grain is the target of any `piggyback`
            // durable caps. It's waking anyway, so deliver anything pending
            // now — "store-and-forward for free," zero extra wakes
            // (docs/durable-held-caps.md).
            sup.drain_piggyback_for_target(&id, &starter).await;
            if pulls_wiring {
                if let Err(e) = sup.sessions.get_or_open_platform(&id, &starter).await {
                    tracing::warn!(instance = %id, "open platform channel at readiness: {e:#}");
                }
            }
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
        match self.release_of(row)? {
            Some(release) => release.manifest(),
            None => self.manifest_on_disk(&row.package_id),
        }
        .with_context(|| format!("read manifest for {}", row.name))
    }

    /// The release a row runs, if it has one.
    fn release_of(&self, row: &AppInstanceRow) -> Result<Option<crate::releases::Release>> {
        match &row.release_id {
            Some(id) => crate::releases::by_id(&self.db, id),
            None => Ok(None),
        }
    }

    /// The manifest under the package's source_url, for a row that has no
    /// release to read it from.
    fn manifest_on_disk(&self, package_id: &str) -> Result<Manifest> {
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
        // Its own release's directory; the package's only for a grain that
        // has no release on record.
        let path = match self.release_of(row)? {
            Some(r) => r.app_dir,
            None => crate::install::app_dir_for_package(&self.db, &row.package_id)?,
        };
        let rel = pathdiff::diff_paths(&path, &self.workspace_root)
            .ok_or_else(|| anyhow!("app dir {} not under workspace", path.display()))?;
        Ok(rel.to_string_lossy().into_owned())
    }
}

/// Graceful-stop signal for a grain. `runsc run` does not forward a SIGTERM
/// aimed at the monitor process to the grain's pid-1 entrypoint, so a raw kill
/// tears the sandbox down before any trap/cleanup runs — and the grain exits
/// uncleanly (which fails a state-template seal). For runsc grains
/// (`runsc_stop` set) use the OCI `kill` subcommand, which delivers the signal
/// to pid 1 inside the sandbox; the entrypoint flushes and exits 0, mirrored by
/// `runsc run`. Verified end-to-end against a real grist grain (raw SIGTERM →
/// 143/255, never cleans up; `runsc kill` → 0). Falls back to the recorded pid
/// if that path can't run, which is also the crun path today. The sweep's
/// SIGKILL escalation still targets the recorded pid — hard teardown is exactly
/// what it's for.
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
    let target = pid;
    // SAFETY: kill(2) on a known pid; a benign failure (already exited)
    // is fine — the reap task is authoritative.
    unsafe {
        if libc::kill(target as libc::pid_t, libc::SIGTERM) != 0 {
            let err = std::io::Error::last_os_error();
            tracing::warn!(pid = target, "graceful stop: SIGTERM failed: {err}");
        }
    }
}
