// Powerbox-offer driver — GRANT-FIRST, pull-delivered.
//
// The accept_cap push (`AcceptCap.accept` + the replay-on-Ready
// re-push) is retired (docs/self-discovery.md step 5). An offer is:
//
//   1. An HTTP handler authenticates the user, validates they own
//      both `target` and `source` grain instances, and dispatches
//      an `offer_cap(target, source)` call via the supervisor
//      command channel (the work must land on the LocalSet).
//   2. On the LocalSet, `offer_cap` routes the offer — a typed
//      requires-slot binding, or the tool channel — and records the
//      broker grant row (`display_tag = "powerbox:<source>"` /
//      `"powerbox-slot:<source>"`). The row IS the delivery: a
//      running receiver's `Self.watch` fires on the mint and it
//      re-projects `Self.held()`; a dormant one syncs at its next
//      platform handshake (offer_cap wakes it to make that prompt).
//      Audit + revocation ride the same row.

use anyhow::{anyhow, Context, Result};
use darude_broker::{Broker, Db, GrantParams};
use std::sync::Arc;

use super::session_pool::{PrincipalKey, SessionPool};
use crate::manifest::{parse as parse_manifest, Manifest};

/// One offer. Pulled out as a struct so the supervisor command
/// channel carries a single payload.
pub struct OfferParams {
    pub target: String,
    pub source: String,
    /// Which of the source's exported interfaces to introduce. None
    /// = the grain's declared `api:` (total by doctrine: one
    /// offerable interface per grain). Some = an explicit pin, e.g.
    /// `accept_cap.v1` to chain receivers; persisted on the grant as
    /// offer_interface so replay re-delivers the same pick.
    pub interface: Option<String>,
    /// Human-readable name the user picked at offer time. Lands in
    /// OpaqueCap.label so the receiver can disambiguate caps of the
    /// same interface (e.g. two waves named "lunch plans" and
    /// "groceries"). Empty/None falls back to the source grain's
    /// app_instances.name; if that's missing, the instance id.
    pub label: Option<String>,
    /// Capability id of the user's existing access grant on the
    /// source, threaded as the introduction grant's parent_id. The
    /// broker's transitive sever walk traverses parent_id, so
    /// revoking the source-share also severs anywhere the user
    /// passed it on. None when the user owns the source.
    pub parent_id: Option<String>,
    /// Offerer's username. When set, the caretaker resolves through
    /// the source grain's SessionBootstrap (per-session connection
    /// keyed by principal + rights), so calls land already
    /// attributed to that user without a per-call shim. None for
    /// non-user-initiated offers (auto-offer at launch, system-
    /// driven shares).
    pub offerer_username: Option<String>,
    /// Rights to grant on the offered cap, a subset of the source
    /// interface's declared `provides[].rights`. `None` grants the
    /// interface's full declared rights (the "offer the whole grain"
    /// default, used by auto-offers); `Some` is the explicit subset the
    /// user picked in the powerbox. offer_cap filters whatever it gets to
    /// the rights the interface actually declares. These rights flow into
    /// both the broker grant (audit/sever) and the source-side session, so
    /// the grain's bridge sees them as `X-Darude-Permissions` / `ctx.rights`
    /// and enforces read vs write accordingly.
    pub rights: Option<Vec<String>>,
    /// Where the cap lands on the target:
    ///   - `Some(name)` — bind into the target's requires slot `name`
    ///     (typed; delivered on the session handshake). A `many:` slot
    ///     accumulates bindings; a singular slot holds at most one —
    ///     binding it REPLACES the previous binding by UNBINDING it
    ///     (the displaced grant stays live and held, just no longer in
    ///     the slot; severing stays an explicit, separate act). This is
    ///     the runtime rewire path. Hard error if the slot doesn't
    ///     exist, the interface doesn't match, or the offered rights
    ///     don't cover the slot's.
    ///   - `Some("")` — force the tool channel (an opaque tool, from
    ///     an agent's view: a plain stash grant the receiver projects
    ///     out of `Self.held()`).
    ///   - `None` — auto-route: the matching slot when exactly one
    ///     matches; the tool channel when none does; an error naming
    ///     the slots when several match (the caller — powerbox UI —
    ///     re-asks the user with an explicit choice).
    pub slot: Option<String>,
}

/// A requires slot on the offer target that the offered interface
/// can bind into — `many:` (0..N bindings) or singular (at most one
/// binding; a new bind REPLACES the old by unbinding it).
struct MatchingSlot {
    logical: String,
    required_rights: Vec<String>,
    many: bool,
    /// A runtime-claimed UNTYPED slot (interface = ""). Typed slots
    /// win auto-routing; an untyped `many:` slot is the fork-closing
    /// DEFAULT destination when nothing typed matches (docs/
    /// grain-abi-v2.md graveyard: "stash-share as a distinct flow" —
    /// the tool channel becomes a binding into the declared slot).
    untyped: bool,
}

