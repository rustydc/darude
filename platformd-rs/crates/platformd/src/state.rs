// Shared state held across all request handlers.
//
// Cheap to clone (Arc inside). Carries the database handle, the broker,
// platform-wide configuration, the snapshot bridge into supervisor
// state, and the command channel out to the supervisor task. The
// supervisor itself can't go directly into AppState — it holds !Send
// state (Rc<InstanceState>, RefCells) tied to a LocalSet — so we
// expose it via the snapshot for reads and a mpsc Sender for writes.

use anyhow::Result;
use darude_broker::{Broker, Db};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

#[derive(Debug)]
pub enum SupervisorCmd {
    /// Boot a freshly-installed instance. The supervisor's
    /// start_instance does manifest load + cap.sock + bwrap spawn.
    StartInstance(String),
    /// User-initiated stop: SIGTERM the running child (reversible —
    /// the grain stays installed and can be restarted). Fire-and-
    /// forget like StartInstance; the UI polls status afterward.
    StopInstance(String),
    SetUdp {
        instance_id: String,
        slot: String,
        grant: bool,
        respond: oneshot::Sender<Result<Option<u16>, String>>,
    },
    /// Permanently delete a grain: kill the process, drop it from the
    /// supervisor + snapshot, sever its capabilities, delete its
    /// control rows, and remove its on-disk state. Awaits a result so
    /// the HTTP layer can report success/failure.
    DeleteInstance { instance_id: String, respond: oneshot::Sender<Result<(), String>> },
    /// Quiesce a grain for state-dir maintenance (backup pack /
    /// restore swap): take the supervisor's maintenance hold, stop the
    /// grain through the graceful hibernation path, and await Stopped.
    /// The HTTP layer packs/swaps the state dir only after this
    /// resolves Ok, and MUST follow up with ResumeInstance — the hold
    /// blocks every wake until released.
    QuiesceInstance {
        instance_id: String,
        respond: oneshot::Sender<Result<crate::supervisor::QuiesceInfo, String>>,
    },
    /// Release a maintenance hold. `restart: true` also wakes the
    /// grain (a grain that was running before its backup/restore comes
    /// straight back); otherwise it stays hibernated and the next
    /// call wakes it. Fire-and-forget.
    ResumeInstance { instance_id: String, restart: bool },
    /// Move a grain to another release of its app (supervisor/update.rs).
    /// Resolves once the new one is up, or the old one is back in place.
    UpdateInstance {
        instance_id: String,
        release_id: String,
        respond: oneshot::Sender<Result<(), String>>,
    },
    /// Undo a grain's last update: the previous release and its data.
    RollbackInstance { instance_id: String, respond: oneshot::Sender<Result<(), String>> },
    /// Wake-on-call for HTTP grains: ensure the instance is Ready
    /// (start it if hibernated/never-started, await readiness),
    /// then report back. The HTTP proxy fires this when a request
    /// arrives for a grain whose http.sock is gone, and awaits the
    /// response before forwarding. Idempotent — a Ready instance
    /// resolves immediately.
    EnsureRunning { instance_id: String, respond: oneshot::Sender<Result<(), String>> },
    /// Powerbox-offer: introduce `source` to `target` by recording a
    /// durable grant the target pulls through Self (a slot binding or
    /// a stash tool). Runs on the supervisor's LocalSet because the
    /// session pool is !Send. The HTTP layer fires this and awaits
    /// the response channel for the result.
    OfferCap {
        target: String,
        source: String,
        /// Which of the source's exported interfaces to introduce.
        /// None means the source grain's declared `api:`.
        interface: Option<String>,
        /// Where the cap lands on the target: None = auto-route
        /// (matching slot when unambiguous, else the tool channel),
        /// Some(name) = bind into that requires slot, Some("") =
        /// force the tool channel. See OfferParams::slot.
        slot: Option<String>,
        /// Human-readable label the user picked at offer time;
        /// becomes OpaqueCap.label so the receiver can name the
        /// cap (e.g. the LLM agent loop uses it as a tool-name
        /// prefix to keep two waves of the same interface
        /// distinguishable).
        label: Option<String>,
        /// Capability id of the user's own access grant to the
        /// source (if any). Threaded into the introduction grant's
        /// parent_id so revoking the user's source-access also
        /// severs the introduced cap. None for owners.
        parent_id: Option<String>,
        /// Offerer's username for SessionBootstrap principal
        /// binding. Set by the user-initiated powerbox path so an
        /// offered cap routes through the source grain's per-session
        /// dispatch and acts as the offerer on the backend. None for
        /// system-driven offers (auto-offer at launch, etc.) where
        /// there's no per-user identity to bind to.
        offerer_username: Option<String>,
        /// Rights to grant, a subset of the source interface's declared
        /// rights. `None` = the interface's full declared set (auto-offers
        /// at launch); `Some` = the explicit subset the user picked in the
        /// powerbox. Threaded into the broker grant and the source-side
        /// session so the grain's bridge enforces read vs write.
        rights: Option<Vec<String>>,
        respond: oneshot::Sender<Result<(), String>>,
    },
    /// Slot-target a DIRECT grant mint after the fact (a shelf share to
    /// a grain — the mint happened in the HTTP layer, which has no slot
    /// machinery): auto-route the row's interface into a matching
    /// declared slot on the target and push the slotBound diff, or wake
    /// the target so its stash pull sees the grant. Fire-and-forget —
    /// the row is already the durable delivery; this only makes the
    /// landing live. Runs on the LocalSet (session pool is !Send).
    SlotTargetGrant { cap_id: String, target: String },
    /// Attach an Observer to a grant (docs/audit.md). Validates that
    /// `observer_instance` exports `observer.v1`, mints a durable SturdyRef
    /// for it chained under `cap_id` (so severing the grant tears down the
    /// observation), and records the token on the grant row. Runs on the
    /// LocalSet because opening the observer's session is !Send. Awaits a
    /// result so the HTTP layer can report success/failure.
    AttachObserver {
        cap_id: String,
        observer_instance: String,
        /// Include a redacted params/results snapshot in fires.
        capture: bool,
        /// Consult the observer before each forward and refuse on veto.
        gate: bool,
        respond: oneshot::Sender<Result<(), String>>,
    },
    /// A grain's rows changed under its open sessions — a severed
    /// binding, a pre-announce provides map — so cached sessions must
    /// lapse. Evict only: the next use re-opens LAZILY over the v2
    /// registration and the factory re-runs against the broker's
    /// current truth. (The v1-era eager re-handshake is graveyard —
    /// docs/grain-abi-v2.md; RebindRequires was this command's name
    /// when it still reopened.) Fire-and-forget; rows are durable.
    ///
    /// `revoked_binding` — Some((slot, label)) when the change was a
    /// SEVER of a slot-bound grant: the handler pushes the best-effort
    /// `Grain.slotRevoked` diff to a registered grain before evicting,
    /// so a live consumer (a chat's tool list, grist's formula table)
    /// reacts without polling. Rows stay the truth; a missed push
    /// reconciles at the next pull.
    EvictSessions { instance_id: String, revoked_binding: Option<(String, String)> },
    /// Console: list the introspectable methods (with param JSON
    /// schemas) of the interfaces a grain provides. Pure schema work,
    /// but runs on the LocalSet because SchemaCache is !Send. The HTTP
    /// layer awaits the JSON result.
    ListMethods { grain_id: String, respond: oneshot::Sender<Result<serde_json::Value, String>> },
    /// Console: invoke one method on a grain's provided cap with
    /// JSON-encoded params, returning the result as JSON. Resolves the
    /// cap under `principal` (so the call audits as that user), waking
    /// the grain if needed.
    InvokeMethod {
        grain_id: String,
        interface: String,
        method: String,
        params: serde_json::Value,
        principal: crate::rpc::session_pool::PrincipalKey,
        rights: Vec<String>,
        /// The caller's access-grant cap id (anchors the audit/sever
        /// caretaker), or None for an owner.
        authority_cap_id: Option<String>,
        /// The calling user's id — used to authorize cap-typed params
        /// (the user must have access to any grain a cap reference names).
        user_id: String,
        respond: oneshot::Sender<Result<serde_json::Value, String>>,
    },
}

