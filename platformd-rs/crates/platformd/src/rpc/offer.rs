// Powerbox-offer driver — the platform side of `AcceptCap.accept`.
//
// The receiver-side capnp interface (`AcceptCap`) lives in
// schemas/accept-cap.capnp. Any grain opting in with
// `hooks: { accept_caps: true }` receives caps offered by
// the user. The driver below is the *platform side* of that flow:
//
//   1. An HTTP handler authenticates the user, validates they own
//      both `target` and `source` grain instances, and dispatches
//      an `offer_cap(target, source)` call via the supervisor
//      command channel (because we need to land on the LocalSet —
//      ProvidersRegistry is !Send).
//   2. On the LocalSet, `offer_cap` does the actual capnp work:
//      pull the source's primary provided cap from the providers
//      registry, package it as an OpaqueCap (with inline CGR bytes
//      via `darude_wire::schema_for_interface`), look up the
//      target's `accept_cap.v1` cap the same way, and call
//      `target.accept(opaqueCap).send().promise.await`.
//   3. A broker grant row is recorded for audit + revocation
//      (`display_tag = "powerbox:<source>"`).

use anyhow::{anyhow, Context, Result};
use capnp::capability::FromClientHook;
use darude_broker::{Broker, Db, GrantParams};
use darude_wire::accept_cap_capnp::accept_cap;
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
    ///   - `Some("")` — force the accept_cap.v1 channel (an opaque
    ///     tool, from an agent's view).
    ///   - `None` — auto-route: the matching slot when exactly one
    ///     matches and the target has no accept_cap.v1; the accept
    ///     channel when nothing matches; an error naming the options
    ///     when both routes are possible (the caller — powerbox UI —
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
            crate::manifest::Requirement::Interface { interface, rights, many }
                if crate::rpc::same_interface(interface, iface)
                    && !crate::rpc::is_platform_synth(interface) =>
            {
                Some(MatchingSlot {
                    logical: logical.clone(),
                    required_rights: rights.clone(),
                    many: *many,
                })
            }
            _ => None,
        })
        .collect()
}

/// The routing decision: which `many:` slot (if any) this offer binds
/// into. `Ok(None)` = the accept_cap.v1 channel. Pure so it's
/// unit-testable; see OfferParams::slot for the contract.
fn route_offer(
    slot_param: Option<&str>,
    candidates: &[MatchingSlot],
    effective_rights: &[String],
    target_has_accept: bool,
    iface: &str,
) -> Result<Option<String>> {
    let covers = |s: &MatchingSlot| {
        s.required_rights
            .iter()
            .all(|r| effective_rights.iter().any(|g| g == r))
    };
    match slot_param {
        // Explicit tools route.
        Some("") => Ok(None),
        // Explicit slot pick: validate hard, never fall back.
        Some(name) => {
            let Some(slot) = candidates.iter().find(|s| s.logical == name) else {
                return Err(anyhow!(
                    "target has no requires slot `{name}` for interface {iface}"
                ));
            };
            if let Some(missing) = slot
                .required_rights
                .iter()
                .find(|r| !effective_rights.iter().any(|g| &g == r))
            {
                return Err(anyhow!(
                    "slot `{name}` requires right `{missing}`, which this offer \
                     does not grant"
                ));
            }
            Ok(Some(slot.logical.clone()))
        }
        // Auto-route. Only slots whose rights the offer covers count.
        None => {
            let eligible: Vec<&MatchingSlot> =
                candidates.iter().filter(|s| covers(s)).collect();
            match (eligible.len(), target_has_accept) {
                (0, _) => Ok(None),
                (1, false) => Ok(Some(eligible[0].logical.clone())),
                // Both routes possible (or several slots): the user
                // decides, not an interface-id guess. The powerbox UI
                // surfaces this error as an explicit choice.
                _ => {
                    let names: Vec<&str> =
                        eligible.iter().map(|s| s.logical.as_str()).collect();
                    Err(anyhow!(
                        "ambiguous offer: target accepts {iface} as a typed \
                         binding (slot{} {}) {}— pass `slot` to pick one, or \"\" for \
                         the tool channel",
                        if names.len() > 1 { "s" } else { "" },
                        names.join(", "),
                        if target_has_accept {
                            "or as an opaque tool (accept_cap.v1) "
                        } else {
                            ""
                        },
                    ))
                }
            }
        }
    }
}