/// The target grain's requires slots whose interface matches what's
/// being offered — singular slots included, since every slot is wired
/// (and rewired) at runtime; boot is not special. Platform-synthesized
/// interfaces are excluded (the platform grants those itself). Rights
/// are checked at routing time (an explicit slot pick with missing
/// rights is a hard error, not a downgrade).
fn matching_slots(grain: &crate::manifest::GrainConfig, iface: &str) -> Vec<MatchingSlot> {
    grain
        .requires
        .iter()
        .filter_map(|(logical, req)| match req {
            crate::manifest::Requirement::Interface { interface, rights, many, .. }
                if crate::rpc::same_interface(interface, iface)
                    && !crate::rpc::is_platform_synth(interface) =>
            {
                Some(MatchingSlot {
                    logical: logical.clone(),
                    required_rights: rights.clone(),
                    many: *many,
                    untyped: false,
                })
            }
            _ => None,
        })
        .collect()
}

/// Extend the manifest slot candidates with the target's RUNTIME slot
/// claims (ABI v2 GrainCtl.declareSlot). A TYPED claim joins
/// auto-route exactly like a manifest slot; an UNTYPED claim
/// (interface = "") accepts anything and joins FLAGGED — typed slots
/// always win auto-routing, and route_offer falls back to a single
/// eligible untyped `many:` slot only when nothing typed matched
/// (the fork close: the tool channel becomes a binding into the
/// declared slot). On a name collision the manifest wins (the more
/// static fact).
fn merge_slot_claims(
    candidates: &mut Vec<MatchingSlot>,
    claims: Vec<darude_broker::SlotClaim>,
    iface: &str,
) {
    for c in claims {
        if candidates.iter().any(|m| m.logical == c.name) {
            continue;
        }
        let untyped = c.interface.is_empty();
        if !untyped && !crate::rpc::same_interface(&c.interface, iface) {
            continue;
        }
        candidates.push(MatchingSlot {
            logical: c.name,
            required_rights: c.rights,
            many: c.many,
            untyped,
        });
    }
}

/// The routing decision: which slot (if any) this offer binds into.
/// `Ok(None)` = the tool channel (a plain stash grant). Pure so it's
/// unit-testable; see OfferParams::slot for the contract.
fn route_offer(
    slot_param: Option<&str>,
    candidates: &[MatchingSlot],
    effective_rights: &[String],
    iface: &str,
) -> Result<Option<String>> {
    let covers = |s: &MatchingSlot| {
        s.required_rights.iter().all(|r| effective_rights.iter().any(|g| g == r))
    };
    match slot_param {
        // Explicit tools route.
        Some("") => Ok(None),
        // Explicit slot pick: validate hard, never fall back.
        Some(name) => {
            let Some(slot) = candidates.iter().find(|s| s.logical == name) else {
                return Err(anyhow!("target has no requires slot `{name}` for interface {iface}"));
            };
            if let Some(missing) =
                slot.required_rights.iter().find(|r| !effective_rights.iter().any(|g| &g == r))
            {
                return Err(anyhow!(
                    "slot `{name}` requires right `{missing}`, which this offer \
                     does not grant"
                ));
            }
            Ok(Some(slot.logical.clone()))
        }
        // Auto-route. TYPED slots (whose rights the offer covers)
        // decide first; when none matches, a single eligible untyped
        // `many:` slot is the default destination — the fork close:
        // what used to be "the tool channel" becomes a binding into
        // the slot the grain DECLARED for exactly this purpose, so
        // slotBound/slotRevoked cover tool deliveries too. No
        // declared untyped slot (or an ambiguity) falls back to the
        // plain grant.
        None => {
            let eligible: Vec<&MatchingSlot> =
                candidates.iter().filter(|s| !s.untyped && covers(s)).collect();
            match eligible.len() {
                0 => {
                    let fallback: Vec<&MatchingSlot> =
                        candidates.iter().filter(|s| s.untyped && s.many && covers(s)).collect();
                    match fallback.len() {
                        1 => Ok(Some(fallback[0].logical.clone())),
                        _ => Ok(None),
                    }
                }
                1 => Ok(Some(eligible[0].logical.clone())),
                // Several typed slots: the user decides, not an
                // interface-id guess. The powerbox UI surfaces this
                // error as an explicit choice.
                _ => {
                    let names: Vec<&str> = eligible.iter().map(|s| s.logical.as_str()).collect();
                    Err(anyhow!(
                        "ambiguous offer: target accepts {iface} in slots {} \
                         — pass `slot` to pick one, or \"\" for the tool channel",
                        names.join(", "),
                    ))
                }
            }
        }
    }
}

