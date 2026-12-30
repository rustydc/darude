// Capability broker — durable record of every cap that's been minted.
// Direct port of packages/platformd/src/broker.ts; same SQLite schema,
// same parent_id-chain semantics, same audit emissions.
//
// The TS broker also creates "caretakers" — live RpcTarget objects
// that wrap a real impl and intercept every call to do sever-checks
// and audit logging. The caretaker layer is RPC-shape-specific and
// lands with slice 5 (the capnp-rpc bridge) — this file is just the
// durable side.

pub mod db;
pub mod egress_scope;
pub mod row;

use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use uuid::Uuid;

pub use db::Db;
pub use egress_scope::{pattern_matches_host, EgressScope};
pub use row::{AuditStatus, CapabilityRow, ScheduledTriggerRow};

/// A declared slot — a typed purpose others may wire into
/// (docs/grain-abi-v2.md, "Slots"). `interface` empty = untyped
/// (explicit-pick only, never auto-routed); `many` slots accumulate
/// labeled bindings.
#[derive(Clone, Debug, Default)]
pub struct SlotClaim {
    pub name: String,
    pub interface: String,
    pub rights: Vec<String>,
    pub many: bool,
    pub doc: String,
}

/// A grant row's description, as Cap.describe projects it.
#[derive(Clone, Debug, Default)]
pub struct GrantDesc {
    /// The row's offer_interface, when recorded ('' otherwise) — the
    /// caretaker's own `interface` field is the authority for a live
    /// edge; this is the durable hint.
    pub interface: String,
    pub rights: Vec<String>,
    /// Requires-slot logical, when this grant is a slot binding.
    pub logical: String,
    pub offer_label: String,
    pub offerer: String,
    pub tag: String,
}

#[derive(Debug, Clone)]
pub struct GrantParams {
    pub subject_id: String,
    pub object_id: String,
    pub rights: Vec<String>,
    pub parent_id: Option<String>,
    pub logical: Option<String>,
    /// Human-readable tag attached to this delegation hop. The audit
    /// log shows it inline; the shell renders parent chains as the
    /// attribution path. Severable independently of its parent.
    pub display_tag: Option<String>,
    /// Username of the user whose powerbox offer minted this grant.
    /// Persisted so the replay-on-Ready path can re-bind caps to the
    /// same identity after the receiver hibernates and restarts.
    /// None for system-driven offers (auto-offer at launch, cluster
    /// from: wires).
    pub offerer_username: Option<String>,
    /// Powerbox offer label (per-offer override, else the source grain's
    /// display name). Persisted so the replay-on-Ready path re-delivers
    /// the cap under the same label the original offer used — receivers
    /// that key on the label (the grist bridge → tool handle) then dedup
    /// the initial delivery and each replay into one cap. None for grants
    /// with no offer label.
    pub offer_label: Option<String>,
    /// Which of the source's exported interfaces this grant vends (the
    /// delivered OpaqueCap's type). Written by the powerbox offer path;
    /// read by replay-on-ready so re-delivery carries what was granted
    /// instead of re-deriving a default. Delivery metadata like
    /// offer_label — never authorization. None for non-offer grants.
    pub offer_interface: Option<String>,
}

/// The Observer governing a grant (docs/audit.md): its saved token plus the
/// two per-grant flags. Returned by `observer_for` after the parent-chain
/// walk, so a caretaker learns in one lookup whether to gate (pre-call) and
/// whether to capture content.
#[derive(Debug, Clone)]
pub struct ObserverConfig {
    pub token: String,
    /// Include a redacted params/results snapshot in the fired Exercise.
    pub capture: bool,
    /// Consult the observer before the forward and refuse on veto.
    pub gate: bool,
}

#[derive(Debug, Clone)]
pub struct SturdyRefRow {
    pub token: String,
    pub provider_id: String,
    pub interface: String,
    pub object_id: Option<String>,
    pub owner_subject: String,
    pub parent_cap_id: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// A holder's durable held cap (docs/durable-held-caps.md): the holder
/// holds `token`, re-vended at its handshake, with the Sink's wakeup
/// policy and the latest coalesced pending payload.
#[derive(Debug, Clone)]
pub struct SavedCapRow {
    pub holder_id: String,
    pub token: String,
    pub policy_kind: String,
    pub policy_interval_ms: Option<i64>,
    pub pending_payload: Option<Vec<u8>>,
    pub last_delivered_at: Option<i64>,
    pub created_at: i64,
    /// Provider-offered display label for this saved sub-object (advisory;
    /// the discovery walk uses it as the entry label, else the interface).
    pub name: Option<String>,
}

/// Where a discovered cap came from — the two sources the discovery walk
/// merges (docs/self-discovery.md, "The one walk"). Both are things the
/// principal *holds*; they differ only in how they're stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapSource {
    /// A live broker grant (the `capabilities` table). `cap_id` is the row id.
    Grant,
    /// A durable saved cap — a SturdyRef the principal holds, re-vended at
    /// its handshake (docs/durable-held-caps.md). `token` identifies it;
    /// restored on `get`, not on list, so enumerating wakes no provider.
    Saved,
}

/// One row of the discovery walk: the cap-*detail* projection over the two
/// structures (docs/self-discovery.md, "Generalize the walk"). This is the
/// pure, broker-known view — interface as stored on the row, rights parsed,
/// provenance carried. The platformd discovery layer resolves a
/// requires-bound cap's interface from the holder's manifest and applies
/// rights-filtering (with the platform-synth exemption); the broker stays
/// policy-free.
///
/// NOTE — held, not rooted. `held_caps` enumerates what a principal
/// *holds* (`subject`); it is deliberately NOT the delegation subtree
/// (`subtree_cap_ids`), which drives sever/observe/audit. Keeping these
/// distinct is load-bearing (docs/self-discovery.md, "Hold vs. rooted").
#[derive(Debug, Clone)]
pub struct CapDetail {
    pub source: CapSource,
    /// The broker grant id (`Grant`), or the anchoring grant of a saved
    /// cap (`Saved`, from the SturdyRef's `parent_cap_id`; empty if none).
    pub cap_id: String,
    /// The durable token — set only for `Saved` entries.
    pub token: Option<String>,
    /// The provider grain this cap points at.
    pub object_id: String,
    /// The interface, when the row already knows it: `offer_interface` for
    /// an offered grant, the SturdyRef's interface for a saved cap. `None`
    /// for a requires-bound grant whose interface lives in the holder's
    /// manifest — the platformd discovery layer fills that in.
    pub interface: Option<String>,
    /// The requires-slot name, when the grant fills one (naming + the
    /// manifest interface lookup the platformd layer does).
    pub logical: Option<String>,
    /// A display label for the shelf: the offer label when set, else the
    /// logical name, else the creation tag.
    pub label: Option<String>,
    /// The rights the grant carries (parsed from `rights_json`). Empty for a
    /// saved cap (the token's authority is its parent grant's).
    pub rights: Vec<String>,
    /// Provenance: who offered it (powerbox), its delegation parent, and the
    /// creation tag (`cluster-wire` / `powerbox:spawn` / `platform:*` / …).
    pub offerer_username: Option<String>,
    pub parent_id: Option<String>,
    pub display_tag: Option<String>,
}

impl CapDetail {
    /// Project a live grant row into the detail view.
    fn from_grant(row: &CapabilityRow) -> Self {
        let rights: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
        let label = row
            .offer_label
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| row.logical.clone())
            .or_else(|| row.display_tag.clone());
        CapDetail {
            source: CapSource::Grant,
            cap_id: row.id.clone(),
            token: None,
            object_id: row.object_id.clone(),
            interface: row.offer_interface.clone().filter(|s| !s.is_empty()),
            logical: row.logical.clone(),
            label,
            rights,
            offerer_username: row.offerer_username.clone(),
            parent_id: row.parent_id.clone(),
            display_tag: row.display_tag.clone(),
        }
    }
}

/// What `route_saved_cap_fire` tells the caller to do after coalescing a fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FireAction {
    /// Wake + deliver now (immediate, or the first fire of a debounce/digest
    /// burst is handled via Defer, so this is the immediate path).
    DeliverNow,
    /// Schedule a drain at `fire_at`; `repeat_ms` set => periodic (digest).
    Defer { fire_at: i64, repeat_ms: Option<i64> },
    /// Do nothing now — a drain is already pending, or piggyback waits for
    /// the holder's next handshake.
    Hold,
    /// (holder, token) isn't a registered saved cap.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct AuditInput {
    pub caretaker_id: String,
    pub subject_id: String,
    pub session_id: Option<String>,
    pub interface: Option<String>,
    pub operation: String,
    pub status: AuditStatus,
    pub error: Option<String>,
}

/// One (instance, host) entry in the egress domain ledger.
#[derive(Debug, Clone)]
pub struct EgressDomainRow {
    pub instance_id: String,
    pub host: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub ok_count: i64,
    pub denied_count: i64,
    pub blocked_at: Option<i64>,
    pub blocked_by: Option<String>,
    pub approved_at: Option<i64>,
    pub approved_by: Option<String>,
    pub pending_at: Option<i64>,
}

/// One (instance, package) entry in the spawn ledger — the
/// egress_domains shape applied to spawning (docs/spawn-policy.md).
#[derive(Debug, Clone)]
pub struct SpawnLedgerRow {
    pub instance_id: String,
    pub package_id: String,
    pub first_at: i64,
    pub last_at: i64,
    pub ok_count: i64,
    pub denied_count: i64,
    pub blocked_at: Option<i64>,
    pub blocked_by: Option<String>,
}

/// The approval/block state of one ledger host, as the forward proxy
/// consults it per connection.
#[derive(Debug, Clone)]
pub struct EgressDomainState {
    pub host: String,
    pub approved: bool,
    pub blocked: bool,
}

/// What the proxy decided about one contact attempt — drives how the
/// ledger row is updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressContact {
    /// Connection permitted. `via` stamps the approval on a row that
    /// doesn't have one yet ("auto", "manifest", "admin-grant"); an
    /// existing approval is never overwritten.
    Allowed { via: &'static str },
    /// Refused by policy (allowlist / SSRF / block) — never prompts.
    Denied,
    /// Refused pending owner approval (prompt mode) — parks the row as
    /// pending so the owner gets asked.
    Pending,
}

/// Canonical ledger form of a host: lowercased, FQDN trailing dot and
/// IPv6 brackets stripped — so the proxy's recorded contacts and the
/// admin's block entries land on the same row.
fn normalize_egress_host(host: &str) -> String {
    host.trim()
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

#[derive(Debug, Clone)]
pub enum BrokerEvent {
    Mint {
        capability_id: String,
        subject_id: String,
    },
    Sever {
        capability_id: String,
        reason: String,
    },
    Audit {
        caretaker_id: String,
        operation: String,
        status: AuditStatus,
    },
    /// A scheduled trigger row was just inserted. The schedule sweep
    /// listens for this to wake immediately instead of polling, so a
    /// freshly-scheduled trigger fires on time rather than at the next
    /// poll tick. Carries the new row's `fire_at` so a listener could
    /// prioritize, though the sweep just re-reads the table.
    ScheduledTriggerAdded {
        id: String,
        fire_at: i64,
    },
    /// The egress domain ledger moved in a way UIs care about: a new
    /// domain appeared, went pending, was approved/blocked/unblocked,
    /// or an instance's egress mode changed. (Per-connection count
    /// bumps on existing rows deliberately do NOT fire this.)
    EgressChanged {
        instance_id: String,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("capability {0} has been revoked")]
pub struct CapabilityRevoked(pub String);

/// `Arc` (not `Box`) so `emit` can clone the callbacks out from under the
/// listeners lock and invoke them unlocked — a listener that drops its own
/// `Subscription` (re-locking the list) then can't deadlock.
type Listener = Arc<dyn Fn(&BrokerEvent) + Send + Sync>;

/// The set of event listeners, keyed by id so a `subscribe` handle can
/// remove exactly its own on drop (unlike `on_event`, which is permanent).
/// Shared via `Arc` so a `Subscription` can reach it after the fact.
type Listeners = Arc<Mutex<Vec<(u64, Listener)>>>;

/// A removable event subscription (docs/self-discovery.md, `Self.watch`).
/// Holding it keeps the listener registered; dropping it deregisters —
/// so a per-grain watch doesn't leak a listener for the process lifetime
/// the way `on_event` would. Returned by [`Broker::subscribe`].
pub struct Subscription {
    listeners: Listeners,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Ok(mut ls) = self.listeners.lock() {
            ls.retain(|(i, _)| *i != self.id);
        }
    }
}

pub struct Broker {
    db: Db,
    /// In-memory mirror of the revocation set + parent chain. Loaded
    /// from disk at startup (`rehydrate`) and kept in lockstep with
    /// `grantCapability` / `sever`. Read-heavy: isSevered walks the
    /// chain on every audited call.
    inner: RwLock<Inner>,
    listeners: Listeners,
    /// Monotonic id source for keyed listeners (both `on_event` and
    /// `subscribe` take one; only `subscribe` hands back the key).
    next_listener_id: std::sync::atomic::AtomicU64,
    /// In-memory audit buffer. `audit()` pushes here (cheap) instead of
    /// writing through to SQLite on every forwarded call — the per-call
    /// fsync was the dominant hot-path cost. `flush_audit()` drains the
    /// buffer to disk in one batched transaction; platformd drives it on
    /// a ~250ms timer, before each audit read, and on shutdown. The live
    /// `BrokerEvent::Audit` still fires synchronously, so any real-time
    /// listener is unaffected by the batching.
    audit_buf: Mutex<Vec<PendingAudit>>,
    /// Test seam — defaults to wall-clock millis.
    now: fn() -> i64,
}

/// A fully-resolved audit row waiting to be flushed to SQLite. ts is
/// stamped at `audit()` time (not flush time) so the durable row
/// records when the call happened, not when the batch landed. (Row ids
/// are minted at flush time, since coalescing may merge rows.)
struct PendingAudit {
    ts: i64,
    input: AuditInput,
}

/// Flush the audit buffer inline once it reaches this many rows, so a
/// burst between timer ticks can't grow memory unbounded. Normal
/// operation flushes on the timer well below this.
const AUDIT_BUF_SOFT_CAP: usize = 1024;

/// Coalescing window for audit rows. Identical events are merged into one
/// row as long as that row *started* within this window, so a hot path
/// produces ~one row per key per window (bounding both row count and the
/// time a single row can span) rather than one row per call.
const AUDIT_COALESCE_WINDOW_MS: i64 = 60_000;

/// The identity of an audit event for coalescing: everything except `id`
/// and the timestamp. Two events with the same key are the "same" call
/// repeated and collapse into one counted row.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CoalesceKey {
    caretaker_id: String,
    subject_id: String,
    session_id: Option<String>,
    interface: Option<String>,
    operation: String,
    status: &'static str,
    error: Option<String>,
}

/// Aggregate for a CoalesceKey within one flush: how many events and
/// their timestamp span.
struct CoalesceAgg {
    count: i64,
    first_ts: i64,
    last_ts: i64,
}

#[derive(Default)]
struct Inner {
    /// TRANSITIVELY severed ids: severing expands the whole subtree into
    /// this set (see `Broker::sever`), so the call-path check is one
    /// lookup with no ancestor walk. The database records only the
    /// directly-severed row (`revoked_at`); this set is the expanded,
    /// in-memory form, rebuilt by `rehydrate`.
    severed: HashSet<String>,
    parent_of: HashMap<String, String>,
    /// Additional revocation dependency of a forwarded callback. Keeping
    /// this separate from parent_of preserves ownership and audit scope.
    callback_via: HashMap<String, String>,
}

impl Inner {
    /// Every id in the subtree rooted at `root` (inclusive): one inversion
    /// of the child→parent map, then a DFS. Cycle-safe (the visited set
    /// terminates any parent_id cycle). Runs at sever/rehydrate/audit-scope
    /// time, never on the call path.
    fn subtree_of(&self, root: &str) -> HashSet<String> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for (child, parent) in self.parent_of.iter() {
            children.entry(parent.as_str()).or_default().push(child.as_str());
        }
        let mut out = HashSet::new();
        let mut stack = vec![root];
        while let Some(cur) = stack.pop() {
            if !out.insert(cur.to_string()) {
                continue; // already visited — cycle-safe
            }
            if let Some(kids) = children.get(cur) {
                stack.extend(kids.iter().copied());
            }
        }
        out
    }

    /// Corrupt parent_id cycles fail closed. A cycle is impossible via
    /// the API (parent_id is written once, at INSERT, to an existing
    /// row) but nothing in the schema forbids one; the old per-call
    /// ancestor walk treated an unresolvable chain as severed, and this
    /// keeps that posture: every id whose ancestor chain never reaches
    /// a root is quarantined into the severed set at rehydrate.
    fn quarantine_cycles(&mut self) {
        let mut ok: HashSet<String> = HashSet::new();
        let mut bad: HashSet<String> = HashSet::new();
        for start in self.parent_of.keys() {
            if ok.contains(start) || bad.contains(start) {
                continue;
            }
            let mut path: Vec<String> = Vec::new();
            let mut on_path: HashSet<String> = HashSet::new();
            let mut cur = start.clone();
            let path_is_bad = loop {
                if ok.contains(&cur) {
                    break false;
                }
                if bad.contains(&cur) || !on_path.insert(cur.clone()) {
                    break true; // known-bad ancestor, or revisit = cycle
                }
                path.push(cur.clone());
                match self.parent_of.get(&cur) {
                    Some(p) => cur = p.clone(),
                    None => break false, // reached a root
                }
            };
            if path_is_bad {
                bad.extend(path);
            } else {
                ok.extend(path);
            }
        }
        if !bad.is_empty() {
            tracing::error!(
                count = bad.len(),
                "rehydrate: parent_id cycle detected; failing closed (quarantined as severed)"
            );
            self.severed.extend(bad);
        }
    }

    /// Follow both authority and callback dependencies on revoke and reload.
    fn expand_severed(&mut self, mut stack: Vec<String>) {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for (child, parent) in self.parent_of.iter().chain(&self.callback_via) {
            children.entry(parent.as_str()).or_default().push(child.as_str());
        }
        let mut visited: HashSet<String> = HashSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur.clone()) {
                continue;
            }
            if let Some(kids) = children.get(cur.as_str()) {
                for k in kids {
                    stack.push((*k).to_string());
                }
            }
            self.severed.insert(cur);
        }
    }
}

impl Broker {
    pub fn new(db: Db) -> Result<Self> {
        let inner = Inner::rehydrate(&db)?;
        Ok(Self {
            db,
            inner: RwLock::new(inner),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener_id: std::sync::atomic::AtomicU64::new(0),
            audit_buf: Mutex::new(Vec::new()),
            now: || chrono_millis(),
        })
    }

    #[cfg(test)]
    pub fn new_with_clock(db: Db, now: fn() -> i64) -> Result<Self> {
        let inner = Inner::rehydrate(&db)?;
        Ok(Self {
            db,
            inner: RwLock::new(inner),
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_listener_id: std::sync::atomic::AtomicU64::new(0),
            audit_buf: Mutex::new(Vec::new()),
            now,
        })
    }

    pub fn db(&self) -> Db {
        self.db.clone()
    }

    /// Write a durable capability row. Used at install/wire time and
    /// by transitive delegation. Returns the new capability id.
    ///
    /// Refuses a parent that is (transitively) severed: every mint path
    /// has already sever-checked the authority it mints under, so a
    /// severed parent here means a racing revocation — fail closed
    /// rather than grow a dead subtree. (The severed set is expanded at
    /// sever time, so a mint that slips between this check and the
    /// parent-map insert is caught below and marked severed in memory;
    /// rehydrate reaches the same answer by re-expanding.)
    pub fn grant_capability(&self, params: &GrantParams) -> Result<String> {
        self.grant_via(params, None)
    }

    fn grant_via(&self, params: &GrantParams, callback_via: Option<&str>) -> Result<String> {
        let id = self.db.with(|c| self.insert_grant(c, params, callback_via))?;
        self.index_grant(&id, params, callback_via);
        self.emit(BrokerEvent::Mint {
            capability_id: id.clone(),
            subject_id: params.subject_id.clone(),
        });
        Ok(id)
    }

    /// Commit a change and its grants together (e.g. creating an invited
    /// account). The closure runs under the database lock: use only the
    /// supplied transaction for SQL. No index entries or events on rollback.
    pub fn transaction_with_grants<T>(
        &self,
        run: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(T, Vec<GrantParams>)>,
    ) -> Result<T> {
        let (value, issued) = self.db.with(|c| -> Result<_> {
            let tx = c.unchecked_transaction()?;
            let (value, grants) = run(&tx)?;
            let mut issued = Vec::with_capacity(grants.len());
            for grant in grants {
                issued.push((self.insert_grant(&tx, &grant, None)?, grant));
            }
            tx.commit()?;
            for (id, grant) in &issued {
                self.index_grant(id, grant, None);
            }
            Ok((value, issued))
        })?;
        // Listeners may themselves query the database.
        for (capability_id, grant) in issued {
            self.emit(BrokerEvent::Mint { capability_id, subject_id: grant.subject_id });
        }
        Ok(value)
    }