/// Execute an offer on the LocalSet. Looks up the source's primary
/// provided interface from its manifest, builds an OpaqueCap, finds
/// the target's accept_cap.v1, calls accept, records the broker
/// grant. The Send-ness of the future is irrelevant — callers
/// should only invoke this on the LocalSet.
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
    let (manifest, source_grain_id) = read_manifest_and_grain_for_instance(db, &source)
        .with_context(|| format!("read manifest for source grain {source}"))?;
    let source_grain = manifest
        .grain(&source_grain_id)
        .unwrap_or_else(|| manifest.primary_grain());
    let primary_iface = match params.interface.as_deref() {
        Some(iface) => {
            if !source_grain.exports().iter().any(|a| a == iface) {
                return Err(anyhow!(
                    "source grain {source} does not export interface {iface}"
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
    let declared_rights: Vec<String> =
        crate::manifest::grain_declared_roles(source_grain);
    let effective_rights: Vec<String> = match &params.rights {
        None => declared_rights.clone(),
        Some(picked) => declared_rights
            .iter()
            .filter(|r| picked.iter().any(|p| p == *r))
            .cloned()
            .collect(),
    };
    let rights_json = serde_json::to_string(&effective_rights).unwrap_or_else(|_| "[]".into());

    // 1b. Route the offer: a `many:` requires slot on the target
    // (typed binding via the session handshake) vs the accept_cap.v1
    // channel (opaque tool). See OfferParams::slot for the contract.
    let (target_manifest, target_grain_id) =
        read_manifest_and_grain_for_instance(db, &target)
            .with_context(|| format!("read manifest for target grain {target}"))?;
    let target_grain = target_manifest
        .grain(&target_grain_id)
        .unwrap_or_else(|| target_manifest.primary_grain());
    let target_has_accept = target_grain.hooks.accept_caps;
    let candidates = matching_slots(target_grain, &primary_iface);
    let chosen_slot = route_offer(
        params.slot.as_deref(),
        &candidates,
        &effective_rights,
        target_has_accept,
        &primary_iface,
    )?;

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
        broker.grant_capability(&GrantParams {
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
        // Liveness: open sessions snapshotted the old binding set at
        // handshake time. Evict and immediately re-open the PLATFORM
        // CHANNEL (bindings are its facts) so the grain's factory
        // re-runs with the new set. Best-effort — the grant is
        // durable; a failed reopen just defers delivery to the next
        // natural handshake.
        sessions.evict_grain(&target);
        if let Err(e) = sessions.get_or_open_platform(&target, &starter).await {
            tracing::warn!(target = %target, "slot bind: platform re-handshake: {e}");
        }
        tracing::info!(
            target = %target, source = %source, iface = %primary_iface, slot = %slot,
            "powerbox: bound cap into requires slot"
        );
        return Ok(());
    }

    // 2. Record the broker grant FIRST — the grant row IS the durable
    // delivery. A pull-first receiver (docs/self-discovery.md step 5)
    // learns of it through `Self.watch` (the mint pokes watchers) and
    // re-enumerates `Self.held()`, where the grant vends as an inline
    // lazy cap; the accept push below is the legacy path for grains
    // that still export the hook. Keyed by display_tag =
    // "powerbox:<source>" so the UI can recognize powerbox-mediated
    // grants. The new cap id becomes the parent of the caretaker we
    // mint below, so receiver-side calls attribute to this grant.
    let intro_cap_id = broker.grant_capability(&GrantParams {
        subject_id: target.clone(),
        object_id: source.clone(),
        rights: effective_rights.clone(),
        parent_id: params.parent_id.clone(),
        logical: None,
        display_tag: Some(format!("powerbox:{source}")),
        // Persist the offerer's identity so the replay-on-Ready path
        // can re-mint the session-bound caretaker with the same
        // principal after the receiver hibernates (the cached
        // LazyProvider is gone after a restart; the broker row is
        // the durable source of truth).
        offerer_username: params.offerer_username.clone(),
        // Persist the label so replay re-delivers under the same name.
        offer_label: Some(label.clone()),
        // Persist the vended interface so replay re-delivers WHAT WAS
        // GRANTED (an explicitly-pinned hook offer survives wakes).
        offer_interface: Some(primary_iface.clone()),
    })?;

    // 3. The legacy accept push: only for a target that still exports
    // accept_cap.v1. A pull-first grain doesn't — the grant above is
    // its delivery — so a missing hook is DONE, not an error. When the
    // hook exists, delivery rides the target's PLATFORM CHANNEL (the
    // platform is the actor here; the accept inlet is a hook exported
    // to the platform), and the source cap is wrapped in a caretaker
    // below so all the standard broker plumbing (audit, sever, save)
    // applies.
    let target_session = sessions
        .get_or_open_platform(&target, &starter)
        .await
        .with_context(|| format!("open platform channel for target {target}"))?;
    let Some(target_accept_hook) = target_session.get("accept_cap.v1") else {
        tracing::info!(
            target = %target, source = %source, iface = %primary_iface,
            "powerbox: offered cap (grant only — pull-first target, no accept hook)"
        );
        return Ok(());
    };

    // 4. Wrap the source cap in a caretaker. Pre-the-broker-membrane
    // change the receiver got the raw provider hook — no audit, no
    // sever check, no cap.save(). Now every offered cap goes through
    // mint_caretaker: a typed override (llm.chat.v1) when one's
    // registered, otherwise the GenericCaretaker which works for any
    // interface. The receiver always sees a wrapped cap.
    let cap_row = darude_broker::CapabilityRow {
        id: intro_cap_id.clone(),
        subject_id: target.clone(),
        object_id: source.clone(),
        rights_json: rights_json.clone(),
        parent_id: params.parent_id.clone(),
        logical: None,
        display_tag: Some(format!("powerbox:{source}")),
        offerer_username: params.offerer_username.clone(),
        offer_label: None,
        offer_interface: Some(primary_iface.clone()),
        created_at: 0,
        expires_at: None,
        revoked_at: None,
    };
    // The source-side dial uses the offerer's principal when known
    // (so calls land already attributed to that user); anonymous
    // otherwise (auto-offer, system-driven shares).
    let source_principal = match params.offerer_username.as_deref() {
        Some(u) if !u.is_empty() => PrincipalKey {
            username: u.to_string(),
            display_name: lookup_display_name(db, u).unwrap_or_default(),
        },
        _ => PrincipalKey::anonymous(),
    };
    let lp = super::lazy_provider::LazyProvider::direct(
        source.clone(),
        primary_iface.clone(),
        starter,
        sessions.clone(),
        source_principal,
        effective_rights.clone(),
    );
    let offered_hook = super::generic_caretaker::mint_caretaker(
        broker,
        &cap_row,
        &primary_iface,
        &target,
        // Audit actor: the platform's powerbox flow, not a user session.
        "platform:powerbox",
        lp,
    )
    .ok_or_else(|| anyhow!("mint_caretaker returned None for {primary_iface}"))?;

    // 5. Construct the AcceptCap.accept call. The capnp method is
    // `accept(cap :OpaqueCap)`, so we fill the request's `cap`
    // field — an OpaqueCap struct — with the source's interface
    // id, label (override / source grain display name; see above),
    // inline CGR bytes, and the caretaker-wrapped cap.
    let (type_id, schema_bytes) =
        darude_wire::schema_for_interface(&primary_iface).ok_or_else(|| {
            anyhow!("no schema registered for interface {primary_iface}")
        })?;
    let accept_client: accept_cap::Client = FromClientHook::new(target_accept_hook);
    let mut req = accept_client.accept_request();
    {
        let mut oc = req.get().init_cap();
        oc.set_interface_id(type_id);
        oc.set_label(&label);
        oc.set_schema(schema_bytes);
        oc.reborrow().init_cap().set_as_capability(offered_hook);
    }
    req.send()
        .promise
        .await
        .map_err(|e| anyhow!("target.acceptCap.accept failed: {e}"))?;

    tracing::info!(
        target = %target, source = %source, iface = %primary_iface,
        "powerbox: offered cap"
    );
    Ok(())
}

/// Re-deliver every live `display_tag = "powerbox:..."` grant whose
/// subject is `target` by re-running the caretaker-mint + AcceptCap.accept
/// half of offer_cap. The broker row is reused as-is — no new grant is
/// recorded, the existing cap id stays stable, and severs taken in the
/// audit UI still apply.
///
/// Called from the supervisor's `mark_ready` so a chat-style receiver
/// that hibernated, crashed, restarted, or just came up fresh on a
/// platformd restart gets its in-memory cap stash repopulated without
/// anyone re-offering by hand. offer_cap creates the broker rows when
/// an offer first happens (powerbox or spawn-time stash grant); this
/// is the replay path that keeps them honoured for the rest of the
/// receiver's lifetime. (Formerly `replay_auto_offers_for_target` —
/// named for the install-time auto-offers that died with multi-grain
/// packages; the mechanism was always the general powerbox replay.)
///
/// Receivers should dedup on `(source_instance_id, interface)` so a
/// replay that overlaps the initial offer doesn't double-stash.
pub async fn replay_powerbox_offers_for_target(
    target: &str,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: std::rc::Rc<SessionPool>,
    starter: std::rc::Rc<dyn super::lazy_provider::InstanceStarter>,
) -> Result<()> {
    let rows = broker
        .list_capabilities_for_subject(target)
        .with_context(|| format!("list caps for subject {target}"))?;
    let powerbox_rows: Vec<_> = rows
        .into_iter()
        .filter(|r| {
            r.display_tag
                .as_deref()
                .map(|t| t.starts_with("powerbox:"))
                .unwrap_or(false)
        })
        .collect();
    if powerbox_rows.is_empty() {
        return Ok(());
    }

    // Open (or reuse) the target's owner session and pull
    // accept_cap.v1 from its provides. If the grain doesn't
    // advertise accept_cap.v1 the replay has nothing to deliver
    // into — return Ok rather than erroring.
    let session = match sessions.get_or_open_platform(target, &starter).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target = %target, "replay: open platform channel: {e}");
            return Ok(());
        }
    };
    let Some(target_accept_hook) = session.get("accept_cap.v1") else {
        return Ok(());
    };
    let accept_client: accept_cap::Client = FromClientHook::new(target_accept_hook);

    for row in powerbox_rows {
        let source = row.object_id.clone();
        // Re-deliver WHAT WAS GRANTED: the offer path persists the
        // vended interface on the row (offer_interface — delivery
        // metadata, not authorization). Rows minted before that
        // column fall back to the source grain's declared api — the
        // same default the original offer used.
        let iface = match row.offer_interface.clone().filter(|s| !s.is_empty()) {
            Some(i) => i,
            None => match read_manifest_and_grain_for_instance(db, &source) {
                Ok((m, gid)) => {
                    let g = m.grain(&gid).unwrap_or_else(|| m.primary_grain());
                    match g.api.clone() {
                        Some(i) => i,
                        None => {
                            tracing::warn!(source = %source, "replay: source declares no api");
                            continue;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(source = %source, "replay: manifest: {e}");
                    continue;
                }
            },
        };
        let source_principal = match row.offerer_username.as_deref() {
            Some(u) if !u.is_empty() => PrincipalKey {
                username: u.to_string(),
                display_name: lookup_display_name(db, u).unwrap_or_default(),
            },
            _ => PrincipalKey::anonymous(),
        };
        // Warm the source (liveness only — the caretaker's first call
        // dials its own attributed session). Platform channel: this is
        // the platform poking a grain awake, no borrowed principal.
        if let Err(e) = sessions.get_or_open_platform(&source, &starter).await {
            tracing::warn!(target = %target, source = %source, "replay: open source: {e}");
            continue;
        }
        // Label must match the original offer so the receiver dedups the
        // initial delivery and this replay as one cap (the bridge keys
        // its tool registry by label/handle). Prefer the label persisted
        // on the grant (offer_cap stores the override / display name);
        // fall back to the same default offer_cap would have used —
        // source grain display name, else instance id — for older grants
        // minted before the column existed.
        let label = row
            .offer_label
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| instance_display_name(db, &source).ok().flatten())
            .unwrap_or_else(|| source.clone());
        let (type_id, schema_bytes) = match darude_wire::schema_for_interface(&iface) {
            Some(p) => p,
            None => {
                tracing::warn!(iface = %iface, "replay: no schema for interface");
                continue;
            }
        };
        // Re-grant the same rights the original offer recorded, so a
        // restart/hibernation replay restores write access rather than
        // silently downgrading the cap to read-only.
        let row_rights: Vec<String> =
            serde_json::from_str(&row.rights_json).unwrap_or_default();
        let lp = super::lazy_provider::LazyProvider::direct(
            source.clone(),
            iface.clone(),
            starter.clone(),
            sessions.clone(),
            source_principal,
            row_rights,
        );
        let Some(offered_hook) = super::generic_caretaker::mint_caretaker(
            broker,
            &row,
            &iface,
            target,
            "auto-offer-replay",
            lp,
        ) else {
            tracing::warn!(cap = %row.id, "replay: mint_caretaker returned None");
            continue;
        };
        let mut req = accept_client.accept_request();
        {
            let mut oc = req.get().init_cap();
            oc.set_interface_id(type_id);
            oc.set_label(&label);
            oc.set_schema(schema_bytes);
            oc.reborrow().init_cap().set_as_capability(offered_hook);
        }
        if let Err(e) = req.send().promise.await {
            tracing::warn!(cap = %row.id, "replay: accept failed: {e}");
        } else {
            tracing::info!(
                target = %target, source = %source, iface = %iface,
                "powerbox: replayed cap"
            );
        }
    }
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
    Some(PrincipalKey {
        username: user.handle,
        display_name: user.display_name,
    })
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

/// The grain id an instance runs. Multi-grain packages instantiate
/// each grain as its own row; callers that need the instance's actual
/// `provides`/`requires` must resolve THIS grain, not the manifest's
/// primary grain. NULL (pre-multigrain rows) → the default "main".
pub fn read_grain_id_for_instance(db: &Db, instance_id: &str) -> Result<String> {
    db.with(|c| -> Result<String> {
        let g: Option<String> = c.query_row(
            "SELECT grain_id FROM app_instances WHERE id = ?1",
            rusqlite::params![instance_id],
            |r| r.get(0),
        )?;
        Ok(g.unwrap_or_else(|| crate::manifest::DEFAULT_GRAIN_ID.to_string()))
    })
}

/// Resolve the GrainConfig an instance actually runs: its manifest +
/// the grain matching the instance's stored grain_id. Falls back to
/// the primary grain if the stored id is missing from the manifest.
pub fn read_manifest_and_grain_for_instance(
    db: &Db,
    instance_id: &str,
) -> Result<(Manifest, String)> {
    let manifest = read_manifest_for_instance(db, instance_id)?;
    let grain_id = read_grain_id_for_instance(db, instance_id)
        .unwrap_or_else(|_| manifest.primary_grain().id.clone());
    Ok((manifest, grain_id))
}

pub fn read_manifest_for_instance(db: &Db, instance_id: &str) -> Result<Manifest> {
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

// End-to-end test for offer_cap. Stands up:
//   - in-memory DB with a source-grain manifest on disk advertising
//     `provides: wave.v1`,
//   - a ProvidersRegistry with a stub wave.v1 cap for the source
//     and a recording AcceptCap impl for the target,
// then runs offer_cap and checks the recording AcceptCap saw exactly
// one accept() call whose OpaqueCap carries the wave.v1 type id,
// the source-grain id as the label, and a non-empty CGR blob.

// Unit tests for offer_cap were keyed to the legacy
// ProvidersRegistry path; with session.sock as the only
// receiver path, an in-process target requires a real
// serve_sessions task on a temp socket. End-to-end coverage
// will return as proper integration tests. The slot-routing
// decision is pure and covered below.

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(logical: &str, rights: &[&str]) -> MatchingSlot {
        MatchingSlot {
            logical: logical.into(),
            required_rights: rights.iter().map(|s| s.to_string()).collect(),
            many: true,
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
        let g = m.primary_grain();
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
        let (fetch_id, fetch_schema) =
            darude_wire::schema_for_interface("web.fetch.v1").unwrap();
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
        let r = route_offer(Some("providers"), &c, &rights(&["complete"]), true, "llm.chat.v1");
        assert_eq!(r.unwrap().as_deref(), Some("providers"));
        // Missing right → hard error, never a downgrade or fallback.
        let r = route_offer(Some("providers"), &c, &rights(&[]), true, "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("complete"));
        // Unknown slot name → hard error.
        let r = route_offer(Some("nope"), &c, &rights(&["complete"]), true, "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("no requires slot"));
    }

    #[test]
    fn empty_slot_forces_tool_channel() {
        let c = vec![slot("providers", &[])];
        let r = route_offer(Some(""), &c, &rights(&[]), true, "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
    }

    #[test]
    fn auto_route_binds_single_unambiguous_slot() {
        let c = vec![slot("providers", &["complete"])];
        // One eligible slot, no accept channel → bind.
        let r = route_offer(None, &c, &rights(&["complete"]), false, "llm.chat.v1");
        assert_eq!(r.unwrap().as_deref(), Some("providers"));
        // No slots at all → accept channel.
        let r = route_offer(None, &[], &rights(&["complete"]), true, "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
        // A slot whose rights the offer doesn't cover isn't eligible —
        // falls through to the accept channel rather than downgrading.
        let r = route_offer(None, &c, &rights(&[]), true, "llm.chat.v1");
        assert_eq!(r.unwrap(), None);
    }

    #[test]
    fn auto_route_refuses_to_guess_when_ambiguous() {
        // Slot + accept channel both possible → the user decides.
        let c = vec![slot("providers", &[])];
        let r = route_offer(None, &c, &rights(&[]), true, "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("ambiguous"));
        // Two eligible slots → same, even without an accept channel.
        let c2 = vec![slot("a", &[]), slot("b", &[])];
        let r = route_offer(None, &c2, &rights(&[]), false, "llm.chat.v1");
        assert!(r.unwrap_err().to_string().contains("ambiguous"));
    }
}