/// Execute an offer on the LocalSet. Looks up the source's primary
/// provided interface from its manifest, routes the offer (typed slot
/// binding vs tool channel), and records the broker grant — the
/// durable delivery the receiver pulls through Self. The Send-ness of
/// the future is irrelevant — callers should only invoke this on the
/// LocalSet.
pub async fn offer_cap(
    params: OfferParams,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: std::rc::Rc<SessionPool>,
    starter: std::rc::Rc<dyn super::lazy_provider::InstanceStarter>,
) -> Result<()> {
    let target = params.target;
    let source = params.source;
    // Label: user-provided > source grain's display name > source
    // instance id. The display name is what the user sees in the
    // shell's instance list, so it's a sensible default if the
    // offer UI doesn't prompt.
    let label = params
        .label
        .filter(|s| !s.is_empty())
        .or_else(|| instance_display_name(db, &source).ok().flatten())
        .unwrap_or_else(|| source.clone());

    // 1. Determine which of the source's exported interfaces to
    // introduce. The default is the grain's one declared `api:` —
    // total and unambiguous by doctrine. A caller can still pin any
    // export (e.g. `accept_cap.v1` to chain receivers — an automation
    // grain that introduces caps to a chat on the user's behalf), but
    // defaulting to a hook would surprise.
    let manifest = read_manifest_for_instance(db, &source)
        .with_context(|| format!("read manifest for source grain {source}"))?;
    let source_grain = &manifest.grain;
    let primary_iface = match params.interface.as_deref() {
        Some(iface) => {
            // A runtime-determined provider's offerable interface isn't
            // in the manifest — it was synthesized and CLAIMED (at a
            // handshake or via Self.announce — capscript's per-project
            // interface). Accept the pin when THIS grain claims it: a
            // primary-key lookup on the claims table, so no other
            // grain's claim can block it. A stale claim still fails
            // cleanly at resolve time.
            let claimed = broker.grain_claims_interface(&source, iface).unwrap_or(false);
            if !claimed && !source_grain.exports().iter().any(|a| a == iface) {
                return Err(anyhow!(
                    "source grain {source} does not export interface {iface}, \
                     and has not announced serving it (a freshly deployed \
                     interface is claimed at the grain's next wake or deploy)"
                ));
            }
            iface.to_string()
        }
        None => source_grain.api.clone().ok_or_else(|| {
            anyhow!(
                "source grain {source} declares no `api:`; pin an exported \
                 interface explicitly to offer a hook"
            )
        })?,
    };

    // Effective rights for this offer. The source grain declares its
    // rights vocabulary once, at the grain level (`grain_declared_roles`);
    // we grant a subset of those. `params.rights = None` -> the full
    // declared set (auto-offers, and the "share everything" default);
    // `Some` -> the user's pick, filtered to what the grain actually
    // declares (so the UI can't smuggle a right the grain doesn't
    // understand). Empty result is a legitimate read-only grant.
    let declared_rights: Vec<String> = crate::manifest::grain_declared_roles(source_grain);
    let effective_rights: Vec<String> = match &params.rights {
        None => declared_rights.clone(),
        Some(picked) => {
            declared_rights.iter().filter(|r| picked.iter().any(|p| p == *r)).cloned().collect()
        }
    };
    // 1b. Route the offer: a requires slot on the target (typed
    // binding via the session handshake) vs the tool channel (opaque
    // stash grant). See OfferParams::slot for the contract.
    let target_manifest = read_manifest_for_instance(db, &target)
        .with_context(|| format!("read manifest for target grain {target}"))?;
    let target_grain = &target_manifest.grain;
    let mut candidates = matching_slots(target_grain, &primary_iface);
    merge_slot_claims(
        &mut candidates,
        broker.list_slot_claims(&target).unwrap_or_default(),
        &primary_iface,
    );
    // Slots are code-declared (the manifest exit): a NEVER-registered
    // target has no claims yet, so an offer racing its first boot (the
    // launch-then-wire flow) would mis-route to the stash — or hard-fail
    // an explicit slot pick — for want of rows that are milliseconds
    // away. Wake it and await the registration (claims are recorded
    // inside registerGrain, before readiness), then re-gather. A
    // previously-run grain needs no wake: its claims persist.
    if candidates.is_empty() && !matches!(params.slot.as_deref(), Some("")) {
        if !sessions.is_v2(&target) {
            if let Err(e) = sessions.get_or_open_platform(&target, &starter).await {
                tracing::warn!(target = %target, "offer: wake for slot claims: {e}");
            }
        }
        merge_slot_claims(
            &mut candidates,
            broker.list_slot_claims(&target).unwrap_or_default(),
            &primary_iface,
        );
    }
    let chosen_slot =
        route_offer(params.slot.as_deref(), &candidates, &effective_rights, &primary_iface)?;

    if let Some(slot) = chosen_slot {
        // Singular slot: at most one binding — a new bind REPLACES the
        // old by UNBINDING it (clearing its `logical`), never by
        // severing. Rebinding repoints the consumer; it must not
        // destroy the displaced authority as a side effect: the
        // offerer here was never authorized over the OLD grant, and a
        // sever would cascade to delegations chained under it (a
        // running subagent's llm, say). The displaced cap stays a live
        // held grant — visible in Self.held() and the capabilities UI,
        // severable there explicitly. `many:` slots accumulate
        // instead.
        let is_many = candidates.iter().any(|c| c.logical == slot && c.many);
        if !is_many {
            for row in broker
                .list_capabilities_for_subject(&target)
                .unwrap_or_default()
                .iter()
                .filter(|r| r.logical.as_deref() == Some(slot.as_str()))
            {
                if let Err(e) = broker.unbind_slot(&row.id) {
                    tracing::warn!(cap = %row.id, "slot rebind: unbind old binding: {e}");
                }
            }
        }
        // Slot binding: the broker row IS the delivery — resolve_for
        // re-reads it on every session handshake (no accept call, no
        // replay needed; revocation works the same way). The distinct
        // display_tag keeps these rows out of the accept-channel
        // replay and recognizable in the audit UI.
        let cap_id = broker.grant_capability(&GrantParams {
            subject_id: target.clone(),
            object_id: source.clone(),
            rights: effective_rights.clone(),
            parent_id: params.parent_id.clone(),
            logical: Some(slot.clone()),
            display_tag: Some(format!("powerbox-slot:{source}")),
            offerer_username: params.offerer_username.clone(),
            offer_label: Some(label.clone()),
            offer_interface: Some(primary_iface.clone()),
        })?;
        // Liveness: the running grain gets a best-effort slotBound
        // push carrying the new caretaker — the row stays the durable
        // truth, the next registration snapshot reconciles any missed
        // push (docs/grain-abi-v2.md).
        //
        // A target mid-boot needs care: the launch-then-wire flow
        // (launch wiring is gone — the shell fires offers right after
        // the launch POST returns) can land here BEFORE the target's
        // registration, and the row may ALSO have missed that
        // registration's snapshot (minted between resolve and
        // register). So when the target isn't registered yet, wake it
        // and WAIT for the registration, then push into it — otherwise
        // the grain would run half-wired until its next boot, with
        // only pull-on-read views covering the gap.
        if !sessions.is_v2(&target) {
            sessions.evict_grain(&target);
            if let Err(e) = sessions.get_or_open_platform(&target, &starter).await {
                tracing::warn!(target = %target, "slot bind: wake for registration: {e}");
            }
        }
        if sessions.is_v2(&target) {
            if let Err(e) =
                push_slot_bound(&cap_id, &slot, &label, db, broker, &sessions, &starter, &target)
                    .await
            {
                tracing::warn!(target = %target, slot = %slot, "slotBound push: {e}");
            }
            // Cached sessions ran their factory against the OLD
            // binding set. Evict them (the registration survives) so
            // the next call's initSession re-runs the factory against
            // fresh rows — the pull, not the push, is what rewires a
            // factory-time consumer. E-order note: the push above
            // travels the registered connection before any re-opened
            // session's initSession, so a SlotSet-reading factory
            // sees the new binding too.
            sessions.evict_grain(&target);
        }
        tracing::info!(
            target = %target, source = %source, iface = %primary_iface, slot = %slot,
            "powerbox: bound cap into requires slot"
        );
        return Ok(());
    }

    // 2. Record the broker grant — the grant row IS the delivery
    // (docs/self-discovery.md step 5; the accept push is retired). A
    // running receiver learns of it through `Self.watch` (the mint
    // pokes watchers) and re-enumerates `Self.held()`, where the grant
    // vends as an inline lazy cap. Keyed by display_tag =
    // "powerbox:<source>" so the UI can recognize powerbox-mediated
    // grants. The persisted offerer/label/interface are what Self's
    // vend reads back: the caretaker dials as the offerer, the label
    // names the tool, and offer_interface pins WHAT WAS GRANTED (an
    // explicitly-pinned offer survives wakes).
    broker.grant_capability(&GrantParams {
        subject_id: target.clone(),
        object_id: source.clone(),
        rights: effective_rights.clone(),
        parent_id: params.parent_id.clone(),
        logical: None,
        display_tag: Some(format!("powerbox:{source}")),
        offerer_username: params.offerer_username.clone(),
        offer_label: Some(label.clone()),
        offer_interface: Some(primary_iface.clone()),
    })?;

    // 3. Wake the target so the grant lands promptly: a dormant grain
    // has no live `Self.watch`, but its platform-channel factory syncs
    // the stash from `Self.held()` on handshake. Best-effort — the
    // grant is durable; a failed wake just defers delivery to the next
    // natural handshake.
    if let Err(e) = sessions.get_or_open_platform(&target, &starter).await {
        tracing::warn!(target = %target, "offer: wake target: {e}");
    }

    tracing::info!(
        target = %target, source = %source, iface = %primary_iface,
        "powerbox: offered cap (durable grant; receiver pulls via Self)"
    );
    Ok(())
}