    fn insert_grant(
        &self,
        c: &rusqlite::Connection,
        params: &GrantParams,
        callback_via: Option<&str>,
    ) -> Result<String> {
        for p in params.parent_id.as_deref().into_iter().chain(callback_via) {
            if self.is_severed(p) {
                return Err(anyhow::anyhow!("grant_capability: parent {p} is severed"));
            }
        }
        let id = Uuid::new_v4().to_string();
        let created_at = (self.now)();
        let rights_json = serde_json::to_string(&params.rights)?;
        c.execute(
            "INSERT INTO capabilities (
                    id, subject_id, object_id, rights_json,
                    parent_id, logical, display_tag, offerer_username,
                    offer_label, offer_interface, created_at, expires_at, revoked_at, callback_via
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, NULL, ?12)",
            params![
                id,
                params.subject_id,
                params.object_id,
                rights_json,
                params.parent_id,
                params.logical,
                params.display_tag,
                params.offerer_username,
                params.offer_label,
                params.offer_interface,
                created_at,
                callback_via,
            ],
        )?;
        Ok(id)
    }

    fn index_grant(&self, id: &str, params: &GrantParams, callback_via: Option<&str>) {
        if let Some(p) = &params.parent_id {
            let mut inner = self.inner.write().unwrap();
            inner.parent_of.insert(id.to_owned(), p.clone());
            if let Some(via) = callback_via {
                inner.callback_via.insert(id.to_owned(), via.to_owned());
            }
            // A sever expanded between the pre-check and this insert
            // couldn't have seen this row — mark it now so the in-memory
            // set stays transitively complete (rehydrate agrees: it
            // re-expands from the direct rows).
            if inner.severed.contains(p)
                || callback_via.is_some_and(|via| inner.severed.contains(via))
            {
                inner.severed.insert(id.to_owned());
            }
        }
    }

    /// Change what a live grant allows, in place, keeping everything minted
    /// under it. For the platform caps a grain update re-scopes; severing and
    /// re-granting would take the grain's own delegations down with it.
    pub fn set_capability_rights(&self, cap_id: &str, rights: &[String]) -> Result<()> {
        let rights_json = serde_json::to_string(rights)?;
        self.db.with(|c| {
            c.execute(
                "UPDATE capabilities SET rights_json = ?2 WHERE id = ?1 AND revoked_at IS NULL",
                params![cap_id, rights_json],
            )
        })?;
        Ok(())
    }

    /// Attach a saved Observer to a grant (docs/audit.md). The observer is a
    /// live cap at grant/offer time; the caretaker `save()`s it and records
    /// the resulting durable SturdyRef `token` here, on the grant row, so the
    /// same row replayed on Ready re-vends the observer with no sidecar. This
    /// is a *derived* write (save() is async), which is why it is set after
    /// `grant_capability` rather than carried in `GrantParams`. Idempotent:
    /// re-attaching overwrites (a re-save mints a fresh token for the same
    /// grant). Purely observation metadata — the sever walk never reads it.
    pub fn set_observer_token(&self, cap_id: &str, token: &str) -> Result<()> {
        self.db.with(|c| {
            c.execute(
                "UPDATE capabilities SET observer_token = ?1 WHERE id = ?2",
                params![token, cap_id],
            )
        })?;
        Ok(())
    }

    /// Attach an Observer with its flags (docs/audit.md) — the form the
    /// attach path uses. `capture` includes a redacted params/results
    /// snapshot in fires; `gate` consults the observer before each forward.
    pub fn set_observer_config(
        &self,
        cap_id: &str,
        token: &str,
        capture: bool,
        gate: bool,
    ) -> Result<()> {
        self.db.with(|c| {
            c.execute(
                "UPDATE capabilities
                 SET observer_token = ?1, observer_capture = ?2, observer_gate = ?3
                 WHERE id = ?4",
                params![token, capture as i64, gate as i64, cap_id],
            )
        })?;
        Ok(())
    }

    /// The Observer token attached directly to `cap_id`, if any. Exact
    /// lookup, no chain walk — used by the attach path and tests. The fire
    /// path wants `observer_token_for` (which covers child caretakers).
    pub fn observer_token(&self, cap_id: &str) -> Result<Option<String>> {
        let tok = self.db.with(|c| {
            c.query_row(
                "SELECT observer_token FROM capabilities WHERE id = ?1",
                params![cap_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
        })?;
        Ok(tok.flatten())
    }

    /// The Observer token governing `cap_id`: its own, else the nearest
    /// ancestor's. Observation attaches to a *grant* and covers the whole
    /// subtree beneath it — and the caretaker that actually forwards a call
    /// is typically a *child* of that grant (the session-bound cap minted
    /// under the durable requires-grant), so an exact lookup on the calling
    /// caretaker would miss it. This walks UP the parent chain, exactly like
    /// `is_severed`, and returns the nearest observer. One DB query over the
    /// (in-memory) ancestor chain — no per-ancestor round trips — so the
    /// common no-observer case costs a single empty `IN` lookup per call.
    pub fn observer_for(&self, cap_id: &str) -> Result<Option<ObserverConfig>> {
        // Ancestor chain, self first, bounded + cycle-safe via the in-memory
        // parent map.
        let chain: Vec<String> = {
            let inner = self.inner.read().unwrap();
            let mut chain = Vec::new();
            let mut seen = HashSet::new();
            let mut cur = cap_id.to_string();
            while seen.insert(cur.clone()) && chain.len() < Self::MAX_SEVER_WALK {
                chain.push(cur.clone());
                match inner.parent_of.get(&cur) {
                    Some(p) => cur = p.clone(),
                    None => break,
                }
            }
            chain
        };
        // Single query for any observed cap on the chain, then pick the
        // nearest (chain is ordered self→root).
        let placeholders = vec!["?"; chain.len()].join(",");
        let found: HashMap<String, ObserverConfig> = self.db.with(|c| -> Result<_> {
            let sql = format!(
                "SELECT id, observer_token, observer_capture, observer_gate FROM capabilities
                 WHERE id IN ({placeholders}) AND observer_token IS NOT NULL"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chain.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ObserverConfig {
                        token: r.get::<_, String>(1)?,
                        capture: r.get::<_, i64>(2)? != 0,
                        gate: r.get::<_, i64>(3)? != 0,
                    },
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })?;
        Ok(chain.iter().find_map(|id| found.get(id).cloned()))
    }

    /// Find or create a tagged child capability under `parent_cap_id`.
    /// Tagged children let callers attribute calls ("alice [agent]")
    /// and are severable independently of the parent. We cache by
    /// (parent, tag) so per-user tagging doesn't spam the DB.
    ///
    /// A REVOKED match is returned as-is, never resurrected: holders
    /// re-tag automatically (basic-chat re-tags whenever its root
    /// refreshes), so minting a live sibling here would undo the
    /// revocation on the next call — severing an attribution lane
    /// must stick until the PARENT grant itself is re-established.
    pub fn find_or_create_tagged_child(
        &self,
        parent_cap_id: &str,
        tag: &str,
        subject_id: &str,
        object_id: &str,
    ) -> Result<String> {
        let existing: Option<(String, Option<i64>)> = self.db.with(|c| {
            c.query_row(
                "SELECT id, revoked_at FROM capabilities
                 WHERE parent_id = ?1 AND display_tag = ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![parent_cap_id, tag],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .ok()
        });
        if let Some((id, _)) = existing {
            return Ok(id);
        }
        self.grant_capability(&GrantParams {
            subject_id: subject_id.into(),
            object_id: object_id.into(),
            rights: vec![],
            parent_id: Some(parent_cap_id.into()),
            logical: None,
            display_tag: Some(tag.into()),
            offerer_username: self.get_capability(parent_cap_id)?.and_then(|p| p.offerer_username),
            offer_label: None,
            offer_interface: None,
        })
    }

    /// Display tag on membrane delegation rows (a branded cap handed
    /// grain-to-grain through a caretaker call). One vocabulary word so
    /// the shell can render the hand-off chain.
    pub const MEMBRANE_PASS_TAG: &'static str = "membrane-pass";

    /// One grant row's description — what Cap.describe projects
    /// (docs/grain-abi-v2.md): the membrane answers for any held edge
    /// from this row plus the schema registry, waking nothing.
    pub fn grant_desc(&self, capability_id: &str) -> Result<Option<GrantDesc>> {
        self.db.with(|c| {
            c.query_row(
                "SELECT COALESCE(offer_interface, ''), rights_json, logical, offer_label,
                        offerer_username, display_tag
                 FROM capabilities WHERE id = ?1",
                params![capability_id],
                |r| {
                    Ok(GrantDesc {
                        interface: r.get::<_, String>(0)?,
                        rights: serde_json::from_str(&r.get::<_, String>(1).unwrap_or_default())
                            .unwrap_or_default(),
                        logical: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        offer_label: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        offerer: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        tag: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    })
                },
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
    }

    /// Mint (or reuse) an ATTENUATED child of `parent_cap_id`: narrowed
    /// rights and/or an attribution tag (docs/grain-abi-v2.md,
    /// Cap.attenuate — the generalization of tagged children). The
    /// child parents under the grant, so severing the parent severs
    /// it; dedup is per (parent, tag, rights) so repeated attenuation
    /// with the same shape reuses one row — coherent audit and sever.
    /// Rights-subset validation is the CALLER's job (the caretaker
    /// knows the parent's rights); this records what it's told.
    pub fn find_or_create_attenuated_child(
        &self,
        parent_cap_id: &str,
        tag: &str,
        rights: &[String],
        subject_id: &str,
        object_id: &str,
        offerer: Option<&str>,
    ) -> Result<String> {
        let rights_json = serde_json::to_string(rights)?;
        let existing: Option<(String, Option<i64>)> = self.db.with(|c| {
            c.query_row(
                "SELECT id, revoked_at FROM capabilities
                 WHERE parent_id = ?1 AND display_tag = ?2 AND rights_json = ?3
                   AND offerer_username IS ?4 AND subject_id = ?5 AND offer_interface IS NULL
                 ORDER BY created_at DESC LIMIT 1",
                params![parent_cap_id, tag, rights_json, offerer, subject_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .ok()
        });
        if let Some((id, _)) = existing {
            // A REVOKED match is returned as-is, never resurrected:
            // the caretaker's per-call sever check is what makes
            // "severed means severed" hold for tagged children.
            // Minting a live sibling under the same (parent, tag,
            // rights) would silently undo the revocation on the next
            // call (the e2e-tags regression). Re-enabling the lane is
            // an explicit new act — a different tag, or a fresh grant.
            return Ok(id);
        }
        self.grant_capability(&GrantParams {
            subject_id: subject_id.into(),
            object_id: object_id.into(),
            rights: rights.to_vec(),
            parent_id: Some(parent_cap_id.into()),
            logical: None,
            display_tag: Some(tag.into()),
            offerer_username: offerer.map(Into::into),
            offer_label: None,
            offer_interface: None,
        })
    }

    /// The nearest row on `cap_id`'s ancestor chain (inclusive, self
    /// first) whose subject is `subject` — i.e. the closest node of the
    /// delegation chain the given principal already IS. The membrane's
    /// generalized unwrap rule (docs/membrane-completion.md): a cap
    /// flowing back toward someone on its own chain hands them their
    /// existing grant instead of minting a copy chained under an
    /// intermediary. Chain from the in-memory parent map (cycle-safe,
    /// bounded), subjects resolved in one query — the `observer_for`
    /// pattern.
    pub fn nearest_ancestor_with_subject(
        &self,
        cap_id: &str,
        subject: &str,
    ) -> Result<Option<String>> {
        let chain: Vec<String> = {
            let inner = self.inner.read().unwrap();
            let mut chain = Vec::new();
            let mut seen = HashSet::new();
            let mut cur = cap_id.to_string();
            while seen.insert(cur.clone()) && chain.len() < Self::MAX_SEVER_WALK {
                chain.push(cur.clone());
                match inner.parent_of.get(&cur) {
                    Some(p) => cur = p.clone(),
                    None => break,
                }
            }
            chain
        };
        let subjects: HashMap<String, String> = self.db.with(|c| -> Result<_> {
            let placeholders = vec!["?"; chain.len()].join(",");
            let sql =
                format!("SELECT id, subject_id FROM capabilities WHERE id IN ({placeholders})");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chain.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })?;
        Ok(chain.into_iter().find(|id| subjects.get(id).is_some_and(|s| s == subject)))
    }

    /// Find or create the DELEGATION row recording that the holder of
    /// `parent_cap_id` passed that cap to `subject_id` through the
    /// membrane (docs/membrane-completion.md). Parent = the passed
    /// cap's OWN row — "re-sharing chains under the sharer" — so a
    /// transitive sever of the original grant reaches the delegation,
    /// and the delegation is severable alone without touching the
    /// passer. Persist the passed caretaker's effective identity, interface
    /// and rights. A single authority row can back several shelf entries
    /// with different rights, so only deduplicate equivalent grants.
    pub fn find_or_create_membrane_delegation(
        &self,
        parent_cap_id: &str,
        subject_id: &str,
        object_id: &str,
        grant: &GrantDesc,
        callback_via: Option<&str>,
    ) -> Result<String> {
        let offerer = (!grant.offerer.is_empty()).then_some(grant.offerer.as_str());
        let rights_json = serde_json::to_string(&grant.rights)?;
        let existing: Option<String> = self.db.with(|c| {
            c.query_row(
                "SELECT id FROM capabilities
                 WHERE parent_id = ?1 AND subject_id = ?2 AND display_tag = ?3
                   AND revoked_at IS NULL AND callback_via IS ?4
                   AND offerer_username IS ?5 AND rights_json = ?6 AND offer_interface = ?7
                 ORDER BY created_at DESC LIMIT 1",
                params![
                    parent_cap_id,
                    subject_id,
                    Self::MEMBRANE_PASS_TAG,
                    callback_via,
                    offerer,
                    rights_json,
                    grant.interface
                ],
                |r| r.get::<_, String>(0),
            )
            .ok()
        });
        if let Some(id) = existing {
            // The row query can't see transitive sever (revoked_at stays
            // NULL on descendants); the in-memory set can.
            if !self.is_severed(&id) {
                return Ok(id);
            }
        }
        self.grant_via(
            &GrantParams {
                subject_id: subject_id.into(),
                object_id: object_id.into(),
                rights: grant.rights.clone(),
                parent_id: Some(parent_cap_id.into()),
                logical: None,
                display_tag: Some(Self::MEMBRANE_PASS_TAG.into()),
                offerer_username: offerer.map(Into::into),
                offer_label: None,
                offer_interface: Some(grant.interface.clone()),
            },
            callback_via,
        )
    }

    /// Record the eagerly-fetched recreate key on a crossing-minted row
    /// (docs/membrane-completion.md, stage 3): the bytes the provider's
    /// `restorable.restore()` rebuilds this cap from. Rebuild metadata,
    /// never authorization. Idempotent — a re-fetch overwrites.
    pub fn set_restore_key(&self, cap_id: &str, key: &[u8]) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE capabilities SET restore_key = ?1 WHERE id = ?2",
                params![key, cap_id],
            )?;
            Ok(())
        })
    }

    /// The recreate key recorded on a row, if any. None = the cap is
    /// ephemeral (its provider never answered an eager save).
    pub fn restore_key(&self, cap_id: &str) -> Result<Option<Vec<u8>>> {
        let key = self.db.with(|c| {
            c.query_row(
                "SELECT restore_key FROM capabilities WHERE id = ?1",
                params![cap_id],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()
        })?;
        Ok(key.flatten())
    }

    /// The recreate key governing `cap_id`: its own, else the nearest
    /// ancestor's — a delegation row wraps the SAME underlying cap as
    /// the row it chains under, so an ancestor's key rebuilds it too
    /// (and the eager save may land on the wrap row after a delegation
    /// child was minted). The `observer_for` chain pattern.
    pub fn restore_key_for(&self, cap_id: &str) -> Result<Option<Vec<u8>>> {
        let chain: Vec<String> = {
            let inner = self.inner.read().unwrap();
            let mut chain = Vec::new();
            let mut seen = HashSet::new();
            let mut cur = cap_id.to_string();
            while seen.insert(cur.clone()) && chain.len() < Self::MAX_SEVER_WALK {
                chain.push(cur.clone());
                match inner.parent_of.get(&cur) {
                    Some(p) => cur = p.clone(),
                    None => break,
                }
            }
            chain
        };
        let keys: HashMap<String, Vec<u8>> = self.db.with(|c| -> Result<_> {
            let placeholders = vec!["?"; chain.len()].join(",");
            let sql = format!(
                "SELECT id, restore_key FROM capabilities
                 WHERE id IN ({placeholders}) AND restore_key IS NOT NULL"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chain.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
        })?;
        Ok(chain.into_iter().find_map(|id| keys.get(&id).cloned()))
    }

    /// Sever a capability. Subsequent calls to caretakers for this cap
    /// — or any descendant via parent_id — will fail with
    /// CapabilityRevoked. The DATABASE marks only the directly-severed
    /// row (`revoked_at` — descendants stay NULL; the honest check for
    /// transitive sever is behavioral, docs/cap-lifecycle.md), but the
    /// IN-MEMORY set is expanded to the whole subtree here, so the
    /// per-call `is_severed` check is a single lookup. O(subtree) once
    /// at sever time (rare) instead of an ancestor walk per call
    /// (common).
    pub fn sever(&self, capability_id: &str, reason: &str) -> Result<()> {
        if self.inner.read().unwrap().severed.contains(capability_id) {
            return Ok(()); // already severed
        }
        // Durable row first, memory second — the same order as
        // grant_capability. Severing memory-first would make a failed DB
        // write return Err while the runtime *behaves* severed, and the
        // next rehydrate() would read the un-revoked row and silently
        // resurrect the cap. This way a failure leaves both sides live
        // and the caller knows to retry. The IS NULL guard keeps the
        // original revocation timestamp if the row was already revoked
        // by another path.
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE capabilities SET revoked_at = ?1
                 WHERE id = ?2 AND revoked_at IS NULL",
                params![now, capability_id],
            )?;
            Ok(())
        })?;
        {
            let mut inner = self.inner.write().unwrap();
            if !inner.severed.insert(capability_id.to_string()) {
                return Ok(()); // raced a concurrent sever; that one emitted
            }
            // Expand: every descendant joins the in-memory set under the
            // same write lock, so no mint can interleave (mints take this
            // lock to insert parent_of, and re-check the parent there).
            inner.expand_severed(vec![capability_id.to_owned()]);
        }
        self.emit(BrokerEvent::Sever {
            capability_id: capability_id.into(),
            reason: reason.into(),
        });
        Ok(())
    }

    /// Retire a grant from its requires SLOT without touching the
    /// authority: clears `logical`, so the row stops answering the slot
    /// (handshake resolution, slot counts) while remaining a live held
    /// grant — still in `held_caps`/`Self.held()`, delegations chained
    /// under it intact, severable EXPLICITLY by whoever holds that
    /// authority. The runtime rewire path uses this when a new binding
    /// replaces an occupied singular slot (`rpc::offer`): rebinding
    /// repoints the consumer; it must not destroy the displaced
    /// authority as a side effect (severing is its own deliberate act,
    /// and a sever here would cascade to delegations — e.g. a running
    /// subagent's llm chained under the displaced grant). No event is
    /// emitted: in the rewire flow the follow-up mint of the
    /// replacement binding is the authority change watchers care about.
    pub fn unbind_slot(&self, capability_id: &str) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE capabilities SET logical = NULL WHERE id = ?1",
                params![capability_id],
            )?;
            Ok(())
        })
    }

    /// Stamp a slot binding onto an existing grant row — the inverse of
    /// `unbind_slot`. Used to slot-target a DIRECT mint (a shelf share,
    /// a delegation) after the fact: the row was minted unslotted by a
    /// path that doesn't know the target's slots, and the routing layer
    /// binds it once it has decided where it lands.
    pub fn bind_slot(&self, capability_id: &str, logical: &str) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE capabilities SET logical = ?2 WHERE id = ?1",
                params![capability_id, logical],
            )?;
            Ok(())
        })
    }

    /// Ancestor-walk bound for the chain walks that still walk
    /// (`observer_for`, `effective_egress_scope`). Real delegation
    /// chains are a handful of hops; anything near this depth is a
    /// corrupt parent_id cycle.
    const MAX_SEVER_WALK: usize = 1024;

    /// True iff this capability or any ancestor has been severed.
    ///
    /// One set lookup — no walk. The severed set is TRANSITIVELY
    /// complete: `sever` expands the subtree at sever time, mints under
    /// a severed parent are refused (or marked, on the race), and
    /// `rehydrate` re-expands at boot. The walk this used to do lives at
    /// those (rare) sites now, off the per-call path.
    pub fn is_severed(&self, capability_id: &str) -> bool {
        self.inner.read().unwrap().severed.contains(capability_id)
    }

    /// Every capability id in the subtree rooted at `root_id` (inclusive) —
    /// the caps whose exercise is "under" the holder of `root_id`. This is
    /// the `is_severed` walk in reverse: `is_severed` walks a cap *up* to
    /// find a severed ancestor; this walks *down* from a root to enumerate
    /// its descendants. Used to scope the audit read to a principal's own
    /// authority (docs/audit.md) — an exercise whose `caretaker_id` is in
    /// this set was made through authority the holder of `root_id` rooted.
    ///
    /// Cycle-safe (the visited set terminates any parent_id cycle) and bounded
    /// by the size of the in-memory parent map.
    pub fn subtree_cap_ids(&self, root_id: &str) -> HashSet<String> {
        self.inner.read().unwrap().subtree_of(root_id)
    }

    // --- Privileged isolation (the admin-controlled host-kernel whitelist) ---
    //
    // Default isolation for every package is gVisor. A `privileged_isolation`
    // row opts a specific package *content digest* into a host-kernel tier
    // ('host-kernel'; legacy rows carry 'bwrap'|'compose'). Keyed on the
    // digest (not name/manifest, which an
    // untrusted author controls), soft-revoked, and audited — the same
    // discipline as capability grants. See docs/isolation-tiers.md.

    /// Record a package's content digest (the identity an admin grant
    /// references). Computed at install; a NULL digest never matches a grant.
    pub fn set_package_content_digest(&self, package_id: &str, digest: &str) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE app_packages SET content_digest = ?1 WHERE id = ?2",
                params![digest, package_id],
            )?;
            Ok(())
        })
    }

    /// The content digest recorded for a package, if any.
    pub fn content_digest_for_package(&self, package_id: &str) -> Result<Option<String>> {
        self.db.with(|c| {
            c.query_row(
                "SELECT content_digest FROM app_packages WHERE id = ?1",
                params![package_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map(|o| o.flatten())
            .map_err(Into::into)
        })
    }

    /// Admin grants a digest a privileged tier ('host-kernel'). Returns
    /// the grant id. Emits an audit row.
    pub fn grant_privileged_isolation(
        &self,
        content_digest: &str,
        tier: &str,
        reason: &str,
        granted_by: &str,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO privileged_isolation
                   (id, content_digest, tier, reason, granted_by, created_at, revoked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                params![id, content_digest, tier, reason, granted_by, now],
            )?;
            Ok(())
        })?;
        // Downgrading isolation is a security-relevant admin action; log it
        // next to capability/egress events.
        let _ = self.audit(&AuditInput {
            caretaker_id: id.clone(),
            subject_id: content_digest.to_string(),
            session_id: Some(granted_by.to_string()),
            interface: Some(tier.to_string()),
            operation: "privileged_isolation.grant".to_string(),
            status: AuditStatus::Ok,
            error: None,
        });
        Ok(id)
    }

    /// Revoke every live privileged grant for a digest. The package falls
    /// back to gVisor on its next launch. Emits an audit row. Returns the
    /// number of grants revoked.
    pub fn revoke_privileged_isolation(
        &self,
        content_digest: &str,
        revoked_by: &str,
    ) -> Result<usize> {
        let now = (self.now)();
        let n = self.db.with(|c| -> Result<usize> {
            let n = c.execute(
                "UPDATE privileged_isolation SET revoked_at = ?1
                 WHERE content_digest = ?2 AND revoked_at IS NULL",
                params![now, content_digest],
            )?;
            Ok(n)
        })?;
        if n > 0 {
            let _ = self.audit(&AuditInput {
                caretaker_id: content_digest.to_string(),
                subject_id: content_digest.to_string(),
                session_id: Some(revoked_by.to_string()),
                interface: None,
                operation: "privileged_isolation.revoke".to_string(),
                status: AuditStatus::Ok,
                error: None,
            });
        }
        Ok(n)
    }

    /// The live (non-revoked) privileged tier granted to a digest, or None
    /// — in which case the package runs under gVisor (the fail-safe default).
    /// `None` digest input (caller had no digest) also yields `None`.
    pub fn privileged_tier_for_digest(
        &self,
        content_digest: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(digest) = content_digest else { return Ok(None) };
        self.db.with(|c| {
            c.query_row(
                "SELECT tier FROM privileged_isolation
                 WHERE content_digest = ?1 AND revoked_at IS NULL
                 ORDER BY created_at DESC LIMIT 1",
                params![digest],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into)
        })
    }

    // --- Private egress (the admin-controlled LAN whitelist) ---
    //
    // The per-grain forward proxy refuses private-range targets
    // (RFC1918/CGNAT/ULA) regardless of the manifest allowlist — the
    // manifest is author/installer-controlled and must never open the
    // LAN. A `private_egress` row is the only override: an admin
    // authorizes one INSTANCE to reach one private IP literal. The
    // proxy consults live rows per connection, so revoking cuts the
    // next connection — the capability-sever discipline, no restart.

    /// Admin grants an instance egress to one private IP literal.
    /// Returns the grant id. Emits an audit row. The HTTP layer
    /// validates the host is actually a private-range literal (the
    /// proxy's hard block — loopback, metadata — holds regardless).
    pub fn grant_private_egress(
        &self,
        instance_id: &str,
        host: &str,
        reason: &str,
        granted_by: &str,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO private_egress
                   (id, instance_id, host, reason, granted_by, created_at, revoked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                params![id, instance_id, host, reason, granted_by, now],
            )?;
            Ok(())
        })?;
        // Opening the LAN is a security-relevant admin action; log it
        // next to capability/egress events.
        let _ = self.audit(&AuditInput {
            caretaker_id: id.clone(),
            subject_id: instance_id.to_string(),
            session_id: Some(granted_by.to_string()),
            interface: Some("net.egress".to_string()),
            operation: format!("private_egress.grant {host}"),
            status: AuditStatus::Ok,
            error: None,
        });
        Ok(id)
    }

    /// Revoke live private-egress grants for an instance — one host, or
    /// every host when `host` is None. The next proxied connection is
    /// refused. Emits an audit row. Returns the number revoked.
    pub fn revoke_private_egress(
        &self,
        instance_id: &str,
        host: Option<&str>,
        revoked_by: &str,
    ) -> Result<usize> {
        let now = (self.now)();
        let n = self.db.with(|c| -> Result<usize> {
            let n = match host {
                Some(h) => c.execute(
                    "UPDATE private_egress SET revoked_at = ?1
                     WHERE instance_id = ?2 AND host = ?3 AND revoked_at IS NULL",
                    params![now, instance_id, h],
                )?,
                None => c.execute(
                    "UPDATE private_egress SET revoked_at = ?1
                     WHERE instance_id = ?2 AND revoked_at IS NULL",
                    params![now, instance_id],
                )?,
            };
            Ok(n)
        })?;
        if n > 0 {
            let _ = self.audit(&AuditInput {
                caretaker_id: instance_id.to_string(),
                subject_id: instance_id.to_string(),
                session_id: Some(revoked_by.to_string()),
                interface: Some("net.egress".to_string()),
                operation: format!("private_egress.revoke {}", host.unwrap_or("*")),
                status: AuditStatus::Ok,
                error: None,
            });
        }
        Ok(n)
    }

    /// The private hosts this instance may currently reach — what the
    /// forward proxy consults on every connection. Empty for the
    /// (overwhelmingly common) ungranted case.
    pub fn private_egress_for_instance(&self, instance_id: &str) -> Result<Vec<String>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT host FROM private_egress
                 WHERE instance_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let it = stmt.query_map(params![instance_id], |r| r.get::<_, String>(0))?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    /// Live grants for one instance as (host, granted_by) — what the
    /// lazy migration to LAN capabilities needs (docs/egress-caps.md).
    pub fn private_egress_for_instance_detailed(
        &self,
        instance_id: &str,
    ) -> Result<Vec<(String, String)>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT host, granted_by FROM private_egress
                 WHERE instance_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let it = stmt.query_map(params![instance_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    /// Every live grant, for the admin dashboard:
    /// (id, instance_id, host, reason, granted_by, created_at).
    pub fn list_private_egress(
        &self,
    ) -> Result<Vec<(String, String, String, String, String, i64)>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT id, instance_id, host, reason, granted_by, created_at
                 FROM private_egress WHERE revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let it = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    // --- egress as a capability (docs/egress-caps.md) ---------------------
    //
    // An egress capability is an ordinary `capabilities` row carrying an
    // `egress_scopes` row: a scope (what the holder may ASK for) and a
    // reach (which network it bottoms out on). Chaining, sever, and audit
    // are inherited unchanged; what is new is the attenuation invariant.
    //
    // Two entry points, deliberately named apart so the invariant cannot be
    // bypassed by accident:
    //
    //   mint_egress_root   — creates unconstrained authority. Parented to a
    //     NON-egress cap (the user root), so there is no parent scope to
    //     check against. This is a privileged operation: the CALLER must
    //     authorize it (signup mints the user's root; an owner widening
    //     past a manifest mints a new one). The broker cannot judge that
    //     for itself, so it does not pretend to.
    //
    //   attenuate_egress_cap — derives a narrower cap from one that exists.
    //     Subset-checked against the parent's EFFECTIVE scope, so it can
    //     only ever shrink authority. This is the safe path and the one
    //     sharing/delegation uses.

    /// Mint a root egress capability — unconstrained by any parent scope.
    ///
    /// `parent_id` is the holder's user-root cap (a non-egress cap), so
    /// suspending the user severs this and everything derived from it. See
    /// the module note above: authorizing a root mint is the caller's job.
    pub fn mint_egress_root(
        &self,
        subject_id: &str,
        object_id: &str,
        parent_id: &str,
        scope: &EgressScope,
        reach: &str,
        logical: Option<&str>,
    ) -> Result<String> {
        let cap_id = self.grant_capability(&GrantParams {
            subject_id: subject_id.into(),
            object_id: object_id.into(),
            rights: vec!["egress".into()],
            parent_id: Some(parent_id.into()),
            logical: logical.map(|s| s.to_string()),
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
        self.put_egress_scope(&cap_id, scope, reach)?;
        Ok(cap_id)
    }

    /// Derive an attenuated child from an existing egress capability.
    ///
    /// Fails unless `scope` is a subset of the parent's effective scope —
    /// authority can only shrink. Reach is INHERITED, never chosen: a
    /// platform cap cannot be narrowed into a transport cap, since they are
    /// separate trees over separate networks.
    pub fn attenuate_egress_cap(
        &self,
        parent_cap_id: &str,
        subject_id: &str,
        scope: &EgressScope,
        display_tag: Option<&str>,
    ) -> Result<String> {
        let (parent_scope, reach) = match self.effective_egress_scope(parent_cap_id)? {
            Some(v) => v,
            None => {
                return Err(anyhow::anyhow!(
                    "attenuate_egress_cap: parent {parent_cap_id} is not a live egress capability"
                ))
            }
        };
        if !scope.is_subset_of(&parent_scope) {
            return Err(anyhow::anyhow!(
                "attenuate_egress_cap: scope is not a subset of the parent's effective scope \
                 (attenuation may only narrow)"
            ));
        }
        let object_id = self.db.with(|c| -> Result<String> {
            Ok(c.query_row(
                "SELECT object_id FROM capabilities WHERE id = ?1",
                params![parent_cap_id],
                |r| r.get(0),
            )?)
        })?;
        let cap_id = self.grant_capability(&GrantParams {
            subject_id: subject_id.into(),
            object_id,
            rights: vec!["egress".into()],
            parent_id: Some(parent_cap_id.into()),
            logical: None,
            display_tag: display_tag.map(|s| s.to_string()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })?;
        self.put_egress_scope(&cap_id, scope, &reach)?;
        Ok(cap_id)
    }

    /// Re-scope an existing egress capability in place — the owner-facing
    /// edit behind the shell's egress surface.
    ///
    /// Bounded by the PARENT's effective scope, so this covers narrowing
    /// and widening with one rule: you may set a child to anything its
    /// parent still admits, and never past it. (Widening past a grain's
    /// manifest needs no special case, because the manifest only seeds the
    /// cap at launch and carries no standing afterwards — the owner's root
    /// is the only ceiling.)
    ///
    /// A cap whose parent is not an egress capability — a user's egress
    /// root, parented to their user root — is bounded only by that
    /// principal's own authority, so any scope is legal there.
    pub fn set_egress_scope(&self, cap_id: &str, scope: &EgressScope) -> Result<()> {
        if self.egress_scope_of(cap_id)?.is_none() {
            return Err(anyhow::anyhow!("set_egress_scope: {cap_id} is not an egress capability"));
        }
        if self.is_severed(cap_id) {
            return Err(anyhow::anyhow!("set_egress_scope: {cap_id} is severed"));
        }
        let parent_id: Option<String> = self.db.with(|c| -> Result<Option<String>> {
            Ok(c.query_row(
                "SELECT parent_id FROM capabilities WHERE id = ?1",
                params![cap_id],
                |r| r.get(0),
            )?)
        })?;
        let bound = match parent_id {
            // A non-egress parent (the user root) imposes no host bound.
            Some(p) => self.effective_egress_scope(&p)?.map(|(s, _)| s).unwrap_or(EgressScope::Any),
            None => EgressScope::Any,
        };
        if !scope.is_subset_of(&bound) {
            return Err(anyhow::anyhow!(
                "set_egress_scope: scope exceeds what the parent capability admits"
            ));
        }
        let col = scope.to_column();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE egress_scopes SET scope_json = ?1 WHERE cap_id = ?2",
                params![col, cap_id],
            )?;
            Ok(())
        })
    }

    fn put_egress_scope(&self, cap_id: &str, scope: &EgressScope, reach: &str) -> Result<()> {
        let scope_col = scope.to_column();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO egress_scopes (cap_id, scope_json, reach) VALUES (?1, ?2, ?3)",
                params![cap_id, scope_col, reach],
            )?;
            Ok(())
        })
    }

    /// The scope+reach declared ON this row (not the chain). `None` when
    /// the capability carries no egress scope — i.e. it is not an egress
    /// capability at all.
    pub fn egress_scope_of(&self, cap_id: &str) -> Result<Option<(EgressScope, String)>> {
        self.db.with(|c| -> Result<Option<(EgressScope, String)>> {
            Ok(c.query_row(
                "SELECT scope_json, reach FROM egress_scopes WHERE cap_id = ?1",
                params![cap_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(raw, reach)| (EgressScope::from_column(raw.as_deref()), reach)))
        })
    }

    /// The scope this capability ACTUALLY carries right now: the
    /// intersection of every egress scope on its chain, with reach taken
    /// from the row itself.
    ///
    /// Returns `None` — meaning "no authority" — if the cap is severed, has
    /// a severed ancestor, is revoked, or is not an egress capability. That
    /// makes narrowing a parent narrow every descendant immediately, and
    /// severing an ancestor kill the leaf, on the next connection. It is a
    /// deliberate departure from textbook ocap (where a delegated cap is
    /// independent once granted) and matches what the platform already does
    /// everywhere else: authority is re-checked live, and only ever shrinks.
    pub fn effective_egress_scope(&self, cap_id: &str) -> Result<Option<(EgressScope, String)>> {
        // The cap must itself be an egress cap, and live.
        let Some((own_scope, reach)) = self.egress_scope_of(cap_id)? else {
            return Ok(None);
        };
        if self.is_severed(cap_id) {
            return Ok(None);
        }
        let mut scope = own_scope;
        let mut cur = cap_id.to_string();
        // Bounded like the sever walk: nothing in the schema forbids a
        // parent_id cycle, and this runs on the per-connection path.
        for _ in 0..Self::MAX_SEVER_WALK {
            let hop =
                self.db.with(|c| -> Result<Option<(Option<String>, Option<String>, bool)>> {
                    Ok(c.query_row(
                        "SELECT c.parent_id, e.scope_json, e.cap_id IS NOT NULL
                     FROM capabilities c
                     LEFT JOIN egress_scopes e ON e.cap_id = c.id
                     WHERE c.id = ?1 AND c.revoked_at IS NULL",
                        params![cur],
                        |r| {
                            Ok((
                                r.get::<_, Option<String>>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, bool>(2)?,
                            ))
                        },
                    )
                    .optional()?)
                })?;
            // A missing or revoked row anywhere on the chain breaks it:
            // fail closed rather than granting on a chain we can't verify.
            let Some((parent_id, scope_json, is_egress)) = hop else {
                return Ok(None);
            };
            // Non-egress ancestors (the user root) impose no host
            // constraint; they still matter for sever, which is_severed
            // already walked.
            if is_egress && cur != cap_id {
                scope = scope.intersect(&EgressScope::from_column(scope_json.as_deref()));
            }
            match parent_id {
                Some(p) => cur = p,
                None => return Ok(Some((scope, reach))),
            }
        }
        tracing::error!(
            cap_id,
            "effective_egress_scope: parent chain too deep (cycle?); failing closed"
        );
        Ok(None)
    }

    /// Every live egress capability held by `subject_id`, with its
    /// effective scope and reach.
    pub fn held_egress_caps(&self, subject_id: &str) -> Result<Vec<(String, EgressScope, String)>> {
        // Ordered so callers get a stable answer: which capability admits
        // a host decides which NETWORK the bytes leave on, and that must
        // not vary between connections (see `egress_admits_host`).
        let ids = self.db.with(|c| -> Result<Vec<String>> {
            let mut stmt = c.prepare(
                "SELECT c.id FROM capabilities c
                 JOIN egress_scopes e ON e.cap_id = c.id
                 WHERE c.subject_id = ?1 AND c.revoked_at IS NULL
                 ORDER BY c.created_at ASC, c.id ASC",
            )?;
            let rows = stmt.query_map(params![subject_id], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        let mut out = Vec::new();
        for id in ids {
            if let Some((scope, reach)) = self.effective_egress_scope(&id)? {
                out.push((id, scope, reach));
            }
        }
        Ok(out)
    }

    /// The scope `subject_id` may reach right now — the query the forward
    /// proxy runs per connection. `None` means NO egress authority, and
    /// the proxy denies.
    ///
    /// Union across the caps the subject holds, intersection down each
    /// cap's chain. There is deliberately no second authority source: a
    /// grain's manifest seeds its capability at launch and has no say
    /// afterwards, so "no live cap" is always a denial — whether the cap
    /// was severed or never minted. Anything else would mean egress is
    /// only *sometimes* a capability.
    ///
    /// Cost note: this walks each held cap's parent chain with a query per
    /// hop, on the per-connection path. Chains are shallow (root → grain)
    /// so it is a handful of indexed reads, in the same budget as the
    /// private-egress/ledger/mode reads already done per connection — but
    /// it is the place to look first if egress-heavy grains show DB
    /// pressure.
    pub fn egress_authority(&self, subject_id: &str) -> Result<Option<EgressScope>> {
        Ok(self.egress_cap_for(subject_id)?.map(|(_, scope, _)| scope))
    }

    /// The transport grains this subject's live egress capabilities point
    /// at — what the supervisor wakes so their sockets exist before the
    /// consumer's first connection. Empty for the ordinary
    /// platform-egress case.
    pub fn egress_transports_for(&self, subject_id: &str) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for (_, _, reach) in self.held_egress_caps(subject_id)? {
            if let Some(provider) = reach.strip_prefix("transport:") {
                // A self-route is a degenerate cycle; ignore it rather than
                // waking ourselves recursively.
                if provider != subject_id && !out.iter().any(|p| p == provider) {
                    out.push(provider.to_string());
                }
            }
        }
        Ok(out)
    }

    /// May `subject_id` reach `host` — and if so, on which cap and network?
    ///
    /// Union across the caps the subject holds, intersection down each
    /// cap's chain: holding more authority reaches more places, and every
    /// path is individually attenuated and individually severable.
    /// The one live egress capability this subject holds, if any.
    ///
    /// **A grain has at most one.** Minting replaces rather than adds
    /// (`replace_egress_cap`), which is what keeps "which network do these
    /// bytes leave on" a question with one answer. Allowing several would
    /// mean a grain could hold, say, a tailnet capability and an any-host
    /// platform one, and the network a given request took would depend on
    /// which capability happened to be consulted first — every one of them
    /// authorized, so not an escalation, but not a decision either. The
    /// old routing model agreed: `egress_routes` had a UNIQUE index on the
    /// consumer, so one network per grain was always the shape.
    ///
    /// Newest wins, defensively — with replacement on mint there should
    /// only ever be one.
    pub fn egress_cap_for(
        &self,
        subject_id: &str,
    ) -> Result<Option<(String, EgressScope, String)>> {
        Ok(self.held_egress_caps(subject_id)?.into_iter().next_back())
    }

    /// Give `subject_id` an egress capability, replacing any it holds.
    ///
    /// Replacement (rather than addition) is the one-capability invariant.
    /// The old capability is severed, so its own descendants — anything it
    /// was delegated into — go with it, which is the honest outcome: that
    /// authority no longer exists.
    pub fn replace_egress_cap(
        &self,
        parent_cap_id: &str,
        subject_id: &str,
        scope: &EgressScope,
        display_tag: Option<&str>,
    ) -> Result<String> {
        let prior: Vec<String> =
            self.held_egress_caps(subject_id)?.into_iter().map(|(id, _, _)| id).collect();
        let cap_id = self.attenuate_egress_cap(parent_cap_id, subject_id, scope, display_tag)?;
        for old in prior {
            self.sever(&old, "egress capability replaced")?;
        }
        Ok(cap_id)
    }

    /// Does `subject_id`'s capability admit `host` — and on which network?
    ///
    /// One capability, so one answer: no union, no precedence, no tie to
    /// break.
    pub fn egress_admits_host(
        &self,
        subject_id: &str,
        host: &str,
    ) -> Result<Option<(String, String)>> {
        Ok(self
            .egress_cap_for(subject_id)?
            .filter(|(_, scope, _)| scope.contains_host(host))
            .map(|(cap_id, _, reach)| (cap_id, reach)))
    }

    // --- Egress domain ledger (per-grain contacted-hosts whitelist) ---
    //
    // The forward proxy records every distinct host a grain asks to
    // reach, so each grain's real egress surface is inspectable per
    // instance instead of buried in the per-connection audit stream.
    // Each row carries an approval: in 'auto' mode (default) the first
    // allowed contact stamps its own approval — the ledger is the
    // audit of those auto-approvals; in 'prompt' mode a host permitted
    // only by an "any host" policy is parked pending until the
    // instance's owner approves it; in 'all' mode allowed contacts are
    // pre-approved and go unrecorded — the owner's opt-out for
    // swarm-scale grains (P2P) whose per-host rows would be noise —
    // while denied contacts still record. Approvals, blocks, and the mode
    // are consulted live per connection, so every decision cuts (or
    // opens) the next connection — the sever discipline. Blocks and
    // approvals can also be created pre-emptively, before first
    // contact.

    /// Record one egress contact attempt for an instance. Upserts the
    /// (instance, host) row: bumps the matching counter, `last_seen`,
    /// and — per the outcome — the approval/pending stamps. Returns
    /// true if the row is newly created or newly pending (the "poke
    /// the owner" signal). No audit row for the contact itself — the
    /// proxy already audits every connection; this is the deduplicated
    /// summary.
    pub fn record_egress_contact(
        &self,
        instance_id: &str,
        host: &str,
        contact: EgressContact,
    ) -> Result<bool> {
        let now = (self.now)();
        let host = normalize_egress_host(host);
        let (ok_inc, denied_inc) = match contact {
            EgressContact::Allowed { .. } => (1i64, 0i64),
            EgressContact::Denied | EgressContact::Pending => (0, 1),
        };
        let via: Option<&str> = match contact {
            EgressContact::Allowed { via } => Some(via),
            _ => None,
        };
        let pending = contact == EgressContact::Pending;
        let noteworthy = self.db.with(|c| -> Result<bool> {
            let existed: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM egress_domains WHERE instance_id = ?1 AND host = ?2)",
                params![instance_id, host],
                |r| r.get(0),
            )?;
            let was_pending: bool = existed
                && c.query_row(
                    "SELECT pending_at IS NOT NULL FROM egress_domains
                     WHERE instance_id = ?1 AND host = ?2",
                    params![instance_id, host],
                    |r| r.get(0),
                )?;
            c.execute(
                "INSERT INTO egress_domains
                   (instance_id, host, first_seen, last_seen, ok_count, denied_count,
                    approved_at, approved_by, pending_at)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(instance_id, host) DO UPDATE SET
                   last_seen = ?3,
                   ok_count = ok_count + ?4,
                   denied_count = denied_count + ?5,
                   approved_at = COALESCE(approved_at, ?6),
                   approved_by = COALESCE(approved_by, ?7),
                   pending_at = COALESCE(?8, pending_at)",
                params![
                    instance_id,
                    host,
                    now,
                    ok_inc,
                    denied_inc,
                    via.map(|_| now),
                    via,
                    pending.then_some(now),
                ],
            )?;
            Ok(!existed || (pending && !was_pending))
        })?;
        if noteworthy {
            self.emit(BrokerEvent::EgressChanged { instance_id: instance_id.to_string() });
        }
        Ok(noteworthy)
    }

    /// The per-host approval/block states the forward proxy consults on
    /// every connection. Empty for a never-contacted instance.
    pub fn egress_states_for_instance(&self, instance_id: &str) -> Result<Vec<EgressDomainState>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT host, approved_at IS NOT NULL, blocked_at IS NOT NULL
                 FROM egress_domains WHERE instance_id = ?1",
            )?;
            let it = stmt.query_map(params![instance_id], |r| {
                Ok(EgressDomainState { host: r.get(0)?, approved: r.get(1)?, blocked: r.get(2)? })
            })?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    /// An instance's egress mode: 'prompt' = new domains need owner
    /// approval; 'auto' (the default, absent a row) = first contact
    /// self-approves; 'all' = everything the policy permits proceeds
    /// with no per-host recording (denials still record).
    pub fn egress_mode(&self, instance_id: &str) -> Result<String> {
        self.db.with(|c| {
            c.query_row(
                "SELECT mode FROM egress_modes WHERE instance_id = ?1",
                params![instance_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map(|m| m.unwrap_or_else(|| "auto".to_string()))
            .map_err(Into::into)
        })
    }

    /// Owner/admin sets an instance's egress mode. Consulted live per
    /// connection, so the switch applies to the next connection.
    pub fn set_egress_mode(&self, instance_id: &str, mode: &str, set_by: &str) -> Result<()> {
        if mode != "auto" && mode != "prompt" && mode != "all" {
            return Err(anyhow::anyhow!(
                "egress mode must be 'auto', 'prompt', or 'all', got {mode:?}"
            ));
        }
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO egress_modes (instance_id, mode, set_by, set_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(instance_id) DO UPDATE SET mode = ?2, set_by = ?3, set_at = ?4",
                params![instance_id, mode, set_by, now],
            )?;
            Ok(())
        })?;
        let _ = self.audit(&AuditInput {
            caretaker_id: format!("egress:{instance_id}"),
            subject_id: instance_id.to_string(),
            session_id: Some(set_by.to_string()),
            interface: Some("net.egress".to_string()),
            operation: format!("egress.mode {mode}"),
            status: AuditStatus::Ok,
            error: None,
        });
        self.emit(BrokerEvent::EgressChanged { instance_id: instance_id.to_string() });
        Ok(())
    }

    /// Owner/admin approves one host for one instance — the human half
    /// of the prompt-mode flow (auto mode stamps the same approval by
    /// itself on first contact). Upserts, so a host can be approved
    /// before the grain ever asks; clears any block and the pending
    /// flag. The proxy honors it on the next connection. Audited.
    pub fn approve_egress_domain(
        &self,
        instance_id: &str,
        host: &str,
        approved_by: &str,
    ) -> Result<()> {
        let now = (self.now)();
        let host = normalize_egress_host(host);
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO egress_domains
                   (instance_id, host, first_seen, last_seen, ok_count, denied_count,
                    approved_at, approved_by)
                 VALUES (?1, ?2, ?3, ?3, 0, 0, ?3, ?4)
                 ON CONFLICT(instance_id, host) DO UPDATE SET
                   approved_at = ?3, approved_by = ?4,
                   blocked_at = NULL, blocked_by = NULL,
                   pending_at = NULL",
                params![instance_id, host, now, approved_by],
            )?;
            Ok(())
        })?;
        let _ = self.audit(&AuditInput {
            caretaker_id: format!("egress:{instance_id}"),
            subject_id: instance_id.to_string(),
            session_id: Some(approved_by.to_string()),
            interface: Some("net.egress".to_string()),
            operation: format!("egress_domain.approve {host}"),
            status: AuditStatus::Ok,
            error: None,
        });
        self.emit(BrokerEvent::EgressChanged { instance_id: instance_id.to_string() });
        Ok(())
    }

    /// Domains parked awaiting owner approval, as (instance_id, host,
    /// pending_at) — only for instances currently in prompt mode, so
    /// flipping a grain back to auto retires its stale prompts instead
    /// of leaving them nagging.
    pub fn list_pending_egress(&self) -> Result<Vec<(String, String, i64)>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT d.instance_id, d.host, d.pending_at
                 FROM egress_domains d
                 JOIN egress_modes m ON m.instance_id = d.instance_id AND m.mode = 'prompt'
                 WHERE d.pending_at IS NOT NULL
                   AND d.approved_at IS NULL
                   AND d.blocked_at IS NULL
                 ORDER BY d.pending_at ASC",
            )?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    /// Admin blocks one host for one instance. Upserts, so a host can be
    /// blocked before the grain ever contacts it (the row starts with
    /// zero counts). The proxy refuses it on the next connection. Emits
    /// an audit row. `host` may be an exact name, an IP literal, or a
    /// `*.example.com` wildcard (matched like the manifest allowlist).
    pub fn block_egress_domain(
        &self,
        instance_id: &str,
        host: &str,
        blocked_by: &str,
    ) -> Result<()> {
        let now = (self.now)();
        let host = normalize_egress_host(host);
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO egress_domains
                   (instance_id, host, first_seen, last_seen, ok_count, denied_count, blocked_at, blocked_by)
                 VALUES (?1, ?2, ?3, ?3, 0, 0, ?3, ?4)
                 ON CONFLICT(instance_id, host) DO UPDATE SET
                   blocked_at = ?3, blocked_by = ?4,
                   pending_at = NULL",
                params![instance_id, host, now, blocked_by],
            )?;
            Ok(())
        })?;
        // Cutting a grain off a host is security-relevant; log it next
        // to the proxy's own egress events.
        let _ = self.audit(&AuditInput {
            caretaker_id: format!("egress:{instance_id}"),
            subject_id: instance_id.to_string(),
            session_id: Some(blocked_by.to_string()),
            interface: Some("net.egress".to_string()),
            operation: format!("egress_domain.block {host}"),
            status: AuditStatus::Ok,
            error: None,
        });
        self.emit(BrokerEvent::EgressChanged { instance_id: instance_id.to_string() });
        Ok(())
    }

    /// Lift a block. The contact history (counts, first/last seen) is
    /// kept. Emits an audit row when something actually changed.
    /// Returns the number of rows unblocked (0 or 1).
    pub fn unblock_egress_domain(
        &self,
        instance_id: &str,
        host: &str,
        unblocked_by: &str,
    ) -> Result<usize> {
        let host = normalize_egress_host(host);
        let n = self.db.with(|c| -> Result<usize> {
            Ok(c.execute(
                "UPDATE egress_domains SET blocked_at = NULL, blocked_by = NULL
                 WHERE instance_id = ?1 AND host = ?2 AND blocked_at IS NOT NULL",
                params![instance_id, host],
            )?)
        })?;
        if n > 0 {
            let _ = self.audit(&AuditInput {
                caretaker_id: format!("egress:{instance_id}"),
                subject_id: instance_id.to_string(),
                session_id: Some(unblocked_by.to_string()),
                interface: Some("net.egress".to_string()),
                operation: format!("egress_domain.unblock {host}"),
                status: AuditStatus::Ok,
                error: None,
            });
            self.emit(BrokerEvent::EgressChanged { instance_id: instance_id.to_string() });
        }
        Ok(n)
    }

    /// The full ledger, for the admin dashboard — most recently
    /// contacted first.
    pub fn list_egress_domains(&self) -> Result<Vec<EgressDomainRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT instance_id, host, first_seen, last_seen, ok_count, denied_count,
                        blocked_at, blocked_by, approved_at, approved_by, pending_at
                 FROM egress_domains ORDER BY last_seen DESC",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(EgressDomainRow {
                    instance_id: r.get(0)?,
                    host: r.get(1)?,
                    first_seen: r.get(2)?,
                    last_seen: r.get(3)?,
                    ok_count: r.get(4)?,
                    denied_count: r.get(5)?,
                    blocked_at: r.get(6)?,
                    blocked_by: r.get(7)?,
                    approved_at: r.get(8)?,
                    approved_by: r.get(9)?,
                    pending_at: r.get(10)?,
                })
            })?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    // --- Spawn ledger (per-grain package spawn record + blocks) ---
    //
    // The egress-domains discipline applied to spawning: record every
    // package a grain asks to spawn (allowed or refused), let the
    // owner block a (grain, package) pair, consult blocks live per
    // call. SpawnImpl checks the spawner AND its instance-tree
    // ancestors, so a block placed on an agent covers everything its
    // subagents try too. docs/spawn-policy.md.

    /// Record one spawn attempt. Upserts the (instance, package) row:
    /// bumps the matching counter and `last_at`.
    pub fn record_spawn(&self, instance_id: &str, package_id: &str, ok: bool) -> Result<()> {
        let now = (self.now)();
        let (ok_inc, denied_inc) = if ok { (1i64, 0i64) } else { (0, 1) };
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO spawn_ledger
                   (instance_id, package_id, first_at, last_at, ok_count, denied_count)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?5)
                 ON CONFLICT(instance_id, package_id) DO UPDATE SET
                   last_at = ?3,
                   ok_count = ok_count + ?4,
                   denied_count = denied_count + ?5",
                params![instance_id, package_id, now, ok_inc, denied_inc],
            )?;
            Ok(())
        })
    }

    /// True iff this (instance, package) pair is blocked. Callers walk
    /// the instance tree themselves (a block on an ancestor covers the
    /// subtree); this checks exactly one level.
    pub fn spawn_package_blocked(&self, instance_id: &str, package_id: &str) -> Result<bool> {
        self.db.with(|c| {
            c.query_row(
                "SELECT blocked_at IS NOT NULL FROM spawn_ledger
                 WHERE instance_id = ?1 AND package_id = ?2",
                params![instance_id, package_id],
                |r| r.get(0),
            )
            .optional()
            .map(|o| o.unwrap_or(false))
            .map_err(Into::into)
        })
    }

    /// Owner/admin blocks one package for one instance. Upserts, so a
    /// package can be blocked before the grain ever tries it (the row
    /// starts with zero counts). The next spawn refuses. Audited.
    pub fn block_spawn_package(
        &self,
        instance_id: &str,
        package_id: &str,
        blocked_by: &str,
    ) -> Result<()> {
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO spawn_ledger
                   (instance_id, package_id, first_at, last_at, ok_count, denied_count, blocked_at, blocked_by)
                 VALUES (?1, ?2, ?3, ?3, 0, 0, ?3, ?4)
                 ON CONFLICT(instance_id, package_id) DO UPDATE SET
                   blocked_at = ?3, blocked_by = ?4",
                params![instance_id, package_id, now, blocked_by],
            )?;
            Ok(())
        })?;
        let _ = self.audit(&AuditInput {
            caretaker_id: format!("spawn:{instance_id}"),
            subject_id: instance_id.to_string(),
            session_id: Some(blocked_by.to_string()),
            interface: Some("spawn.v1".to_string()),
            operation: format!("spawn_package.block {package_id}"),
            status: AuditStatus::Ok,
            error: None,
        });
        Ok(())
    }

    /// Lift a block. The spawn history (counts, first/last) is kept.
    /// Returns the number of rows unblocked (0 or 1). Audited when
    /// something actually changed.
    pub fn unblock_spawn_package(
        &self,
        instance_id: &str,
        package_id: &str,
        unblocked_by: &str,
    ) -> Result<usize> {
        let n = self.db.with(|c| -> Result<usize> {
            Ok(c.execute(
                "UPDATE spawn_ledger SET blocked_at = NULL, blocked_by = NULL
                 WHERE instance_id = ?1 AND package_id = ?2 AND blocked_at IS NOT NULL",
                params![instance_id, package_id],
            )?)
        })?;
        if n > 0 {
            let _ = self.audit(&AuditInput {
                caretaker_id: format!("spawn:{instance_id}"),
                subject_id: instance_id.to_string(),
                session_id: Some(unblocked_by.to_string()),
                interface: Some("spawn.v1".to_string()),
                operation: format!("spawn_package.unblock {package_id}"),
                status: AuditStatus::Ok,
                error: None,
            });
        }
        Ok(n)
    }

    /// The full spawn ledger, most recently active first.
    pub fn list_spawn_ledger(&self) -> Result<Vec<SpawnLedgerRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT instance_id, package_id, first_at, last_at, ok_count, denied_count,
                        blocked_at, blocked_by
                 FROM spawn_ledger ORDER BY last_at DESC",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(SpawnLedgerRow {
                    instance_id: r.get(0)?,
                    package_id: r.get(1)?,
                    first_at: r.get(2)?,
                    last_at: r.get(3)?,
                    ok_count: r.get(4)?,
                    denied_count: r.get(5)?,
                    blocked_at: r.get(6)?,
                    blocked_by: r.get(7)?,
                })
            })?;
            it.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    // --- Launch authority (package launch policy + per-principal grants) ---
    //
    // Mirrors privileged isolation: a package's `launch_policy` is the
    // default ('published' = any real user; 'restricted' = grant-gated),
    // and a 'launch' capability row is the per-principal exception. The
    // grant is an ordinary cap (subject=principal, object=package,
    // logical='launch') parented to the principal's root, so suspending
    // the principal revokes launch rights via the same is_severed walk,
    // and revoking a single grant is just sever().

    pub fn launch_policy(&self, package_id: &str) -> Result<String> {
        self.db.with(|c| {
            c.query_row(
                "SELECT launch_policy FROM app_packages WHERE id = ?1",
                params![package_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map(|o| o.unwrap_or_else(|| "published".into()))
            .map_err(Into::into)
        })
    }

    pub fn set_launch_policy(&self, package_id: &str, policy: &str) -> Result<()> {
        if policy != "published" && policy != "restricted" {
            return Err(anyhow::anyhow!("launch_policy must be 'published' or 'restricted'"));
        }
        let n = self.db.with(|c| -> Result<usize> {
            Ok(c.execute(
                "UPDATE app_packages SET launch_policy = ?1 WHERE id = ?2",
                params![policy, package_id],
            )?)
        })?;
        if n == 0 {
            return Err(anyhow::anyhow!("no such package {package_id}"));
        }
        Ok(())
    }

    /// Grant `principal_id` the right to launch `package_id`. Idempotent:
    /// reuses a live grant if one exists. `parent_root_cap` is the
    /// principal's root cap, so the grant is severed when the principal
    /// is suspended.
    pub fn grant_launch(
        &self,
        principal_id: &str,
        package_id: &str,
        parent_root_cap: &str,
    ) -> Result<String> {
        if let Some(existing) = self.live_launch_grant(principal_id, package_id)? {
            return Ok(existing);
        }
        self.grant_capability(&GrantParams {
            subject_id: principal_id.into(),
            object_id: package_id.into(),
            rights: vec!["launch".into()],
            parent_id: Some(parent_root_cap.into()),
            logical: Some("launch".into()),
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })
    }

    /// The id of `principal_id`'s live (unrevoked, unsevered) launch
    /// grant for `package_id`, if any.
    fn live_launch_grant(&self, principal_id: &str, package_id: &str) -> Result<Option<String>> {
        let ids: Vec<String> = self.db.with(|c| -> Result<Vec<String>> {
            let mut stmt = c.prepare(
                "SELECT id FROM capabilities
                 WHERE subject_id = ?1 AND object_id = ?2
                   AND logical = 'launch' AND revoked_at IS NULL",
            )?;
            let rows =
                stmt.query_map(params![principal_id, package_id], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        Ok(ids.into_iter().find(|id| !self.is_severed(id)))
    }

    /// True iff `principal_id` holds a live launch grant for `package_id`.
    pub fn may_launch(&self, principal_id: &str, package_id: &str) -> Result<bool> {
        Ok(self.live_launch_grant(principal_id, package_id)?.is_some())
    }

    // State templates are package-build artifacts now (built by `platformd
    // build-state-template`, cloned at instance create from the package's
    // shipped `template/` dir). There is no runtime build, so the broker holds
    // no single-flight/seal/ready state for them; the legacy `state_templates`
    // table (migration 0024) was dropped in 0029.

    /// Record an audited call. Stamps id + timestamp and buffers the row
    /// in memory; the durable SQLite write happens later in a batched
    /// `flush_audit`. The live `BrokerEvent::Audit` fires synchronously
    /// here so real-time observers don't wait for the flush. Returns an
    /// error only if a soft-cap inline flush fails.
    pub fn audit(&self, input: &AuditInput) -> Result<()> {
        let row = PendingAudit { ts: (self.now)(), input: input.clone() };
        let over_cap = {
            let mut buf = self.audit_buf.lock().unwrap();
            buf.push(row);
            buf.len() >= AUDIT_BUF_SOFT_CAP
        };
        self.emit(BrokerEvent::Audit {
            caretaker_id: input.caretaker_id.clone(),
            operation: input.operation.clone(),
            status: input.status,
        });
        if over_cap {
            self.flush_audit()?;
        }
        Ok(())
    }

    /// Drain the in-memory audit buffer to SQLite in one transaction,
    /// coalescing identical events. Returns the number of *events* flushed
    /// (not rows written — repeated identical calls collapse into one
    /// counted row). Idempotent and cheap when the buffer is empty. On a
    /// write failure the drained rows are pushed back so the next flush
    /// retries them — buffered audit is never silently dropped. Call before
    /// any read of `audit_events` for read-your-writes (platformd flushes
    /// in the audit HTTP handler).
    ///
    /// Coalescing: events sharing a `CoalesceKey` are aggregated within the
    /// batch, then merged into the most recent existing row for that key if
    /// it started within `AUDIT_COALESCE_WINDOW_MS` (bumping its count and
    /// last_ts); otherwise a fresh counted row is inserted. The merge target
    /// is resolved from the durable table, so it survives restarts.
    pub fn flush_audit(&self) -> Result<usize> {
        let batch = {
            let mut buf = self.audit_buf.lock().unwrap();
            if buf.is_empty() {
                return Ok(0);
            }
            std::mem::take(&mut *buf)
        };
        let n = batch.len();

        // Coalesce within the batch: group by key, aggregate count + span.
        // `order` preserves first-seen order so inserts are deterministic.
        let mut order: Vec<CoalesceKey> = Vec::new();
        let mut groups: HashMap<CoalesceKey, CoalesceAgg> = HashMap::new();
        for p in &batch {
            let key = CoalesceKey {
                caretaker_id: p.input.caretaker_id.clone(),
                subject_id: p.input.subject_id.clone(),
                session_id: p.input.session_id.clone(),
                interface: p.input.interface.clone(),
                operation: p.input.operation.clone(),
                status: p.input.status.as_str(),
                error: p.input.error.clone(),
            };
            match groups.get_mut(&key) {
                Some(a) => {
                    a.count += 1;
                    a.first_ts = a.first_ts.min(p.ts);
                    a.last_ts = a.last_ts.max(p.ts);
                }
                None => {
                    order.push(key.clone());
                    groups.insert(key, CoalesceAgg { count: 1, first_ts: p.ts, last_ts: p.ts });
                }
            }
        }

        let write = self.db.with(|c| -> Result<()> {
            let tx = c.unchecked_transaction()?;
            {
                // Most recent existing row for a key that started within the
                // coalescing window — the merge target, or none.
                let mut find = tx.prepare_cached(
                    "SELECT id FROM audit_events
                     WHERE caretaker_id = ?1 AND subject_id = ?2 AND session_id IS ?3
                       AND interface IS ?4 AND operation = ?5 AND status = ?6 AND error IS ?7
                       AND ts >= ?8
                     ORDER BY ts DESC LIMIT 1",
                )?;
                let mut upd = tx.prepare_cached(
                    "UPDATE audit_events
                     SET event_count = event_count + ?1, last_ts = MAX(COALESCE(last_ts, ts), ?2)
                     WHERE id = ?3",
                )?;
                let mut ins = tx.prepare_cached(
                    "INSERT INTO audit_events (
                        id, ts, last_ts, event_count, caretaker_id, subject_id,
                        session_id, interface, operation, status, error
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )?;
                for key in &order {
                    let a = &groups[key];
                    let cutoff = a.first_ts - AUDIT_COALESCE_WINDOW_MS;
                    let existing: Option<String> = find
                        .query_row(
                            params![
                                key.caretaker_id,
                                key.subject_id,
                                key.session_id,
                                key.interface,
                                key.operation,
                                key.status,
                                key.error,
                                cutoff,
                            ],
                            |r| r.get(0),
                        )
                        .optional()?;
                    match existing {
                        Some(id) => {
                            upd.execute(params![a.count, a.last_ts, id])?;
                        }
                        None => {
                            ins.execute(params![
                                Uuid::new_v4().to_string(),
                                a.first_ts,
                                a.last_ts,
                                a.count,
                                key.caretaker_id,
                                key.subject_id,
                                key.session_id,
                                key.interface,
                                key.operation,
                                key.status,
                                key.error,
                            ])?;
                        }
                    }
                }
            }
            tx.commit()?;
            Ok(())
        });
        if let Err(e) = write {
            // Re-buffer the failed batch ahead of anything enqueued
            // since, preserving order, so we retry next flush.
            let mut buf = self.audit_buf.lock().unwrap();
            let mut combined = batch;
            combined.append(&mut buf);
            *buf = combined;
            return Err(e);
        }
        Ok(n)
    }

    /// Delete durable audit rows older than `cutoff_ts` (epoch millis).
    /// Retention sweep; returns the number of rows removed. Does not
    /// touch buffered-but-unflushed rows. The `audit_events_ts` index
    /// keeps this cheap.
    pub fn prune_audit_older_than(&self, cutoff_ts: i64) -> Result<usize> {
        self.db
            .with(|c| Ok(c.execute("DELETE FROM audit_events WHERE ts < ?1", params![cutoff_ts])?))
    }

    pub fn get_capability(&self, id: &str) -> Result<Option<CapabilityRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM capabilities WHERE id = ?1")?;
            let mut rows = stmt.query(params![id])?;
            match rows.next()? {
                Some(r) => Ok(Some(CapabilityRow::from_row(r)?)),
                None => Ok(None),
            }
        })
    }

    pub fn list_capabilities(&self) -> Result<Vec<CapabilityRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM capabilities ORDER BY created_at DESC")?;
            let rows = stmt.query_map([], CapabilityRow::from_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// Live grant rows for a subject, for handshake delivery and
    /// powerbox replay. Parented rows are included — a binding or
    /// introduction chained under its granter's access cap is still
    /// the grain's bootstrap grant (callers select further by
    /// `logical` / display_tag, which caretaker-minted tagged children
    /// never carry). Callers must still gate use through is_severed:
    /// revoked_at only reflects direct severs.
    pub fn list_capabilities_for_subject(&self, subject_id: &str) -> Result<Vec<CapabilityRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM capabilities
                 WHERE subject_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![subject_id], CapabilityRow::from_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// The discovery walk (docs/self-discovery.md, "Generalize the walk"):
    /// enumerate the caps a principal *holds*, as cap-detail rows, merging
    /// both sources — live grants and durable saved caps. This is the
    /// broker-pure half; the platformd discovery layer resolves
    /// requires-bound interfaces from the manifest and applies rights
    /// filtering on top.
    ///
    /// Held, NOT rooted: this is `subject = subject_id`, the principal's own
    /// holdings — the shelf. It is deliberately distinct from the delegation
    /// subtree (`rooted_caps`/`subtree_cap_ids`), which drives
    /// sever/observe/audit (docs/self-discovery.md, "Hold vs. rooted").
    ///
    /// Saved caps are LIVE-filtered: a token whose parent grant was severed
    /// (its privileged restore returns `None`) is dropped, so a revoked cap
    /// vanishes from the walk exactly as it vanishes from its filings. The
    /// merge does NOT restore the provider — it reads the SturdyRef row only
    /// (interface, provider, anchor), honouring "restored on get, not list".
    pub fn held_caps(&self, subject_id: &str) -> Result<Vec<CapDetail>> {
        let mut out: Vec<CapDetail> = self
            .list_capabilities_for_subject(subject_id)?
            .iter()
            // SQL only excludes direct revocations. A revoked parent also
            // removes its deliveries from Self.held and Principal.held.
            .filter(|row| !self.is_severed(&row.id))
            .map(CapDetail::from_grant)
            .collect();
        // Merge the principal's durable saved caps, live ones only.
        for saved in self.list_saved_caps(subject_id)? {
            let Some(row) = self.restore_sturdy_ref_privileged(&saved.token)? else {
                // Severed/forgotten — not a live holding; skip (and it can be
                // GC'd elsewhere, as the handshake re-vend already does).
                continue;
            };
            out.push(CapDetail {
                source: CapSource::Saved,
                cap_id: row.parent_cap_id.clone().unwrap_or_default(),
                token: Some(saved.token.clone()),
                object_id: row.provider_id.clone(),
                interface: Some(row.interface.clone()),
                logical: None,
                // The provider-offered name labels the entry; fall back to the
                // interface when the save was unnamed (docs/self-discovery.md).
                label: Some(
                    saved
                        .name
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| row.interface.clone()),
                ),
                rights: Vec::new(),
                offerer_username: None,
                parent_id: row.parent_cap_id.clone(),
                display_tag: Some("saved".into()),
            });
        }
        Ok(out)
    }

    /// The cap-detail projection over a principal's *rooted* subtree — the
    /// delegation descendants of `root_id` (`subtree_cap_ids`), the authority
    /// it granted. This is the targeting/observe view (docs/self-discovery.md,
    /// "The `Self` metacap"): what a grain may sever/observe, all of it inside
    /// its own subtree. Unlike `held_caps`, these span many subjects (every
    /// delegate) and carry no saved-cap merge — a subtree is pure delegation.
    /// The root itself is included (subtree_cap_ids is inclusive); callers
    /// that want strictly-delegated caps can drop `cap_id == root_id`.
    pub fn rooted_caps(&self, root_id: &str) -> Result<Vec<CapDetail>> {
        let ids = self.subtree_cap_ids(root_id);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            // subtree_cap_ids walks the parent map, which sever does NOT
            // prune, so filter revoked/transitively-severed caps here — a
            // discovery view is of authority you can still act on.
            if self.is_severed(&id) {
                continue;
            }
            if let Some(row) = self.get_capability(&id)? {
                out.push(CapDetail::from_grant(&row));
            }
        }
        Ok(out)
    }

    /// Is `target_cap_id` within `subject`'s ROOTED authority — rooted under
    /// (or equal to) some cap `subject` holds? This is the authorization
    /// gate for the `Self` operations half (docs/self-discovery.md): a grain
    /// may sever/observe only authority it *rooted*, never outside its own
    /// subtree. The union of `subtree_cap_ids` over the subject's held caps
    /// is exactly "authority I granted (transitively), plus my own caps".
    pub fn is_rooted_by(&self, subject: &str, target_cap_id: &str) -> Result<bool> {
        for cap in self.list_capabilities_for_subject(subject)? {
            if self.subtree_cap_ids(&cap.id).contains(target_cap_id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Mint a SturdyRef token for (provider_id, interface) on behalf
    /// of `owner_subject`. The `parent_cap_id` is the broker grant
    /// that authorized this save — restore walks the parent chain to
    /// detect revocation. Returns the opaque token (url-safe base64).
    pub fn mint_sturdy_ref(
        &self,
        provider_id: &str,
        interface: &str,
        object_id: Option<&str>,
        owner_subject: &str,
        parent_cap_id: Option<&str>,
    ) -> Result<String> {
        use base64::Engine;
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("rng failure: {e}"))?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO sturdy_refs (
                    token, provider_id, interface, object_id,
                    owner_subject, parent_cap_id, created_at, last_used_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
                params![
                    token,
                    provider_id,
                    interface,
                    object_id,
                    owner_subject,
                    parent_cap_id,
                    now,
                ],
            )?;
            Ok(())
        })?;
        Ok(token)
    }

    /// Look up a SturdyRef. Returns the row only if (a) the row
    /// exists, (b) the requesting subject is the owner, and (c) the
    /// parent_cap_id (if set) is not severed. The "owner" check is
    /// per-instance for now — phase 3+ may relax via delegated
    /// SturdyRef grants. Updates last_used_at on success.
    pub fn restore_sturdy_ref(
        &self,
        token: &str,
        requesting_subject: &str,
    ) -> Result<Option<SturdyRefRow>> {
        let Some(row) = self.lookup_sturdy_ref(token)? else { return Ok(None) };
        if row.owner_subject != requesting_subject {
            return Ok(None);
        }
        if let Some(p) = &row.parent_cap_id {
            if self.is_severed(p) {
                return Ok(None);
            }
        }
        let now = (self.now)();
        let token = row.token.clone();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE sturdy_refs SET last_used_at = ?1 WHERE token = ?2",
                params![now, token],
            )?;
            Ok(())
        })?;
        let mut row = row;
        row.last_used_at = Some(now);
        Ok(Some(row))
    }

    /// Look up a SturdyRef row by token, with no ownership or sever
    /// checks and without touching `last_used_at`. Shared by
    /// `restore_sturdy_ref` and `restore_sturdy_ref_privileged`.
    fn lookup_sturdy_ref(&self, token: &str) -> Result<Option<SturdyRefRow>> {
        self.db.with(|c| -> Result<Option<SturdyRefRow>> {
            let mut stmt = c.prepare(
                "SELECT token, provider_id, interface, object_id,
                        owner_subject, parent_cap_id, created_at, last_used_at
                 FROM sturdy_refs WHERE token = ?1",
            )?;
            let mut q = stmt.query(params![token])?;
            match q.next()? {
                Some(r) => Ok(Some(SturdyRefRow {
                    token: r.get(0)?,
                    provider_id: r.get(1)?,
                    interface: r.get(2)?,
                    object_id: r.get(3)?,
                    owner_subject: r.get(4)?,
                    parent_cap_id: r.get(5)?,
                    created_at: r.get(6)?,
                    last_used_at: r.get(7)?,
                })),
                None => Ok(None),
            }
        })
    }

    /// Privileged restore for the platform's trigger-fire paths
    /// (`Deliver.deliver` and the scheduler sweep). Unlike
    /// `restore_sturdy_ref`, it does NOT check the requesting subject —
    /// the caller is the trusted platform core acting on the token
    /// holder's behalf. Authorization is the `parent_cap_id` sever walk
    /// only: revoke any ancestor grant and the token stops resolving.
    /// Does not update `last_used_at`.
    pub fn restore_sturdy_ref_privileged(&self, token: &str) -> Result<Option<SturdyRefRow>> {
        let Some(row) = self.lookup_sturdy_ref(token)? else { return Ok(None) };
        if let Some(p) = &row.parent_cap_id {
            if self.is_severed(p) {
                return Ok(None);
            }
        }
        Ok(Some(row))
    }

    /// Forget (delete) a SturdyRef the requesting subject owns. The
    /// explicit end of a token's durable lifetime (`Persistent.forget`).
    /// Returns `true` if a row was deleted, `false` if there was nothing
    /// to delete (unknown / already-forgotten token) or the requester is
    /// not the owner. **Idempotent** — a redundant forget is a no-op, not
    /// an error, so a crash-retry is safe. Ownership is per-instance, the
    /// same check `restore_sturdy_ref` applies.
    pub fn forget_sturdy_ref(&self, token: &str, requesting_subject: &str) -> Result<bool> {
        let Some(row) = self.lookup_sturdy_ref(token)? else { return Ok(false) };
        if row.owner_subject != requesting_subject {
            return Ok(false);
        }
        let token = row.token;
        let n = self.db.with(|c| -> Result<usize> {
            Ok(c.execute("DELETE FROM sturdy_refs WHERE token = ?1", params![token])?)
        })?;
        Ok(n > 0)
    }

    /// Forget a SturdyRef on behalf of the token holder, skipping the
    /// owner check — the platform-core analogue of
    /// `restore_sturdy_ref_privileged`. Used by the durable-held-cap
    /// wrapper's `forget()`: in mechanism 1a the token's `owner_subject`
    /// is the *provider* (it minted the ref through its own `save()`), so
    /// the *holder* — the legitimate party tearing down its own
    /// subscription — would fail the ownership check in
    /// `forget_sturdy_ref`. The platform deletes on its behalf; the
    /// `parent_cap_id` sever chain remains the real authorization (a
    /// holder can only have obtained the token by holding the offered
    /// cap). Idempotent.
    pub fn forget_sturdy_ref_privileged(&self, token: &str) -> Result<bool> {
        let n = self.db.with(|c| -> Result<usize> {
            Ok(c.execute("DELETE FROM sturdy_refs WHERE token = ?1", params![token])?)
        })?;
        Ok(n > 0)
    }

    // --- Saved caps: the holder<->token registry for durable held caps
    // (docs/durable-held-caps.md). ---

    /// Record that `holder` holds `token`. Idempotent per (holder, token):
    /// a repeat updates the wakeup policy. `policy_kind` is one of
    /// immediate|debounce|digest|piggyback; `policy_interval_ms` applies to
    /// debounce/digest.
    pub fn record_saved_cap(
        &self,
        holder: &str,
        token: &str,
        policy_kind: &str,
        policy_interval_ms: Option<i64>,
        name: &str,
    ) -> Result<()> {
        // Empty name = unnamed; store NULL so held() falls back to the
        // interface. On re-save, only overwrite the name when a non-empty one
        // is offered — a later unnamed save shouldn't wipe a provider's label.
        let name: Option<&str> = if name.is_empty() { None } else { Some(name) };
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO saved_caps
                   (holder_id, token, policy_kind, policy_interval_ms, created_at, name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(holder_id, token) DO UPDATE SET
                   policy_kind = excluded.policy_kind,
                   policy_interval_ms = excluded.policy_interval_ms,
                   name = COALESCE(excluded.name, saved_caps.name)",
                params![holder, token, policy_kind, policy_interval_ms, now, name],
            )?;
            Ok(())
        })
    }

    /// Delegate a saved sub-cap that `holder` holds (identified by the durable
    /// `source_token` it got from `save()`) to `recipient`. The recipient gets
    /// its OWN grant + sturdy_ref for the SAME sub-object + a `saved_caps` row,
    /// so the unchanged per-holder re-vend delivers it on the recipient's next
    /// handshake and severing the holder's hold cascades (the mechanics the
    /// `delegated_saved_sub_cap_revends_to_recipient_and_cascades` spike
    /// proved). The recipient's grant is *independently* severable — severing
    /// it revokes only the recipient; severing the holder's anchor revokes
    /// everyone downstream. Returns `(recipient_grant_id, recipient_token)`.
    ///
    /// Only saved (`Persistent`) sub-caps are delegable this way — a
    /// session-scoped captured cap has no token to pass. Errors if `holder`
    /// doesn't actually hold `source_token`, if the source ref is gone, or if
    /// it has no anchor cap to chain the recipient's revocation under.
    pub fn delegate_held(
        &self,
        holder: &str,
        source_token: &str,
        recipient: &str,
        rights: &[String],
    ) -> Result<(String, String)> {
        // Authorization: the holder must actually hold this token. The
        // (holder, token) saved_caps row is the proof, and its policy is the
        // sub-object's wakeup tolerance — inherited, since it's the same sink.
        let src = self
            .list_saved_caps(holder)?
            .into_iter()
            .find(|r| r.token == source_token)
            .ok_or_else(|| anyhow::anyhow!("delegate_held: {holder} does not hold this token"))?;
        // The sub-object identity + the holder's own anchor cap.
        let row = self
            .lookup_sturdy_ref(source_token)?
            .ok_or_else(|| anyhow::anyhow!("delegate_held: source ref is gone"))?;
        let anchor = row.parent_cap_id.clone().ok_or_else(|| {
            anyhow::anyhow!("delegate_held: source ref has no anchor cap to chain under")
        })?;
        // The recipient's own grant, chained under the holder's anchor so a
        // sever of the holder's hold cascades — yet severable on its own.
        let grant = self.grant_capability(&GrantParams {
            subject_id: recipient.into(),
            object_id: row.provider_id.clone(),
            rights: rights.to_vec(),
            parent_id: Some(anchor),
            logical: None,
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: Some(row.interface.clone()),
        })?;
        // The recipient's own token for the SAME sub-object, anchored on its
        // grant (so restore's is_severed(parent) check cascades correctly) and
        // owned by the recipient (so it can restore it).
        let token = self.mint_sturdy_ref(
            &row.provider_id,
            &row.interface,
            row.object_id.as_deref(),
            recipient,
            Some(&grant),
        )?;
        // The recipient inherits the provider-offered name (it's the same
        // sub-object); the recipient can relabel it later via the shelf.
        self.record_saved_cap(
            recipient,
            &token,
            &src.policy_kind,
            src.policy_interval_ms,
            src.name.as_deref().unwrap_or(""),
        )?;
        Ok((grant, token))
    }

    /// The durable caps a holder holds — re-vended at its handshake.
    pub fn list_saved_caps(&self, holder: &str) -> Result<Vec<SavedCapRow>> {
        self.db.with(|c| -> Result<Vec<SavedCapRow>> {
            let mut stmt = c.prepare(
                "SELECT holder_id, token, policy_kind, policy_interval_ms,
                        pending_payload, last_delivered_at, created_at, name
                 FROM saved_caps WHERE holder_id = ?1 ORDER BY created_at",
            )?;
            let rows = stmt
                .query_map(params![holder], Self::map_saved_cap)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Coalesce a fire: overwrite `pending_payload` (latest wins). Returns
    /// the row (carrying its policy) so the caller can route delivery, or
    /// None if (holder, token) isn't registered.
    pub fn set_saved_cap_pending(
        &self,
        holder: &str,
        token: &str,
        payload: &[u8],
    ) -> Result<Option<SavedCapRow>> {
        self.db.with(|c| -> Result<Option<SavedCapRow>> {
            let n = c.execute(
                "UPDATE saved_caps SET pending_payload = ?3
                 WHERE holder_id = ?1 AND token = ?2",
                params![holder, token, payload],
            )?;
            if n == 0 {
                return Ok(None);
            }
            let mut stmt = c.prepare(
                "SELECT holder_id, token, policy_kind, policy_interval_ms,
                        pending_payload, last_delivered_at, created_at, name
                 FROM saved_caps WHERE holder_id = ?1 AND token = ?2",
            )?;
            let mut q = stmt.query(params![holder, token])?;
            match q.next()? {
                Some(r) => Ok(Some(Self::map_saved_cap(r)?)),
                None => Ok(None),
            }
        })
    }

    /// Take + clear the pending payload on delivery, stamping
    /// `last_delivered_at`. Returns the payload that was pending (None if
    /// nothing was pending or the row is gone).
    pub fn take_saved_cap_pending(&self, holder: &str, token: &str) -> Result<Option<Vec<u8>>> {
        let now = (self.now)();
        self.db.with(|c| -> Result<Option<Vec<u8>>> {
            let payload: Option<Vec<u8>> = c
                .query_row(
                    "SELECT pending_payload FROM saved_caps
                     WHERE holder_id = ?1 AND token = ?2",
                    params![holder, token],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if payload.is_some() {
                c.execute(
                    "UPDATE saved_caps SET pending_payload = NULL, last_delivered_at = ?3
                     WHERE holder_id = ?1 AND token = ?2",
                    params![holder, token, now],
                )?;
            }
            Ok(payload)
        })
    }

    // --- Inbox-keyed batched delivery (docs/durable-held-caps.md). ---
    //
    // An "inbox" is a Sink Trigger sub-object = `(provider_id, object_id)` —
    // the cap a `notifyMe` returned. A Sink can hand that one cap to several
    // sources; each source `save()`s it, minting a distinct token, but all the
    // tokens share the inbox. Coalescing/policy stay per-token (the cap's
    // save() returns one policy, so an inbox's tokens agree), but DELIVERY
    // gathers the inbox: when any token drains, it sweeps every token's pending
    // for the same inbox and delivers them as one batch. The other tokens'
    // later drains then find nothing pending and no-op.

    /// The inbox `(provider_id, object_id)` a token targets, from its
    /// sturdy_ref. None if the token is unknown or has no object_id (a
    /// whole-bootstrap ref, not a sub-object inbox).
    pub fn inbox_for_token(&self, token: &str) -> Result<Option<(String, String)>> {
        Ok(self.lookup_sturdy_ref(token)?.and_then(|r| r.object_id.map(|oid| (r.provider_id, oid))))
    }

    /// Take + clear the pending payload of EVERY token in the inbox
    /// `(provider_id, object_id)`, newest-cap-first, stamping
    /// `last_delivered_at`. Returns each non-empty pending blob — the caller
    /// (platformd) decodes + concatenates them into one batch. Empty when
    /// nothing is pending across the inbox.
    pub fn take_inbox_pending(&self, provider_id: &str, object_id: &str) -> Result<Vec<Vec<u8>>> {
        let now = (self.now)();
        self.db.with(|c| -> Result<Vec<Vec<u8>>> {
            // Gather the inbox's tokens with pending, via the sturdy_ref join.
            let mut stmt = c.prepare(
                "SELECT s.holder_id, s.token, s.pending_payload, r.parent_cap_id
                 FROM saved_caps s JOIN sturdy_refs r ON r.token = s.token
                 WHERE r.provider_id = ?1 AND r.object_id = ?2
                   AND s.pending_payload IS NOT NULL
                 ORDER BY s.created_at",
            )?;
            let rows: Vec<_> = stmt
                .query_map(params![provider_id, object_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (holder, token, bytes, parent) in rows {
                c.execute(
                    "UPDATE saved_caps SET pending_payload = NULL, last_delivered_at = ?3
                     WHERE holder_id = ?1 AND token = ?2",
                    params![holder, token, now],
                )?;
                // A live sibling must not deliver messages queued by a
                // revoked subscription to the same callback.
                if !parent.is_some_and(|p| self.is_severed(&p)) {
                    out.push(bytes);
                }
            }
            Ok(out)
        })
    }

    /// Apply the saved-cap's wakeup policy to a fire. Always coalesces the
    /// payload into `pending_payload` (latest wins), then returns what the
    /// caller should do. State is the pending-emptiness, not a wall clock,
    /// so a burst schedules ONE drain on its first fire and coalesces the
    /// rest. The caller (durable wrapper) acts on the action: DeliverNow =
    /// take_pending + restore + fire; Defer = schedule a drain; Hold =
    /// nothing (a drain is already pending, or piggyback waits for handshake).
    pub fn route_saved_cap_fire(
        &self,
        holder: &str,
        token: &str,
        payload: &[u8],
        now: i64,
    ) -> Result<FireAction> {
        let Some(before) = self.db.with(|c| -> Result<Option<SavedCapRow>> {
            let mut stmt = c.prepare(
                "SELECT holder_id, token, policy_kind, policy_interval_ms,
                        pending_payload, last_delivered_at, created_at, name
                 FROM saved_caps WHERE holder_id = ?1 AND token = ?2",
            )?;
            let mut q = stmt.query(params![holder, token])?;
            match q.next()? {
                Some(r) => Ok(Some(Self::map_saved_cap(r)?)),
                None => Ok(None),
            }
        })?
        else {
            return Ok(FireAction::Unknown);
        };
        let was_pending = before.pending_payload.is_some();
        // Coalesce the payload.
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE saved_caps SET pending_payload = ?3
                 WHERE holder_id = ?1 AND token = ?2",
                params![holder, token, payload],
            )?;
            Ok(())
        })?;
        let interval = before.policy_interval_ms.unwrap_or(0);
        Ok(match before.policy_kind.as_str() {
            "piggyback" => FireAction::Hold,
            "debounce" if was_pending => FireAction::Hold,
            "debounce" => FireAction::Defer { fire_at: now + interval, repeat_ms: None },
            "digest" if was_pending => FireAction::Hold,
            "digest" => FireAction::Defer { fire_at: now + interval, repeat_ms: Some(interval) },
            // "immediate" and any unknown kind deliver synchronously.
            _ => FireAction::DeliverNow,
        })
    }

    /// Piggyback drains owed to a grain that is waking naturally: every
    /// `(holder, token)` whose token targets `target_grain` and carries a
    /// `piggyback` policy with something pending. Joined saved_caps ->
    /// sturdy_refs by token (the token's `provider_id` is the target).
    /// Returns the keys to drain; the caller delivers + clears each.
    /// "Store-and-forward for free" — see docs/durable-held-caps.md.
    pub fn pending_piggyback_for_target(
        &self,
        target_grain: &str,
    ) -> Result<Vec<(String, String)>> {
        self.db.with(|c| -> Result<Vec<(String, String)>> {
            let mut stmt = c.prepare(
                "SELECT s.holder_id, s.token
                 FROM saved_caps s JOIN sturdy_refs r ON r.token = s.token
                 WHERE r.provider_id = ?1
                   AND s.policy_kind = 'piggyback'
                   AND s.pending_payload IS NOT NULL",
            )?;
            let rows = stmt
                .query_map(params![target_grain], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Drop a holder's saved cap (on Persistent.forget, or when the
    /// underlying sturdy_ref is gone). Idempotent.
    pub fn delete_saved_cap(&self, holder: &str, token: &str) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            c.execute(
                "DELETE FROM saved_caps WHERE holder_id = ?1 AND token = ?2",
                params![holder, token],
            )?;
            Ok(())
        })
    }

    fn map_saved_cap(r: &rusqlite::Row<'_>) -> rusqlite::Result<SavedCapRow> {
        Ok(SavedCapRow {
            holder_id: r.get(0)?,
            token: r.get(1)?,
            policy_kind: r.get(2)?,
            policy_interval_ms: r.get(3)?,
            pending_payload: r.get(4)?,
            last_delivered_at: r.get(5)?,
            created_at: r.get(6)?,
            name: r.get(7)?,
        })
    }

    /// Record a scheduled trigger: fire `token` (a saved-Trigger
    /// SturdyRef) with `payload` at `fire_at` epoch millis, repeating
    /// every `repeat_ms` if set. `owner_subject` is the scheduling
    /// instance (gates `cancel`); `parent_cap_id` anchors the sever
    /// walk. Returns the row id, which doubles as the cancel handle.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_trigger(
        &self,
        token: &str,
        payload: Option<&[u8]>,
        method: Option<&str>,
        fire_at: i64,
        repeat_ms: Option<i64>,
        owner_subject: &str,
        parent_cap_id: Option<&str>,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let created_at = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO scheduled_triggers (
                    id, token, payload, method, fire_at, repeat_ms,
                    owner_subject, parent_cap_id, created_at, last_fired_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    id,
                    token,
                    payload,
                    method,
                    fire_at,
                    repeat_ms,
                    owner_subject,
                    parent_cap_id,
                    created_at,
                ],
            )?;
            Ok(())
        })?;
        self.emit(BrokerEvent::ScheduledTriggerAdded { id: id.clone(), fire_at });
        Ok(id)
    }

    /// All scheduled triggers owned by `owner_subject` (the scheduling
    /// instance), soonest fire first. Backs the console's "scheduled"
    /// list + cancel view.
    pub fn list_scheduled_triggers_for_owner(
        &self,
        owner_subject: &str,
    ) -> Result<Vec<ScheduledTriggerRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM scheduled_triggers
                 WHERE owner_subject = ?1 ORDER BY fire_at ASC",
            )?;
            let rows = stmt.query_map(params![owner_subject], ScheduledTriggerRow::from_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// All scheduled triggers due at or before `now_ms`, soonest first.
    /// The sweep fires these; rows whose parent grant is severed are
    /// still returned (the sweep prunes them — it's the single place
    /// that decides fire-vs-drop).
    pub fn due_scheduled_triggers(&self, now_ms: i64) -> Result<Vec<ScheduledTriggerRow>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM scheduled_triggers
                 WHERE fire_at <= ?1 ORDER BY fire_at ASC",
            )?;
            let rows = stmt.query_map(params![now_ms], ScheduledTriggerRow::from_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// The earliest `fire_at` across all scheduled triggers, or None if
    /// the table is empty. The sweep sleeps until this instant.
    pub fn next_scheduled_trigger_at(&self) -> Result<Option<i64>> {
        self.db.with(|c| {
            let v: Option<i64> = c
                .query_row("SELECT MIN(fire_at) FROM scheduled_triggers", [], |r| r.get(0))
                .ok()
                .flatten();
            Ok(v)
        })
    }

    /// Re-arm a repeating trigger: bump `fire_at` by `repeat_ms` and
    /// stamp `last_fired_at`. Used by the sweep after a repeating row
    /// fires.
    pub fn rearm_scheduled_trigger(&self, id: &str, next_fire_at: i64) -> Result<()> {
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE scheduled_triggers
                 SET fire_at = ?1, last_fired_at = ?2 WHERE id = ?3",
                params![next_fire_at, now, id],
            )?;
            Ok(())
        })
    }

    /// Delete a scheduled trigger by id. Used for one-shots after they
    /// fire, for severed/dead rows the sweep prunes, and for `cancel`.
    /// When `owner_subject` is Some, the delete is scoped to that owner
    /// (the `cancel` path); None deletes unconditionally (sweep prune).
    pub fn delete_scheduled_trigger(&self, id: &str, owner_subject: Option<&str>) -> Result<()> {
        self.db.with(|c| -> Result<()> {
            match owner_subject {
                Some(owner) => {
                    c.execute(
                        "DELETE FROM scheduled_triggers WHERE id = ?1 AND owner_subject = ?2",
                        params![id, owner],
                    )?;
                }
                None => {
                    c.execute("DELETE FROM scheduled_triggers WHERE id = ?1", params![id])?;
                }
            }
            Ok(())
        })
    }

    /// Record (upsert) an interface schema a grain declared at handshake:
    /// its platform name, capnp type id, and serialized CGR bytes. The
    /// wire schema registry rehydrates from these at boot, so a grain's
    /// interfaces are introspectable/offerable without compiling them in
    /// or contacting the grain first. `interface_id` is a u64 stored in
    /// the i64 column via bit-cast.
    /// `registered_by` is the grain INSTANCE that declared it — the
    /// provenance the offer path checks when a pinned interface isn't
    /// in the source's manifest ("" for platform-seeded rows, which
    /// never satisfy a provenance check).
    /// Record an interface CLAIM: grain `grain_id` asserts it serves
    /// `name` (docs/grain-abi-v2.md, "the registry"). Keyed per
    /// (grain, name) — many grains claiming the same name is the
    /// NORMAL case (every grain providing restorable.v1), so there is
    /// no cross-grain guard; a claim is only ever the caller's own
    /// assertion, and re-claiming upserts (schema evolution on
    /// redeploy). `schema` may be empty for wire-known interfaces —
    /// the serving fact without the payload.
    pub fn record_interface_claim(
        &self,
        grain_id: &str,
        name: &str,
        interface_id: u64,
        schema: &[u8],
    ) -> Result<()> {
        let now = (self.now)();
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT OR REPLACE INTO interface_claims (grain_id, name, interface_id, schema, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![grain_id, name, interface_id as i64, schema, now],
            )?;
            Ok(())
        })
    }

    /// Retract a claim — the explicit end of "G serves N". Idempotent.
    pub fn retract_interface_claim(&self, grain_id: &str, name: &str) -> Result<()> {
        self.db.with(|c| {
            c.execute(
                "DELETE FROM interface_claims WHERE grain_id = ?1 AND name = ?2",
                params![grain_id, name],
            )?;
            Ok(())
        })
    }

    /// Does `grain_id` claim to serve `name`? The offer path's
    /// acceptance test for pinning an interface the manifest doesn't
    /// export (a runtime-determined provider — capscript). A
    /// primary-key lookup: claims are per-grain, so no other grain's
    /// claim can shadow or block this one.
    pub fn grain_claims_interface(&self, grain_id: &str, name: &str) -> Result<bool> {
        self.db.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM interface_claims
                 WHERE grain_id = ?1 AND name = ?2",
                params![grain_id, name],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
    }

    /// Record a SLOT claim: grain `grain_id` declares that others may
    /// wire `slot.name` (docs/grain-abi-v2.md, "Slots" — the
    /// needs-side mirror of interface claims). Upserts; bindings are
    /// never gated on this (rows tolerate skew) — the claim is for
    /// the powerbox's rendering and the offer path's validation.
    pub fn record_slot_claim(&self, grain_id: &str, slot: &SlotClaim) -> Result<()> {
        let now = (self.now)();
        let rights_json = serde_json::to_string(&slot.rights)?;
        self.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT OR REPLACE INTO slot_claims
                 (grain_id, name, interface, rights_json, many, doc, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    grain_id,
                    slot.name,
                    slot.interface,
                    rights_json,
                    slot.many as i64,
                    slot.doc,
                    now
                ],
            )?;
            Ok(())
        })
    }

    /// Retract a slot claim. Existing bindings become orphans — held,
    /// visible, no longer offer targets. Idempotent.
    pub fn retract_slot_claim(&self, grain_id: &str, name: &str) -> Result<()> {
        self.db.with(|c| {
            c.execute(
                "DELETE FROM slot_claims WHERE grain_id = ?1 AND name = ?2",
                params![grain_id, name],
            )?;
            Ok(())
        })
    }

    /// All slots `grain_id` declares — what the powerbox renders and
    /// the offer path validates against, grain asleep or not.
    pub fn list_slot_claims(&self, grain_id: &str) -> Result<Vec<SlotClaim>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT name, interface, rights_json, many, doc FROM slot_claims
                 WHERE grain_id = ?1 ORDER BY name",
            )?;
            let rows = stmt.query_map(params![grain_id], |r| {
                Ok(SlotClaim {
                    name: r.get(0)?,
                    interface: r.get(1)?,
                    rights: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                    many: r.get::<_, i64>(3)? != 0,
                    doc: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// A principal's persona profile: (persona, notes). Both "" when
    /// no row exists — absence and emptiness are the same fact.
    pub fn principal_profile(&self, principal_id: &str) -> Result<(String, String)> {
        self.db.with(|c| {
            Ok(c.query_row(
                "SELECT persona, notes FROM principal_profiles WHERE principal_id = ?1",
                params![principal_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or_default())
        })
    }

    /// Bytes each persona field may hold. The row keeps the PINNED
    /// bits only (docs/grain-abi-v2.md scope guard) — the full memory
    /// apparatus is grain territory, not platform rows.
    pub const PROFILE_FIELD_MAX: usize = 4096;

    /// Set the OWNER-controlled persona (injected as a system prompt).
    pub fn set_principal_persona(&self, principal_id: &str, persona: &str) -> Result<()> {
        self.set_profile_field(principal_id, "persona", persona)
    }

    /// Set the AGENT-controlled notes ("Humor setting: 75%").
    pub fn set_principal_notes(&self, principal_id: &str, notes: &str) -> Result<()> {
        self.set_profile_field(principal_id, "notes", notes)
    }

    fn set_profile_field(&self, principal_id: &str, field: &str, value: &str) -> Result<()> {
        if value.len() > Self::PROFILE_FIELD_MAX {
            anyhow::bail!(
                "profile {field} exceeds {} bytes — the row holds pinned bits, \
                 not a memory store",
                Self::PROFILE_FIELD_MAX
            );
        }
        let now = (self.now)();
        // field is one of two compile-time literals, never caller data.
        let sql = format!(
            "INSERT INTO principal_profiles (principal_id, {field}, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(principal_id) DO UPDATE SET {field} = ?2, updated_at = ?3"
        );
        self.db.with(|c| {
            c.execute(&sql, params![principal_id, value, now])?;
            Ok(())
        })
    }

    /// The platform NAME claimed for a capnp type id, if any — newest
    /// claim wins. Used by the membrane to attribute a crossing cap
    /// whose declared field type names a runtime-registered interface
    /// (a capscript closure) that the compiled registry can't resolve.
    pub fn claim_name_for_interface_id(&self, interface_id: u64) -> Result<Option<String>> {
        self.db.with(|c| {
            Ok(c.query_row(
                "SELECT name FROM interface_claims WHERE interface_id = ?1
                 ORDER BY updated_at DESC LIMIT 1",
                params![interface_id as i64],
                |r| r.get(0),
            )
            .ok())
        })
    }

    /// All claims carrying schema bytes: (name, interface_id, bytes),
    /// newest-first per name. Used at boot to seed the wire schema
    /// registry (which is first-wins, so compiled built-ins registered
    /// earlier stay authoritative and the newest claim wins among
    /// duplicates). Empty-schema claims (wire-known interfaces) are
    /// skipped — there is nothing to rehydrate.
    pub fn list_interface_claims(&self) -> Result<Vec<(String, u64, Vec<u8>)>> {
        self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT name, interface_id, schema FROM interface_claims
                 WHERE length(schema) > 0 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, Vec<u8>>(2)?))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    /// Register a PERMANENT event listener — never removed for the process
    /// lifetime. For the SSE/notify feeders that live as long as the node.
    /// For a scoped listener (a per-grain watch), use [`subscribe`].
    pub fn on_event(&self, listener: impl Fn(&BrokerEvent) + Send + Sync + 'static) {
        let id = self.next_listener_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.listeners.lock().unwrap().push((id, Arc::new(listener)));
    }

    /// Register a REMOVABLE event listener. The returned [`Subscription`]
    /// keeps it registered; dropping the handle deregisters it — so a
    /// per-grain `Self.watch` doesn't leak a listener the way `on_event`
    /// would (docs/self-discovery.md, migration step 2, `watch`).
    #[must_use = "dropping the Subscription immediately deregisters the listener"]
    pub fn subscribe(
        &self,
        listener: impl Fn(&BrokerEvent) + Send + Sync + 'static,
    ) -> Subscription {
        let id = self.next_listener_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.listeners.lock().unwrap().push((id, Arc::new(listener)));
        Subscription { listeners: self.listeners.clone(), id }
    }

    fn emit(&self, event: BrokerEvent) {
        // Clone the Arc callbacks out under the lock, then invoke UNLOCKED —
        // so a listener that drops its own Subscription (which re-locks the
        // list to deregister) doesn't deadlock on the listeners mutex.
        let cbs: Vec<Listener> = {
            let listeners = self.listeners.lock().unwrap();
            listeners.iter().map(|(_, l)| l.clone()).collect()
        };
        for l in &cbs {
            // Listener panics don't escape into broker invariants.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| l(&event)));
        }
    }
}

impl Inner {
    fn rehydrate(db: &Db) -> Result<Self> {
        let mut inner = Inner::default();
        db.with(|c| -> Result<()> {
            let mut stmt =
                c.prepare("SELECT id, parent_id, revoked_at, callback_via FROM capabilities")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, parent_id, revoked_at, callback_via) = row?;
                if let Some(via) = callback_via {
                    inner.callback_via.insert(id.clone(), via);
                }
                if let Some(p) = parent_id {
                    inner.parent_of.insert(id.clone(), p);
                }
                if revoked_at.is_some() {
                    inner.severed.insert(id);
                }
            }
            Ok(())
        })?;
        // The DB stamps only directly-severed rows; the in-memory set is
        // the transitive expansion (one lookup per call). Re-derive it,
        // quarantining any corrupt parent cycle first (fail closed).
        inner.quarantine_cycles();
        inner.expand_severed(inner.severed.iter().cloned().collect());
        Ok(inner)
    }
}

fn chrono_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Broker {
        Broker::new(Db::memory().unwrap()).unwrap()
    }

    fn grant(b: &Broker, parent: Option<&str>) -> String {
        b.grant_capability(&GrantParams {
            subject_id: "subj".into(),
            object_id: "obj".into(),
            rights: vec![],
            parent_id: parent.map(|s| s.into()),
            logical: None,
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })
        .unwrap()
    }

    #[test]
    fn grant_creates_row() {
        let b = fresh();
        let id = grant(&b, None);
        let row = b.get_capability(&id).unwrap().unwrap();
        assert_eq!(row.subject_id, "subj");
        assert!(row.revoked_at.is_none());
    }

    // --- egress as a capability (docs/egress-caps.md) ---------------------

    fn hostset(v: &[&str]) -> EgressScope {
        EgressScope::Hosts(v.iter().map(|s| s.to_string()).collect())
    }

    /// A user root (non-egress) with an egress root beneath it — the
    /// signup shape.
    fn egress_root(b: &Broker, scope: &EgressScope) -> (String, String) {
        let user_root = grant(b, None);
        let root = b
            .mint_egress_root(
                "user-1",
                "user-1",
                &user_root,
                scope,
                "platform",
                Some("egress-root"),
            )
            .unwrap();
        (user_root, root)
    }

    #[test]
    fn attenuation_may_only_narrow() {
        let b = fresh();
        let (_, root) = egress_root(&b, &hostset(&["*.example.com"]));
        // Narrowing is fine.
        let child =
            b.attenuate_egress_cap(&root, "grain-a", &hostset(&["api.example.com"]), None).unwrap();
        assert_eq!(
            b.effective_egress_scope(&child).unwrap().unwrap().0,
            hostset(&["api.example.com"])
        );
        // Widening past the parent is refused — that is what makes this
        // attenuation rather than an arbitrary re-grant.
        assert!(b.attenuate_egress_cap(&root, "grain-b", &hostset(&["evil.com"]), None).is_err());
        assert!(b.attenuate_egress_cap(&root, "grain-b", &EgressScope::Any, None).is_err());
        // Nor may a child re-widen beyond ITS parent.
        assert!(b
            .attenuate_egress_cap(&child, "grain-c", &hostset(&["other.example.com"]), None)
            .is_err());
    }

    #[test]
    fn effective_scope_is_the_intersection_down_the_chain() {
        let b = fresh();
        let (_, root) = egress_root(&b, &EgressScope::Any);
        let mid = b
            .attenuate_egress_cap(&root, "grain-a", &hostset(&["*.example.com", "other.com"]), None)
            .unwrap();
        let leaf =
            b.attenuate_egress_cap(&mid, "grain-b", &hostset(&["api.example.com"]), None).unwrap();
        assert_eq!(
            b.effective_egress_scope(&leaf).unwrap().unwrap().0,
            hostset(&["api.example.com"])
        );

        // Narrowing an ANCESTOR narrows the leaf live, with no re-grant:
        // authority only ever shrinks. Here the mid cap is re-scoped to a
        // branch that no longer covers the leaf's host.
        b.db.with(|c| -> Result<()> {
            c.execute(
                "UPDATE egress_scopes SET scope_json = ?1 WHERE cap_id = ?2",
                params![hostset(&["other.com"]).to_column(), mid],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            b.effective_egress_scope(&leaf).unwrap().unwrap().0,
            hostset(&[]),
            "leaf must lose the host its ancestor stopped covering"
        );
    }

    #[test]
    fn severing_an_ancestor_kills_the_leaf() {
        let b = fresh();
        let (user_root, root) = egress_root(&b, &EgressScope::Any);
        let leaf =
            b.attenuate_egress_cap(&root, "grain-a", &hostset(&["api.example.com"]), None).unwrap();
        assert!(b.effective_egress_scope(&leaf).unwrap().is_some());
        // Severing the USER root — suspending the account — takes the
        // whole egress subtree with it, for free, via the existing walk.
        b.sever(&user_root, "suspended").unwrap();
        assert!(b.effective_egress_scope(&leaf).unwrap().is_none());
        assert!(b.egress_admits_host("grain-a", "api.example.com").unwrap().is_none());
    }

    #[test]
    fn a_non_egress_cap_has_no_egress_authority() {
        // A plain grant carries no scope row, so it is not an egress cap
        // and grants no egress — the scope table is what makes one.
        let b = fresh();
        let plain = grant(&b, None);
        assert!(b.effective_egress_scope(&plain).unwrap().is_none());
        assert!(b.attenuate_egress_cap(&plain, "grain-a", &hostset(&["a.com"]), None).is_err());
        assert!(b.egress_admits_host("subj", "a.com").unwrap().is_none());
    }

    #[test]
    fn egress_authority_is_the_capability_or_nothing() {
        let b = fresh();
        // No capability, no egress. There is no second authority source to
        // fall back to — a grain's manifest seeds its cap at launch and has
        // no say afterwards.
        assert_eq!(b.egress_authority("grain-x").unwrap(), None);

        let (_, root) = egress_root(&b, &EgressScope::Any);
        let cap = b.attenuate_egress_cap(&root, "grain-x", &hostset(&["a.com"]), None).unwrap();
        assert_eq!(b.egress_authority("grain-x").unwrap(), Some(hostset(&["a.com"])));

        // Severing returns it to exactly the no-authority state, rather
        // than to some weaker-but-nonzero one.
        b.sever(&cap, "revoked").unwrap();
        assert_eq!(b.egress_authority("grain-x").unwrap(), None);
    }

    #[test]
    fn set_scope_is_bounded_by_the_parent_not_by_history() {
        let b = fresh();
        let (_, root) = egress_root(&b, &hostset(&["*.example.com", "other.com"]));
        let cap =
            b.attenuate_egress_cap(&root, "grain-a", &hostset(&["api.example.com"]), None).unwrap();
        // Narrowing: fine.
        b.set_egress_scope(&cap, &hostset(&[])).unwrap();
        assert_eq!(b.egress_authority("grain-a").unwrap(), Some(hostset(&[])));
        // WIDENING back out is also fine, as long as the parent still
        // admits it — the cap's own history is not a ceiling, the parent
        // is. This is what lets an owner grant a grain a host its manifest
        // never declared.
        b.set_egress_scope(&cap, &hostset(&["other.com"])).unwrap();
        assert_eq!(b.egress_authority("grain-a").unwrap(), Some(hostset(&["other.com"])));
        // But never past the parent.
        assert!(b.set_egress_scope(&cap, &hostset(&["elsewhere.com"])).is_err());
        assert!(b.set_egress_scope(&cap, &EgressScope::Any).is_err());
        // A root, whose parent is a non-egress user root, is unbounded.
        b.set_egress_scope(&root, &EgressScope::Any).unwrap();
    }

    #[test]
    fn transport_reach_is_carried_and_reported() {
        let b = fresh();
        // A transport root is rooted somewhere else entirely (in practice
        // the owner's cap on the transport grain), and its reach is
        // inherited by everything derived from it.
        let owner_cap = grant(&b, None);
        let root = b
            .mint_egress_root(
                "user-1",
                "tailnet-grain",
                &owner_cap,
                &EgressScope::Any,
                "transport:tailnet-grain",
                Some("egress-root"),
            )
            .unwrap();
        let cap = b.attenuate_egress_cap(&root, "grain-a", &hostset(&["home-nas"]), None).unwrap();
        assert_eq!(b.effective_egress_scope(&cap).unwrap().unwrap().1, "transport:tailnet-grain");
        // The supervisor wakes exactly the transports a grain's caps name.
        assert_eq!(b.egress_transports_for("grain-a").unwrap(), vec!["tailnet-grain".to_string()]);
        // The reach travels with the admitting cap, so a host admitted by
        // this cap leaves on that network.
        assert_eq!(
            b.egress_admits_host("grain-a", "home-nas").unwrap(),
            Some((cap, "transport:tailnet-grain".to_string()))
        );
        // Severing the OWNERSHIP of the transport grain kills every cap
        // over its network — holding the grain is holding the network.
        b.sever(&owner_cap, "gave up the tailnet grain").unwrap();
        assert_eq!(b.egress_transports_for("grain-a").unwrap(), Vec::<String>::new());
        assert_eq!(b.egress_authority("grain-a").unwrap(), None);
    }

    #[test]
    fn a_grain_holds_exactly_one_egress_capability() {
        // The invariant that makes "which network do these bytes leave
        // on" a question with one answer. Minting REPLACES: the old
        // capability is severed, so nothing accumulates.
        let b = fresh();
        let (_, root) = egress_root(&b, &EgressScope::Any);
        let first = b.replace_egress_cap(&root, "grain-a", &hostset(&["a.com"]), None).unwrap();
        assert_eq!(b.egress_authority("grain-a").unwrap(), Some(hostset(&["a.com"])));

        let second = b.replace_egress_cap(&root, "grain-a", &hostset(&["b.com"]), None).unwrap();
        assert_eq!(b.egress_authority("grain-a").unwrap(), Some(hostset(&["b.com"])));
        assert_eq!(b.held_egress_caps("grain-a").unwrap().len(), 1);
        // The replaced capability is severed, not merely shadowed — so
        // anything delegated from it dies too, which is the honest
        // outcome: that authority no longer exists.
        assert!(b.is_severed(&first));
        assert!(!b.is_severed(&second));
        // And the old scope is genuinely gone, not unioned in.
        assert!(b.egress_admits_host("grain-a", "a.com").unwrap().is_none());
    }

    #[test]
    fn routing_moves_a_grain_between_networks_rather_than_adding_one() {
        // Platform and transport are separate trees, and a grain lives in
        // exactly one at a time. Routing it to a transport takes its
        // platform egress away — holding both would be "the tailnet OR
        // the open internet", which is not what routing means.
        let b = fresh();
        let (_, plat) = egress_root(&b, &EgressScope::Any);
        b.replace_egress_cap(&plat, "grain-a", &EgressScope::Any, None).unwrap();
        assert_eq!(b.egress_admits_host("grain-a", "example.com").unwrap().unwrap().1, "platform");

        let owner_cap = grant(&b, None);
        let tnet = b
            .mint_egress_root("user-1", "tn", &owner_cap, &EgressScope::Any, "transport:tn", None)
            .unwrap();
        b.replace_egress_cap(&tnet, "grain-a", &hostset(&["home-nas"]), None).unwrap();

        assert_eq!(b.egress_admits_host("grain-a", "home-nas").unwrap().unwrap().1, "transport:tn");
        // The public internet is no longer reachable — one network.
        assert!(b.egress_admits_host("grain-a", "example.com").unwrap().is_none());
        assert_eq!(b.egress_transports_for("grain-a").unwrap(), vec!["tn".to_string()]);
    }

    #[test]
    fn lan_reach_is_an_ordinary_capability() {
        // What replaced the admin private_egress table: LAN access is a
        // capability whose reach permits private ranges at the dial, and
        // whose scope names the one host — attenuable and severable like
        // anything else, instead of a row in a bespoke side table.
        let b = fresh();
        let user_root = grant(&b, None);
        let lan = b
            .mint_egress_root("admin-1", "admin-1", &user_root, &hostset(&[]), "lan", None)
            .unwrap();
        // The root starts EMPTY — a LAN root granting everything by
        // default would be the hole it replaces.
        assert_eq!(b.effective_egress_scope(&lan).unwrap().unwrap().0, hostset(&[]));
        b.set_egress_scope(&lan, &hostset(&["192.168.1.50"])).unwrap();
        let cap = b
            .attenuate_egress_cap(&lan, "ha-grain", &hostset(&["192.168.1.50"]), Some("lan"))
            .unwrap();
        assert_eq!(
            b.egress_admits_host("ha-grain", "192.168.1.50").unwrap(),
            Some((cap.clone(), "lan".to_string()))
        );
        // A grain cannot reach a LAN host the admin never authorized,
        // even though its own cap could name one syntactically.
        assert!(b
            .attenuate_egress_cap(&lan, "ha-grain", &hostset(&["192.168.1.99"]), None)
            .is_err());
        // Revoking is a sever, and it takes effect on the next connection.
        b.sever(&cap, "LAN egress revoked").unwrap();
        assert_eq!(b.egress_admits_host("ha-grain", "192.168.1.50").unwrap(), None);
    }

    #[test]
    fn reach_is_inherited_not_chosen() {
        // Attenuation never picks a network: a child of a platform cap is
        // a platform cap. Transport trees are separate trees.
        let b = fresh();
        let (_, root) = egress_root(&b, &EgressScope::Any);
        let child = b.attenuate_egress_cap(&root, "grain-a", &hostset(&["a.com"]), None).unwrap();
        assert_eq!(b.effective_egress_scope(&child).unwrap().unwrap().1, "platform");
    }

    #[test]
    fn offer_label_round_trips() {
        // The replay-on-Ready path reads offer_label off the grant to
        // re-deliver under the same handle; persist + read it back.
        let b = fresh();
        let id = b
            .grant_capability(&GrantParams {
                subject_id: "subj".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: Some("powerbox:obj".into()),
                offerer_username: None,
                offer_label: Some("My Notes".into()),
                offer_interface: None,
            })
            .unwrap();
        let row = b.get_capability(&id).unwrap().unwrap();
        assert_eq!(row.offer_label.as_deref(), Some("My Notes"));
        // Also visible through the list path the replay actually uses.
        let listed = b.list_capabilities_for_subject("subj").unwrap();
        assert_eq!(
            listed.iter().find(|r| r.id == id).and_then(|r| r.offer_label.as_deref()),
            Some("My Notes")
        );
    }

    #[test]
    fn list_for_subject_includes_parented_grants() {
        // A binding cap chained under its granter's access cap (the
        // normal shape since owners joined the lattice) is still the
        // grain's bootstrap grant — the handshake must see it.
        let b = fresh();
        let owner_cap = grant(&b, None);
        let id = b
            .grant_capability(&GrantParams {
                subject_id: "grain".into(),
                object_id: "llm-grain".into(),
                rights: vec!["complete".into()],
                parent_id: Some(owner_cap),
                logical: Some("llm".into()),
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let listed = b.list_capabilities_for_subject("grain").unwrap();
        assert!(listed.iter().any(|r| r.id == id));
    }

    #[test]
    fn sever_marks_self_severed() {
        let b = fresh();
        let id = grant(&b, None);
        assert!(!b.is_severed(&id));
        b.sever(&id, "test").unwrap();
        assert!(b.is_severed(&id));
    }

    #[test]
    fn sever_transitively_severs_descendants() {
        let b = fresh();
        let parent = grant(&b, None);
        let child = grant(&b, Some(&parent));
        let grandchild = grant(&b, Some(&child));
        b.sever(&parent, "test").unwrap();
        assert!(b.is_severed(&parent));
        assert!(b.is_severed(&child));
        assert!(b.is_severed(&grandchild));
    }

    #[test]
    fn sever_child_doesnt_affect_sibling() {
        let b = fresh();
        let parent = grant(&b, None);
        let a = grant(&b, Some(&parent));
        let bid = grant(&b, Some(&parent));
        b.sever(&a, "test").unwrap();
        assert!(b.is_severed(&a));
        assert!(!b.is_severed(&bid));
        assert!(!b.is_severed(&parent));
    }

    #[test]
    fn subtree_cap_ids_enumerates_descendants_inclusive() {
        let b = fresh();
        let root = grant(&b, None);
        let child = grant(&b, Some(&root));
        let grandchild = grant(&b, Some(&child));
        // A separate root and its child — a different principal's authority.
        let other = grant(&b, None);
        let other_child = grant(&b, Some(&other));

        let sub = b.subtree_cap_ids(&root);
        // Root plus the whole chain beneath it, and nothing from the other tree.
        assert!(sub.contains(&root));
        assert!(sub.contains(&child));
        assert!(sub.contains(&grandchild));
        assert!(!sub.contains(&other));
        assert!(!sub.contains(&other_child));
        assert_eq!(sub.len(), 3);

        // A leaf's subtree is just itself.
        assert_eq!(b.subtree_cap_ids(&grandchild), std::iter::once(grandchild).collect());
    }

    #[test]
    fn observer_token_round_trips_on_grant() {
        let b = fresh();
        let cap = grant(&b, None);
        // No observer by default.
        assert_eq!(b.observer_token(&cap).unwrap(), None);
        // Attach, read back, overwrite (a re-save mints a fresh token).
        b.set_observer_token(&cap, "tok-1").unwrap();
        assert_eq!(b.observer_token(&cap).unwrap(), Some("tok-1".to_string()));
        b.set_observer_token(&cap, "tok-2").unwrap();
        assert_eq!(b.observer_token(&cap).unwrap(), Some("tok-2".to_string()));
        // An unknown cap has no token (and no row) — None, not an error.
        assert_eq!(b.observer_token("nope").unwrap(), None);
    }

    #[test]
    fn observer_for_walks_up_to_the_nearest_observer() {
        let b = fresh();
        let root = grant(&b, None);
        let child = grant(&b, Some(&root)); // the caretaker minted for calls
        let grandchild = grant(&b, Some(&child));

        // No observer anywhere on the chain → None.
        assert!(b.observer_for(&grandchild).unwrap().is_none());

        // Attach to the grant with flags; a descendant caretaker resolves to
        // it, flags and all.
        b.set_observer_config(&root, "tok-grant", true, false).unwrap();
        let c = b.observer_for(&child).unwrap().unwrap();
        assert_eq!(c.token, "tok-grant");
        assert!(c.capture && !c.gate);
        assert_eq!(b.observer_for(&grandchild).unwrap().unwrap().token, "tok-grant");

        // A nearer observer wins over a farther one.
        b.set_observer_config(&child, "tok-child", false, true).unwrap();
        let c = b.observer_for(&grandchild).unwrap().unwrap();
        assert_eq!(c.token, "tok-child");
        assert!(!c.capture && c.gate);
        // The exact-lookup variant still only sees a cap's own token.
        assert_eq!(b.observer_token(&grandchild).unwrap(), None);
    }

    #[test]
    fn failed_sever_leaves_cap_live_for_retry() {
        // sever() must write the durable row before the in-memory set:
        // if the DB write fails, the cap stays live on both sides and
        // the caller retries — never "reported Err, behaves severed,
        // resurrects on the next rehydrate."
        let db = Db::memory().unwrap();
        let b = Broker::new(db.clone()).unwrap();
        let id = grant(&b, None);
        db.with(|c| {
            c.execute("ALTER TABLE capabilities RENAME TO capabilities_hidden", []).unwrap()
        });
        assert!(b.sever(&id, "test").is_err());
        assert!(!b.is_severed(&id), "failed sever must not mutate memory");
        db.with(|c| {
            c.execute("ALTER TABLE capabilities_hidden RENAME TO capabilities", []).unwrap()
        });
        b.sever(&id, "test").unwrap();
        assert!(b.is_severed(&id));
        // And the retried sever is durable.
        let b2 = Broker::new(db).unwrap();
        assert!(b2.is_severed(&id));
    }

    #[test]
    fn grant_refuses_severed_parent() {
        // The severed set is expanded at sever time, so a mint under a
        // severed chain must be refused — it would otherwise escape the
        // expansion. A severed parent at mint time means a racing
        // revocation; fail closed. Transitive: a grandchild mint under
        // a live child of a severed root is refused too.
        let b = fresh();
        let root = grant(&b, None);
        let child = grant(&b, Some(&root));
        b.sever(&root, "test").unwrap();
        assert!(b
            .grant_capability(&GrantParams {
                subject_id: "s".into(),
                object_id: "o".into(),
                rights: vec![],
                parent_id: Some(child.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .is_err());
    }

    #[test]
    fn sever_expands_to_children_minted_before_and_blocks_after() {
        // A child minted BEFORE the sever is transitively severed (one
        // set lookup — no walk); the same subtree severs identically
        // across a rehydrate (expansion re-derived from the direct row).
        let db = Db::memory().unwrap();
        let b = Broker::new(db.clone()).unwrap();
        let root = grant(&b, None);
        let mid = grant(&b, Some(&root));
        let leaf = grant(&b, Some(&mid));
        b.sever(&root, "test").unwrap();
        assert!(b.is_severed(&mid));
        assert!(b.is_severed(&leaf));
        let b2 = Broker::new(db).unwrap();
        assert!(b2.is_severed(&mid));
        assert!(b2.is_severed(&leaf));
    }

    #[test]
    fn sever_walk_survives_parent_cycle() {
        // Nothing in the schema forbids a parent_id cycle; is_severed
        // walks the chain on every audited call holding the read lock,
        // so a cycle must terminate (fail closed), not hang.
        let db = Db::memory().unwrap();
        let b1 = Broker::new(db.clone()).unwrap();
        let a = grant(&b1, None);
        let c = grant(&b1, Some(&a));
        db.with(|conn| {
            conn.execute("UPDATE capabilities SET parent_id = ?1 WHERE id = ?2", params![c, a])
                .unwrap()
        });
        let b2 = Broker::new(db).unwrap();
        assert!(b2.is_severed(&a), "unresolvable chain must fail closed");
        assert!(b2.is_severed(&c));
    }

    #[test]
    fn rehydrate_preserves_revocation_chain() {
        let db = Db::memory().unwrap();
        let b1 = Broker::new(db.clone()).unwrap();
        let parent = b1
            .grant_capability(&GrantParams {
                subject_id: "s".into(),
                object_id: "o".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let child = b1
            .grant_capability(&GrantParams {
                subject_id: "s".into(),
                object_id: "o".into(),
                rights: vec![],
                parent_id: Some(parent.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        b1.sever(&parent, "test").unwrap();
        drop(b1);

        // Re-open with the same db handle (same memory).
        let b2 = Broker::new(db).unwrap();
        assert!(b2.is_severed(&parent));
        assert!(b2.is_severed(&child));
    }

    #[test]
    fn tagged_child_dedupes() {
        let b = fresh();
        let parent = grant(&b, None);
        let c1 = b.find_or_create_tagged_child(&parent, "agent", "s", "o").unwrap();
        let c2 = b.find_or_create_tagged_child(&parent, "agent", "s", "o").unwrap();
        assert_eq!(c1, c2);
    }

    #[test]
    fn severed_tagged_child_is_not_resurrected() {
        // Holders re-tag automatically (a root refresh clears their
        // tagged cache), so a post-sever remint would silently undo
        // the revocation — the same key must return the revoked row
        // and let the caretaker's sever check refuse.
        let b = fresh();
        let parent = grant(&b, None);
        let c1 = b.find_or_create_tagged_child(&parent, "agent", "s", "o").unwrap();
        b.sever(&c1, "test").unwrap();
        let c2 = b.find_or_create_tagged_child(&parent, "agent", "s", "o").unwrap();
        assert_eq!(c1, c2);
    }

    #[test]
    fn sturdy_ref_mint_and_restore_roundtrip() {
        let b = fresh();
        let parent = grant(&b, None);
        let token =
            b.mint_sturdy_ref("prov", "llm.chat.v1", None, "owner-grain", Some(&parent)).unwrap();
        // The owner can restore.
        let row = b
            .restore_sturdy_ref(&token, "owner-grain")
            .unwrap()
            .expect("restore should succeed for owner");
        assert_eq!(row.provider_id, "prov");
        assert_eq!(row.parent_cap_id.as_deref(), Some(parent.as_str()));
        // Last-used got bumped.
        assert!(row.last_used_at.is_some());
    }

    #[test]
    fn sturdy_ref_rejects_non_owner() {
        let b = fresh();
        let token = b.mint_sturdy_ref("prov", "llm.chat.v1", None, "alice", None).unwrap();
        let r = b.restore_sturdy_ref(&token, "mallory").unwrap();
        assert!(r.is_none(), "restore should reject non-owner");
    }

    #[test]
    fn sturdy_ref_rejects_when_parent_severed() {
        let b = fresh();
        let parent = grant(&b, None);
        let token = b.mint_sturdy_ref("prov", "llm.chat.v1", None, "owner", Some(&parent)).unwrap();
        b.sever(&parent, "test").unwrap();
        let r = b.restore_sturdy_ref(&token, "owner").unwrap();
        assert!(r.is_none(), "restore should refuse after sever");
    }

    #[test]
    fn sturdy_ref_unknown_token_returns_none() {
        let b = fresh();
        let r = b.restore_sturdy_ref("nope", "owner").unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn forget_deletes_for_owner_and_is_idempotent() {
        let b = fresh();
        let parent = grant(&b, None);
        let token =
            b.mint_sturdy_ref("prov", "trigger.v1", Some("blob"), "owner", Some(&parent)).unwrap();
        // A non-owner can't forget it.
        assert!(!b.forget_sturdy_ref(&token, "mallory").unwrap());
        assert!(b.restore_sturdy_ref(&token, "owner").unwrap().is_some());
        // The owner forgets it: deleted, and no longer restorable.
        assert!(b.forget_sturdy_ref(&token, "owner").unwrap());
        assert!(b.restore_sturdy_ref(&token, "owner").unwrap().is_none());
        assert!(b.restore_sturdy_ref_privileged(&token).unwrap().is_none());
        // Idempotent: forgetting again (or an unknown token) is a no-op, not an error.
        assert!(!b.forget_sturdy_ref(&token, "owner").unwrap());
        assert!(!b.forget_sturdy_ref("never-existed", "owner").unwrap());
    }

    #[test]
    fn forget_privileged_deletes_regardless_of_owner() {
        let b = fresh();
        let parent = grant(&b, None);
        // The provider owns the ref (1a: the holder isn't the owner), yet the
        // platform forgets it on the holder's behalf.
        let token = b
            .mint_sturdy_ref("prov", "trigger.v1", Some("blob"), "provider", Some(&parent))
            .unwrap();
        assert!(b.forget_sturdy_ref_privileged(&token).unwrap());
        assert!(b.restore_sturdy_ref_privileged(&token).unwrap().is_none());
        // Idempotent.
        assert!(!b.forget_sturdy_ref_privileged(&token).unwrap());
        assert!(!b.forget_sturdy_ref_privileged("never-existed").unwrap());
    }

    #[test]
    fn delegated_saved_sub_cap_revends_to_recipient_and_cascades() {
        // Phase-2 spike (docs/self-discovery.md, "sharing a held cap"):
        // delegating a saved sub-cap from holder A to recipient B is a pure
        // recombination of existing broker methods — the re-vend
        // (list_saved_caps by holder) and restore (token-keyed) paths need no
        // change. This proves the delegation data model: B is re-vended the
        // SAME sub-object, and severing A's hold cascades to B.
        let b = fresh();

        // A holds a captured sub-cap: A's grant + a sturdy_ref for the
        // sub-object (host provider + object_id recreate key), chained under
        // A's cap, recorded in A's saved_caps. (The shape handle_captured_save
        // produces.)
        let mk = |subject: &str, parent: Option<&str>| {
            b.grant_capability(&GrantParams {
                subject_id: subject.into(),
                object_id: "provider".into(),
                rights: vec![],
                parent_id: parent.map(|s| s.to_string()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap()
        };
        let a_cap = mk("grain-a", None);
        let a_token = b
            .mint_sturdy_ref("provider", "foo.v1", Some("obj-1"), "grain-a", Some(&a_cap))
            .unwrap();
        b.record_saved_cap("grain-a", &a_token, "immediate", None, "").unwrap();

        // Delegate to B: B gets its OWN grant (chained under A's cap) and its
        // OWN sturdy_ref for the SAME sub-object, recorded under holder=B.
        let b_grant = mk("grain-b", Some(&a_cap));
        let b_token = b
            .mint_sturdy_ref("provider", "foo.v1", Some("obj-1"), "grain-b", Some(&b_grant))
            .unwrap();
        b.record_saved_cap("grain-b", &b_token, "immediate", None, "").unwrap();

        // (1) B's wake re-vend keys on holder — list_saved_caps(B) sees it, so
        //     the unchanged resolver delivers it to B on handshake.
        let bs = b.list_saved_caps("grain-b").unwrap();
        assert_eq!(bs.len(), 1);
        assert_eq!(bs[0].token, b_token);

        // (2) B re-derives the SAME sub-object as A (provider, interface,
        //     object_id) — restore is token-keyed and holder-agnostic.
        let ra = b.restore_sturdy_ref_privileged(&a_token).unwrap().unwrap();
        let rb = b.restore_sturdy_ref_privileged(&b_token).unwrap().unwrap();
        assert_eq!(rb.provider_id, "provider");
        assert_eq!(rb.interface, "foo.v1");
        assert_eq!(rb.object_id, ra.object_id, "same recreate key → same sub-object");

        // (3) While A's hold is live, B restores its OWN token fine (owner
        //     check passes — the ref was minted with owner_subject = grain-b).
        assert!(b.restore_sturdy_ref(&b_token, "grain-b").unwrap().is_some());

        // (4) Sever A's hold → cascades to B: B's grant is severed (chained
        //     under A), and B's token stops restoring because restore checks
        //     is_severed(parent). B can't outlive the authority A lent it.
        b.sever(&a_cap, "test").unwrap();
        assert!(b.is_severed(&b_grant), "sever of A cascades to B's grant");
        assert!(
            b.restore_sturdy_ref(&b_token, "grain-b").unwrap().is_none(),
            "B's delegated saved cap dies with A's hold"
        );
        assert!(
            b.restore_sturdy_ref(&a_token, "grain-a").unwrap().is_none(),
            "A's own saved cap dies too"
        );
    }

    #[test]
    fn delegate_held_mints_recipient_grant_and_authorizes() {
        // Phase 0: the delegate_held method drives what the spike did by hand.
        let b = fresh();
        let mk = |subject: &str, parent: Option<&str>| {
            b.grant_capability(&GrantParams {
                subject_id: subject.into(),
                object_id: "provider".into(),
                rights: vec![],
                parent_id: parent.map(|s| s.to_string()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap()
        };
        // A holds a saved sub-cap (with a non-default wakeup policy).
        let a_cap = mk("grain-a", None);
        let a_token = b
            .mint_sturdy_ref("provider", "foo.v1", Some("obj-1"), "grain-a", Some(&a_cap))
            .unwrap();
        b.record_saved_cap("grain-a", &a_token, "debounce", Some(500), "").unwrap();

        // Delegate to B via the method.
        let (b_grant, b_token) =
            b.delegate_held("grain-a", &a_token, "grain-b", &["read".into()]).unwrap();

        // Recipient re-vend pickup, same sub-object, inherited policy.
        let bs = b.list_saved_caps("grain-b").unwrap();
        assert_eq!(bs.len(), 1);
        assert_eq!(bs[0].token, b_token);
        assert_eq!(bs[0].policy_kind, "debounce", "policy inherited from the source");
        let rb = b.restore_sturdy_ref_privileged(&b_token).unwrap().unwrap();
        assert_eq!(rb.provider_id, "provider");
        assert_eq!(rb.interface, "foo.v1");
        assert_eq!(rb.object_id.as_deref(), Some("obj-1"));

        // Independently severable: severing B's grant revokes only B.
        // (Sever a fresh delegation to check this without disturbing the rest.)
        let (b2_grant, b2_token) = b.delegate_held("grain-a", &a_token, "grain-b2", &[]).unwrap();
        b.sever(&b2_grant, "test").unwrap();
        assert!(b.restore_sturdy_ref(&b2_token, "grain-b2").unwrap().is_none());
        assert!(
            b.restore_sturdy_ref(&b_token, "grain-b").unwrap().is_some(),
            "severing one recipient must not touch another"
        );

        // Cascade: severing A's hold revokes every delegate.
        b.sever(&a_cap, "test").unwrap();
        assert!(b.is_severed(&b_grant));
        assert!(b.restore_sturdy_ref(&b_token, "grain-b").unwrap().is_none());

        // Authorization: a grain that doesn't hold the token can't delegate it.
        let c_cap = mk("grain-c", None);
        let c_token =
            b.mint_sturdy_ref("provider", "bar.v1", Some("o"), "grain-c", Some(&c_cap)).unwrap();
        b.record_saved_cap("grain-c", &c_token, "immediate", None, "").unwrap();
        assert!(
            b.delegate_held("grain-b", &c_token, "grain-x", &[]).is_err(),
            "grain-b does not hold grain-c's token"
        );
    }

    #[test]
    fn is_rooted_by_covers_own_and_delegated_but_not_others() {
        let b = fresh();
        // "me" holds a root and delegates a child onward to a subagent.
        let my_root = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let delegated = b
            .grant_capability(&GrantParams {
                subject_id: "subagent".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: Some(my_root.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        // Someone else's cap, unrelated to me.
        let other = b
            .grant_capability(&GrantParams {
                subject_id: "other".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        assert!(b.is_rooted_by("me", &my_root).unwrap(), "my own cap");
        assert!(b.is_rooted_by("me", &delegated).unwrap(), "a cap I delegated onward");
        assert!(!b.is_rooted_by("me", &other).unwrap(), "someone else's cap is out of scope");
        // The delegate does NOT root my cap (rooting is downward only).
        assert!(!b.is_rooted_by("subagent", &my_root).unwrap());
    }

    #[test]
    fn subscribe_fires_events_and_drop_deregisters() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let b = fresh();
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let sub = b.subscribe(move |ev| {
            if matches!(ev, BrokerEvent::Mint { .. }) {
                h2.fetch_add(1, Ordering::Relaxed);
            }
        });
        // A grant emits Mint -> the listener runs.
        let _g = grant(&b, None);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        // Dropping the handle deregisters: further events don't reach it.
        drop(sub);
        let _g2 = grant(&b, None);
        assert_eq!(hits.load(Ordering::Relaxed), 1, "dropped subscription must not fire");
    }

    #[test]
    fn unbind_slot_retires_the_binding_but_keeps_the_authority() {
        let b = fresh();
        let id = b
            .grant_capability(&GrantParams {
                subject_id: "chat".into(),
                object_id: "provider".into(),
                rights: vec!["complete".into()],
                parent_id: None,
                logical: Some("llm".into()),
                display_tag: None,
                offerer_username: None,
                offer_label: Some("llm".into()),
                offer_interface: Some("llm.chat.v1".into()),
            })
            .unwrap();
        // A delegation chained under the binding (a subagent's llm).
        let child = grant(&b, Some(&id));

        b.unbind_slot(&id).unwrap();

        // The slot membership is gone...
        let row = b.get_capability(&id).unwrap().unwrap();
        assert_eq!(row.logical, None, "unbind clears the slot's logical");
        // ...but the authority is untouched: the row is live, still a
        // held cap (label preserved), and the delegation under it works.
        assert!(!b.is_severed(&id), "unbind must not sever");
        assert!(!b.is_severed(&child), "delegations under the displaced grant survive");
        let held = b.held_caps("chat").unwrap();
        let h = held.iter().find(|c| c.cap_id == id).expect("still held");
        assert_eq!(h.logical, None);
        assert_eq!(h.label.as_deref(), Some("llm"), "display label survives the unbind");
        // Severing remains available as its own explicit act.
        b.sever(&id, "explicit").unwrap();
        assert!(b.is_severed(&child), "an explicit sever still cascades");
    }

    #[test]
    fn held_caps_projects_detail_and_merges_live_saved() {
        // The discovery walk: a subject's held grants + its live saved caps,
        // with detail (rights, label, interface, provenance), and severed
        // saved caps dropped.
        let b = fresh();
        // A grant with full provenance: offered, labeled, rights, interface.
        let g = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "backend".into(),
                rights: vec!["read".into(), "write".into()],
                parent_id: None,
                logical: Some("repos".into()),
                display_tag: None,
                offerer_username: Some("alice".into()),
                offer_label: Some("my-repo".into()),
                offer_interface: Some("forgejo.v1".into()),
            })
            .unwrap();
        // Two saved caps the subject holds: one live, one about-to-be-severed.
        let anchor = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "provider".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let live_tok =
            b.mint_sturdy_ref("provider", "trigger.v1", Some("o1"), "me", Some(&anchor)).unwrap();
        b.record_saved_cap("me", &live_tok, "immediate", None, "").unwrap();
        let dead_anchor = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "provider2".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let dead_tok = b
            .mint_sturdy_ref("provider2", "trigger.v1", Some("o2"), "me", Some(&dead_anchor))
            .unwrap();
        b.record_saved_cap("me", &dead_tok, "immediate", None, "").unwrap();
        b.sever(&dead_anchor, "test").unwrap();

        let held = b.held_caps("me").unwrap();
        // The offered grant, projected with detail.
        let repo = held.iter().find(|c| c.cap_id == g).expect("grant present");
        assert_eq!(repo.source, CapSource::Grant);
        assert_eq!(repo.interface.as_deref(), Some("forgejo.v1"));
        assert_eq!(repo.label.as_deref(), Some("my-repo"));
        assert_eq!(repo.rights, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(repo.offerer_username.as_deref(), Some("alice"));
        assert_eq!(repo.object_id, "backend");
        // The live saved cap merged in; the severed one did NOT.
        let saved: Vec<_> = held.iter().filter(|c| c.source == CapSource::Saved).collect();
        assert_eq!(saved.len(), 1, "only the live saved cap should merge");
        assert_eq!(saved[0].token.as_deref(), Some(live_tok.as_str()));
        assert_eq!(saved[0].interface.as_deref(), Some("trigger.v1"));
        assert_eq!(saved[0].object_id, "provider");
    }

    #[test]
    fn saved_cap_name_labels_the_held_entry() {
        let b = fresh();
        let anchor = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "provider".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        // A named saved cap and an unnamed one.
        let named =
            b.mint_sturdy_ref("provider", "forgejo.v1", Some("o1"), "me", Some(&anchor)).unwrap();
        b.record_saved_cap("me", &named, "immediate", None, "acme/backend · write").unwrap();
        let unnamed =
            b.mint_sturdy_ref("provider", "trigger.v1", Some("o2"), "me", Some(&anchor)).unwrap();
        b.record_saved_cap("me", &unnamed, "immediate", None, "").unwrap();

        let held = b.held_caps("me").unwrap();
        let by_tok = |t: &str| {
            held.iter()
                .find(|c| c.token.as_deref() == Some(t))
                .and_then(|c| c.label.clone())
                .unwrap_or_default()
        };
        assert_eq!(by_tok(&named), "acme/backend · write", "the provider name labels the entry");
        assert_eq!(by_tok(&unnamed), "trigger.v1", "an unnamed save falls back to the interface");

        // A later unnamed re-save must NOT wipe the provider's name.
        b.record_saved_cap("me", &named, "immediate", None, "").unwrap();
        assert_eq!(by_tok(&named), "acme/backend · write", "re-save keeps the name");
    }

    #[test]
    fn held_is_not_rooted() {
        // Held (subject) and rooted (subtree) are different sets. A cap I
        // delegated onward is in MY rooted subtree but on the DELEGATE's
        // shelf, not mine; a cap shared to me is on my shelf but rooted by
        // the sharer.
        let b = fresh();
        // My own root grant.
        let my_root = b
            .grant_capability(&GrantParams {
                subject_id: "me".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        // I delegate it onward to a subagent (chained under my root).
        let delegated = b
            .grant_capability(&GrantParams {
                subject_id: "subagent".into(),
                object_id: "obj".into(),
                rights: vec![],
                parent_id: Some(my_root.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        let my_held: Vec<_> = b.held_caps("me").unwrap().iter().map(|c| c.cap_id.clone()).collect();
        assert!(my_held.contains(&my_root), "my root is on my shelf");
        assert!(!my_held.contains(&delegated), "a cap I delegated onward is NOT on my shelf");

        // But the delegated cap IS in my rooted subtree (I can sever it).
        let my_rooted: Vec<_> =
            b.rooted_caps(&my_root).unwrap().iter().map(|c| c.cap_id.clone()).collect();
        assert!(my_rooted.contains(&my_root), "root is in its own subtree");
        assert!(my_rooted.contains(&delegated), "a cap I rooted is in my subtree");
        // And it's on the delegate's shelf.
        let sub_held: Vec<_> =
            b.held_caps("subagent").unwrap().iter().map(|c| c.cap_id.clone()).collect();
        assert_eq!(sub_held, vec![delegated], "the delegate holds it");

        b.sever(&my_root, "revoke delegation").unwrap();
        assert!(b.held_caps("subagent").unwrap().is_empty(), "revoked parent hides the delivery");
    }

    #[test]
    fn rooted_caps_filters_severed_descendants() {
        // rooted_caps walks the subtree but drops severed caps (sever does
        // not prune the parent map, so the walk must filter).
        let b = fresh();
        let root = grant(&b, None);
        let child = grant(&b, Some(&root));
        let grandchild = grant(&b, Some(&child));
        // Sever the middle: child + grandchild go, root stays.
        b.sever(&child, "test").unwrap();
        let ids: Vec<_> = b.rooted_caps(&root).unwrap().iter().map(|c| c.cap_id.clone()).collect();
        assert!(ids.contains(&root));
        assert!(!ids.contains(&child), "severed cap dropped");
        assert!(!ids.contains(&grandchild), "transitively-severed cap dropped");
    }

    #[test]
    fn saved_caps_record_list_pending_and_forget() {
        let b = fresh();
        b.record_saved_cap("source", "tokA", "piggyback", None, "").unwrap();
        b.record_saved_cap("source", "tokB", "debounce", Some(300_000), "").unwrap();
        assert_eq!(b.list_saved_caps("source").unwrap().len(), 2);

        // Dedup per (holder, token): re-record updates the policy in place.
        b.record_saved_cap("source", "tokA", "immediate", None, "").unwrap();
        let caps = b.list_saved_caps("source").unwrap();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps.iter().find(|c| c.token == "tokA").unwrap().policy_kind, "immediate");

        // Pending coalesces — latest payload wins.
        assert!(b.set_saved_cap_pending("source", "tokA", b"cur1").unwrap().is_some());
        let row = b.set_saved_cap_pending("source", "tokA", b"cur2").unwrap().unwrap();
        assert_eq!(row.pending_payload.as_deref(), Some(&b"cur2"[..]));
        // ...firing an unregistered (holder, token) is a no-op.
        assert!(b.set_saved_cap_pending("source", "nope", b"x").unwrap().is_none());

        // take drains + clears, stamping last_delivered_at.
        assert_eq!(
            b.take_saved_cap_pending("source", "tokA").unwrap().as_deref(),
            Some(&b"cur2"[..])
        );
        assert!(b.take_saved_cap_pending("source", "tokA").unwrap().is_none());

        // forget drops just that row.
        b.delete_saved_cap("source", "tokA").unwrap();
        let caps = b.list_saved_caps("source").unwrap();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].token, "tokB");
        assert_eq!(caps[0].policy_interval_ms, Some(300_000));
    }

    #[test]
    fn piggyback_pending_for_target_joins_by_token_provider() {
        let b = fresh();
        let parent = grant(&b, None);
        // Two piggyback tokens targeting grain "sink", one targeting "other".
        let t1 = b.mint_sturdy_ref("sink", "trigger.v1", Some("a"), "sink", Some(&parent)).unwrap();
        let t2 = b.mint_sturdy_ref("sink", "trigger.v1", Some("b"), "sink", Some(&parent)).unwrap();
        let t3 =
            b.mint_sturdy_ref("other", "trigger.v1", Some("c"), "other", Some(&parent)).unwrap();
        b.record_saved_cap("src1", &t1, "piggyback", None, "").unwrap();
        b.record_saved_cap("src2", &t2, "piggyback", None, "").unwrap();
        b.record_saved_cap("src3", &t3, "piggyback", None, "").unwrap();

        // Nothing pending yet -> nothing to drain.
        assert!(b.pending_piggyback_for_target("sink").unwrap().is_empty());

        // Pending on t1 (sink) and t3 (other): only t1 is owed to "sink".
        b.set_saved_cap_pending("src1", &t1, b"x").unwrap();
        b.set_saved_cap_pending("src3", &t3, b"y").unwrap();
        let owed = b.pending_piggyback_for_target("sink").unwrap();
        assert_eq!(owed, vec![("src1".to_string(), t1.clone())]);

        // A non-piggyback pending targeting sink is NOT returned here (it
        // drains via immediate/Defer, not the natural-wake path).
        let t4 = b.mint_sturdy_ref("sink", "trigger.v1", Some("d"), "sink", Some(&parent)).unwrap();
        b.record_saved_cap("src4", &t4, "debounce", Some(1000), "").unwrap();
        b.set_saved_cap_pending("src4", &t4, b"z").unwrap();
        assert_eq!(b.pending_piggyback_for_target("sink").unwrap(), vec![("src1".to_string(), t1)]);
    }

    #[test]
    fn forwarded_callback_requires_both_grants_even_after_restart() {
        let b = fresh();
        let callback = grant(&b, None);
        let share = grant(&b, None);
        let tool = grant(&b, Some(&share));
        let other = grant(&b, None);
        let pass = |via: &str| {
            b.find_or_create_membrane_delegation(
                &callback,
                "source",
                "sink",
                &GrantDesc { interface: "trigger.v1".into(), ..Default::default() },
                Some(via),
            )
        };
        let first = pass(&tool).unwrap();
        assert_eq!(first, pass(&tool).unwrap());
        let second = pass(&other).unwrap();
        assert_ne!(first, second);
        assert!(!b.subtree_cap_ids(&tool).contains(&first), "no extra authority");
        let save = |id: &str, payload: &[u8]| {
            let token =
                b.mint_sturdy_ref("sink", "trigger.v1", Some("inbox"), "sink", Some(id)).unwrap();
            b.record_saved_cap("source", &token, "piggyback", None, "").unwrap();
            b.set_saved_cap_pending("source", &token, payload).unwrap();
            token
        };
        let revoked = save(&first, b"private");
        let live = save(&second, b"allowed");
        let child = grant(&b, Some(&first));
        b.sever(&share, "unshare").unwrap();
        assert!(pass(&tool).is_err());
        assert!(b.is_severed(&first));
        assert!(b.is_severed(&child));
        assert!(!b.is_severed(&callback));

        let b = Broker::new(b.db()).unwrap();
        assert!(b.is_severed(&child));
        assert!(b.restore_sturdy_ref_privileged(&revoked).unwrap().is_none());
        assert!(b.restore_sturdy_ref_privileged(&live).unwrap().is_some());
        assert_eq!(b.take_inbox_pending("sink", "inbox").unwrap(), vec![b"allowed".to_vec()]);
        b.sever(&callback, "stop all callbacks").unwrap();
        assert!(b.restore_sturdy_ref_privileged(&live).unwrap().is_none());
        assert!(!b.is_severed(&other));
    }

    #[test]
    fn take_inbox_pending_gathers_across_tokens_sharing_an_inbox() {
        let b = fresh();
        let parent = grant(&b, None);
        // One inbox: provider "sink", object "inbox-1". Two sources save the
        // same cap -> two tokens, same (provider, object_id).
        let t_out = b
            .mint_sturdy_ref("sink", "trigger.v1", Some("inbox-1"), "sink", Some(&parent))
            .unwrap();
        let t_mem = b
            .mint_sturdy_ref("sink", "trigger.v1", Some("inbox-1"), "sink", Some(&parent))
            .unwrap();
        // A different inbox on the same sink (object "inbox-2").
        let t_other = b
            .mint_sturdy_ref("sink", "trigger.v1", Some("inbox-2"), "sink", Some(&parent))
            .unwrap();
        b.record_saved_cap("outline", &t_out, "debounce", Some(1000), "").unwrap();
        b.record_saved_cap("memos", &t_mem, "debounce", Some(1000), "").unwrap();
        b.record_saved_cap("outline", &t_other, "debounce", Some(1000), "").unwrap();

        // inbox_for_token resolves the (provider, object_id).
        assert_eq!(
            b.inbox_for_token(&t_out).unwrap(),
            Some(("sink".to_string(), "inbox-1".to_string()))
        );

        // Both sources fire inbox-1; the other inbox has its own pending.
        b.set_saved_cap_pending("outline", &t_out, b"out-poke").unwrap();
        b.set_saved_cap_pending("memos", &t_mem, b"mem-poke").unwrap();
        b.set_saved_cap_pending("outline", &t_other, b"other").unwrap();

        // Draining inbox-1 sweeps BOTH its tokens (ordered by created_at),
        // leaves inbox-2 alone.
        let batch = b.take_inbox_pending("sink", "inbox-1").unwrap();
        assert_eq!(batch, vec![b"out-poke".to_vec(), b"mem-poke".to_vec()]);
        // A second drain finds nothing (the other token's later drain no-ops).
        assert!(b.take_inbox_pending("sink", "inbox-1").unwrap().is_empty());
        // inbox-2 untouched.
        assert_eq!(b.take_inbox_pending("sink", "inbox-2").unwrap(), vec![b"other".to_vec()]);
    }

    #[test]
    fn route_fire_applies_each_wakeup_policy() {
        let b = fresh();
        let p = b"cursor";

        // immediate -> deliver synchronously every fire.
        b.record_saved_cap("h", "imm", "immediate", None, "").unwrap();
        assert_eq!(b.route_saved_cap_fire("h", "imm", p, 1000).unwrap(), FireAction::DeliverNow);
        assert_eq!(b.route_saved_cap_fire("h", "imm", p, 1100).unwrap(), FireAction::DeliverNow);

        // piggyback -> never wake; just coalesce.
        b.record_saved_cap("h", "pig", "piggyback", None, "").unwrap();
        assert_eq!(b.route_saved_cap_fire("h", "pig", p, 1000).unwrap(), FireAction::Hold);

        // debounce -> first fire of a burst schedules a one-shot drain;
        // subsequent fires coalesce (Hold); after a drain, the next burst
        // schedules again.
        b.record_saved_cap("h", "deb", "debounce", Some(300_000), "").unwrap();
        assert_eq!(
            b.route_saved_cap_fire("h", "deb", p, 1_000).unwrap(),
            FireAction::Defer { fire_at: 301_000, repeat_ms: None }
        );
        assert_eq!(b.route_saved_cap_fire("h", "deb", p, 1_500).unwrap(), FireAction::Hold);
        // a drain clears pending...
        assert_eq!(b.take_saved_cap_pending("h", "deb").unwrap().as_deref(), Some(&p[..]));
        // ...so the next fire opens a new window.
        assert_eq!(
            b.route_saved_cap_fire("h", "deb", p, 5_000).unwrap(),
            FireAction::Defer { fire_at: 305_000, repeat_ms: None }
        );

        // digest -> like debounce but periodic (repeat_ms set).
        b.record_saved_cap("h", "dig", "digest", Some(86_400_000), "").unwrap();
        assert_eq!(
            b.route_saved_cap_fire("h", "dig", p, 0).unwrap(),
            FireAction::Defer { fire_at: 86_400_000, repeat_ms: Some(86_400_000) }
        );

        // unregistered (holder, token).
        assert_eq!(b.route_saved_cap_fire("h", "nope", p, 0).unwrap(), FireAction::Unknown);
    }

    #[test]
    fn privileged_restore_skips_owner_check_but_honors_sever() {
        let b = fresh();
        let parent = grant(&b, None);
        let token =
            b.mint_sturdy_ref("prov", "trigger.v1", Some("blob"), "alice", Some(&parent)).unwrap();
        // The platform fire path restores without being the owner.
        let row = b
            .restore_sturdy_ref_privileged(&token)
            .unwrap()
            .expect("privileged restore ignores requesting subject");
        assert_eq!(row.provider_id, "prov");
        assert_eq!(row.object_id.as_deref(), Some("blob"));
        // The grain-facing restore still rejects the same non-owner.
        assert!(b.restore_sturdy_ref(&token, "platform").unwrap().is_none());
        // ...but severing the parent stops even the privileged path.
        b.sever(&parent, "test").unwrap();
        assert!(b.restore_sturdy_ref_privileged(&token).unwrap().is_none());
    }

    #[test]
    fn privileged_restore_unknown_token_returns_none() {
        let b = fresh();
        assert!(b.restore_sturdy_ref_privileged("nope").unwrap().is_none());
    }

    #[test]
    fn scheduled_trigger_due_and_next() {
        let b = fresh();
        let early =
            b.schedule_trigger("tok-a", Some(b"p"), None, 100, None, "alice", None).unwrap();
        b.schedule_trigger("tok-b", None, Some("chat"), 300, Some(60), "alice", None).unwrap();
        // next is the earliest fire_at.
        assert_eq!(b.next_scheduled_trigger_at().unwrap(), Some(100));
        // Only the early one is due at t=200.
        let due = b.due_scheduled_triggers(200).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, early);
        assert_eq!(due[0].payload.as_deref(), Some(b"p".as_slice()));
        // Both due at t=300.
        assert_eq!(b.due_scheduled_triggers(300).unwrap().len(), 2);
    }

    #[test]
    fn scheduled_trigger_rearm_and_delete() {
        let b = fresh();
        let id = b.schedule_trigger("tok", None, None, 100, Some(50), "alice", None).unwrap();
        b.rearm_scheduled_trigger(&id, 150).unwrap();
        assert_eq!(b.next_scheduled_trigger_at().unwrap(), Some(150));
        let row = &b.due_scheduled_triggers(200).unwrap()[0];
        assert!(row.last_fired_at.is_some());
        // cancel scoped to a different owner is a no-op...
        b.delete_scheduled_trigger(&id, Some("mallory")).unwrap();
        assert_eq!(b.due_scheduled_triggers(200).unwrap().len(), 1);
        // ...the real owner can delete.
        b.delete_scheduled_trigger(&id, Some("alice")).unwrap();
        assert!(b.next_scheduled_trigger_at().unwrap().is_none());
    }

    #[test]
    fn scheduled_trigger_carries_method_and_lists_by_owner() {
        let b = fresh();
        b.schedule_trigger("tok", Some(b"p"), Some("appendBlip"), 100, None, "alice", None)
            .unwrap();
        b.schedule_trigger("tok2", None, None, 200, None, "bob", None).unwrap();
        let mine = b.list_scheduled_triggers_for_owner("alice").unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].method.as_deref(), Some("appendBlip"));
        // A legacy-shaped (NULL method) row round-trips as None.
        let bobs = b.list_scheduled_triggers_for_owner("bob").unwrap();
        assert_eq!(bobs.len(), 1);
        assert_eq!(bobs[0].method, None);
    }

    #[test]
    fn interface_claims_are_per_grain_assertions() {
        let b = fresh();
        // u64 type ids round-trip through the i64 column (incl. high bit).
        let big_id = 0x_8000_0000_0000_0001_u64;
        b.record_interface_claim("g-wave", "wave.v1", big_id, &[1, 2, 3]).unwrap();
        b.record_interface_claim("g-grist", "grist.v1", 42, &[9]).unwrap();
        assert!(b.grain_claims_interface("g-wave", "wave.v1").unwrap());
        assert!(!b.grain_claims_interface("g-grist", "wave.v1").unwrap());
        assert!(!b.grain_claims_interface("", "wave.v1").unwrap());

        // The steal-guard is GONE: two grains claiming one name is the
        // normal case (restorable.v1), not an error. Each claim stands.
        b.record_interface_claim("g-two", "wave.v1", big_id, &[7]).unwrap();
        assert!(b.grain_claims_interface("g-wave", "wave.v1").unwrap());
        assert!(b.grain_claims_interface("g-two", "wave.v1").unwrap());

        // Re-claiming upserts (schema evolution on redeploy).
        b.record_interface_claim("g-wave", "wave.v1", big_id, &[8]).unwrap();
        let rows = b.list_interface_claims().unwrap();
        assert_eq!(rows.iter().filter(|r| r.0 == "wave.v1").count(), 2);
        assert!(rows.iter().any(|r| r.0 == "wave.v1" && r.2 == vec![8]));

        // Empty-schema claims (wire-known interfaces) record the fact
        // but don't rehydrate.
        b.record_interface_claim("g-wave", "restorable.v1", 7, &[]).unwrap();
        assert!(b.grain_claims_interface("g-wave", "restorable.v1").unwrap());
        assert!(!b.list_interface_claims().unwrap().iter().any(|r| r.0 == "restorable.v1"));

        // id → name resolution for membrane attribution.
        assert_eq!(b.claim_name_for_interface_id(big_id).unwrap().as_deref(), Some("wave.v1"));
        assert_eq!(b.claim_name_for_interface_id(555).unwrap(), None);

        // Retract ends the fact; idempotent.
        b.retract_interface_claim("g-two", "wave.v1").unwrap();
        b.retract_interface_claim("g-two", "wave.v1").unwrap();
        assert!(!b.grain_claims_interface("g-two", "wave.v1").unwrap());
        assert!(b.grain_claims_interface("g-wave", "wave.v1").unwrap(), "others' claims survive");
    }

    #[test]
    fn severed_attenuated_child_is_not_resurrected() {
        let b = fresh();
        let parent = b
            .grant_capability(&GrantParams {
                subject_id: "chat".into(),
                object_id: "llm".into(),
                rights: vec!["complete".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let rights = vec!["complete".to_string()];
        let child = b
            .find_or_create_attenuated_child(&parent, "bob [agent]", &rights, "chat", "llm", None)
            .unwrap();
        // Same shape dedupes to the same live row.
        assert_eq!(
            b.find_or_create_attenuated_child(&parent, "bob [agent]", &rights, "chat", "llm", None)
                .unwrap(),
            child
        );
        // Severed means severed: the same key returns the REVOKED row
        // (the caretaker's sever check then refuses), never a fresh
        // live sibling that would undo the revocation.
        b.sever(&child, "test").unwrap();
        assert_eq!(
            b.find_or_create_attenuated_child(&parent, "bob [agent]", &rights, "chat", "llm", None)
                .unwrap(),
            child
        );
        // A DIFFERENT tag is a new lane — that one still mints live.
        let other = b
            .find_or_create_attenuated_child(&parent, "carol [agent]", &rights, "chat", "llm", None)
            .unwrap();
        assert_ne!(other, child);
    }

    #[test]
    fn principal_profile_round_trips_and_caps_size() {
        let b = fresh();
        // Absent row = empty fields, same fact.
        assert_eq!(b.principal_profile("agent-1").unwrap(), (String::new(), String::new()));
        // Owner sets persona; agent sets notes; neither clobbers the other.
        b.set_principal_persona("agent-1", "You are a pirate.").unwrap();
        b.set_principal_notes("agent-1", "Humor setting: 75%").unwrap();
        assert_eq!(
            b.principal_profile("agent-1").unwrap(),
            ("You are a pirate.".to_string(), "Humor setting: 75%".to_string())
        );
        b.set_principal_persona("agent-1", "You are a ninja.").unwrap();
        assert_eq!(
            b.principal_profile("agent-1").unwrap(),
            ("You are a ninja.".to_string(), "Humor setting: 75%".to_string())
        );
        // The row holds pinned bits, not a memory store.
        let big = "x".repeat(Broker::PROFILE_FIELD_MAX + 1);
        assert!(b.set_principal_notes("agent-1", &big).is_err());
        assert!(b.set_principal_persona("agent-1", &big).is_err());
    }

    #[test]
    fn slot_claims_are_per_grain_needs_assertions() {
        let b = fresh();
        let typed = SlotClaim {
            name: "llm".into(),
            interface: "llm.chat.v1".into(),
            rights: vec!["complete".into()],
            many: false,
            doc: "the model".into(),
        };
        let untyped = SlotClaim {
            name: "tools".into(),
            interface: String::new(),
            rights: Vec::new(),
            many: true,
            doc: "anything callable".into(),
        };
        b.record_slot_claim("g-cs", &typed).unwrap();
        b.record_slot_claim("g-cs", &untyped).unwrap();
        b.record_slot_claim("g-other", &typed).unwrap();

        // Per-grain listing, name-ordered, full round-trip.
        let claims = b.list_slot_claims("g-cs").unwrap();
        assert_eq!(
            claims.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["llm", "tools"]
        );
        let llm = &claims[0];
        assert_eq!(llm.interface, "llm.chat.v1");
        assert_eq!(llm.rights, vec!["complete".to_string()]);
        assert!(!llm.many);
        let tools = &claims[1];
        assert!(tools.interface.is_empty(), "untyped slot round-trips");
        assert!(tools.many);

        // Re-declaring upserts (a plugin host reshaping a slot).
        let mut wider = typed.clone();
        wider.many = true;
        b.record_slot_claim("g-cs", &wider).unwrap();
        let claims = b.list_slot_claims("g-cs").unwrap();
        assert_eq!(claims.len(), 2);
        assert!(claims.iter().find(|c| c.name == "llm").unwrap().many);

        // Retract ends the claim; idempotent; others unaffected.
        b.retract_slot_claim("g-cs", "llm").unwrap();
        b.retract_slot_claim("g-cs", "llm").unwrap();
        assert_eq!(b.list_slot_claims("g-cs").unwrap().len(), 1);
        assert_eq!(b.list_slot_claims("g-other").unwrap().len(), 1);
    }

    #[test]
    fn audit_writes_row() {
        let b = fresh();
        b.audit(&AuditInput {
            caretaker_id: "c".into(),
            subject_id: "s".into(),
            session_id: Some("sess".into()),
            interface: Some("llm.chat.v1".into()),
            operation: "chat".into(),
            status: AuditStatus::Ok,
            error: None,
        })
        .unwrap();
        // audit() buffers; the durable row appears after a flush.
        let count_before: i64 = b
            .db()
            .with(|c| c.query_row("SELECT COUNT(*) FROM audit_events", [], |r| r.get(0)).unwrap());
        assert_eq!(count_before, 0, "audit should buffer, not write through");
        assert_eq!(b.flush_audit().unwrap(), 1);
        let count: i64 = b
            .db()
            .with(|c| c.query_row("SELECT COUNT(*) FROM audit_events", [], |r| r.get(0)).unwrap());
        assert_eq!(count, 1);
        // Flushing again is a no-op.
        assert_eq!(b.flush_audit().unwrap(), 0);
    }

    #[test]
    fn two_phase_invoked_then_completion_are_distinct_durable_rows() {
        // The caretaker records `invoked` before the forward and `ok`/`error`
        // after (docs/audit.md). They differ only by status, so they land as
        // two coalesce keys — two durable rows — which is what lets an
        // in-flight or crashed call show up as an `invoked` with no matching
        // completion.
        let b = fresh();
        let mk = |status| AuditInput {
            caretaker_id: "c".into(),
            subject_id: "s".into(),
            session_id: None,
            interface: Some("llm.chat.v1".into()),
            operation: "llm.chat.v1#0".into(),
            status,
            error: None,
        };
        b.audit(&mk(AuditStatus::Invoked)).unwrap();
        b.audit(&mk(AuditStatus::Ok)).unwrap();
        b.flush_audit().unwrap();
        let statuses: Vec<String> = b.db().with(|c| {
            let mut s = c.prepare("SELECT status FROM audit_events ORDER BY status").unwrap();
            s.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        });
        assert_eq!(statuses, vec!["invoked".to_string(), "ok".to_string()]);
    }

    #[test]
    fn prune_removes_old_audit_rows() {
        let b = fresh();
        b.audit(&AuditInput {
            caretaker_id: "c".into(),
            subject_id: "s".into(),
            session_id: None,
            interface: None,
            operation: "op".into(),
            status: AuditStatus::Ok,
            error: None,
        })
        .unwrap();
        b.flush_audit().unwrap();
        let ts: i64 =
            b.db().with(|c| c.query_row("SELECT ts FROM audit_events", [], |r| r.get(0)).unwrap());
        assert_eq!(b.prune_audit_older_than(ts).unwrap(), 0, "cutoff is exclusive");
        assert_eq!(b.prune_audit_older_than(ts + 1).unwrap(), 1);
        let count: i64 = b
            .db()
            .with(|c| c.query_row("SELECT COUNT(*) FROM audit_events", [], |r| r.get(0)).unwrap());
        assert_eq!(count, 0);
    }

    fn audit_rows_and_total(b: &Broker) -> (i64, i64) {
        b.db().with(|c| {
            c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(event_count), 0) FROM audit_events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        })
    }

    fn ev(op: &str) -> AuditInput {
        AuditInput {
            caretaker_id: "c".into(),
            subject_id: "s".into(),
            session_id: None,
            interface: None,
            operation: op.into(),
            status: AuditStatus::Ok,
            error: None,
        }
    }

    #[test]
    fn flush_coalesces_identical_events_within_a_batch() {
        let b = fresh();
        for _ in 0..5 {
            b.audit(&ev("op")).unwrap();
        }
        assert_eq!(b.flush_audit().unwrap(), 5, "five events drained");
        let (rows, total) = audit_rows_and_total(&b);
        assert_eq!(rows, 1, "collapsed to one row");
        assert_eq!(total, 5, "event_count preserves the call total");
    }

    #[test]
    fn flush_keeps_distinct_keys_separate() {
        let b = fresh();
        b.audit(&ev("op1")).unwrap();
        b.audit(&ev("op2")).unwrap();
        let mut err = ev("op1");
        err.status = AuditStatus::Error;
        err.error = Some("boom".into());
        b.audit(&err).unwrap();
        b.flush_audit().unwrap();
        let (rows, total) = audit_rows_and_total(&b);
        assert_eq!(rows, 3, "op1/ok, op2/ok and op1/error are distinct keys");
        assert_eq!(total, 3);
    }

    #[test]
    fn flush_merges_into_recent_row_across_flushes() {
        let b = fresh();
        b.audit(&ev("op")).unwrap();
        b.flush_audit().unwrap();
        b.audit(&ev("op")).unwrap();
        b.flush_audit().unwrap();
        let (rows, total) = audit_rows_and_total(&b);
        assert_eq!(rows, 1, "second flush merges into the recent row");
        assert_eq!(total, 2);
    }

    thread_local! {
        static TEST_CLOCK: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    }
    fn test_clock() -> i64 {
        TEST_CLOCK.with(|c| c.get())
    }

    #[test]
    fn flush_starts_new_row_past_coalesce_window() {
        let b = Broker::new_with_clock(Db::memory().unwrap(), test_clock).unwrap();
        TEST_CLOCK.with(|c| c.set(1_000));
        b.audit(&ev("op")).unwrap();
        b.flush_audit().unwrap();
        // Same key, but this event starts past the window from the first.
        TEST_CLOCK.with(|c| c.set(1_000 + AUDIT_COALESCE_WINDOW_MS + 1));
        b.audit(&ev("op")).unwrap();
        b.flush_audit().unwrap();
        let (rows, total) = audit_rows_and_total(&b);
        assert_eq!(rows, 2, "beyond the window a fresh row starts");
        assert_eq!(total, 2);
    }

    // --- privileged isolation -----------------------------------------

    #[test]
    fn privileged_default_is_none() {
        // No grant → no privileged tier → the package runs under gVisor.
        let b = fresh();
        assert_eq!(b.privileged_tier_for_digest(Some("sha256:abc")).unwrap(), None);
        // A caller with no digest at all also gets None (fail safe).
        assert_eq!(b.privileged_tier_for_digest(None).unwrap(), None);
    }

    #[test]
    fn privileged_grant_then_query() {
        let b = fresh();
        b.grant_privileged_isolation("sha256:abc", "bwrap", "first-party perf", "admin1").unwrap();
        assert_eq!(
            b.privileged_tier_for_digest(Some("sha256:abc")).unwrap().as_deref(),
            Some("bwrap")
        );
        // A different digest is unaffected — grants are per content digest.
        assert_eq!(b.privileged_tier_for_digest(Some("sha256:other")).unwrap(), None);
    }

    // --- private egress --------------------------------------------------

    #[test]
    fn private_egress_default_is_empty() {
        // No grant → the proxy sees no private hosts → LAN stays shut.
        let b = fresh();
        assert!(b.private_egress_for_instance("inst-1").unwrap().is_empty());
    }

    #[test]
    fn private_egress_grant_query_revoke() {
        let b = fresh();
        b.grant_private_egress("inst-1", "192.168.1.10", "rusty's HA box", "admin1").unwrap();
        b.grant_private_egress("inst-1", "192.168.1.11", "the NAS", "admin1").unwrap();
        b.grant_private_egress("inst-2", "10.0.0.5", "other grain", "admin1").unwrap();
        assert_eq!(
            b.private_egress_for_instance("inst-1").unwrap(),
            vec!["192.168.1.10".to_string(), "192.168.1.11".to_string()]
        );
        // Grants are per instance — inst-2's host never leaks to inst-1.
        assert_eq!(b.private_egress_for_instance("inst-2").unwrap(), vec!["10.0.0.5".to_string()]);

        // Revoke one host; the other survives.
        assert_eq!(b.revoke_private_egress("inst-1", Some("192.168.1.10"), "admin1").unwrap(), 1);
        assert_eq!(
            b.private_egress_for_instance("inst-1").unwrap(),
            vec!["192.168.1.11".to_string()]
        );
        // Revoke-all sweeps the rest; revoking again is a no-op.
        assert_eq!(b.revoke_private_egress("inst-1", None, "admin1").unwrap(), 1);
        assert!(b.private_egress_for_instance("inst-1").unwrap().is_empty());
        assert_eq!(b.revoke_private_egress("inst-1", None, "admin1").unwrap(), 0);
        // The dashboard listing shows only live grants.
        let live = b.list_private_egress().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].1, "inst-2");
        assert_eq!(live[0].2, "10.0.0.5");
    }

    /// Blocked hosts for an instance, as the old single-purpose query
    /// returned them — states filtered down to the blocked set.
    fn blocked_hosts(b: &Broker, instance_id: &str) -> Vec<String> {
        b.egress_states_for_instance(instance_id)
            .unwrap()
            .into_iter()
            .filter(|s| s.blocked)
            .map(|s| s.host)
            .collect()
    }

    #[test]
    fn egress_domain_ledger_records_and_counts() {
        let b = fresh();
        let auto = EgressContact::Allowed { via: "auto" };
        // First contact creates the row (noteworthy), repeat doesn't.
        assert!(b.record_egress_contact("inst-1", "api.openai.com", auto).unwrap());
        assert!(!b.record_egress_contact("inst-1", "API.OpenAI.com.", auto).unwrap()); // same row after normalization
        b.record_egress_contact("inst-1", "evil.example", EgressContact::Denied).unwrap();
        b.record_egress_contact("inst-2", "api.openai.com", auto).unwrap();

        let rows = b.list_egress_domains().unwrap();
        assert_eq!(rows.len(), 3);
        let openai =
            rows.iter().find(|r| r.instance_id == "inst-1" && r.host == "api.openai.com").unwrap();
        assert_eq!(openai.ok_count, 2);
        assert_eq!(openai.denied_count, 0);
        assert!(openai.blocked_at.is_none());
        // Auto mode's allowed contact stamped its own approval…
        assert_eq!(openai.approved_by.as_deref(), Some("auto"));
        assert!(openai.approved_at.is_some());
        let evil =
            rows.iter().find(|r| r.instance_id == "inst-1" && r.host == "evil.example").unwrap();
        assert_eq!(evil.ok_count, 0);
        assert_eq!(evil.denied_count, 1);
        // …while a policy-denied host is neither approved nor pending
        // (it must never prompt anyone).
        assert!(evil.approved_at.is_none());
        assert!(evil.pending_at.is_none());
    }

    #[test]
    fn egress_domain_block_unblock() {
        let b = fresh();
        b.record_egress_contact(
            "inst-1",
            "tracker.example",
            EgressContact::Allowed { via: "auto" },
        )
        .unwrap();
        assert!(blocked_hosts(&b, "inst-1").is_empty());

        // Block a contacted host; history survives, the proxy sees it.
        b.block_egress_domain("inst-1", "tracker.example", "admin1").unwrap();
        assert_eq!(blocked_hosts(&b, "inst-1"), vec!["tracker.example".to_string()]);
        // Blocks are per instance.
        assert!(blocked_hosts(&b, "inst-2").is_empty());

        // Pre-emptive block: never contacted, row created with zero counts.
        b.block_egress_domain("inst-1", "*.ads.example", "admin1").unwrap();
        let rows = b.list_egress_domains().unwrap();
        let pre = rows.iter().find(|r| r.host == "*.ads.example").unwrap();
        assert_eq!((pre.ok_count, pre.denied_count), (0, 0));
        assert!(pre.blocked_at.is_some());

        // Unblock keeps the contact history; unblocking again is a no-op.
        assert_eq!(b.unblock_egress_domain("inst-1", "tracker.example", "admin1").unwrap(), 1);
        assert_eq!(b.unblock_egress_domain("inst-1", "tracker.example", "admin1").unwrap(), 0);
        assert_eq!(blocked_hosts(&b, "inst-1"), vec!["*.ads.example".to_string()]);
        let kept = b
            .list_egress_domains()
            .unwrap()
            .into_iter()
            .find(|r| r.host == "tracker.example")
            .unwrap();
        assert_eq!(kept.ok_count, 1);
        assert!(kept.blocked_at.is_none());
    }

    #[test]
    fn egress_mode_defaults_auto_and_flips() {
        let b = fresh();
        assert_eq!(b.egress_mode("inst-1").unwrap(), "auto");
        b.set_egress_mode("inst-1", "prompt", "owner1").unwrap();
        assert_eq!(b.egress_mode("inst-1").unwrap(), "prompt");
        b.set_egress_mode("inst-1", "all", "owner1").unwrap();
        assert_eq!(b.egress_mode("inst-1").unwrap(), "all");
        b.set_egress_mode("inst-1", "auto", "owner1").unwrap();
        assert_eq!(b.egress_mode("inst-1").unwrap(), "auto");
        assert!(b.set_egress_mode("inst-1", "yolo", "owner1").is_err());
    }

    #[test]
    fn egress_prompt_pending_approve_lifecycle() {
        let b = fresh();
        b.set_egress_mode("inst-1", "prompt", "owner1").unwrap();

        // First pending contact parks the row and is noteworthy (poke
        // the owner); retries are quiet.
        assert!(b.record_egress_contact("inst-1", "api.example", EgressContact::Pending).unwrap());
        assert!(!b.record_egress_contact("inst-1", "api.example", EgressContact::Pending).unwrap());
        let pending = b.list_pending_egress().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!((pending[0].0.as_str(), pending[0].1.as_str()), ("inst-1", "api.example"));

        // Owner approves: pending clears, the proxy will let it through,
        // and the approval records who said yes.
        b.approve_egress_domain("inst-1", "api.example", "owner1").unwrap();
        assert!(b.list_pending_egress().unwrap().is_empty());
        let states = b.egress_states_for_instance("inst-1").unwrap();
        assert!(states.iter().any(|s| s.host == "api.example" && s.approved && !s.blocked));
        let row =
            b.list_egress_domains().unwrap().into_iter().find(|r| r.host == "api.example").unwrap();
        assert_eq!(row.approved_by.as_deref(), Some("owner1"));
        assert!(row.pending_at.is_none());

        // A later Allowed contact must not overwrite the human approval.
        b.record_egress_contact("inst-1", "api.example", EgressContact::Allowed { via: "auto" })
            .unwrap();
        let row =
            b.list_egress_domains().unwrap().into_iter().find(|r| r.host == "api.example").unwrap();
        assert_eq!(row.approved_by.as_deref(), Some("owner1"));

        // Deny path: blocking a pending host answers the prompt.
        b.record_egress_contact("inst-1", "evil.example", EgressContact::Pending).unwrap();
        assert_eq!(b.list_pending_egress().unwrap().len(), 1);
        b.block_egress_domain("inst-1", "evil.example", "owner1").unwrap();
        assert!(b.list_pending_egress().unwrap().is_empty());

        // Flipping the instance back to auto retires stale prompts.
        b.record_egress_contact("inst-1", "later.example", EgressContact::Pending).unwrap();
        assert_eq!(b.list_pending_egress().unwrap().len(), 1);
        b.set_egress_mode("inst-1", "auto", "owner1").unwrap();
        assert!(b.list_pending_egress().unwrap().is_empty());
    }

    // --- state templates ------------------------------------------------

    #[test]
    fn privileged_revoke_falls_back_to_gvisor() {
        let b = fresh();
        b.grant_privileged_isolation("sha256:abc", "compose", "needs podman", "admin1").unwrap();
        assert_eq!(
            b.privileged_tier_for_digest(Some("sha256:abc")).unwrap().as_deref(),
            Some("compose")
        );
        let n = b.revoke_privileged_isolation("sha256:abc", "admin1").unwrap();
        assert_eq!(n, 1);
        // Back to the default.
        assert_eq!(b.privileged_tier_for_digest(Some("sha256:abc")).unwrap(), None);
        // Revoking again is a no-op.
        assert_eq!(b.revoke_privileged_isolation("sha256:abc", "admin1").unwrap(), 0);
    }

    #[test]
    fn content_digest_round_trips() {
        let b = fresh();
        b.db.with(|c| -> Result<()> {
            c.execute(
                "INSERT INTO app_packages
                       (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                     VALUES ('pkg1','u','r','c','{}',0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(b.content_digest_for_package("pkg1").unwrap(), None);
        b.set_package_content_digest("pkg1", "sha256:abc").unwrap();
        assert_eq!(b.content_digest_for_package("pkg1").unwrap().as_deref(), Some("sha256:abc"));
    }

    fn seed_pkg(b: &Broker, id: &str) {
        b.db.with(|c| {
            c.execute(
                "INSERT INTO app_packages
                       (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                     VALUES (?1,'u','r','c','{}',0)",
                params![id],
            )
        })
        .unwrap();
    }

    #[test]
    fn launch_policy_defaults_published_and_toggles() {
        let b = fresh();
        seed_pkg(&b, "pkg1");
        assert_eq!(b.launch_policy("pkg1").unwrap(), "published");
        // Unknown package reads as published (fail-open default).
        assert_eq!(b.launch_policy("nope").unwrap(), "published");
        b.set_launch_policy("pkg1", "restricted").unwrap();
        assert_eq!(b.launch_policy("pkg1").unwrap(), "restricted");
        assert!(b.set_launch_policy("pkg1", "bogus").is_err());
        assert!(b.set_launch_policy("nope", "restricted").is_err());
    }

    #[test]
    fn launch_grant_round_trips_and_is_idempotent() {
        let b = fresh();
        seed_pkg(&b, "pkg1");
        let root = grant(&b, None); // stand-in for the user's root cap
        assert!(!b.may_launch("alice", "pkg1").unwrap());
        let g1 = b.grant_launch("alice", "pkg1", &root).unwrap();
        assert!(b.may_launch("alice", "pkg1").unwrap());
        // Idempotent — a second grant reuses the live row.
        let g2 = b.grant_launch("alice", "pkg1", &root).unwrap();
        assert_eq!(g1, g2);
        // Scoped to (principal, package).
        assert!(!b.may_launch("bob", "pkg1").unwrap());
        assert!(!b.may_launch("alice", "pkg2").unwrap());
    }

    #[test]
    fn launch_grant_dies_with_direct_sever_and_root_suspend() {
        let b = fresh();
        seed_pkg(&b, "pkg1");
        let root = grant(&b, None);
        let g = b.grant_launch("alice", "pkg1", &root).unwrap();
        // Direct sever of the launch grant.
        b.sever(&g, "revoked").unwrap();
        assert!(!b.may_launch("alice", "pkg1").unwrap());

        // Severing the root (account suspended) revokes launch
        // transitively, since the grant is parented to it.
        let root2 = grant(&b, None);
        b.grant_launch("carol", "pkg1", &root2).unwrap();
        assert!(b.may_launch("carol", "pkg1").unwrap());
        b.sever(&root2, "suspended").unwrap();
        assert!(!b.may_launch("carol", "pkg1").unwrap());
    }
}
