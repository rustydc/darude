// SpawnImpl — platform-side server for the spawn.v1 cap.
//
// A grain holding this cap can call spawn(package_id, interface,
// params) to instantiate a previously-installed package. The new
// instance is owned by the calling grain in the broker (parent_id
// chains through the spawner's grant, so revoking the spawner
// cascades to every instance spawned through it).
//
// Implementation strategy: spawn does
//   1. validate package_id + that the package advertises the
//      requested interface,
//   2. install::create_instance to register a new app_instance row,
//   3. mint the ownership grant (subject=spawner → object=new
//      instance, parented to the spawner's authority cap) plus one
//      broker row per SpawnGrant — all BEFORE the child boots, so
//      its first handshake dials the slot grants and the readiness
//      replay delivers the stash grants (birth authority, not
//      post-launch fixup),
//   4. supervisor.start_instance to spawn the sandboxed subprocess,
//   5. wait for the provider to register the requested interface
//      (via the standard providers registry — same machinery the
//      handshake's eager resolve used to do), then run the
//      auto-offer replay synchronously so stash grants are in the
//      child's hands before spawn returns,
//   6. wrap in a GenericCaretaker via mint_caretaker and return.
//
// The returned cap is identical in shape to any other handshake-
// or restore-time cap — same audit, sever, save() machinery
// applies uniformly.

use anyhow::Context;
use capnp::capability::Promise;
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_broker::{Broker, Db, GrantParams};
use darude_wire::spawn_capnp::spawn;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};

/// How long to wait for a freshly-spawned grain to register its
/// provided interface in the providers registry. Spawn waits
/// synchronously because the caller's contract is "you get a cap
/// you can use immediately"; falling back to lazy-resolve would
/// surprise callers whose first method should just work.
const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(20);

pub struct SpawnImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    pub data_dir: PathBuf,
    /// The grain that holds this Spawn cap. New instances are
    /// owned by this id in the broker's capabilities table.
    pub spawner_instance_id: String,
    /// Broker cap row id for the spawner's Spawn grant. Becomes
    /// parent_id on every grant minted by spawn() calls, so
    /// revoking this cap severs all descendants transitively.
    pub authority_cap_id: String,
    /// What this cap may instantiate. Parsed from the grant's
    /// rights_json. An empty scope means "spawn nothing" — fail-safe,
    /// never fail-open.
    pub scope: SpawnScope,
    pub session_id: String,
}

/// A Spawn cap's package scope (docs/spawn-policy.md). Two
/// vocabularies compose:
///
/// - `packages` — explicit `spawn:<package_id>` rights entries:
///   these packages, statically, no further checks. The sibling-only
///   default grant is one explicit entry (the grain's own package).
/// - `star` — the `spawn:*` rights entry: the DERIVED universe,
///   whatever the grain's owning user may currently launch. Nothing
///   is enumerated or stored; `spawn()` evaluates the launch policy
///   live per call (see `spawn_authorized`), so the spawnable set
///   tracks the owner's shelf with no rows to drift.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnScope {
    pub star: bool,
    pub packages: Vec<String>,
}

impl SpawnScope {
    /// Parse a scope out of a grant's rights_json. Rights are a JSON
    /// array of opaque strings; spawn entries are `spawn:*` or
    /// `spawn:<package_id>`. Anything else is ignored. A malformed
    /// blob yields an empty scope (deny-all), never a panic.
    pub fn from_rights_json(rights_json: &str) -> Self {
        let Ok(rights) = serde_json::from_str::<Vec<String>>(rights_json) else {
            return Self::default();
        };
        Self::from_rights(rights.iter().map(|s| s.as_str()))
    }

    /// Parse from rights entries directly (manifest-declared rights
    /// on a spawn.v1 require use the same vocabulary).
    pub fn from_rights<'a>(rights: impl Iterator<Item = &'a str>) -> Self {
        let mut out = Self::default();
        for r in rights {
            match r.strip_prefix("spawn:") {
                Some("*") => out.star = true,
                Some(pkg) if !pkg.is_empty()
                    && !out.packages.iter().any(|p| p == pkg) => {
                        out.packages.push(pkg.to_string());
                    }
                _ => {}
            }
        }
        out
    }

    /// Back to rights entries for a broker grant.
    pub fn to_rights(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.star {
            out.push("spawn:*".to_string());
        }
        out.extend(self.packages.iter().map(|p| format!("spawn:{p}")));
        out
    }

    pub fn is_empty(&self) -> bool {
        !self.star && self.packages.is_empty()
    }

    /// Structural check only: is `pkg` within this scope's shape?
    /// (`star` structurally admits anything — the live owner-policy
    /// check is separate and per-call.)
    pub fn admits(&self, pkg: &str) -> bool {
        self.star || self.packages.iter().any(|p| p == pkg)
    }

    /// Set intersection, with `star` as "everything": used to clamp a
    /// child's manifest-declared scope to what its spawner may pass
    /// on. Delegation only narrows.
    pub fn intersect(&self, other: &SpawnScope) -> SpawnScope {
        let star = self.star && other.star;
        let mut packages: Vec<String> = self
            .packages
            .iter()
            .filter(|p| other.admits(p))
            .cloned()
            .collect();
        if self.star {
            for p in &other.packages {
                if !packages.iter().any(|q| q == p) {
                    packages.push(p.clone());
                }
            }
        }
        SpawnScope { star, packages }
    }
}

/// Apply a spawn()-caller's `spawnMask` to its own scope, producing
/// the bound the child's spawn caps are clamped to. Empty = inherit
/// the parent's scope; the literal single entry "none" = no spawn
/// authority; "*" or package ids narrow. An entry outside the
/// parent's scope is REFUSED, not clamped — you can't delegate what
/// you don't hold, and the caller should learn (the same posture as
/// SpawnGrant rights attenuation).
pub fn narrow_mask(parent: &SpawnScope, mask: &[String]) -> anyhow::Result<SpawnScope> {
    if mask.is_empty() {
        return Ok(parent.clone());
    }
    if mask.len() == 1 && mask[0] == "none" {
        return Ok(SpawnScope::default());
    }
    let mut out = SpawnScope::default();
    for m in mask {
        if m == "*" {
            if !parent.star {
                anyhow::bail!("spawnMask entry \"*\" exceeds the spawner's own scope");
            }
            out.star = true;
        } else if parent.admits(m) {
            if !out.packages.iter().any(|p| p == m) {
                out.packages.push(m.clone());
            }
        } else {
            anyhow::bail!("spawnMask entry {m:?} is outside the spawner's own scope");
        }
    }
    Ok(out)
}