/// Slot-target a DIRECT grant mint (a shelf share to a grain, a
/// delegation) after the fact — the stage-2 graveyard tail closing:
/// those paths mint their row without knowing the target's slots, so
/// this routes the row's interface against the target's declared slots
/// (auto-route only — there is no user in the loop to pick), stamps
/// `logical` on the row, and pushes the slotBound diff / evicts exactly
/// like a powerbox offer. When nothing matches (or several typed slots
/// tie), the row stays an unslotted stash grant and the target is woken
/// so pull-on-read views converge promptly either way.
///
/// Best-effort by design: the row is already the durable delivery; this
/// only decides where it lands and makes the landing live. Returns the
/// chosen slot, None for the stash.
pub async fn slot_target_grant(
    cap_id: &str,
    target: &str,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: std::rc::Rc<SessionPool>,
    starter: std::rc::Rc<dyn super::lazy_provider::InstanceStarter>,
) -> Result<Option<String>> {
    let row = broker
        .get_capability(cap_id)?
        .ok_or_else(|| anyhow!("slot-target: grant row {cap_id} vanished"))?;
    let Some(iface) = row.offer_interface.clone().filter(|i| !i.is_empty()) else {
        // No recorded interface — nothing to route by; stash it is.
        return Ok(None);
    };
    let rights: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
    let label = row.offer_label.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| iface.clone());
    // Manifest slots when the target has a readable manifest (a user
    // subject doesn't — its runtime claims, if any, still route), plus
    // the runtime slot claims. ONLY `many:` slots are eligible: a
    // direct mint accumulating into a collection slot is safe, but
    // auto-displacing a SINGULAR binding (a delegated llm.chat.v1
    // silently rewiring a chat's model backend) is a rewiring nobody
    // asked for — that stays a user-driven powerbox move. A singular
    // match falls back to the stash.
    let mut candidates = read_manifest_for_instance(db, target)
        .map(|m| matching_slots(&m.grain, &iface))
        .unwrap_or_default();
    merge_slot_claims(&mut candidates, broker.list_slot_claims(target).unwrap_or_default(), &iface);
    candidates.retain(|c| c.many);
    // Auto-route; ambiguity (>1 typed slot) is a stash fallback here,
    // not an error — a direct mint has no user to ask.
    let chosen = route_offer(None, &candidates, &rights, &iface).unwrap_or(None);
    let Some(slot) = chosen else {
        // Unslotted: wake the target so its stash pull sees the grant.
        if let Err(e) = sessions.get_or_open_platform(target, &starter).await {
            tracing::warn!(target = %target, "slot-target: wake target: {e}");
        }
        return Ok(None);
    };
    broker.bind_slot(cap_id, &slot)?;
    // Same mid-boot care as offer_cap: an unregistered target is woken
    // and awaited so the push lands instead of silently missing.
    if !sessions.is_v2(target) {
        sessions.evict_grain(target);
        if let Err(e) = sessions.get_or_open_platform(target, &starter).await {
            tracing::warn!(target = %target, "slot-target: wake for registration: {e}");
        }
    }
    if sessions.is_v2(target) {
        if let Err(e) =
            push_slot_bound(cap_id, &slot, &label, db, broker, &sessions, &starter, target).await
        {
            tracing::warn!(target = %target, slot = %slot, "slot-target slotBound push: {e}");
        }
        sessions.evict_grain(target);
    }
    tracing::info!(
        target = %target, iface = %iface, slot = %slot,
        "direct mint slot-targeted (shelf share / delegation)"
    );
    Ok(Some(slot))
}

