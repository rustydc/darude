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
    build_bwrap_argv, build_oci_config, resolve, runsc_global_flags, OciBind, OciGrainSpec,
    OciResourceLimits, Packaging, Runtime, SandboxSpec, TrustClass,
};
use std::future::Future;
use std::pin::Pin;

/// Time we give a hibernating grain to handle SIGTERM before
/// escalating to SIGKILL. Grains that trap SIGTERM and flush state
/// finish well within this window; grains that ignore it (or are
/// genuinely wedged) get force-killed and the platform moves on.
const HIBERNATE_GRACE: Duration = Duration::from_secs(10);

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
    /// (state_templates.rs). start_instance consults this to force
    /// egress off and set DARUDE_TEMPLATE_BUILD=1 — the build is an
    /// ordinary boot denied its instance inputs, never a code path of
    /// its own.
    template_builds: RefCell<std::collections::HashSet<String>>,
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
    /// runtime; other runtimes keep the legacy direct signal. (Cell:
    /// the runtime is resolved after this state is registered.)
    pub signal_inner: std::cell::Cell<bool>,
    /// Exit status from the reap task. A state-template build requires
    /// a successful exit (the entrypoint handled SIGTERM and flushed) —
    /// death by signal means the state was not cleanly shut down.
    pub last_exit: RefCell<Option<std::process::ExitStatus>>,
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
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    /// Mark / unmark an instance id as a state-template build (see the
    /// `template_builds` field). Called only by state_templates.rs.
    pub fn register_template_build(&self, instance_id: &str) {
        self.template_builds.borrow_mut().insert(instance_id.to_string());
    }

    pub fn unregister_template_build(&self, instance_id: &str) {
        self.template_builds.borrow_mut().remove(instance_id);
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

    /// Install the SupervisorRequiresResolver on the SessionPool.
    /// Called once at startup, after the supervisor is wrapped in
    /// `Rc` (the resolver needs `Rc<Self>`).
    pub fn install_requires_resolver(self: &Rc<Self>) {
        self.sessions
            .set_requires_resolver(Rc::new(SupervisorRequiresResolver {
                sup: self.clone(),
            }));
    }

    /// Open the grain's "owner session" — a session keyed by
    /// `(grain, owner handle, [])` that the supervisor warms
    /// at mark_ready so the grain's requires (HTTP-side LLM cap,
    /// etc) are populated before any HTTP request lands. No-op for
    /// grains with no recorded owner.
    pub async fn open_owner_session(self: &Rc<Self>, instance_id: &str) -> Result<()> {
        let Some(owner_id) = crate::owners::get_owner(&self.db, instance_id).ok().flatten()
        else {
            return Ok(());
        };
        let Some(user) = crate::users::get_user_by_id(&self.db, &owner_id).ok().flatten()
        else {
            return Ok(());
        };
        let principal = crate::rpc::PrincipalKey {
            username: user.handle.clone(),
            display_name: user.display_name.clone(),
        };
        let starter: Rc<dyn InstanceStarter> =
            Rc::new(SupervisorStarter { sup: self.clone() });
        // The owner session carries the "owner" right so grains
        // that key admin-style permissions off rights (e.g. the
        // memos darude-trust patch, which maps "owner" to memos
        // ADMIN) see the right role for owner-initiated traffic.
        self.sessions
            .get_or_open(instance_id, &principal, &["owner".to_string()], &starter)
            .await?;
        Ok(())
    }

    fn push_snapshot(&self, instance_id: &str) {
        if let Some(s) = self.state.borrow().get(instance_id).cloned() {
            self.snapshot.upsert(crate::snapshot::SnapshotEntry {
                instance_id: s.row.id.clone(),
                app_id: s.manifest.id.clone(),
                name: s.row.name.clone(),
                status: *s.status.borrow(),
                route_host: s.row.route_host.clone(),
                http_socket: s.http_socket_path.clone(),
                owner_id: None, // filled in elsewhere from instance_owners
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
                    "supervisor: failed to start: {e}"
                );
            }
        }
        Ok(())
    }

    pub async fn start_instance(self: &Rc<Self>, row: AppInstanceRow) -> Result<()> {
        if let Some(existing) = self.state.borrow().get(&row.id) {
            match *existing.status.borrow() {
                InstanceStatus::Ready | InstanceStatus::Starting => return Ok(()),
                _ => {}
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
            last_exit: RefCell::new(None),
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
        // Egress shape:
        //   - no egress      → empty netns, no proxy
        //   - proxied egress → empty netns; the grain reaches the network
        //     ONLY through the per-grain forward proxy on its
        //     bind-mounted UDS (every process grain with egress)
        //   - host egress    → keep host networking. Compose grains run
        //     rootless podman, which owns the netns and does its own
        //     container networking; funneling that through a 127.0.0.1
        //     HTTP proxy isn't meaningful, so they keep host net for now
        //     (a documented residual — see README egress caveats).
        let proxied_egress = egress && !is_compose;
        let host_egress = egress && is_compose;
        let unshare_net = !host_egress;

        // Isolation = (trust class × packaging) → concrete runtime
        // (docs/isolation-tiers.md). The admin owns the *trust class* (default
        // gVisor; HostKernel by digest-keyed grant); the author owns the
        // *packaging* (binary/image = single container, compose = multi); the
        // platform combines them here. Nothing an app author controls picks
        // the class, and nothing the admin controls picks the packaging.
        //
        // Rollout gate: until runsc is a provisioned dependency and the
        // in-supervisor gVisor launch is e2e-proven, the default trust class
        // stays HostKernel so legacy bwrap/compose behavior is byte-for-byte
        // unchanged; DARUDE_DEFAULT_ISOLATION=gvisor flips the default to the
        // whitelist-governed gVisor class.
        let packaging = if is_compose {
            Packaging::Compose
        } else {
            // No single-image packaging is produced from manifests yet; a
            // Node/Command grain is a single binary. (Image would route to the
            // same direct-bundle runtime as Binary, never compose.)
            Packaging::Binary
        };
        let class = if std::env::var("DARUDE_DEFAULT_ISOLATION")
            .map(|v| v.eq_ignore_ascii_case("gvisor"))
            .unwrap_or(false)
        {
            let digest = self.broker.content_digest_for_package(&row.package_id)?;
            let granted = self.broker.privileged_tier_for_digest(digest.as_deref())?;
            TrustClass::from_grant(granted.as_deref())
        } else {
            // Legacy: every grain runs host-kernel (bwrap / podman), unchanged.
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

        // Advisory flag for state-template builds: a script MAY branch
        // on it (skip serving, exit early) — never required.
        if is_template_build {
            env.push(("DARUDE_TEMPLATE_BUILD".into(), "1".into()));
        }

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
        }

        // Substitute {{workspace}} → real workspace path in the
        // manifest's command. The Rust apps' manifests use this
        // placeholder so the manifest is checked in without an
        // absolute host path baked in.
        let workspace_str = self.workspace_root.to_string_lossy().into_owned();
        let node_path = std::env::var("DARUDE_NODE_PATH").unwrap_or_else(|_| "/usr/bin/node".into());
        let raw_command = grain_command(&grain, &node_path);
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
        if proxied_egress {
            let bridge_host =
                format!("{workspace_str}/platformd-rs/target/release/darude-egress-bridge");
            let inner: Vec<String> = command
                .into_iter()
                .map(|c| match c.strip_prefix(&workspace_str) {
                    Some(rest) => format!("/darude/workspace{rest}"),
                    None => c,
                })
                .collect();
            let mut wrapped = vec![
                bridge_host,
                "--listen".to_string(),
                format!("127.0.0.1:{EGRESS_PROXY_PORT}"),
                "--uds".to_string(),
                format!("{run_base}/egress.sock"),
                "--".to_string(),
            ];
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

        // Launcher per concrete runtime. Bwrap (host-kernel binary) and
        // PodmanCrun (host-kernel compose) are today's paths; Runsc is the
        // gVisor single-container tier (reachable under
        // DARUDE_DEFAULT_ISOLATION=gvisor). Crun (single-image host-kernel)
        // and PodmanRunsc (compose under gVisor) are valid cells of the
        // resolver but not yet wired — refuse loudly rather than run wrong.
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
        let mut cmd = match runtime {
            // gVisor, single container — staged rootfs + runsc.
            Runtime::Runsc => self.build_gvisor_command(
                &row,
                &command,
                &env,
                &run_dir_spec,
                &state_dir_spec,
                proxied_egress,
            )?,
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
            Runtime::Crun => {
                return Err(anyhow!(
                    "instance {}: single-image host-kernel runtime (crun) is not yet wired",
                    row.id
                ));
            }
            Runtime::PodmanRunsc => {
                return Err(anyhow!(
                    "instance {}: compose under gVisor (podman --runtime=runsc) is not yet wired",
                    row.id
                ));
            }
        };
        let spawn_what = match runtime {
            Runtime::Runsc => "spawn runsc",
            Runtime::PodmanCrun => "spawn podman unshare",
            Runtime::Bwrap => "spawn bwrap",
            Runtime::Crun | Runtime::PodmanRunsc => unreachable!("refused above"),
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| spawn_what)?;
        // Record the pid so the hibernation sweep can SIGTERM it.
        *state.pid.borrow_mut() = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Some(s) = stdout {
            tail_lines(s, format!("[{}]", manifest.id), false);
        }
        if let Some(s) = stderr {
            tail_lines(s, format!("[{}]", manifest.id), true);
        }

        // 3. readiness. Two signals (whichever fires first):
        //    - session.sock appears (grain's serve_sessions
        //      listener is bound; the grain can accept incoming
        //      dials)
        //    - http.sock appears (any app with an HTTP route)
        // Pure consumers without either are rare now that every
        // grain serves sessions; they still fire on session.sock.
        let sup = self.clone();
        let id = row.id.clone();
        let manifest_id = manifest.id.clone();
        let http_sock = http_socket_path.clone();
        let session_sock = run_dir.join("session.sock");
        let needs_rpc = grain_needs_rpc(&grain);
        // Template builds get a longer readiness budget: build-mode
        // entrypoints may defer their readiness socket until first-boot
        // provisioning completes (grist), precisely so "ready" means
        // "init done" for the seal — which can exceed the normal 30s.
        let ready_deadline = if is_template_build {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(30)
        };
        tokio::task::spawn_local(async move {
            let deadline = tokio::time::Instant::now() + ready_deadline;
            loop {
                // http.sock signal
                if let Some(sock) = &http_sock {
                    if sock.exists() {
                        sup.mark_ready(&id);
                        return;
                    }
                }
                // session.sock signal — the grain bound its
                // SessionBootstrap listener.
                if needs_rpc && session_sock.exists() {
                    sup.mark_ready(&id);
                    return;
                }
                // No-rpc, no-http apps (rare) — mark ready
                // optimistically once the child has been spawned.
                if !needs_rpc && http_sock.is_none() {
                    sup.mark_ready(&id);
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(instance = %manifest_id, "supervisor: readiness timed out");
                    return;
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
            // Evict any cached SessionPool entries — the hooks they
            // hold reference the now-dead RpcSystem driver task, and
            // the next caretaker resolve must open a fresh session.
            sup.sessions.evict_grain(&id);
            if let Some(s) = sup.state.borrow().get(&id).cloned() {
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

        // First spawn of a state_template grain kicks the one-time
        // background template build (state_templates.rs). Single-flight
        // is the DB claim, so wakes and later instances no-op cheaply;
        // the build instance itself must not recurse.
        if grain.state_template && !is_template_build {
            crate::state_templates::maybe_build(self, &row, &row.grain_id);
        }

        Ok(())
    }

    /// Build the `runsc` command for a grain's gVisor sandbox (the untrusted
    /// tier). Stages a readonly rootfs (the grain binary + its shared libs),
    /// writes the OCI bundle via `darude_sandbox::build_oci_config`, and
    /// returns the `runsc run` Command. The grain ABI is identical to bwrap
    /// (same `/darude/run/session.sock` listener), proven in
    /// `crates/gvisor-session-spike`.
    ///
    /// Experimental and intentionally narrow today: supports a single
    /// self-contained binary grain with no egress. Egress under
    /// `--network=none` (the bind-mounted proxy UDS) and node/multi-file
    /// runtimes (which need the workspace staged into the rootfs) are
    /// follow-ups (docs/isolation-tiers.md); they're refused here rather than
    /// run wrong.
    fn build_gvisor_command(
        &self,
        row: &AppInstanceRow,
        command: &[String],
        env: &[(String, String)],
        run_dir: &std::path::Path,
        state_dir: &std::path::Path,
        proxied_egress: bool,
    ) -> Result<tokio::process::Command> {
        if proxied_egress {
            return Err(anyhow!(
                "instance {}: egress grains under the gVisor tier are not yet wired \
                 (the bind-mounted proxy UDS under --network=none is a follow-up)",
                row.id
            ));
        }
        let bin = command.first().ok_or_else(|| anyhow!("instance {}: empty command", row.id))?;
        if command.len() != 1 || !bin.starts_with('/') {
            return Err(anyhow!(
                "instance {}: the gVisor tier currently supports a single self-contained \
                 binary grain; `{:?}` is unsupported (node/multi-arg is a follow-up)",
                row.id,
                command
            ));
        }
        let bin_name = std::path::Path::new(bin)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("instance {}: bad grain binary path {bin}", row.id))?;
        let in_bin = format!("/darude/bin/{bin_name}");

        // Stage the bundle under the instance run dir.
        let bundle = run_dir.join("oci-bundle");
        let rootfs = bundle.join("rootfs");
        let _ = std::fs::remove_dir_all(&bundle);
        std::fs::create_dir_all(&bundle)?;
        stage_binary_rootfs(&rootfs, std::path::Path::new(bin), &in_bin)
            .with_context(|| format!("instance {}: stage gVisor rootfs", row.id))?;

        let spec = OciGrainSpec {
            rootfs: rootfs.clone(),
            command: vec![in_bin],
            env: env.to_vec(),
            // The state/run dirs writable, mirroring bwrap. The run dir is
            // where the grain binds session.sock, which the host dials via
            // --host-uds.
            binds: vec![
                OciBind {
                    source: run_dir.to_path_buf(),
                    destination: "/darude/run".into(),
                    readonly: false,
                },
                OciBind {
                    source: state_dir.to_path_buf(),
                    destination: "/darude/state".into(),
                    readonly: false,
                },
            ],
            cwd: "/".into(),
            limits: OciResourceLimits {
                memory_bytes: Some(512 * 1024 * 1024),
                pids: Some(512),
                ..Default::default()
            },
        };
        let cfg = build_oci_config(&spec);
        std::fs::write(bundle.join("config.json"), serde_json::to_string_pretty(&cfg)?)?;

        let runsc = std::env::var("DARUDE_RUNSC").unwrap_or_else(|_| "runsc".into());
        let state_root = self.data_dir.join("runsc").to_string_lossy().into_owned();
        let platform = std::env::var("DARUDE_RUNSC_PLATFORM").unwrap_or_else(|_| "systrap".into());
        let ignore_cgroups = std::env::var("DARUDE_RUNSC_IGNORE_CGROUPS")
            .map(|v| v == "1")
            .unwrap_or(false);

        let mut c = tokio::process::Command::new(&runsc);
        c.args(runsc_global_flags(&state_root, &platform, ignore_cgroups));
        c.arg("run")
            .arg(format!("--bundle={}", bundle.display()))
            .arg(format!("grain-{}", row.id));
        // runsc doesn't --clearenv the guest the way bwrap does; the guest's
        // env is exactly the OCI spec's process.env. Clear the host env on
        // the runsc process itself for hygiene.
        c.env_clear();
        Ok(c)
    }

    /// User-initiated stop: SIGTERM the running child so the reap task
    /// transitions it to Stopped, and mark Stopping so the UI reflects
    /// it immediately. The hibernation sweep's SIGKILL escalation
    /// covers a child that ignores SIGTERM. Idempotent — a grain with
    /// no live pid is just marked Stopped. Unlike delete, the instance
    /// stays installed and can be restarted.
    pub fn stop_instance(&self, instance_id: &str) {
        let Some(s) = self.state.borrow().get(instance_id).cloned() else {
            return;
        };
        if let Some(pid) = *s.pid.borrow() {
            *s.status.borrow_mut() = InstanceStatus::Stopping;
            *s.kill_deadline.borrow_mut() = Some(std::time::Instant::now() + HIBERNATE_GRACE);
            s.status_change.notify_waiters();
            sigterm_grain(&s, pid);
        } else {
            *s.status.borrow_mut() = InstanceStatus::Stopped;
            s.status_change.notify_waiters();
        }
        self.push_snapshot(instance_id);
    }

    /// Delete a grain: tombstone its identity, purge its data. Kills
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
    pub fn delete_instance(&self, instance_id: &str) -> Result<()> {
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
    /// instance with a hibernate policy, and SIGTERM the ones idle
    /// longer than their `idle_secs`. Also walks Stopping instances
    /// to escalate to SIGKILL if SIGTERM was ignored past the grace
    /// period. The reap task in start_instance catches the exit and
    /// transitions the state machine to Stopped; the next
    /// ensure_running call wakes it back up.
    ///
    /// Designed to be spawned once from main on the LocalSet. Loops
    /// forever; returns Future is never completed except by panic.
    pub async fn hibernation_sweep_loop(self: Rc<Self>, check_interval: Duration) {
        loop {
            tokio::time::sleep(check_interval).await;
            self.hibernation_sweep_once(std::time::Instant::now());
        }
    }

    /// One sweep iteration. Extracted so tests can drive it without
    /// running the timer loop.
    pub(crate) fn hibernation_sweep_once(&self, now: std::time::Instant) {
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
                        // Bump the deadline so we don't spam SIGKILL
                        // every tick if the kernel takes a moment.
                        *s.kill_deadline.borrow_mut() =
                            Some(now + Duration::from_secs(5));
                    }
                }
                continue;
            }

            let Some(policy) = s.grain.hibernate.as_ref() else {
                continue;
            };
            if policy.idle_secs == 0 {
                continue;
            }
            if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < Duration::from_secs(policy.idle_secs) {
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
            sigterm_grain(&s, pid);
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
            let payload = decode_trigger_payload(row.payload.as_deref());
            let fired = crate::rpc::triggers::invoke_saved(
                &row.token,
                row.method.as_deref(),
                &payload,
                &self.db,
                &self.broker,
                self.sessions.clone(),
                starter.clone(),
            )
            .await;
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
            // Warm the owner session first so the grain's requires
            // (HTTP-side LLM cap, etc) are populated before any
            // HTTP request can land. Best-effort: a grain with no
            // recorded owner skips this silently.
            if let Err(e) = sup.open_owner_session(&id).await {
                tracing::warn!(target = %id, "open owner session: {e}");
            }
            let starter: std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter> =
                std::rc::Rc::new(SupervisorStarter { sup: sup.clone() });
            if let Err(e) = crate::rpc::offer::replay_auto_offers_for_target(
                &id,
                &sup.db,
                &sup.broker,
                sup.sessions.clone(),
                starter,
            )
            .await
            {
                tracing::warn!(target = %id, "replay auto-offers: {e}");
            }
        });
    }

    fn load_manifest(&self, row: &AppInstanceRow) -> Result<Manifest> {
        let raw: String = self.db.with(|c| {
            c.query_row(
                "SELECT manifest_json FROM app_packages WHERE id = ?1",
                params![row.package_id],
                |r| r.get::<_, String>(0),
            )
        })?;
        // We stored a JSON summary at install time, but the real manifest
        // lives on disk under app_dir. Locate via source_url.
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
        let manifest_yaml = std::fs::read_to_string(path.join("darude.app.yaml"))
            .with_context(|| format!("read manifest for {}", row.name))?;
        let _ = raw; // unused; manifest_json is a summary, real source is the yaml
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

/// Graceful-stop signal for a grain. bwrap does not forward signals: a
/// SIGTERM to the monitor process just tears the pidns down, SIGKILLing
/// the grain entrypoint before any trap/cleanup runs — so for the plain
/// Bwrap runtime we signal bwrap's direct child (the entrypoint, pid 1
/// in its pidns) instead. When the entrypoint exits, bwrap follows and
/// the reap task observes its exit status. Falls back to the recorded
/// pid if the child can't be resolved (already exiting, or a non-bwrap
/// runtime). The sweep's SIGKILL escalation still targets the recorded
/// pid — hard teardown is exactly what it's for.
fn sigterm_grain(s: &InstanceState, pid: u32) {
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

/// Wall-clock millis since the epoch. Matches the convention used
/// elsewhere in platformd (auth, install, main) — no chrono dep.
fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Stage a minimal readonly rootfs for a gVisor grain: copy the grain
/// binary to `dest` inside `rootfs`, plus its shared libraries (resolved
/// with `ldd`) at their absolute paths. The same recipe the
/// gvisor-session-spike harness uses, lifted into the supervisor.
fn stage_binary_rootfs(rootfs: &std::path::Path, host_bin: &std::path::Path, dest: &str) -> Result<()> {
    let dest_rel = dest.trim_start_matches('/');
    let dest_path = rootfs.join(dest_rel);
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(host_bin, &dest_path)
        .with_context(|| format!("copy grain binary {} → {}", host_bin.display(), dest_path.display()))?;

    // Resolve and stage shared libs + the dynamic loader via ldd. A static
    // binary yields "not a dynamic executable" / no matches — fine, nothing
    // to stage.
    let out = std::process::Command::new("ldd").arg(host_bin).output();
    if let Ok(out) = out {
        let text = String::from_utf8_lossy(&out.stdout);
        for token in text.split_whitespace() {
            // ldd lines look like "libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x...)"
            // and "/lib64/ld-linux-x86-64.so.2 (0x...)". Copy any absolute path.
            if token.starts_with('/') && std::path::Path::new(token).is_file() {
                let lib_rel = token.trim_start_matches('/');
                let lib_dest = rootfs.join(lib_rel);
                if let Some(parent) = lib_dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let _ = std::fs::copy(token, &lib_dest);
            }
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
    use crate::manifest::{GrainConfig, HibernatePolicy, Manifest, ProvidesEntry, RuntimeSpec};
    use crate::snapshot::SupervisorSnapshot;
    use darude_broker::{Broker, Db};
    use std::collections::BTreeMap;

    #[test]
    fn stage_binary_rootfs_copies_binary_and_libs() {
        // Use a real dynamic binary on the host (/bin/cat) and verify it +
        // at least one of its shared libs land in the staged rootfs.
        let dir = std::env::temp_dir().join(format!("darude-stage-{}", uuid::Uuid::new_v4()));
        let rootfs = dir.join("rootfs");
        let host_bin = std::path::Path::new("/bin/cat");
        if !host_bin.exists() {
            return; // unusual host; nothing to assert
        }
        stage_binary_rootfs(&rootfs, host_bin, "/darude/bin/cat").unwrap();
        assert!(rootfs.join("darude/bin/cat").is_file(), "binary staged");
        // /bin/cat is dynamically linked on Linux; libc should be staged at
        // its absolute path under the rootfs.
        let staged_any_lib = walk_files(&rootfs).any(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().contains(".so"))
                .unwrap_or(false)
        });
        assert!(staged_any_lib, "at least one shared lib staged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn walk_files(root: &std::path::Path) -> impl Iterator<Item = PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
        out.into_iter()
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
            provides: Vec::<ProvidesEntry>::new(),
            requires: BTreeMap::new(),
            permissions: vec![],
            hibernate,
            offer_to: None,
            state_template: false,
        }
    }

    fn dummy_manifest(hibernate: Option<HibernatePolicy>) -> Manifest {
        Manifest {
            id: "test-app".into(),
            name: "Test".into(),
            version: "0.0.0".into(),
            hidden: false,
            grains: vec![dummy_grain(hibernate)],
            default_grain: crate::manifest::DEFAULT_GRAIN_ID.into(),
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
            last_exit: RefCell::new(None),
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
    /// - No hibernate policy → leave alone, even if idle for ages.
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

            // 3. Ineligible: idle but no policy.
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
                let Some(policy) = s.grain.hibernate.as_ref() else {
                    continue;
                };
                if policy.idle_secs == 0 {
                    continue;
                }
                if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                    continue;
                }
                let idle = now.duration_since(*s.last_seen_at.borrow());
                if idle < std::time::Duration::from_secs(policy.idle_secs) {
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
                let Some(policy) = s.grain.hibernate.as_ref() else {
                    continue;
                };
                if policy.idle_secs == 0
                    || !matches!(*s.status.borrow(), InstanceStatus::Ready)
                {
                    continue;
                }
                let idle = now.duration_since(*s.last_seen_at.borrow());
                if idle < std::time::Duration::from_secs(policy.idle_secs) {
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
            sup.hibernation_sweep_once(t0);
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
            sup.hibernation_sweep_once(t0 + std::time::Duration::from_secs(1));
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(
                sigterm_ignorer.try_wait().unwrap().is_none(),
                "process should still be alive before grace expires"
            );

            // Tick 3 PAST grace → SIGKILL.
            sup.hibernation_sweep_once(t0 + HIBERNATE_GRACE + std::time::Duration::from_secs(1));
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
        rights: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Box<dyn capnp::private::capability::ClientHook>)>>> + 'a>>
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
            let mut out: Vec<(String, Box<dyn capnp::private::capability::ClientHook>)> =
                Vec::new();
            for cap in caps {
                let Some(logical) = cap.logical.clone() else {
                    continue;
                };
                let Some(req) = grain.requires.get(&logical) else {
                    // Grant for a logical the manifest no longer
                    // declares — orphan, skip.
                    continue;
                };
                let (interface, _req_rights) = match req {
                    crate::manifest::Requirement::Egress { .. } => continue,
                    crate::manifest::Requirement::Interface { interface, rights, .. } => {
                        (interface.clone(), rights.clone())
                    }
                };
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
                        session_id: format!("owner-session:{}", principal.username),
                    };
                    let client: spawn::Client = capnp_rpc::new_client(spawn_impl);
                    out.push((logical, client.into_client_hook()));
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
                    out.push((logical, client.into_client_hook()));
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
                    out.push((logical, client.into_client_hook()));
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
                    out.push((logical, client.into_client_hook()));
                    continue;
                }
                let provider = crate::rpc::LazyProvider::direct(
                    cap.object_id.clone(),
                    interface.clone(),
                    starter.clone(),
                    self.sup.sessions.clone(),
                    principal.clone(),
                    rights.to_vec(),
                );
                if let Some(hook) = crate::rpc::generic_caretaker::mint_caretaker(
                    &self.sup.broker,
                    &cap,
                    &interface,
                    grain_id,
                    "owner-session",
                    provider,
                ) {
                    out.push((logical, hook));
                }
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
fn tail_lines<R>(stream: R, prefix: String, is_err: bool)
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
                    if is_err {
                        eprintln!("{prefix} {l}");
                    } else {
                        println!("{prefix} {l}");
                    }
                }
                Err(e) => {
                    tracing::warn!("supervisor: read child stream: {e}");
                    return;
                }
            }
        }
    });
}
