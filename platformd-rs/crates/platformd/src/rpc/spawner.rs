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
    /// Package ids this cap is allowed to instantiate. Parsed from
    /// the grant's rights_json (`spawn:<package_id>` entries). The
    /// default-grant at install scopes this to the grain's own
    /// package (sibling-only); an empty list means "spawn nothing"
    /// — fail-safe, never fail-open.
    pub allow_packages: Vec<String>,
    pub session_id: String,
}

/// Parse the spawn allowlist out of a grant's rights_json. Rights
/// are a JSON array of opaque strings; spawn entries are
/// `spawn:<package_id>`. Anything else is ignored. A malformed
/// blob yields an empty allowlist (deny-all), never a panic.
pub fn parse_spawn_allowlist(rights_json: &str) -> Vec<String> {
    let Ok(rights) = serde_json::from_str::<Vec<String>>(rights_json) else {
        return Vec::new();
    };
    rights
        .into_iter()
        .filter_map(|r| r.strip_prefix("spawn:").map(|s| s.to_string()))
        .collect()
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
        match crate::rpc::offer::read_manifest_and_grain_for_instance(db, &row.object_id) {
            Ok((m, gid)) => {
                let sg = m.grain(&gid).unwrap_or_else(|| m.primary_grain());
                (sg.exports(), sg.api.clone())
            }
            Err(e) => anyhow::bail!("grant cap {}: source manifest: {e}", row.id),
        };

    let (logical, display_tag, offer_label, offer_interface) = if g.slot.is_empty() {
        // Stash delivery: vends the source's api through the child's
        // accept_cap inlet (persisted on the row; the readiness
        // replay re-delivers exactly it).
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
        // Slot delivery: the child's manifest must declare the slot,
        // the source must provide its interface, and the delegated
        // rights must cover the slot's declared rights.
        let Some(req) = child_grain.requires.get(&g.slot) else {
            anyhow::bail!("grant targets slot {:?}, which the grain does not declare", g.slot);
        };
        let crate::manifest::Requirement::Interface { interface, rights: req_rights, .. } = req
        else {
            anyhow::bail!("grant targets slot {:?}, which is not an interface require", g.slot);
        };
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
        if let Some(missing) = req_rights.iter().find(|r| !effective.iter().any(|e| e == *r)) {
            anyhow::bail!(
                "slot {:?} declares right {missing:?}, which the delegated cap lacks",
                g.slot
            );
        }
        (Some(g.slot.clone()), "spawn-grant".to_string(), None, Some(interface.clone()))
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
                // raw hook out of the cap pointer (same trick as the
                // accept_cap receivers).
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

        // Empty packageId = "my own package", valid only when the
        // allowlist is unambiguous (the sibling-only default). Saves
        // grains from having to learn their package id out-of-band.
        if package_id.is_empty() {
            match self.allow_packages.as_slice() {
                [only] => package_id = only.clone(),
                _ => {
                    return Promise::err(capnp::Error::failed(format!(
                        "spawn: empty packageId needs a single-entry allowlist \
                         (this cap allows {:?})",
                        self.allow_packages
                    )));
                }
            }
        }

        // Authorization: the requested package must be on this cap's
        // allowlist. Default-deny — an empty allowlist spawns
        // nothing. This is what keeps a Spawn cap from being a
        // spawn-anything cap.
        if !self.allow_packages.iter().any(|p| p == &package_id) {
            return Promise::err(capnp::Error::failed(format!(
                "spawn: cap not authorized to spawn package {package_id} \
                 (allowed: {:?})",
                self.allow_packages
            )));
        }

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
                package_id,
                interface,
                init_params,
                grants,
                instance_name,
                grain_hint,
                keep,
                &mut results,
            )
            .await
            // `{e:#}` keeps the anyhow context chain so the caller sees
            // the root cause (e.g. "... is severed"), not just the
            // outermost "spawn grant (slot …)" wrapper.
            .map_err(|e| capnp::Error::failed(format!("spawn: {e:#}")))
        })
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
    package_id: String,
    interface: String,
    init_params: Vec<u8>,
    grants: Vec<GrantSpec>,
    instance_name: String,
    grain_hint: String,
    keep: bool,
    results: &mut spawn::SpawnResults,
) -> anyhow::Result<()> {
    // 1. Look up the package + its manifest, then pick the grain
    //    template. When `grain_hint` names a grain, use it (and check
    //    it advertises the interface); otherwise select by interface
    //    alone, which is an error if more than one grain matches (the
    //    caller must then disambiguate with grainId).
    let pkg_manifest = crate::rpc::offer::read_manifest_for_package(&db, &package_id)
        .with_context(|| format!("package {package_id} not registered"))?;
    let grain = if !grain_hint.is_empty() {
        let g = pkg_manifest.grain(&grain_hint).ok_or_else(|| {
            anyhow::anyhow!("package {package_id} has no grain `{grain_hint}`")
        })?;
        if g.api.as_deref() != Some(interface.as_str()) {
            anyhow::bail!("grain `{grain_hint}` does not declare api {interface}");
        }
        g
    } else {
        let matching: Vec<&crate::manifest::GrainConfig> = pkg_manifest
            .grains
            .iter()
            .filter(|g| g.api.as_deref() == Some(interface.as_str()))
            .collect();
        match matching.as_slice() {
            [g] => *g,
            [] => anyhow::bail!(
                "package {package_id} has no grain advertising interface {interface}"
            ),
            _ => anyhow::bail!(
                "package {package_id} has multiple grains advertising {interface}; \
                 pass grainId to disambiguate"
            ),
        }
    };
    let grain_id = grain.id.clone();

    // 1b. A keep-spawn ends with the child's interface offered back
    //     through the spawner's accept_cap.v1 inlet — validate the
    //     inlet exists BEFORE the instance is created, so a keep that
    //     can't be honored fails with no orphan (same fail-closed
    //     posture as grant validation).
    if keep {
        let (spawner_manifest, spawner_grain_id) =
            crate::rpc::offer::read_manifest_and_grain_for_instance(&db, &spawner_id)
                .with_context(|| format!("read manifest for spawner {spawner_id}"))?;
        let spawner_grain = spawner_manifest
            .grain(&spawner_grain_id)
            .unwrap_or_else(|| spawner_manifest.primary_grain());
        if !spawner_grain.hooks.accept_caps {
            anyhow::bail!(
                "keep: spawner grain does not accept caps (hooks.accept_caps), so \
                 the kept child cap has nowhere to land"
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
    )?;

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
    //    handshake cost.
    let spawner_principal = PrincipalKey {
        username: spawner_id.clone(),
        display_name: String::new(),
    };
    let entry = sessions
        .get_or_open(&inst.instance_id, &spawner_principal, &[], &starter)
        .await
        .with_context(|| {
            format!(
                "spawned instance {} did not bring up its session listener",
                inst.instance_id
            )
        })?;
    if entry.get(&interface).is_none() {
        return Err(anyhow::anyhow!(
            "spawned instance {} did not provide {} on its owner session",
            inst.instance_id,
            interface
        ));
    }

    // 8. Deliver the stash grants now, synchronously. mark_ready's
    //    async replay would get there too, but "the returned cap is
    //    usable now" must include the child's toolbox — a parent
    //    that calls run() the moment spawn returns must not race
    //    the delivery. The receiver dedups by (label, interface),
    //    so the eventual replay is harmless.
    if grants.iter().any(|g| g.slot.is_empty()) {
        crate::rpc::offer::replay_auto_offers_for_target(
            &inst.instance_id,
            &db,
            &broker,
            sessions.clone(),
            starter.clone(),
        )
        .await
        .with_context(|| "deliver spawn-time stash grants")?;
    }

    // 8b. keep: offer the child's `interface` back to the spawner as
    //     a durable powerbox-style grant. offer_cap does the whole
    //     job — mints the `powerbox:<child>` row (parented under the
    //     ownership grant, so the sever walk covers it), wraps a
    //     LazyProvider caretaker (calls wake a hibernated child), and
    //     delivers it through the spawner's accept_cap.v1 now. The
    //     replay-on-ready re-delivers from the row on every spawner
    //     wake, which is what makes the hold durable. slot "" forces
    //     the tool channel: a kept child is a tool, never a typed
    //     binding. This runs BEFORE the child's first task, so a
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand up the chat-stack fixture (provider → enforcer → chat,
    /// launch-wired) plus a "child" instance of the chat grain, and
    /// return everything a mint_spawn_grant call needs. The chat
    /// instance plays the SPAWNER; its launch-wired `llm` grant row
    /// (rights ["complete"]) is the cap being delegated.
    struct Fixture {
        db: Db,
        broker: darude_broker::Broker,
        manifest: crate::manifest::Manifest,
        provider_inst: String,
        enforcer_inst: String,
        chat_inst: String,
        child_inst: String,
        /// The spawner's own llm cap row (chat → enforcer, logical llm).
        chat_llm_cap: String,
    }

    fn fixture() -> Fixture {
        let tmp = std::env::temp_dir().join(format!("darude-spawner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(
            tmp.join("darude.app.yaml"),
            r#"
id: chat-stack
name: Chat Stack
version: 0.0.0
default_grain: chat
grains:
  - id: provider
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    api: llm.chat.v1
  - id: enforcer
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    api: llm.chat.v1
    requires:
      llm: { interface: llm.chat.v1, rights: [complete], from: provider }
  - id: chat
    auto_start: true
    runtime: { type: command, command: ["/bin/true"] }
    routes: [{ path: /, type: http }]
    api: subagent.v1
    hooks: { accept_caps: true }
    requires:
      llm: { interface: llm.chat.v1, rights: [complete], from: enforcer }
      spawner: { interface: spawn.v1 }
"#,
        )
        .unwrap();
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let pkg = crate::install::install_app(&db, &tmp, &tmp).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let launched = rt
            .block_on(crate::install::launch_auto_start_grains(
                &db, &broker, &pkg, &data_dir, "owner-user",
            ))
            .unwrap();
        let inst_of = |gid: &str| -> String {
            launched.iter().find(|l| l.grain_id == gid).unwrap().instance.instance_id.clone()
        };
        let provider_inst = inst_of("provider");
        let enforcer_inst = inst_of("enforcer");
        let chat_inst = inst_of("chat");
        // A fresh instance of the chat grain plays the spawned child.
        let child = rt
            .block_on(crate::install::create_instance(
                &db,
                &pkg,
                &data_dir,
                Some("subagent"),
                "chat",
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
            manifest: pkg.manifest.clone(),
            provider_inst,
            enforcer_inst,
            chat_inst,
            child_inst: child.instance_id,
            chat_llm_cap,
        }
    }

    fn chat_grain(m: &crate::manifest::Manifest) -> &crate::manifest::GrainConfig {
        m.grain("chat").unwrap()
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
        let bad_slot = GrantSpec {
            caretaker_id: f.chat_llm_cap.clone(),
            slot: "nope".into(),
            rights: vec![],
            label: String::new(),
        };
        let err = mint_spawn_grant(
            &f.db,
            &f.broker,
            &f.chat_inst,
            &f.child_inst,
            chat_grain(&f.manifest),
            &bad_slot,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not declare"), "{err}");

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
}