/// Best-effort slotBound push to a running ABI v2 grain: mint the
/// same session-bound caretaker the next registration snapshot (or a
/// Self.held pull) would deliver for this grant row, and hand it over
/// `Grain.slotBound`. Failure is fine — the row is durable, and the
/// grain reconciles from it at its next registration.
#[allow(clippy::too_many_arguments)]
async fn push_slot_bound(
    cap_id: &str,
    slot: &str,
    label: &str,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: &std::rc::Rc<SessionPool>,
    starter: &std::rc::Rc<dyn super::lazy_provider::InstanceStarter>,
    target: &str,
) -> Result<()> {
    use capnp::capability::FromClientHook;
    let Some(grain_hook) = sessions.v2_grain(target) else {
        // Registration dropped between the is_v2 check and now — the
        // next registration's snapshot delivers the binding.
        return Ok(());
    };
    let row =
        broker.get_capability(cap_id)?.ok_or_else(|| anyhow!("grant row {cap_id} vanished"))?;
    let iface = row.offer_interface.clone().unwrap_or_default();
    // Dial as the offerer when there is one — the requires resolver's
    // exact rule, so the pushed cap is attributed identically to the
    // one a fresh registration would receive.
    let source_principal = match row.offerer_username.as_deref() {
        Some(u) if !u.is_empty() => PrincipalKey {
            username: u.to_string(),
            display_name: lookup_display_name(db, u).unwrap_or_default(),
        },
        _ => PrincipalKey::anonymous(),
    };
    let rights: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
    let provider = super::lazy_provider::LazyProvider::direct(
        row.object_id.clone(),
        iface.clone(),
        starter.clone(),
        sessions.clone(),
        source_principal,
        rights,
    );
    let hook = super::generic_caretaker::mint_caretaker(
        broker,
        &row,
        &iface,
        target,
        "platform-channel",
        provider,
    )
    .ok_or_else(|| anyhow!("caretaker mint failed for {cap_id}"))?;
    let grain: darude_wire::grain_v2_capnp::grain::Client = FromClientHook::new(grain_hook);
    let mut req = grain.slot_bound_request();
    {
        let mut b = req.get().init_binding();
        b.set_slot(slot);
        b.set_label(label);
        b.get_cap().set_as_capability(hook);
    }
    req.send().promise.await?;
    tracing::info!(target = %target, slot = %slot, "slotBound pushed to running v2 grain");
    Ok(())
}