#[derive(Clone)]
pub struct AppState(pub Arc<AppStateInner>);

pub struct AppStateInner {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub snapshot: crate::snapshot::SupervisorSnapshot,
    pub data_dir: PathBuf,
    pub workspace_root: PathBuf,
    /// Server-side random salt for HMAC-signed handoff tokens and
    /// per-grain cookies (see handoff.rs). Persisted in the data dir so
    /// grain cookies survive restarts.
    pub server_salt: String,
    /// Host:port the shell answers on (e.g. "localhost:7777").
    pub public_host: String,
    pub public_scheme: String,
    /// Channel to the supervisor task on the LocalSet. None in test
    /// configurations that don't run the supervisor.
    pub supervisor_tx: Option<UnboundedSender<SupervisorCmd>>,
    /// Live-update bus (events.rs): supervisor/log/broker producers
    /// poke it; the /api/events SSE stream fans it out to the shell.
    pub events: crate::events::EventBus,
}

impl AppState {
    pub fn new(inner: AppStateInner) -> Self {
        Self(Arc::new(inner))
    }
}

impl std::ops::Deref for AppState {
    type Target = AppStateInner;
    fn deref(&self) -> &AppStateInner {
        &self.0
    }
}

/// Read or create the server salt file under the data dir. Mirrors the
/// TS behavior which keeps a `salt.txt` for the same reason.
pub fn load_or_create_salt(data_dir: &std::path::Path) -> Result<String> {
    use rand::RngCore;
    let p = data_dir.join("salt.txt");
    if p.exists() {
        let s = std::fs::read_to_string(&p)?;
        return Ok(s.trim().to_string());
    }
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    let s = hex::encode(buf);
    std::fs::write(&p, &s)?;
    // This file is the forgery key for every HMAC-signed grain cookie and
    // handoff token — anyone who can read it can mint a valid one. Lock it
    // to owner-only before returning (write() lands it at the default umask,
    // typically 0644).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(s)
}