/// The live parent of an instance in the app tree, or None for a
/// root (or a deleted / unknown instance — a tombstoned link must
/// not conduct authority, same rule as derived shell access).
fn instance_parent(db: &Db, instance_id: &str) -> Option<String> {
    db.with(|c| {
        c.query_row(
            "SELECT parent_id FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![instance_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    })
}

/// The user behind a grain subtree: walk `app_instances.parent_id`
/// upward from `instance_id` to the nearest instance some USER holds
/// a live ownership cap on — the same walk (and the same authorization
/// stance) as derived shell access in owners.rs. Spawned grains are
/// grain-held, so the spawner itself usually has no user owner; its
/// launched ancestor does. None = orphan subtree or suspended owner
/// (ownership caps chain under the user's root, so suspension severs
/// them) — the derived (`spawn:*`) scope then grants nothing.
pub fn resolve_subtree_owner(
    db: &Db,
    broker: &Broker,
    instance_id: &str,
) -> anyhow::Result<Option<crate::users::UserRow>> {
    let mut cur = instance_id.to_string();
    let mut hops = std::collections::HashSet::new();
    while hops.insert(cur.clone()) {
        let caps: Vec<(String, String)> = db.with(|c| -> anyhow::Result<Vec<(String, String)>> {
            let mut stmt = c.prepare(
                "SELECT id, subject_id FROM capabilities
                 WHERE object_id = ?1 AND logical = 'owner' AND revoked_at IS NULL
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt.query_map(rusqlite::params![cur], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for (cap_id, subject) in caps {
            // Transitive severs live only in the broker's in-memory
            // chain — revoked_at alone is not the truth.
            if broker.is_severed(&cap_id) {
                continue;
            }
            if let Some(user) = crate::users::get_user_by_id(db, &subject)? {
                return Ok(Some(user));
            }
        }
        match instance_parent(db, &cur) {
            Some(p) => cur = p,
            None => break,
        }
    }
    Ok(None)
}

/// May this Spawn cap instantiate `package_id`, right now? Explicit
/// entries pass on their own (they are the grant). The derived star
/// scope resolves the subtree's owning user and asks the launch
/// policy — `published` ⇒ any real user, `restricted` ⇒ launch-grant
/// holders, admins always — live, per call. Fail-closed on every
/// axis: no owner, no policy pass, no scope ⇒ refused.
pub fn spawn_authorized(
    db: &Db,
    broker: &Broker,
    scope: &SpawnScope,
    spawner_id: &str,
    package_id: &str,
    app_id: &str,
) -> anyhow::Result<()> {
    // An explicit entry may name either identity: the install-minted
    // package ROW id (the sibling-only default entry) or the
    // manifest-stable APP id (what a manifest-declared `spawn:<id>`
    // names — row ids are per-install uuids a manifest can't know).
    if scope
        .packages
        .iter()
        .any(|p| p == package_id || (!app_id.is_empty() && p == app_id))
    {
        return Ok(());
    }
    if scope.star {
        let Some(owner) = resolve_subtree_owner(db, broker, spawner_id)? else {
            anyhow::bail!(
                "cap has derived (spawn:*) scope but no live owning user was found \
                 above instance {spawner_id}"
            );
        };
        if crate::shelf::may_launch_package(broker, &owner, package_id) {
            return Ok(());
        }
        anyhow::bail!(
            "owner {:?} may not launch package {package_id} (launch policy)",
            owner.handle
        );
    }
    anyhow::bail!(
        "cap not authorized to spawn package {package_id} (explicit scope: {:?})",
        scope.packages
    )
}

/// Resolve a spawn() packageId reference to an installed package.
/// Accepts either a package ROW id (the install-minted uuid — what
/// the empty-packageId self-spawn resolves to) or a manifest APP id
/// (`id:` in the yaml — the stable name a caller or a manifest's
/// `spawn:<id>` scope entry can know statically). An app-id lookup
/// takes the newest install. Returns (row_id, manifest).
pub fn resolve_package_ref(
    db: &Db,
    package_ref: &str,
) -> anyhow::Result<(String, crate::manifest::Manifest)> {
    if let Ok(m) = crate::rpc::offer::read_manifest_for_package(db, package_ref) {
        return Ok((package_ref.to_string(), m));
    }
    let rows: Vec<(String, String)> = db.with(|c| -> anyhow::Result<Vec<(String, String)>> {
        let mut stmt = c.prepare(
            "SELECT id, manifest_json FROM app_packages ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for (row_id, manifest_json) in rows {
        let is_match = serde_json::from_str::<serde_json::Value>(&manifest_json)
            .ok()
            .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(|i| i == package_ref))
            .unwrap_or(false);
        if is_match {
            let m = crate::rpc::offer::read_manifest_for_package(db, &row_id)?;
            return Ok((row_id, m));
        }
    }
    anyhow::bail!("package {package_ref} not registered")
}

/// Is `package_id` blocked in the spawn ledger for `spawner_id` or
/// any of its live ancestors? A block placed on an agent covers
/// everything its subagents try — the subtree is the unit an owner
/// reasons about. Returns the instance carrying the block.
pub fn spawn_block_on_chain(
    db: &Db,
    broker: &Broker,
    spawner_id: &str,
    package_id: &str,
) -> anyhow::Result<Option<String>> {
    let mut cur = spawner_id.to_string();
    let mut hops = std::collections::HashSet::new();
    while hops.insert(cur.clone()) {
        if broker.spawn_package_blocked(&cur, package_id)? {
            return Ok(Some(cur));
        }
        match instance_parent(db, &cur) {
            Some(p) => cur = p,
            None => break,
        }
    }
    Ok(None)
}

fn env_limit(name: &str, default: i64) -> i64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Platform-side resource limits, checked before any instance row is
/// created. These are what make a permissive scope safe to hold: a
/// spawn cap must never be a fork-bomb license, whatever its package
/// scope says. All three are env-tunable knobs, enforced here — in
/// the platform — rather than advisory app-side counters.
///
/// - depth: the new child's ancestor-chain length may not exceed
///   DARUDE_SPAWN_MAX_DEPTH (default 8).
/// - subtree: the spawner's whole instance tree (from its top-level
///   root) may not hold more than DARUDE_SPAWN_MAX_SUBTREE live
///   instances (default 64).
/// - rate: one spawner may not create more than
///   DARUDE_SPAWN_RATE_PER_MIN children per minute (default 10;
///   counts every created row in the window, including since-deleted
///   ones, so create/delete spinning doesn't evade it).
pub fn enforce_spawn_limits(db: &Db, spawner_id: &str) -> anyhow::Result<()> {
    let tree: Vec<(String, Option<String>)> =
        db.with(|c| -> anyhow::Result<Vec<(String, Option<String>)>> {
            let mut stmt = c.prepare(
                "SELECT id, parent_id FROM app_instances WHERE deleted_at IS NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    let parent_of: std::collections::HashMap<&str, Option<&str>> =
        tree.iter().map(|(id, p)| (id.as_str(), p.as_deref())).collect();

    // Depth of the spawner (root = 0); the child would sit one deeper.
    let max_depth = env_limit("DARUDE_SPAWN_MAX_DEPTH", 8);
    let mut depth: i64 = 0;
    let mut root = spawner_id;
    let mut hops = std::collections::HashSet::new();
    while hops.insert(root) {
        match parent_of.get(root).copied().flatten() {
            Some(p) => {
                depth += 1;
                root = p;
            }
            None => break,
        }
    }
    if depth + 1 > max_depth {
        anyhow::bail!(
            "spawn depth limit: child would sit at depth {} (max {max_depth}; \
             DARUDE_SPAWN_MAX_DEPTH)",
            depth + 1
        );
    }

    // Live size of the whole tree this spawner belongs to.
    let max_subtree = env_limit("DARUDE_SPAWN_MAX_SUBTREE", 64);
    let mut children: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for (id, p) in &tree {
        if let Some(p) = p.as_deref() {
            children.entry(p).or_default().push(id.as_str());
        }
    }
    let mut count: i64 = 0;
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(n) = stack.pop() {
        if !seen.insert(n) {
            continue;
        }
        count += 1;
        if let Some(kids) = children.get(n) {
            stack.extend(kids.iter().copied());
        }
    }
    if count + 1 > max_subtree {
        anyhow::bail!(
            "spawn subtree limit: tree under {root} already holds {count} live instances \
             (max {max_subtree}; DARUDE_SPAWN_MAX_SUBTREE)"
        );
    }

    // Per-spawner rate.
    let max_rate = env_limit("DARUDE_SPAWN_RATE_PER_MIN", 10);
    let window_start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
        - 60_000;
    let recent: i64 = db.with(|c| -> anyhow::Result<i64> {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE parent_id = ?1 AND created_at > ?2",
            rusqlite::params![spawner_id, window_start],
            |r| r.get(0),
        )?)
    })?;
    if recent >= max_rate {
        anyhow::bail!(
            "spawn rate limit: {recent} spawns in the last minute \
             (max {max_rate}/min; DARUDE_SPAWN_RATE_PER_MIN)"
        );
    }
    Ok(())
}

/// One spawn-time delegation, extracted from the wire `SpawnGrant`.
/// `caretaker_id` is the broker row of the cap the spawner passed —
/// recovered from the hook itself, which is what makes a raw
/// (un-membraned) cap detectable and refusable.
pub struct GrantSpec {
    pub caretaker_id: String,
    pub slot: String,
    pub rights: Vec<String>,
    pub label: String,
}

/// Recover the broker cap row id from a capability the caller passed
/// in. A cap the spawner legitimately holds is a platform-minted
/// caretaker; when it crosses back into platformd, capnp-rpc resolves
/// it to the original exported hook, whose `darude_caretaker_id`
/// carries the row id. Follows the resolution chain defensively for
/// promise-wrapped hooks. None = not a membrane cap (refuse).
pub(crate) fn caretaker_row_id(hook: &dyn ClientHook) -> Option<String> {
    if let Some(id) = hook.darude_caretaker_id() {
        return Some(id);
    }
    let mut cur = hook.get_resolved();
    for _ in 0..8 {
        let Some(h) = cur else { break };
        if let Some(id) = h.darude_caretaker_id() {
            return Some(id);
        }
        cur = h.get_resolved();
    }
    None
}


/// Validate one spawn-time grant against the broker and the child
/// grain's manifest, then mint the child's broker row. Returns the
/// new row id.
///
/// Fail-closed on every axis: the cap must be a live caretaker the
/// SPAWNER's own subject holds; requested rights must be a subset of
/// the parent row's; a slot grant must name a declared `requires:`
/// whose interface the source instance actually provides and whose
/// declared rights the delegated subset still covers (otherwise the
/// child's handshake would silently skip the binding — better to
/// fail the spawn loudly than boot a half-provisioned child).
pub fn mint_spawn_grant(
    db: &Db,
    broker: &Broker,
    spawner_id: &str,
    child_id: &str,
    child_grain: &crate::manifest::GrainConfig,
    g: &GrantSpec,
) -> anyhow::Result<String> {
    let row = broker
        .get_capability(&g.caretaker_id)?
        .ok_or_else(|| anyhow::anyhow!("grant cap row {} not found", g.caretaker_id))?;
    if broker.is_severed(&row.id) {
        anyhow::bail!("grant cap {} is severed", row.id);
    }
    if row.subject_id != spawner_id {
        anyhow::bail!(
            "grant cap {} belongs to {}, not the spawner {spawner_id}",
            row.id,
            row.subject_id
        );
    }

    // Rights attenuation: empty = inherit the parent row's rights;
    // non-empty must be a subset (you can't delegate what you don't
    // hold — refused, not clamped, so the caller learns).
    let parent_rights: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
    let effective: Vec<String> = if g.rights.is_empty() {
        parent_rights.clone()
    } else {
        if let Some(extra) = g.rights.iter().find(|r| !parent_rights.iter().any(|p| p == *r)) {
            anyhow::bail!(
                "grant requests right {extra:?} the spawner's cap {} does not hold",
                row.id
            );
        }
        g.rights.clone()
    };

    // What the source grain exports (api + hooks) — needed to route
    // both shapes — and its declared api, the interface a stash
    // delivery vends.
    let (source_provides, source_api): (Vec<String>, Option<String>) =
        match crate::rpc::offer::read_manifest_for_instance(db, &row.object_id) {
            Ok(m) => {
                let sg = &m.grain;
                (sg.exports(), sg.api.clone())
            }
            Err(e) => anyhow::bail!("grant cap {}: source manifest: {e}", row.id),
        };

    let (logical, display_tag, offer_label, offer_interface) = if g.slot.is_empty() {
        // Stash delivery: a plain grant of the source's api, which the
        // child projects out of Self.held() (the persisted interface
        // pins exactly what was granted).
        let Some(api) = source_api else {
            anyhow::bail!(
                "grant cap {}: source {} declares no api to deliver",
                row.id,
                row.object_id
            );
        };
        let label = (!g.label.is_empty()).then(|| g.label.clone());
        (None, "powerbox:spawn".to_string(), label, Some(api))
    } else {
        // Slot delivery. Slots are code-declared at the child's first
        // registration (the manifest exit), so a spawn — which wires
        // BEFORE the child ever boots — cannot validate the slot name
        // against declarations. The row lands under the spawner's
        // asserted slot name and the child's registration binds it; a
        // mistyped name sits unbound (grains must survive an unbound
        // slot), and the grain-side pull refuses bindings whose rights
        // don't cover ITS declared minimum — enforcement lives with
        // the consumer, where the declaration lives.
        //
        // A manifest that still declares the slot (mounts, legacy)
        // keeps the strict pre-boot checks.
        let interface = match child_grain.requires.get(&g.slot) {
            Some(crate::manifest::Requirement::Interface { interface, rights: req_rights, .. }) => {
                if crate::rpc::is_platform_synth(interface) {
                    anyhow::bail!(
                        "slot {:?} is platform-synthesized ({interface}); it cannot be \
                         delegated through a SpawnGrant — the child's manifest gets its own",
                        g.slot
                    );
                }
                if !source_provides.iter().any(|i| i == interface) {
                    anyhow::bail!(
                        "grant cap {}: source {} does not provide {interface} for slot {:?}",
                        row.id,
                        row.object_id,
                        g.slot
                    );
                }
                if let Some(missing) =
                    req_rights.iter().find(|r| !effective.iter().any(|e| e == *r))
                {
                    anyhow::bail!(
                        "slot {:?} declares right {missing:?}, which the delegated cap lacks",
                        g.slot
                    );
                }
                interface.clone()
            }
            Some(_) => {
                anyhow::bail!("grant targets slot {:?}, which is not an interface require", g.slot)
            }
            // Code-declared slot: the delivered interface is the
            // source's api (the same rule as a stash delivery).
            None => source_api.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "grant cap {}: source {} declares no api to deliver into slot {:?}",
                    row.id,
                    row.object_id,
                    g.slot
                )
            })?,
        };
        if crate::rpc::is_platform_synth(&interface) {
            anyhow::bail!(
                "slot {:?} is platform-synthesized ({interface}); it cannot be \
                 delegated through a SpawnGrant — the child's manifest gets its own",
                g.slot
            );
        }
        (Some(g.slot.clone()), "spawn-grant".to_string(), None, Some(interface))
    };

    // The child's row: parented to the SPAWNER'S OWN cap row (not the
    // spawn authority), so the lattice records where the authority
    // actually came from — sever the parent's cap and the child's
    // access dies transitively; sever the child's row and only the
    // child loses it. The child's calls audit under this new row.
    let child_cap = broker.grant_capability(&GrantParams {
        subject_id: child_id.to_string(),
        object_id: row.object_id.clone(),
        rights: effective,
        parent_id: Some(row.id.clone()),
        logical,
        display_tag: Some(display_tag),
        offerer_username: None,
        offer_label,
        offer_interface,
    })?;
    Ok(child_cap)
}

impl spawn::Server for SpawnImpl {
    fn spawn(
        &mut self,
        params: spawn::SpawnParams,
        mut results: spawn::SpawnResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "spawn: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let mut package_id = pry!(pry!(p.get_package_id()).to_str()).to_string();
        let interface = pry!(pry!(p.get_interface()).to_str()).to_string();
        let init_params = pry!(p.get_params()).to_vec();
        let instance_name = pry!(pry!(p.get_name()).to_str()).to_string();
        let grain_hint = pry!(pry!(p.get_grain_id()).to_str()).to_string();
        let keep = p.get_keep();

        // Extract the spawn-time grants. The row-id recovery happens
        // here, while the params (and their cap table) are live; the
        // validation + minting runs in do_spawn against the broker.
        // A cap without a caretaker id is raw — refuse the whole
        // spawn (fail closed; the membrane's rule, applied here).
        let mut grants: Vec<GrantSpec> = Vec::new();
        {
            let list = pry!(p.get_grants());
            for g in list.iter() {
                // Any typed client works as a carrier for pulling the
                // raw hook out of the cap pointer.
                let carrier: spawn::Client = pry!(g.get_cap().get_as_capability());
                let hook = capnp::capability::FromClientHook::into_client_hook(carrier);
                let Some(caretaker_id) = caretaker_row_id(&*hook) else {
                    return Promise::err(capnp::Error::failed(
                        "spawn: grant cap is not a platform caretaker; only caps the \
                         spawner holds through the membrane can be delegated"
                            .into(),
                    ));
                };
                let mut rights = Vec::new();
                for r in pry!(g.get_rights()).iter() {
                    rights.push(pry!(pry!(r).to_str()).to_string());
                }
                grants.push(GrantSpec {
                    caretaker_id,
                    slot: pry!(pry!(g.get_slot()).to_str()).to_string(),
                    rights,
                    label: pry!(pry!(g.get_label()).to_str()).to_string(),
                });
            }
        }

        // The child's spawn-authority mask (see narrow_mask). Read
        // here while params are live; validated in do_spawn.
        let mut spawn_mask: Vec<String> = Vec::new();
        {
            let list = pry!(p.get_spawn_mask());
            for m in list.iter() {
                spawn_mask.push(pry!(pry!(m).to_str()).to_string());
            }
        }

        // Empty packageId = "my own package" — resolved from the
        // spawner's own instance row, so a grain can self-spawn
        // without learning its package id out-of-band. Authorization
        // (scope + live owner policy), ledger blocks, and resource
        // limits are all checked in do_spawn, package id in hand.
        if package_id.is_empty() {
            let own: Option<String> = self.db.with(|c| {
                c.query_row(
                    "SELECT package_id FROM app_instances WHERE id = ?1",
                    rusqlite::params![self.spawner_instance_id],
                    |r| r.get(0),
                )
                .ok()
            });
            match own {
                Some(p) => package_id = p,
                None => {
                    return Promise::err(capnp::Error::failed(
                        "spawn: empty packageId and the spawner's own instance row \
                         is gone"
                            .into(),
                    ));
                }
            }
        }

        let scope = self.scope.clone();
        let db = self.db.clone();
        let broker = self.broker.clone();
        let sessions = self.sessions.clone();
        let starter = self.starter.clone();
        let data_dir = self.data_dir.clone();
        let spawner_id = self.spawner_instance_id.clone();
        let authority_cap_id = self.authority_cap_id.clone();
        let session_id = self.session_id.clone();

        Promise::from_future(async move {
            do_spawn(
                db,
                broker,
                sessions,
                starter,
                data_dir,
                spawner_id,
                authority_cap_id,
                session_id,
                scope,
                package_id,
                interface,
                init_params,
                grants,
                instance_name,
                grain_hint,
                keep,
                spawn_mask,
                &mut results,
            )
            .await
            // `{e:#}` keeps the anyhow context chain so the caller sees
            // the root cause (e.g. "... is severed"), not just the
            // outermost "spawn grant (slot …)" wrapper.
            .map_err(|e| capnp::Error::failed(format!("spawn: {e:#}")))
        })
    }

    fn list(
        &mut self,
        _params: spawn::ListParams,
        mut results: spawn::ListResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "spawn.list: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        // Explicit entries verbatim; the star scope enumerates the
        // owner's live launchable universe — the same projection the
        // shelf's factory entries show the user (visible = !hidden ∧
        // launch policy), so agent and human see one catalog.
        let mut ids: Vec<String> = self.scope.packages.clone();
        if self.scope.star {
            let owner = resolve_subtree_owner(&self.db, &self.broker, &self.spawner_instance_id)
                .ok()
                .flatten();
            if let Some(owner) = owner {
                let all: Vec<String> = self.db.with(|c| {
                    let mut stmt = match c
                        .prepare("SELECT id FROM app_packages ORDER BY created_at ASC")
                    {
                        Ok(s) => s,
                        Err(_) => return Vec::new(),
                    };
                    stmt.query_map([], |r| r.get::<_, String>(0))
                        .map(|rows| rows.filter_map(|r| r.ok()).collect())
                        .unwrap_or_default()
                });
                for pkg in all {
                    if ids.iter().any(|p| p == &pkg) {
                        continue;
                    }
                    let Ok(m) = crate::rpc::offer::read_manifest_for_package(&self.db, &pkg)
                    else {
                        continue;
                    };
                    if m.hidden {
                        continue;
                    }
                    if crate::shelf::may_launch_package(&self.broker, &owner, &pkg) {
                        ids.push(pkg);
                    }
                }
            }
        }
        // The list is honest about what a spawn would allow: drop
        // packages a ledger block (here or on an ancestor) would
        // refuse anyway.
        ids.retain(|pkg| {
            !matches!(
                spawn_block_on_chain(&self.db, &self.broker, &self.spawner_instance_id, pkg),
                Ok(Some(_))
            )
        });

        struct Row {
            id: String,
            name: String,
            version: String,
            grains: Vec<(String, String)>,
        }
        let rows: Vec<Row> = ids
            .into_iter()
            .filter_map(|pkg| {
                let m = crate::rpc::offer::read_manifest_for_package(&self.db, &pkg).ok()?;
                let g = &m.grain;
                let grains = g
                    .api
                    .clone()
                    .map(|api| vec![(g.id.clone(), api)])
                    .unwrap_or_default();
                Some(Row { id: pkg, name: m.name.clone(), version: m.version.clone(), grains })
            })
            .collect();

        let mut out = results.get().init_packages(rows.len() as u32);
        for (i, row) in rows.iter().enumerate() {
            let mut p = out.reborrow().get(i as u32);
            p.set_package_id(&row.id);
            p.set_name(&row.name);
            p.set_version(&row.version);
            let mut gs = p.init_grains(row.grains.len() as u32);
            for (j, (gid, api)) in row.grains.iter().enumerate() {
                let mut g = gs.reborrow().get(j as u32);
                g.set_grain_id(gid);
                g.set_api(api);
            }
        }
        Promise::ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn do_spawn(
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
    data_dir: PathBuf,
    spawner_id: String,
    authority_cap_id: String,
    session_id: String,
    scope: SpawnScope,
    package_id: String,
    interface: String,
    init_params: Vec<u8>,
    grants: Vec<GrantSpec>,
    instance_name: String,
    grain_hint: String,
    keep: bool,
    spawn_mask: Vec<String>,
    results: &mut spawn::SpawnResults,
) -> anyhow::Result<()> {
    // 0. Resolve the packageId reference. spawn() addresses a package
    //    by either its install-minted ROW id (what the empty-packageId
    //    self-spawn resolves to) or its manifest-stable APP id (what a
    //    caller names statically — e.g. basic-chat spawning
    //    "llm-enforcer"; row ids are per-install uuids no manifest can
    //    know). Resolved before the gate so authorization sees both
    //    identities and the ledger records the real row.
    let (package_id, pkg_manifest) = resolve_package_ref(&db, &package_id)?;
    let app_id = pkg_manifest.id.clone();

    // 0.5 Authorization + governance, all before any row exists, all
    //    recorded in the spawn ledger (refusals included — the owner
    //    sees what a grain TRIED, the egress-ledger discipline):
    //    scope gate (explicit entry, or star ∩ live owner launch
    //    policy), owner blocks (spawner or any ancestor), then the
    //    platform resource limits (depth / subtree / rate).
    let gate = spawn_authorized(&db, &broker, &scope, &spawner_id, &package_id, &app_id)
        .and_then(|()| {
            match spawn_block_on_chain(&db, &broker, &spawner_id, &package_id)? {
                Some(holder) if holder == spawner_id => {
                    anyhow::bail!("package {package_id} is blocked for this grain (spawn ledger)")
                }
                Some(holder) => anyhow::bail!(
                    "package {package_id} is blocked for ancestor {holder} (spawn ledger)"
                ),
                None => Ok(()),
            }
        })
        .and_then(|()| enforce_spawn_limits(&db, &spawner_id));
    if let Err(e) = gate {
        let _ = broker.record_spawn(&spawner_id, &package_id, false);
        return Err(e);
    }
    // The child's spawn-authority bound: the caller's mask applied to
    // its own scope. Validated here — a mask entry the spawner's own
    // scope doesn't admit fails the spawn (delegation error, not a
    // policy event; no ledger row).
    let child_bound = narrow_mask(&scope, &spawn_mask)?;

    // 1. The package's one grain must advertise the requested
    //    interface. `grain_hint` (the wire's grainId, a multi-grain
    //    relic) is validated when present but selects nothing — a
    //    package IS a grain now.
    let grain = &pkg_manifest.grain;
    if !grain_hint.is_empty() && grain_hint != grain.id {
        anyhow::bail!("package {package_id} has no grain `{grain_hint}`");
    }
    if grain.api.as_deref() != Some(interface.as_str()) {
        anyhow::bail!(
            "package {package_id} does not advertise interface {interface}"
        );
    }
    let grain_id = grain.id.clone();

    // 1b. A keep-spawn ends with the child's interface granted back
    //     to the spawner, who pulls it from Self.held() — validate the
    //     spawner HAS a Self (a self.v1 require) BEFORE the instance
    //     is created, so a keep that could never be seen fails with no
    //     orphan (same fail-closed posture as grant validation).
    if keep {
        let spawner_manifest = crate::rpc::offer::read_manifest_for_instance(&db, &spawner_id)
            .with_context(|| format!("read manifest for spawner {spawner_id}"))?;
        let spawner_grain = &spawner_manifest.grain;
        let can_pull = spawner_grain.requires.values().any(|r| {
            matches!(r, crate::manifest::Requirement::Interface { interface, .. }
                if interface == "self.v1")
        });
        if !can_pull {
            anyhow::bail!(
                "keep: spawner grain does not require self.v1, so it could \
                 never see the kept child cap — offered caps are grants \
                 pulled from Self.held()"
            );
        }
    }

    // 2. Materialize a fresh app_instance row for that grain.
    let installed_pkg = crate::install::InstalledPackage {
        package_id: package_id.clone(),
        manifest: pkg_manifest.clone(),
        app_dir: std::path::PathBuf::new(), // create_instance only reads .manifest
        app_dir_rel: String::new(),
    };
    // The spawned subagent nests under its spawner in the app tree.
    let display_name = if instance_name.is_empty() { &pkg_manifest.id } else { &instance_name };
    let inst = crate::install::create_instance(
        &db,
        &installed_pkg,
        &data_dir,
        Some(display_name),
        &grain_id,
        Some(&spawner_id),
    )
    .await
    .with_context(|| "create_instance")?;

    // 3. Optional grain-init payload. Written before spawn so the
    //    first child read sees it; grain reads $DARUDE_STATE_DIR/init.dat.
    if !init_params.is_empty() {
        std::fs::write(inst.state_dir.join("init.dat"), &init_params)
            .with_context(|| "write init.dat")?;
    }

    // 4. Birth authority. Each SpawnGrant becomes a broker row for
    //    the child (subject = child, parent = the spawner's own cap
    //    row — see mint_spawn_grant); slot rows are dialed by the
    //    child's first handshake, stash rows delivered by the
    //    readiness replay. Any validation failure aborts the spawn
    //    before the process exists — and unwinds the rows just
    //    created, so no half-provisioned orphan lingers in the shell.
    let minted: anyhow::Result<()> = grants.iter().try_for_each(|g| {
        mint_spawn_grant(&db, &broker, &spawner_id, &inst.instance_id, grain, g)
            .map(|_| ())
            .with_context(|| format!("spawn grant (slot {:?})", g.slot))
    });
    if let Err(e) = minted {
        let _ = db.with(|c| -> anyhow::Result<()> {
            c.execute(
                "DELETE FROM capabilities WHERE subject_id = ?1",
                rusqlite::params![inst.instance_id],
            )?;
            c.execute(
                "DELETE FROM app_instances WHERE id = ?1",
                rusqlite::params![inst.instance_id],
            )?;
            Ok(())
        });
        let _ = std::fs::remove_dir_all(data_dir.join("instances").join(&inst.instance_id));
        return Err(e);
    }

    // 5. Record the ownership grant. parent_id = spawner's Spawn
    //    authority cap so transitive sever works: revoke the
    //    spawner's Spawn cap and every instance spawned through it
    //    becomes uncallable. Minted BEFORE the child boots; the
    //    child's own manifest-declared spawn caps chain under it, so
    //    tearing down the child (or anything above it) also revokes
    //    whatever the child spawned.
    //
    //    Rights = the spawned grain's declared vocabulary, so a
    //    spawned provider's cap is usable AND re-delegatable exactly
    //    like a launch-wired one (the `from:` wiring grant carries the
    //    require's rights). Without this, re-delegating a spawned
    //    enforcer into a child chat's `llm` slot fails the slot's
    //    rights-coverage check — the returned cap would hold no rights.
    let owner_rights = crate::manifest::grain_owner_roles(grain);
    let new_cap_id = broker.grant_capability(&GrantParams {
        subject_id: spawner_id.clone(),
        object_id: inst.instance_id.clone(),
        rights: owner_rights,
        parent_id: Some(authority_cap_id),
        logical: None,
        display_tag: Some(format!("spawn:{}", &package_id[..8.min(package_id.len())])),
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    crate::install::grant_spawn_caps(
        &broker,
        &inst.instance_id,
        grain,
        &package_id,
        Some(&new_cap_id),
        // Clamp the child's manifest-declared spawn scope to what
        // this spawner may pass on (its own scope ∩ spawnMask):
        // delegation only narrows, at any recursion depth.
        Some(&child_bound),
    )?;
    // The child's OTHER declared platform caps — notify, delegate,
    // self — exactly as a launch grants them. Spawned grains used to
    // miss these entirely (the accept-cap push masked it: spawn-time
    // tools arrived pushed, so nobody noticed the child had no Self).
    // Now the tool stash is PULLED through Self, so the self cap is
    // load-bearing for a child's spawn-time tools; notify/delegate
    // make a child's attention + delegation tools work like its
    // parent's. (shelf/powerbox-request stay launch-only: they carry
    // user-scoped authority a spawned child shouldn't inherit
    // implicitly.)
    crate::install::grant_user_notify_caps(&broker, &inst.instance_id, grain)?;
    crate::install::grant_delegate_caps(&broker, &inst.instance_id, grain)?;
    crate::install::grant_self_caps(&broker, &inst.instance_id, grain)?;

    // 6. Kick the supervisor to spawn the sandboxed process. Same
    //    code path the install handler uses.
    starter
        .ensure_running(&inst.instance_id)
        .await
        .with_context(|| format!("start_instance {}", inst.instance_id))?;

    // 7. Open the new grain's owner session so its `interface`
    //    provide is reachable (and warm) by the time spawn returns.
    //    Spawn's contract is "the returned cap is usable now"; we
    //    block on session bring-up rather than rely on lazy-resolve
    //    so the first method through the cap doesn't pay the
    //    handshake cost. Provisioning is platform work — the child's
    //    PLATFORM CHANNEL, not a session wearing the spawner's name.
    let entry = sessions
        .get_or_open_platform(&inst.instance_id, &starter)
        .await
        .with_context(|| {
            format!(
                "spawned instance {} did not bring up its session listener",
                inst.instance_id
            )
        })?;
    if entry.get(&interface).is_none() {
        return Err(anyhow::anyhow!(
            "spawned instance {} did not export {} on its platform channel",
            inst.instance_id,
            interface
        ));
    }

    // 8. Stash-grant delivery is the rows themselves: they were minted
    //    before the child launched, so the child's platform-channel
    //    factory already projected them out of Self.held() during the
    //    handshake step 7 gated on — "the returned cap is usable now"
    //    includes the child's toolbox, no re-push needed.

    // 8b. keep: offer the child's `interface` back to the spawner as
    //     a durable powerbox-style grant. offer_cap does the whole
    //     job — mints the `powerbox:<child>` row (parented under the
    //     ownership grant, so the sever walk covers it) and wakes the
    //     spawner, whose Self.watch/handshake sync stashes it; calls
    //     through the vended caretaker wake a hibernated child. The
    //     durable row is what makes the hold survive restarts. slot ""
    //     forces the tool channel: a kept child is a tool, never a
    //     typed binding. This runs BEFORE the child's first task, so a
    //     keep-spawn whose offer fails errors out with the child
    //     idle, not mid-work.
    if keep {
        crate::rpc::offer::offer_cap(
            crate::rpc::offer::OfferParams {
                target: spawner_id.clone(),
                source: inst.instance_id.clone(),
                interface: Some(interface.clone()),
                label: Some(display_name.clone()),
                parent_id: Some(new_cap_id.clone()),
                offerer_username: None,
                rights: None,
                slot: Some(String::new()),
            },
            &db,
            &broker,
            sessions.clone(),
            starter.clone(),
        )
        .await
        .with_context(|| "keep: offer child cap back to spawner")?;
    }

    // 9. Build a caretaker pointing at the new instance's
    //    `interface` provider and return it. mint_caretaker
    //    wraps in the GenericCaretaker — same audit, sever,
    //    save() machinery as every other cap.
    let cap_row = darude_broker::CapabilityRow {
        id: new_cap_id,
        subject_id: spawner_id.clone(),
        object_id: inst.instance_id.clone(),
        rights_json: "[]".into(),
        parent_id: None,
        logical: None,
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
        created_at: 0,
        expires_at: None,
        restore_key: None,
        revoked_at: None,
    };
    let lp = LazyProvider::direct(
        inst.instance_id.clone(),
        interface.clone(),
        starter.clone(),
        sessions.clone(),
        PrincipalKey {
            username: spawner_id.clone(),
            display_name: String::new(),
        },
        Vec::new(),
    );
    let hook = mint_caretaker(&broker, &cap_row, &interface, &spawner_id, &session_id, lp)
        .ok_or_else(|| anyhow::anyhow!("mint_caretaker returned None"))?;

    let mut r = results.get();
    r.reborrow().get_cap().set_as_capability(hook);
    r.set_instance_id(&inst.instance_id);
    // The ledger records the completed spawn — after every validation
    // and boot step, so a failed spawn shows as nothing rather than a
    // phantom ok.
    let _ = broker.record_spawn(&spawner_id, &package_id, true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand up the chat-stack fixture — provider → enforcer → chat as
    /// THREE single-grain packages wired post-launch (slot-bound
    /// grants, the powerbox shape) — plus a "child" instance of the
    /// chat package, and return everything a mint_spawn_grant call
    /// needs. The chat instance plays the SPAWNER; its launch-bound
    /// `llm` grant row (rights ["complete"]) is the cap being
    /// delegated.
    struct Fixture {
        db: Db,
        broker: darude_broker::Broker,
        /// The CHAT package's manifest (the spawner's own package).
        manifest: crate::manifest::Manifest,
        provider_inst: String,
        enforcer_inst: String,
        chat_inst: String,
        child_inst: String,
        /// The spawner's own llm cap row (chat → enforcer, logical llm).
        chat_llm_cap: String,
        /// The CHAT package's id (the spawn target in these tests).
        package_id: String,
    }

    fn fixture() -> Fixture {
        let tmp = std::env::temp_dir().join(format!("darude-spawner-{}", uuid::Uuid::new_v4()));
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        // Install + launch one single-grain package; returns (pkg, inst).
        let mk = |id: &str, yaml: &str| -> (crate::install::InstalledPackage, String) {
            let dir = tmp.join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
            let pkg = crate::install::install_app(&db, &tmp, &dir).unwrap();
            let launched = rt
                .block_on(crate::install::launch_auto_start_grains(
                    &db, &broker, &pkg, &data_dir, "owner-user",
                ))
                .unwrap();
            let inst = launched[0].instance.instance_id.clone();
            (pkg, inst)
        };
        let (_provider_pkg, provider_inst) = mk(
            "provider",
            "id: provider\nname: Provider\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             abi: 2\n\
             api: llm.chat.v1\n",
        );
        let (enforcer_pkg, enforcer_inst) = mk(
            "enforcer",
            "id: enforcer\nname: Enforcer\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             abi: 2\n\
             api: llm.chat.v1\n\
             requires:\n  llm: { interface: llm.chat.v1, rights: [complete] }\n",
        );
        let (chat_pkg, chat_inst) = mk(
            "chat",
            "id: chat\nname: Chat\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             abi: 2\n\
             routes: [{ path: /, type: http }]\n\
             api: subagent.v1\n\
             requires:\n  llm: { interface: llm.chat.v1, rights: [complete] }\n\
             \x20\x20self: { interface: self.v1, rights: [read] }\n\
             \x20\x20spawner: { interface: spawn.v1 }\n",
        );

        // Wire the chain the way the powerbox now does post-launch
        // (launch wiring is gone): slot-bound grants into `llm`.
        let bind = |inst: &str, target: &str| {
            broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: inst.to_string(),
                    object_id: target.to_string(),
                    rights: vec!["complete".into()],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: Some("llm.chat.v1".into()),
                })
                .unwrap();
        };
        bind(&enforcer_inst, &provider_inst);
        bind(&chat_inst, &enforcer_inst);

        // A fresh instance of the chat package plays the spawned child.
        let child = rt
            .block_on(crate::install::create_instance(
                &db,
                &chat_pkg,
                &data_dir,
                Some("subagent"),
                crate::manifest::DEFAULT_GRAIN_ID,
                Some(&chat_inst),
            ))
            .unwrap();
        let chat_llm_cap: String = db.with(|c| {
            c.query_row(
                "SELECT id FROM capabilities WHERE subject_id = ?1 AND logical = 'llm'",
                rusqlite::params![chat_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        Fixture {
            db,
            broker,
            manifest: chat_pkg.manifest.clone(),
            provider_inst,
            enforcer_inst,
            chat_inst,
            child_inst: child.instance_id,
            chat_llm_cap,
            package_id: chat_pkg.package_id.clone(),
        }
    }

    /// Seed a real users-table row (owners.rs seed pattern) so
    /// resolve_subtree_owner / launch policy checks can find it.
    fn seed_user(db: &Db, id: &str, is_admin: bool) {
        db.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO objects (id, type, name, created_at)
                 VALUES (?1, 'user', ?1, 0)",
                rusqlite::params![id],
            )
            .unwrap();
            c.execute(
                "INSERT OR IGNORE INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES (?1, ?1, ?1, ?2, 0)",
                rusqlite::params![id, is_admin as i64],
            )
            .unwrap();
        });
    }

    fn chat_grain(m: &crate::manifest::Manifest) -> &crate::manifest::GrainConfig {
        &m.grain
    }

    fn row(db: &Db, id: &str) -> (String, String, Option<String>, Option<String>, String, Option<String>) {
        db.with(|c| {
            c.query_row(
                "SELECT subject_id, object_id, parent_id, logical, rights_json, display_tag
                 FROM capabilities WHERE id = ?1",
                rusqlite::params![id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap()
        })
    }

    #[test]
    fn slot_grant_mints_child_row_with_parent_chain() {
        let f = fixture();
        let spec = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "llm".into(),
            rights: vec![],
            label: "llm".into(),
        };
        let child_cap = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap();

        let (subject, object, parent, logical, rights, tag) = row(&f.db, &child_cap);
        assert_eq!(subject, f.child_inst, "child holds the new cap");
        assert_eq!(object, f.enforcer_inst, "points at the same provider as the parent's");
        assert_eq!(parent.as_deref(), Some(f.chat_llm_cap.as_str()), "chained under the spawner's own cap");
        assert_eq!(logical.as_deref(), Some("llm"), "fills the child's llm slot");
        assert_eq!(tag.as_deref(), Some("spawn-grant"));
        let rights: Vec<String> = serde_json::from_str(&rights).unwrap();
        assert_eq!(rights, vec!["complete"], "empty request inherits the parent row's rights");

        // Independent sever: cutting the child's row leaves the
        // spawner's own access intact.
        f.broker.sever(&child_cap, "test").unwrap();
        assert!(f.broker.is_severed(&child_cap));
        assert!(!f.broker.is_severed(&f.chat_llm_cap));
    }

    #[test]
    fn severing_the_spawners_cap_cascades_to_the_child_row() {
        let f = fixture();
        let spec = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "llm".into(),
            rights: vec![],
            label: String::new(),
        };
        let child_cap = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap();
        f.broker.sever(&f.chat_llm_cap, "test").unwrap();
        assert!(
            f.broker.is_severed(&child_cap),
            "transitive sever must reach the spawn-time delegation"
        );
    }

    #[test]
    fn stash_grant_uses_powerbox_replay_shape() {
        let f = fixture();
        // Delegate the enforcer→provider edge as a stash tool for the
        // child (any offerable source works; the shape is what's under
        // test). Spawner here is the enforcer, which owns that row.
        let enf_llm_cap: String = f.db.with(|c| {
            c.query_row(
                "SELECT id FROM capabilities WHERE subject_id = ?1 AND logical = 'llm'",
                rusqlite::params![f.enforcer_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        let spec = GrantSpec {
            caretaker_id: enf_llm_cap.clone(),
            slot: String::new(),
            rights: vec![],
            label: "prov".into(),
        };
        let child_cap = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.enforcer_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap();
        let (_, object, parent, logical, _, tag) = row(&f.db, &child_cap);
        assert_eq!(object, f.provider_inst);
        assert_eq!(parent.as_deref(), Some(enf_llm_cap.as_str()));
        assert_eq!(logical, None, "stash grants fill no slot");
        assert_eq!(
            tag.as_deref(),
            Some("powerbox:spawn"),
            "readiness replay keys on the powerbox: prefix"
        );
        let label: Option<String> = f.db.with(|c| {
            c.query_row(
                "SELECT offer_label FROM capabilities WHERE id = ?1",
                rusqlite::params![child_cap],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(label.as_deref(), Some("prov"), "label rides the grant for the replay");
    }

    #[test]
    fn foreign_cap_is_refused() {
        let f = fixture();
        let spec = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "llm".into(),
            rights: vec![],
            label: String::new(),
        };
        // The enforcer tries to delegate the CHAT's cap: not its own.
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.enforcer_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not the spawner"), "{err}");
    }

    #[test]
    fn severed_cap_is_refused() {
        let f = fixture();
        f.broker.sever(&f.chat_llm_cap, "test").unwrap();
        let spec = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "llm".into(),
            rights: vec![],
            label: String::new(),
        };
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap_err();
        assert!(err.to_string().contains("severed"), "{err}");
    }

    #[test]
    fn rights_escalation_is_refused_and_subset_is_recorded() {
        let f = fixture();
        // Requesting a right the parent row doesn't hold: refused.
        let escalate = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: String::new(),
            rights: vec!["admin".into()],
            label: "t".into(),
        };
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &escalate,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not hold"), "{err}");

        // A genuine subset is recorded verbatim on the child row.
        let subset = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: String::new(),
            rights: vec!["complete".into()],
            label: "t".into(),
        };
        let cap = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &subset,
        )
        .unwrap();
        let (_, _, _, _, rights, _) = row(&f.db, &cap);
        let rights: Vec<String> = serde_json::from_str(&rights).unwrap();
        assert_eq!(rights, vec!["complete"]);
    }

    #[test]
    fn undeclared_slot_and_platform_slots_are_refused() {
        let f = fixture();
        // A slot the child's MANIFEST doesn't declare is accepted (the
        // manifest exit: slots are code-declared at the child's first
        // registration, which a pre-boot spawn can't consult). The row
        // lands under the asserted name with the source's api as its
        // interface; a mistyped name simply sits unbound.
        let code_slot = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "nope".into(),
            rights: vec![],
            label: String::new(),
        };
        let cap_id = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &code_slot,
        )
        .unwrap();
        let row = f.broker.get_capability(&cap_id).unwrap().unwrap();
        assert_eq!(row.logical.as_deref(), Some("nope"));
        assert!(row.offer_interface.is_some(), "interface pinned from the source api");

        // The child's `spawner` slot is platform-synthesized; it can't
        // be filled by delegating the parent's cap.
        let synth = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "spawner".into(),
            rights: vec![],
            label: String::new(),
        };
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &synth,
        )
        .unwrap_err();
        assert!(err.to_string().contains("platform-synthesized"), "{err}");
    }

    #[test]
    fn slot_rights_coverage_is_enforced() {
        let f = fixture();
        // The chat grain's llm slot declares rights [complete]; a
        // delegation attenuated to nothing can't fill it — the child
        // would boot with a silently-skipped binding otherwise.
        // (An empty request inherits, so build a parent row with a
        // non-covering right first.)
        let weak_parent = f
            .broker
            .grant_capability(&GrantParams {
                subject_id: f.chat_inst.clone(),
                object_id: f.enforcer_inst.clone(),
                rights: vec!["view".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let spec = GrantSpec {
            caretaker_id: weak_parent,
            slot: "llm".into(),
            rights: vec![],
            label: String::new(),
        };
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &spec,
        )
        .unwrap_err();
        assert!(err.to_string().contains("declares right"), "{err}");
    }

    // --- SpawnScope: parsing, intersection, mask narrowing -----------

    #[test]
    fn spawn_scope_parses_and_encodes() {
        let s = SpawnScope::from_rights_json(r#"["spawn:*","spawn:pkg-a","complete","spawn:pkg-a"]"#);
        assert!(s.star);
        assert_eq!(s.packages, vec!["pkg-a"], "deduped, non-spawn entries ignored");
        assert_eq!(s.to_rights(), vec!["spawn:*", "spawn:pkg-a"]);
        // Malformed rights blob = deny-all, never a panic.
        assert!(SpawnScope::from_rights_json("not json").is_empty());
        assert!(SpawnScope::from_rights_json(r#"["spawn:"]"#).is_empty());
    }

    #[test]
    fn spawn_scope_intersection_only_narrows() {
        let star = SpawnScope { star: true, packages: vec![] };
        let a = SpawnScope { star: false, packages: vec!["a".into(), "b".into()] };
        let b = SpawnScope { star: false, packages: vec!["b".into(), "c".into()] };
        assert_eq!(star.intersect(&a), a, "star ∩ list = list");
        assert_eq!(a.intersect(&star), a, "list ∩ star = list");
        assert_eq!(a.intersect(&b).packages, vec!["b"], "list ∩ list = set intersection");
        assert!(star.intersect(&star).star, "star ∩ star = star");
        assert!(a.intersect(&SpawnScope::default()).is_empty());
    }

    #[test]
    fn narrow_mask_inherits_narrows_and_refuses() {
        let parent = SpawnScope { star: false, packages: vec!["a".into(), "b".into()] };
        // Empty mask inherits the parent's scope verbatim.
        assert_eq!(narrow_mask(&parent, &[]).unwrap(), parent);
        // The literal "none" grants nothing.
        assert!(narrow_mask(&parent, &["none".into()]).unwrap().is_empty());
        // A subset narrows.
        assert_eq!(narrow_mask(&parent, &["b".into()]).unwrap().packages, vec!["b"]);
        // Escalation is refused, not clamped.
        let err = narrow_mask(&parent, &["c".into()]).unwrap_err();
        assert!(err.to_string().contains("outside the spawner's own scope"), "{err}");
        // "*" needs a star parent…
        let err = narrow_mask(&parent, &["*".into()]).unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
        // …and passes with one; arbitrary ids ride under a star parent.
        let star = SpawnScope { star: true, packages: vec![] };
        assert!(narrow_mask(&star, &["*".into()]).unwrap().star);
        assert_eq!(narrow_mask(&star, &["zzz".into()]).unwrap().packages, vec!["zzz"]);
    }

    // --- owner resolution + the live launch-policy gate --------------

    #[test]
    fn subtree_owner_resolves_through_grain_held_children() {
        let f = fixture();
        seed_user(&f.db, "owner-user", false);
        // The child instance is grain-held (parent = chat, no user
        // rows); its owner derives from the launched ancestor.
        let owner = resolve_subtree_owner(&f.db, &f.broker, &f.child_inst).unwrap().unwrap();
        assert_eq!(owner.id, "owner-user");
        // Severing the ownership caps (suspension via root would do
        // the same transitively) blanks the resolution.
        let caps: Vec<String> = f.db.with(|c| {
            let mut stmt = c
                .prepare("SELECT id FROM capabilities WHERE logical = 'owner' AND subject_id = 'owner-user'")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        });
        assert!(!caps.is_empty());
        for id in caps {
            f.broker.sever(&id, "test").unwrap();
        }
        assert!(resolve_subtree_owner(&f.db, &f.broker, &f.child_inst).unwrap().is_none());
    }

    #[test]
    fn star_scope_tracks_launch_policy_live() {
        let f = fixture();
        seed_user(&f.db, "owner-user", false);
        let star = SpawnScope { star: true, packages: vec![] };

        // published (the default) ⇒ any real user ⇒ permitted, even
        // from the grain-held child.
        spawn_authorized(&f.db, &f.broker, &star, &f.child_inst, &f.package_id, "").unwrap();

        // Flip the package to restricted: the same call refuses at
        // the very next evaluation — nothing stored, nothing synced.
        f.broker.set_launch_policy(&f.package_id, "restricted").unwrap();
        let err = spawn_authorized(&f.db, &f.broker, &star, &f.child_inst, &f.package_id, "")
            .unwrap_err();
        assert!(err.to_string().contains("launch policy"), "{err}");

        // A launch grant (an admin shared the app) re-admits it.
        let root =
            crate::users::ensure_user_root_cap(&f.db, "owner-user").unwrap();
        f.broker.grant_launch("owner-user", &f.package_id, &root).unwrap();
        spawn_authorized(&f.db, &f.broker, &star, &f.child_inst, &f.package_id, "").unwrap();

        // An explicit entry ignores policy entirely — it IS the grant.
        let explicit = SpawnScope { star: false, packages: vec![f.package_id.clone()] };
        f.broker.set_launch_policy(&f.package_id, "restricted").unwrap();
        spawn_authorized(&f.db, &f.broker, &explicit, &f.child_inst, &f.package_id, "").unwrap();

        // Empty scope spawns nothing, and an unknown package refuses.
        let err = spawn_authorized(
            &f.db,
            &f.broker,
            &SpawnScope::default(),
            &f.child_inst,
            &f.package_id,
            "",
        )
        .unwrap_err();
        assert!(err.to_string().contains("not authorized"), "{err}");

        // An explicit entry naming the manifest-stable APP id admits a
        // spawn of that package too (row ids are per-install uuids a
        // manifest's declared `spawn:<id>` can't know).
        let by_app = SpawnScope { star: false, packages: vec!["llm-enforcer".into()] };
        spawn_authorized(&f.db, &f.broker, &by_app, &f.child_inst, &f.package_id, "llm-enforcer")
            .unwrap();
        let err = spawn_authorized(
            &f.db,
            &f.broker,
            &by_app,
            &f.child_inst,
            &f.package_id,
            "other-app",
        )
        .unwrap_err();
        assert!(err.to_string().contains("not authorized"), "{err}");
    }

    #[test]
    fn star_scope_with_no_owner_grants_nothing() {
        let f = fixture();
        // No users row seeded: the ownership caps point at a user id
        // the users table doesn't know — fail closed.
        let star = SpawnScope { star: true, packages: vec![] };
        let err =
            spawn_authorized(&f.db, &f.broker, &star, &f.child_inst, &f.package_id, "").unwrap_err();
        assert!(err.to_string().contains("no live owning user"), "{err}");
    }

    // --- grant_spawn_caps: declared scope + parent bound --------------

    #[test]
    fn grant_spawn_caps_defaults_sibling_and_honors_declared_star() {
        let f = fixture();
        // The fixture chat declares `spawner: { interface: spawn.v1 }`
        // with no rights ⇒ sibling-only default.
        let rights: String = f.db.with(|c| {
            c.query_row(
                "SELECT rights_json FROM capabilities
                 WHERE subject_id = ?1 AND logical = 'spawner'",
                rusqlite::params![f.chat_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(
            SpawnScope::from_rights_json(&rights).packages,
            vec![f.package_id.clone()],
            "manifest with no spawn rights gets the sibling-only default"
        );

        // A declared star clamps against the bound: a parent whose
        // own scope is one explicit package passes exactly that on,
        // whatever the child manifest asks for.
        let grain = chat_grain(&f.manifest);
        let bound = SpawnScope { star: false, packages: vec!["only-pkg".into()] };
        crate::install::grant_spawn_caps(
            &f.broker,
            &f.child_inst,
            grain,
            &f.package_id,
            None,
            Some(&bound),
        )
        .unwrap();
        let rights: String = f.db.with(|c| {
            c.query_row(
                "SELECT rights_json FROM capabilities
                 WHERE subject_id = ?1 AND logical = 'spawner'",
                rusqlite::params![f.child_inst],
                |r| r.get(0),
            )
            .unwrap()
        });
        let scope = SpawnScope::from_rights_json(&rights);
        assert!(!scope.star);
        assert!(
            scope.is_empty(),
            "sibling default ∩ bound {{only-pkg}} = ∅ (the chat's own package is not in the bound): {scope:?}"
        );
    }

    // --- platform limits ----------------------------------------------

    /// Seed a bare instance row (grain-held stand-in), owners.rs style.
    fn seed_inst(db: &Db, id: &str, parent: Option<&str>, created_at: i64) {
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', ?1, ?2)",
                rusqlite::params![id, created_at],
            )
            .unwrap();
            c.execute(
                "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at, parent_id)
                 VALUES (?1, 'limits-pkg', ?1, '', '', 'running', ?2, ?3)",
                rusqlite::params![id, created_at, parent],
            )
            .unwrap();
        });
    }

    fn limits_db() -> Db {
        let db = Db::memory().unwrap();
        let _broker = darude_broker::Broker::new(db.clone()).unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                 VALUES ('limits-pkg','','','','{}',0)",
                [],
            )
            .unwrap();
        });
        db
    }

    #[test]
    fn depth_limit_stops_deep_chains() {
        let db = limits_db();
        // A chain root→c1→…→c8: c7 sits at depth 7 (child would be 8,
        // at the default cap), c8 at 8 (child would be 9 — refused).
        seed_inst(&db, "root", None, 0);
        for i in 1..=8 {
            let parent = if i == 1 { "root".to_string() } else { format!("c{}", i - 1) };
            seed_inst(&db, &format!("c{i}"), Some(&parent), 0);
        }
        enforce_spawn_limits(&db, "c7").unwrap();
        let err = enforce_spawn_limits(&db, "c8").unwrap_err();
        assert!(err.to_string().contains("depth limit"), "{err}");
    }

    #[test]
    fn subtree_limit_counts_the_whole_tree() {
        let db = limits_db();
        seed_inst(&db, "root", None, 0);
        // 63 children under root: 64 live instances total — the next
        // spawn would make 65, over the default cap of 64.
        for i in 0..63 {
            seed_inst(&db, &format!("k{i}"), Some("root"), 0);
        }
        let err = enforce_spawn_limits(&db, "k0").unwrap_err();
        assert!(err.to_string().contains("subtree limit"), "{err}");
        // Deleting some makes room again — the count is live.
        db.with(|c| {
            c.execute("UPDATE app_instances SET deleted_at = 1 WHERE id LIKE 'k5%'", [])
                .unwrap();
        });
        enforce_spawn_limits(&db, "k0").unwrap();
    }

    #[test]
    fn rate_limit_counts_recent_children_only() {
        let db = limits_db();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        seed_inst(&db, "root", None, 0);
        // 10 children born just now: at the default 10/min cap.
        for i in 0..10 {
            seed_inst(&db, &format!("r{i}"), Some("root"), now);
        }
        let err = enforce_spawn_limits(&db, "root").unwrap_err();
        assert!(err.to_string().contains("rate limit"), "{err}");
        // Age them out of the window and the spawner breathes again.
        db.with(|c| {
            c.execute("UPDATE app_instances SET created_at = 1000", []).unwrap();
        });
        enforce_spawn_limits(&db, "root").unwrap();
    }

    // --- spawn ledger: record, block, subtree coverage ----------------

    #[test]
    fn ledger_blocks_cover_the_subtree() {
        let db = limits_db();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        seed_inst(&db, "agent", None, 0);
        seed_inst(&db, "sub", Some("agent"), 0);
        seed_inst(&db, "subsub", Some("sub"), 0);

        broker.record_spawn("sub", "some-pkg", true).unwrap();
        broker.record_spawn("sub", "some-pkg", false).unwrap();
        let rows = broker.list_spawn_ledger().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].ok_count, rows[0].denied_count), (1, 1));

        // No block anywhere yet.
        assert!(spawn_block_on_chain(&db, &broker, "subsub", "some-pkg").unwrap().is_none());
        // Block at the AGENT: the grandchild's spawns of that package
        // are covered by the ancestor walk.
        broker.block_spawn_package("agent", "some-pkg", "alice").unwrap();
        assert_eq!(
            spawn_block_on_chain(&db, &broker, "subsub", "some-pkg").unwrap().as_deref(),
            Some("agent")
        );
        // Other packages are untouched; unblock lifts it.
        assert!(spawn_block_on_chain(&db, &broker, "subsub", "other-pkg").unwrap().is_none());
        assert_eq!(broker.unblock_spawn_package("agent", "some-pkg", "alice").unwrap(), 1);
        assert!(spawn_block_on_chain(&db, &broker, "subsub", "some-pkg").unwrap().is_none());
    }
}