/// Look up the PrincipalKey for the owner of a grain instance —
/// joins `instance_owners` to `users` so we get a properly-shaped
/// principal for the SessionBootstrap dial. Returns None for grains
/// with no recorded owner (mostly tests + the platform's own
/// orphan grains).
/// The owner's PrincipalKey for a grain, anonymous when no owner is
/// recorded. The shape session re-handshakes (slot bind / sever) need.
pub fn owner_principal_for(db: &Db, instance_id: &str) -> PrincipalKey {
    lookup_owner_principal(db, instance_id).unwrap_or_else(PrincipalKey::anonymous)
}

fn lookup_owner_principal(db: &Db, instance_id: &str) -> Option<PrincipalKey> {
    let owner_id = crate::owners::get_owner(db, instance_id).ok().flatten()?;
    let user = crate::users::get_user_by_id(db, &owner_id).ok().flatten()?;
    Some(PrincipalKey { username: user.handle, display_name: user.display_name })
}

/// Pull the human display name for a username out of the users
/// table. Threaded into the SessionBootstrap handshake so the grain
/// can render a sensible label without a second roundtrip. Returns
/// None on any error or missing row — the principal still works,
/// it just falls back to the username for display.
pub(crate) fn lookup_display_name(db: &Db, username: &str) -> Option<String> {
    db.with(|c| -> rusqlite::Result<Option<String>> {
        c.query_row(
            "SELECT display_name FROM users WHERE username = ?1",
            rusqlite::params![username],
            |r| r.get::<_, Option<String>>(0),
        )
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
    })
    .ok()
    .flatten()
    .filter(|s| !s.is_empty())
}

fn instance_display_name(db: &Db, instance_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        let n: Option<String> = c
            .query_row(
                "SELECT name FROM app_instances WHERE id = ?1",
                rusqlite::params![instance_id],
                |r| r.get(0),
            )
            .ok();
        Ok(n.filter(|s| !s.is_empty()))
    })
}

/// Resolve an instance's manifest — and with it the package's ONE
/// grain (`manifest.grain`; a package IS a grain, the app_instances
/// grain_id column is always "main").
pub fn read_manifest_for_instance(db: &Db, instance_id: &str) -> Result<Manifest> {
    // The release the grain runs, not whatever its app ships today.
    if let Some(release) = crate::releases::for_instance(db, instance_id)? {
        return release.manifest();
    }
    let source_url = db.with(|c| -> Result<String> {
        let s: String = c.query_row(
            "SELECT p.source_url
             FROM app_instances i
             JOIN app_packages p ON p.id = i.package_id
             WHERE i.id = ?1",
            rusqlite::params![instance_id],
            |r| r.get(0),
        )?;
        Ok(s)
    })?;
    read_manifest_from_source_url(&source_url)
}

pub fn read_manifest_for_package(db: &Db, package_id: &str) -> Result<Manifest> {
    if let Some(release) = crate::releases::current(db, package_id)? {
        return release.manifest();
    }
    let source_url = db.with(|c| -> Result<String> {
        let s: String = c.query_row(
            "SELECT source_url FROM app_packages WHERE id = ?1",
            rusqlite::params![package_id],
            |r| r.get(0),
        )?;
        Ok(s)
    })?;
    read_manifest_from_source_url(&source_url)
}

fn read_manifest_from_source_url(source_url: &str) -> Result<Manifest> {
    let path = source_url
        .strip_prefix("file://")
        .ok_or_else(|| anyhow!("non-file source_url: {source_url}"))?;
    let manifest_path = std::path::Path::new(path).join("darude.app.yaml");
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("read {}", manifest_path.display()))?;
    parse_manifest(&raw)
}

// offer_cap's observable outcome is a broker grant row (+ a target
// wake); end-to-end delivery — the receiver projecting the grant out
// of Self.held() — is covered by the e2e scripts (powerbox, slot,
// subagent). The slot-routing decision is pure and covered below.

#[cfg(test)]
mod tests {
    use super::*;

    // A direct mint (shelf share / delegation shape: unslotted row,
    // offer_interface recorded) lands in the target's declared untyped
    // `many:` slot via slot_target_grant — and a typed match displaces
    // a singular slot's old binding without severing it.
    #[test]
    fn slot_target_grant_binds_direct_mints() {
        use darude_broker::{Broker, GrantParams, SlotClaim};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let db = darude_broker::Db::memory().unwrap();
            let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
            let sessions = std::rc::Rc::new(SessionPool::new(std::env::temp_dir()));
            let starter: std::rc::Rc<dyn super::super::lazy_provider::InstanceStarter> =
                std::rc::Rc::new(super::super::lazy_provider::NoopStarter);
            // The target declares an untyped many "tools" slot and a
            // typed singular "llm" slot at runtime (no manifest staged —
            // slot claims alone must route).
            broker
                .record_slot_claim(
                    "agent",
                    &SlotClaim {
                        name: "tools".into(),
                        interface: String::new(),
                        rights: Vec::new(),
                        many: true,
                        doc: String::new(),
                    },
                )
                .unwrap();
            broker
                .record_slot_claim(
                    "agent",
                    &SlotClaim {
                        name: "llm".into(),
                        interface: "llm.chat.v1".into(),
                        rights: Vec::new(),
                        many: false,
                        doc: String::new(),
                    },
                )
                .unwrap();

            // 1. A shelf-share-shaped mint (shelves.v1, no typed match)
            // falls into the untyped many slot.
            let shelf_cap = broker
                .grant_capability(&GrantParams {
                    subject_id: "agent".into(),
                    object_id: "shelf-1".into(),
                    rights: vec!["view".into()],
                    parent_id: None,
                    logical: None,
                    display_tag: Some("shelf-share".into()),
                    offerer_username: None,
                    offer_label: Some("agent tools".into()),
                    offer_interface: Some("shelves.v1".into()),
                })
                .unwrap();
            let chosen = slot_target_grant(
                &shelf_cap,
                "agent",
                &db,
                &broker,
                sessions.clone(),
                starter.clone(),
            )
            .await
            .unwrap();
            assert_eq!(chosen.as_deref(), Some("tools"));
            let row = broker.get_capability(&shelf_cap).unwrap().unwrap();
            assert_eq!(row.logical.as_deref(), Some("tools"));

            // 2. A delegation-shaped mint whose interface matches only
            // the typed SINGULAR slot must NOT auto-displace its
            // binding — a direct mint rewiring a chat's llm backend is
            // a change nobody asked for. It falls into the untyped
            // many slot instead (the tool channel), and the old
            // binding stays put.
            let old = broker
                .grant_capability(&GrantParams {
                    subject_id: "agent".into(),
                    object_id: "old-provider".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: Some("llm".into()),
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: Some("llm.chat.v1".into()),
                })
                .unwrap();
            let deleg = broker
                .grant_capability(&GrantParams {
                    subject_id: "agent".into(),
                    object_id: "new-provider".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: Some("llm.chat.v1".into()),
                })
                .unwrap();
            let chosen =
                slot_target_grant(&deleg, "agent", &db, &broker, sessions.clone(), starter.clone())
                    .await
                    .unwrap();
            assert_eq!(chosen.as_deref(), Some("tools"), "singular slots are powerbox-only");
            let old_row = broker.get_capability(&old).unwrap().unwrap();
            assert_eq!(old_row.logical.as_deref(), Some("llm"), "singular binding untouched");

            // 3. No matching slot (interface nothing declares, typed
            // slots not applicable): the row stays a stash grant.
            let stray = broker
                .grant_capability(&GrantParams {
                    subject_id: "loner".into(),
                    object_id: "x".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: Some("web.fetch.v1".into()),
                })
                .unwrap();
            let chosen =
                slot_target_grant(&stray, "loner", &db, &broker, sessions, starter).await.unwrap();
            assert_eq!(chosen, None);
            let row = broker.get_capability(&stray).unwrap().unwrap();
            assert_eq!(row.logical, None);
        });
    }

    fn slot(logical: &str, rights: &[&str]) -> MatchingSlot {
        MatchingSlot {
            logical: logical.into(),
            required_rights: rights.iter().map(|s| s.to_string()).collect(),
            many: true,
            untyped: false,
        }
    }
    fn rights(rs: &[&str]) -> Vec<String> {
        rs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn matching_slots_finds_requires_by_interface() {
        let m = crate::manifest::parse(
            r#"
id: router
name: Router
version: 0.1.0
runtime: { type: image, image: darude.local/t, command: ["./r"] }
requires:
  providers: { interface: llm.chat.v1, rights: [complete], many: true }
  llm: { interface: llm.chat.v1, rights: [complete] }
  web: { interface: web.fetch.v1, many: true }
  spawner: { interface: spawn.v1 }
"#,
        )
        .unwrap();
        let g = &m.grain;
        // Every wiring is runtime wiring: singular slots are offer
        // destinations too (binding one replaces the old binding).
        let llm = matching_slots(g, "llm.chat.v1");
        assert_eq!(llm.len(), 2);
        let providers = llm.iter().find(|s| s.logical == "providers").unwrap();
        assert!(providers.many);
        let singular = llm.iter().find(|s| s.logical == "llm").unwrap();
        assert!(!singular.many);
        assert_eq!(matching_slots(g, "web.fetch.v1").len(), 1);
        assert!(matching_slots(g, "wave.v1").is_empty());
        // Platform-synthesized interfaces are never offer destinations.
        assert!(matching_slots(g, "spawn.v1").is_empty());

        // Interface IDENTITY is the capnp type id, not the name: an
        // ALIAS (a second name registered for the same schema) matches
        // the slot, while an unregistered stranger name does not.
        let (fetch_id, fetch_schema) = darude_wire::schema_for_interface("web.fetch.v1").unwrap();
        darude_wire::register_schema("test.fetch.alias", fetch_id, fetch_schema.to_vec());
        assert_eq!(
            matching_slots(g, "test.fetch.alias").len(),
            1,
            "an alias name with the same type id matches the declared slot"
        );
        assert!(matching_slots(g, "test.fetch.stranger").is_empty());
    }

    #[test]
    fn explicit_slot_binds_or_errors_hard() {
        let c = vec![slot("providers", &["complete"])];
        // Match with covering rights → bind.
        let r = route_offer(Some("providers"), &c, &rights(&["complete"]), "llm.chat.v1");
        assert_eq!(r.unwrap().as_deref(), Some("providers"));
        // Missing right → hard error, never a downgrade or fallback.
        let r = route_offer(Some("providers"), &c, &rights(&[]), "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("complete"));
        // Unknown slot name → hard error.
        let r = route_offer(Some("nope"), &c, &rights(&["complete"]), "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("no requires slot"));
    }

    #[test]
    fn empty_slot_forces_tool_channel() {
        let c = vec![slot("providers", &[])];
        let r = route_offer(Some(""), &c, &rights(&[]), "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
    }

    #[test]
    fn auto_route_binds_single_unambiguous_slot() {
        let c = vec![slot("providers", &["complete"])];
        // One eligible slot → bind.
        let r = route_offer(None, &c, &rights(&["complete"]), "llm.chat.v1");
        assert_eq!(r.unwrap().as_deref(), Some("providers"));
        // No slots at all → the tool channel (a plain stash grant).
        let r = route_offer(None, &[], &rights(&["complete"]), "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
        // A slot whose rights the offer doesn't cover isn't eligible —
        // falls through to the tool channel rather than downgrading.
        let r = route_offer(None, &c, &rights(&[]), "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
    }

    #[test]
    fn runtime_slot_claims_extend_candidates() {
        let typed = darude_broker::SlotClaim {
            name: "llm".into(),
            interface: "llm.chat.v1".into(),
            rights: vec!["complete".into()],
            many: false,
            doc: String::new(),
        };
        let untyped = darude_broker::SlotClaim {
            name: "tools".into(),
            interface: String::new(),
            rights: Vec::new(),
            many: true,
            doc: String::new(),
        };

        // A typed claim wins auto-route like a manifest slot, even
        // with an untyped claim present.
        let mut c = Vec::new();
        merge_slot_claims(&mut c, vec![typed.clone(), untyped.clone()], "llm.chat.v1");
        assert_eq!(c.len(), 2);
        let r = route_offer(None, &c, &rights(&["complete"]), "llm.chat.v1");
        assert_eq!(r.unwrap().as_deref(), Some("llm"));

        // The fork close: with NO typed match, a single untyped
        // `many:` claim is the default destination — the tool channel
        // became a binding into the declared slot.
        let mut c = Vec::new();
        merge_slot_claims(&mut c, vec![untyped.clone()], "wave.v1");
        assert_eq!(c.len(), 1);
        let r = route_offer(None, &c, &rights(&[]), "wave.v1");
        assert_eq!(r.unwrap().as_deref(), Some("tools"));

        // Explicit "" still forces the plain grant.
        let r = route_offer(Some(""), &c, &rights(&[]), "wave.v1");
        assert_eq!(r.unwrap(), None);

        // An explicit pick lands in it, whatever the interface.
        let r = route_offer(Some("tools"), &c, &rights(&[]), "wave.v1");
        assert_eq!(r.unwrap().as_deref(), Some("tools"));

        // A bogus explicit pick still errors hard: no claim, no slot.
        let r = route_offer(Some("nope"), &c, &rights(&[]), "wave.v1");
        assert!(r.unwrap_err().to_string().contains("no requires slot"));

        // No declared untyped slot -> the plain grant, as before.
        let r = route_offer(None, &[], &rights(&[]), "wave.v1");
        assert_eq!(r.unwrap(), None);

        // Manifest wins a name collision.
        let mut c = vec![slot("llm", &["complete"])];
        merge_slot_claims(&mut c, vec![typed], "llm.chat.v1");
        assert_eq!(c.len(), 1);
        assert!(c[0].many, "the manifest slot (many in this fixture) survived");
    }

    #[test]
    fn auto_route_refuses_to_guess_when_ambiguous() {
        // Two eligible slots → the user decides, not an interface-id guess.
        let c2 = vec![slot("a", &[]), slot("b", &[])];
        let r = route_offer(None, &c2, &rights(&[]), "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("ambiguous"));
    }
}
