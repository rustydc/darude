// Powerbox-offer driver — the platform side of `AcceptCap.accept`.
//
// The receiver-side capnp interface (`AcceptCap`) lives in
// schemas/accept-cap.capnp. Any grain advertising
// `provides: accept_cap.v1` opts in to receiving caps offered by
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

use super::providers::ProvidersRegistry;
use super::session_pool::{PrincipalKey, SessionPool};
use crate::manifest::{parse as parse_manifest, Manifest};

/// One offer. Pulled out as a struct so the supervisor command
/// channel carries a single payload.
pub struct OfferParams {
    pub target: String,
    pub source: String,
    /// Which of the source's provided interfaces to introduce. None
    /// = pick the first non-acceptCap interface (the typical case
    /// for single-interface grains like wave). Used when the source
    /// advertises more than one offerable interface and the user
    /// wants to pick which.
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
    /// Offerer's username, used to bind the cap to that identity if
    /// it extends Personable (e.g. wave.v1 → withParticipant). The
    /// caretaker re-binds on every call so the binding survives
    /// source-grain hibernate/restart. None for non-user-initiated
    /// offers (auto-offer at launch, system-driven shares).
    pub offerer_username: Option<String>,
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
    providers: &ProvidersRegistry,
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

    // 1. Determine which of the source's provided interfaces to
    // introduce. If the caller pinned one, validate it's actually
    // advertised. Otherwise pick the first non-acceptCap entry —
    // the typical "I want to share this wave" case; the user can
    // explicitly pick `accept_cap.v1` to chain receivers (e.g. an
    // automation grain that introduces caps to a chat on the
    // user's behalf), but defaulting to it would surprise.
    let (manifest, source_grain_id) = read_manifest_and_grain_for_instance(db, &source)
        .with_context(|| format!("read manifest for source grain {source}"))?;
    let source_grain = manifest
        .grain(&source_grain_id)
        .unwrap_or_else(|| manifest.primary_grain());
    let advertised: Vec<&str> = source_grain
        .provides
        .iter()
        .map(|p| p.interface.as_str())
        .collect();
    let primary_iface = match params.interface.as_deref() {
        Some(iface) => {
            if !advertised.iter().any(|a| *a == iface) {
                return Err(anyhow!(
                    "source grain {source} does not advertise interface {iface}"
                ));
            }
            iface.to_string()
        }
        None => advertised
            .iter()
            .find(|iface| **iface != "accept_cap.v1")
            .ok_or_else(|| {
                anyhow!("source grain {source} has no non-acceptCap interface; pin one explicitly to offer accept_cap.v1")
            })?
            .to_string(),
    };

    // 2. Target's accept_cap (the receiver). The source cap is NOT
    // pulled raw — we wrap it in a caretaker below so all the
    // standard broker plumbing (audit, sever, save) applies.
    //
    // Make sure the receiver is up first: auto-offer at launch fires
    // right after the grains are told to start, possibly before the
    // chat grain finished its handshake, and the manual powerbox path
    // may target a hibernated grain. ensure_running waits for Ready;
    // we then poll the registry briefly because accept_cap.v1
    // registration can lag the readiness signal by a beat.
    starter.ensure_running(&target).await.ok();
    let target_accept_hook = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(hook) = providers.get(&target, "accept_cap.v1") {
                break hook;
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!("target {target} does not provide accept_cap.v1"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };

    // 3. Record a broker grant so the introduction shows up in the
    // audit trail and the user can revoke it later. Keyed by
    // display_tag = "powerbox:<source>" so the UI can recognize
    // powerbox-mediated grants. The new cap id becomes the parent
    // of the caretaker we mint below, so receiver-side calls
    // attribute to this grant.
    let intro_cap_id = broker.grant_capability(&GrantParams {
        subject_id: target.clone(),
        object_id: source.clone(),
        interface: primary_iface.clone(),
        rights: vec![],
        parent_id: params.parent_id.clone(),
        logical: None,
        display_tag: Some(format!("powerbox:{source}")),
        // Persist the offerer's identity so the replay-on-Ready path
        // can re-bind this cap to the same user after the receiver
        // hibernates (the cached LazyProvider with bind_as_user is
        // gone after a restart; the broker row is the durable source
        // of truth).
        offerer_username: params.offerer_username.clone(),
    })?;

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
        interface: primary_iface.clone(),
        rights_json: "[]".into(),
        parent_id: params.parent_id.clone(),
        logical: None,
        display_tag: Some(format!("powerbox:{source}")),
        offerer_username: params.offerer_username.clone(),
        created_at: 0,
        expires_at: None,
        revoked_at: None,
    };
    let lp = super::lazy_provider::LazyProvider::direct(
        source.clone(),
        primary_iface.clone(),
        providers.clone(),
        starter,
    );
    // When the offerer is known, prefer the session-handshake path:
    // the source grain receives (principal, rights) once at
    // connect-time and returns a cap already scoped to that
    // identity. No per-call Personable shim, no provider-registry
    // dance — and a grain that's been migrated to SessionBootstrap
    // doesn't need a Personable impl at all.
    let lp = match &params.offerer_username {
        Some(u) if !u.is_empty() => lp.with_session(
            sessions.clone(),
            PrincipalKey {
                username: u.clone(),
                display_name: lookup_display_name(db, u).unwrap_or_default(),
            },
            // TODO: thread share-grant rights through OfferParams.
            // Empty rights matches today's "offer the whole grain"
            // semantics; the grain factory ignores rights for now.
            Vec::new(),
        ),
        _ => lp,
    };
    let offered_hook = super::bootstrap::mint_caretaker(
        broker,
        &cap_row,
        &target,
        "powerbox", // session_id placeholder for audit attribution
        lp,
    )
    .ok_or_else(|| anyhow!("mint_caretaker returned None for {primary_iface}"))?;

    // 5. Construct the AcceptCap.accept call. The capnp method is
    // `accept(cap :OpaqueCap)`, so we fill the request's `cap`
    // field — an OpaqueCap struct — with the source's interface
    // id, label (source grain id), inline CGR bytes, and the
    // caretaker-wrapped cap.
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
/// the user re-launching the package. The launch handler still fires
/// offer_cap once at launch time to create the broker rows; this is the
/// replay path that keeps them honoured for the rest of the cluster's
/// lifetime.
///
/// Receivers should dedup on `(source_instance_id, interface)` so a
/// replay that overlaps the initial offer doesn't double-stash.
pub async fn replay_auto_offers_for_target(
    target: &str,
    db: &Db,
    broker: &Arc<Broker>,
    providers: &ProvidersRegistry,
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

    // We're called right after the target hit Ready, but provides
    // registration can lag readiness by a beat; poll briefly.
    let target_accept_hook = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(hook) = providers.get(target, "accept_cap.v1") {
                break Some(hook);
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let Some(target_accept_hook) = target_accept_hook else {
        // The grain doesn't advertise accept_cap.v1 (or hasn't yet).
        // Nothing to replay into — either it's not a receiver, or the
        // race lost.
        return Ok(());
    };
    let accept_client: accept_cap::Client = FromClientHook::new(target_accept_hook);

    for row in powerbox_rows {
        let source = row.object_id.clone();
        let iface = row.interface.clone();
        // Bring the source up if hibernated — offered caps route
        // through it, so the receiver's first call would wake it
        // anyway. Doing it here gives a clearer error if the source
        // is gone.
        if let Err(e) = starter.ensure_running(&source).await {
            tracing::warn!(target = %target, source = %source, "replay: ensure_running: {e}");
            continue;
        }
        let label = read_grain_id_for_instance(db, &source).unwrap_or_else(|_| source.clone());
        let (type_id, schema_bytes) = match darude_wire::schema_for_interface(&iface) {
            Some(p) => p,
            None => {
                tracing::warn!(iface = %iface, "replay: no schema for interface");
                continue;
            }
        };
        let lp = super::lazy_provider::LazyProvider::direct(
            source.clone(),
            iface.clone(),
            providers.clone(),
            starter.clone(),
        );
        let lp = match row.offerer_username.as_deref() {
            Some(u) if !u.is_empty() => lp.with_session(
                sessions.clone(),
                PrincipalKey {
                    username: u.to_string(),
                    display_name: lookup_display_name(db, u).unwrap_or_default(),
                },
                Vec::new(),
            ),
            _ => lp,
        };
        let Some(offered_hook) =
            super::bootstrap::mint_caretaker(broker, &row, target, "auto-offer-replay", lp)
        else {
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

/// End-to-end test for offer_cap. Stands up:
///   - in-memory DB with a source-grain manifest on disk advertising
///     `provides: wave.v1`,
///   - a ProvidersRegistry with a stub wave.v1 cap for the source
///     and a recording AcceptCap impl for the target,
/// then runs offer_cap and checks the recording AcceptCap saw exactly
/// one accept() call whose OpaqueCap carries the wave.v1 type id,
/// the source-grain id as the label, and a non-empty CGR blob.
#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;
    use capnp_rpc::{new_client, pry};
    use darude_wire::accept_cap_capnp::accept_cap as accept_cap_iface;
    use darude_wire::wave_v1_capnp::wave_v1 as wave_v1_iface;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use tokio::task::LocalSet;

    /// Records every accept() call so the test can introspect what
    /// OpaqueCap shape the offer delivered.
    #[derive(Default)]
    struct Recorded {
        iface_id: u64,
        label: String,
        schema_len: usize,
        called: bool,
    }

    struct RecordingAcceptCap(Rc<RefCell<Recorded>>);
    impl accept_cap_iface::Server for RecordingAcceptCap {
        fn accept(
            &mut self,
            params: accept_cap_iface::AcceptParams,
            _: accept_cap_iface::AcceptResults,
        ) -> Promise<(), capnp::Error> {
            let cap = pry!(pry!(params.get()).get_cap());
            let label = pry!(pry!(cap.get_label()).to_str()).to_string();
            let schema = pry!(cap.get_schema());
            let mut rec = self.0.borrow_mut();
            rec.iface_id = cap.get_interface_id();
            rec.label = label;
            rec.schema_len = schema.len();
            rec.called = true;
            Promise::ok(())
        }
    }

    struct StubProvider;
    // wave_v1 extends Personable; tests don't exercise withIdentity,
    // so an empty Personable::Server impl is enough to satisfy the
    // trait bound.
    impl darude_wire::personable_capnp::personable::Server for StubProvider {}
    impl wave_v1_iface::Server for StubProvider {}

    #[test]
    fn offer_cap_routes_through_accept_with_opaque_cap() {
        use capnp::capability::FromClientHook;
        use capnp::traits::HasTypeId;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            // 1. Write a stub manifest for the source grain so
            // read_manifest_for_instance can parse it. tempdir is
            // referenced as file:// in the package row below.
            let tmp = std::env::temp_dir()
                .join(format!("darude-offer-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: source-grain\nname: Source\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: wave.v1\n    rights: []\n",
            )
            .unwrap();

            // 2. DB: rows for app_packages + app_instances + objects
            // so the JOIN in read_manifest_for_instance succeeds and
            // grant_capability's bookkeeping is happy.
            let db = darude_broker::Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", tmp.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name,
                       state_path, route_path, status, created_at)
                     VALUES ('source-grain', 'pkg', 'src',
                       '/tmp', '/app/source-grain/', 'ready', 0)",
                    [],
                )
                .unwrap();
                for id in ["source-grain", "target-grain"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            // 3. ProvidersRegistry: source provides wave.v1, target
            // provides accept_cap.v1. Both stubs.
            let providers = ProvidersRegistry::new();
            let source_cap: wave_v1_iface::Client = new_client(StubProvider);
            providers.register("source-grain", "wave.v1", source_cap.into_client_hook());
            let recorded = Rc::new(RefCell::new(Recorded::default()));
            let target_cap: accept_cap_iface::Client =
                new_client(RecordingAcceptCap(recorded.clone()));
            providers.register(
                "target-grain",
                "accept_cap.v1",
                target_cap.into_client_hook(),
            );

            // 4. Fire the offer with a user-chosen label. The label
            // is what the LLM will eventually see as the tool-name
            // prefix, so the round-trip through OpaqueCap matters.
            offer_cap(
                OfferParams {
                    target: "target-grain".into(),
                    source: "source-grain".into(),
                    interface: None,
                    label: Some("lunch plans".into()),
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("offer should succeed");

            // 5. Verify the AcceptCap impl saw the offered cap with
            // the user-provided label intact.
            let rec = recorded.borrow();
            assert!(rec.called, "AcceptCap.accept was not called");
            assert_eq!(rec.label, "lunch plans");
            assert_eq!(
                rec.iface_id,
                <wave_v1_iface::Client as HasTypeId>::TYPE_ID,
                "OpaqueCap.interfaceId should be wave.v1's type id"
            );
            assert!(rec.schema_len > 0, "OpaqueCap.schema should be non-empty");

            // 6. Verify the broker recorded an audit-grant row.
            let caps = broker
                .list_capabilities_for_subject("target-grain")
                .unwrap();
            let powerbox_grants: Vec<_> = caps
                .iter()
                .filter(|c| c.interface == "wave.v1" && c.object_id == "source-grain")
                .collect();
            assert_eq!(powerbox_grants.len(), 1);
            assert_eq!(
                powerbox_grants[0].display_tag.as_deref(),
                Some("powerbox:source-grain")
            );

            // 7. Re-offer with no label: should fall back to the
            // source grain's app_instances.name ("src" above).
            // Release the immutable borrow first — the second
            // accept() call needs to borrow_mut on RefCell.
            drop(rec);
            offer_cap(
                OfferParams {
                    target: "target-grain".into(),
                    source: "source-grain".into(),
                    interface: None,
                    label: None,
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("second offer should succeed");
            let rec2 = recorded.borrow();
            assert_eq!(
                rec2.label, "src",
                "missing label should fall back to app_instances.name"
            );
        });
    }

    /// When the user re-shares a cap they hold via share-grant
    /// (not ownership), the introduction grant's parent_id chains
    /// back to the user's source-side cap. Revoking that cap
    /// transitively severs the introduction — same broker walk
    /// that handles every other share chain.
    #[test]
    fn parent_id_chains_introduction_to_users_source_grant() {
        use capnp::capability::FromClientHook;
        use capnp_rpc::new_client;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let tmp = std::env::temp_dir()
                .join(format!("darude-offer-parent-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: src\nname: Source\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: wave.v1\n    rights: []\n",
            )
            .unwrap();
            let db = darude_broker::Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", tmp.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name,
                       state_path, route_path, status, created_at)
                     VALUES ('source', 'pkg', 'src',
                       '/tmp', '/app/source/', 'ready', 0)",
                    [],
                )
                .unwrap();
                for id in ["source", "target"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            // The user's existing share-grant on the source. In
            // reality this would have been minted by the source's
            // owner via /api/instances/:id/share. Here we mint it
            // directly to stand in for that history.
            let user_grant = broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: "alice".into(),
                    object_id: "source".into(),
                    interface: "http.route.v1".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: None,
                    display_tag: Some("share-with-alice".into()),
                    offerer_username: None,
                })
                .unwrap();

            let providers = ProvidersRegistry::new();
            let source_cap: wave_v1_iface::Client = new_client(StubProvider);
            providers.register("source", "wave.v1", source_cap.into_client_hook());
            let recorded = Rc::new(RefCell::new(Recorded::default()));
            let target_cap: accept_cap_iface::Client =
                new_client(RecordingAcceptCap(recorded.clone()));
            providers.register("target", "accept_cap.v1", target_cap.into_client_hook());

            offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: None,
                    label: Some("lunch plans".into()),
                    parent_id: Some(user_grant.clone()),
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("offer should succeed");

            // The introduction grant's parent_id points at the
            // user's source-side grant. list_capabilities_for_subject
            // filters to bootstrap (parent_id IS NULL) rows, so we
            // query directly for the child.
            let intro_row: (String, Option<String>) = db.with(|c| {
                c.query_row(
                    "SELECT id, parent_id FROM capabilities
                     WHERE subject_id = 'target' AND object_id = 'source'
                       AND interface = 'wave.v1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
            });
            assert_eq!(intro_row.1.as_deref(), Some(user_grant.as_str()));

            // Sever the user's source-side grant. The transitive
            // walk should mark the introduction severed too.
            broker.sever(&user_grant, "test").unwrap();
            assert!(
                broker.is_severed(&intro_row.0),
                "introduction grant should be severed when its parent is"
            );
        });
    }

    /// When the source advertises multiple interfaces, the caller
    /// can pin which one to introduce via OfferParams.interface.
    /// Without a pin, the helper picks the first non-acceptCap one;
    /// with a pin, it uses that (and rejects bogus picks).
    #[test]
    fn explicit_interface_pins_which_capability_is_offered() {
        use capnp::capability::FromClientHook;
        use capnp_rpc::new_client;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            // Source manifest advertises BOTH wave.v1 (first) and
            // llm.chat.v1 (second). Without an explicit pick, the
            // helper goes with wave.v1; the test then pins to
            // llm.chat.v1 and checks the resulting OpaqueCap.
            let tmp = std::env::temp_dir()
                .join(format!("darude-offer-iface-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: multi\nname: Multi\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: wave.v1\n    rights: []\n\
                 \x20\x20- interface: llm.chat.v1\n    rights: []\n",
            )
            .unwrap();
            let db = darude_broker::Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", tmp.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name,
                       state_path, route_path, status, created_at)
                     VALUES ('source', 'pkg', 'multi',
                       '/tmp', '/app/source/', 'ready', 0)",
                    [],
                )
                .unwrap();
                for id in ["source", "target"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            // Register both interfaces under the same source grain
            // so each pick has a real cap to find.
            let providers = ProvidersRegistry::new();
            let wave_cap: wave_v1_iface::Client = new_client(StubProvider);
            providers.register("source", "wave.v1", wave_cap.into_client_hook());
            // For llm.chat.v1 we need a typed stub; reuse the
            // RecordingAcceptCap shape — any Server impl works,
            // but we want the right interface type. Wave's stub
            // satisfies a Wave shape; for chat we use the local
            // chat impl shape via a fresh stub.
            struct ChatStub;
            impl darude_wire::llm_chat_v1_capnp::llm_chat_v1::Server for ChatStub {}
            impl darude_wire::persistent_capnp::persistent::Server for ChatStub {}
            let chat_cap: darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client =
                new_client(ChatStub);
            providers.register("source", "llm.chat.v1", chat_cap.into_client_hook());

            let recorded = Rc::new(RefCell::new(Recorded::default()));
            let target_cap: accept_cap_iface::Client =
                new_client(RecordingAcceptCap(recorded.clone()));
            providers.register("target", "accept_cap.v1", target_cap.into_client_hook());

            // 1. Pin interface to llm.chat.v1 — the second advertised
            // entry — to prove it's not just first-wins.
            offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: Some("llm.chat.v1".into()),
                    label: Some("pinned chat".into()),
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("pinned offer should succeed");
            {
                let rec = recorded.borrow();
                use capnp::traits::HasTypeId;
                assert_eq!(
                    rec.iface_id,
                    <darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client as HasTypeId>::TYPE_ID,
                    "explicit interface pick should win over first-non-acceptCap"
                );
            }

            // 2. Pin an interface the source doesn't advertise →
            // error, with a message that includes the iface name.
            let err = offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: Some("shelf.v1".into()),
                    label: None,
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect_err("unadvertised interface should fail");
            assert!(
                err.to_string().contains("shelf.v1"),
                "error should mention the rejected interface: {err}"
            );

            // 3. Pin accept_cap.v1 explicitly. This is a legitimate
            // pattern: an automation grain holding a chat's
            // acceptCap can introduce caps to the chat without the
            // user clicking through the picker each time. The
            // platform allows it; we just don't default to it.
            // Register an acceptCap on the source for the lookup
            // to succeed, then add it to the manifest provides.
            let extra_target_recorded = Rc::new(RefCell::new(Recorded::default()));
            let extra_target_cap: accept_cap_iface::Client =
                new_client(RecordingAcceptCap(extra_target_recorded.clone()));
            providers.register(
                "source",
                "accept_cap.v1",
                extra_target_cap.into_client_hook(),
            );
            // Rewrite the manifest to also advertise accept_cap.v1.
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: multi\nname: Multi\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: wave.v1\n    rights: []\n\
                 \x20\x20- interface: llm.chat.v1\n    rights: []\n\
                 \x20\x20- interface: accept_cap.v1\n    rights: []\n",
            )
            .unwrap();
            offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: Some("accept_cap.v1".into()),
                    label: Some("source's acceptCap".into()),
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                std::rc::Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                std::rc::Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as std::rc::Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("offering accept_cap.v1 explicitly should be allowed");
            {
                use capnp::traits::HasTypeId;
                let rec = recorded.borrow();
                assert_eq!(
                    rec.iface_id,
                    <accept_cap_iface::Client as HasTypeId>::TYPE_ID,
                    "explicit accept_cap.v1 pick should land as that iface"
                );
            }
        });
    }

    /// Generic caretaker proves the membrane is now interface-
    /// agnostic: offer a wave.v1 cap (NO typed wave caretaker
    /// registered, NO `extends(Persistent)` on the wave schema)
    /// and the receiver can still call Persistent.save() via the
    /// typed cast. The save dispatch is routed by the generic
    /// caretaker's interface_id check, not by per-interface code.
    /// This is the "platform can't know about wave" property.
    #[test]
    fn offered_wave_cap_supports_save_via_generic_caretaker() {
        use capnp::capability::FromClientHook;
        use capnp_rpc::new_client;
        use darude_wire::persistent_capnp::persistent;
        use darude_wire::wave_v1_capnp::wave_v1;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;
        use tokio::task::LocalSet;

        struct WaveStub;
        impl darude_wire::personable_capnp::personable::Server for WaveStub {}
        impl wave_v1::Server for WaveStub {}

        struct Capture(Rc<RefCell<Option<wave_v1::Client>>>);
        impl darude_wire::accept_cap_capnp::accept_cap::Server for Capture {
            fn accept(
                &mut self,
                params: darude_wire::accept_cap_capnp::accept_cap::AcceptParams,
                _: darude_wire::accept_cap_capnp::accept_cap::AcceptResults,
            ) -> capnp::capability::Promise<(), capnp::Error> {
                let oc = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_cap());
                let inner: wave_v1::Client =
                    capnp_rpc::pry!(oc.get_cap().get_as_capability());
                *self.0.borrow_mut() = Some(inner);
                capnp::capability::Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            let tmp = std::env::temp_dir()
                .join(format!("darude-offer-generic-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: src\nname: Source\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: wave.v1\n    rights: []\n",
            )
            .unwrap();

            let db = darude_broker::Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", tmp.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name,
                       state_path, route_path, status, created_at)
                     VALUES ('source', 'pkg', 'src',
                       '/tmp', '/x/', 'ready', 0)",
                    [],
                )
                .unwrap();
                for id in ["source", "target"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            let providers = ProvidersRegistry::new();
            let wave_impl: wave_v1::Client = new_client(WaveStub);
            providers.register("source", "wave.v1", wave_impl.into_client_hook());
            let captured: Rc<RefCell<Option<wave_v1::Client>>> =
                Rc::new(RefCell::new(None));
            let target_cap: darude_wire::accept_cap_capnp::accept_cap::Client =
                new_client(Capture(captured.clone()));
            providers.register(
                "target",
                "accept_cap.v1",
                target_cap.into_client_hook(),
            );

            offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: None,
                    label: None,
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("offer should succeed");

            // Receiver casts the wave.v1 cap to Persistent and
            // calls save(). The generic caretaker's ClientHook
            // routes the call by interface_id, hits the Persistent
            // branch, mints a SturdyRef. With raw delivery this
            // would have hit WaveStub's (nonexistent) save and
            // failed; with no per-interface caretaker it works
            // anyway because the platform is interface-agnostic.
            let received = captured.borrow().clone().expect("accept fired");
            let persistent_view: persistent::Client =
                FromClientHook::new(received.into_client_hook());
            let save_resp = persistent_view
                .save_request()
                .send()
                .promise
                .await
                .expect("generic caretaker should route save");
            let token = save_resp.get().unwrap().get_token().unwrap().to_vec();
            assert!(!token.is_empty(), "token should be non-empty");

            // Sanity: the broker has a sturdy_refs row for our
            // token, pointing at the wave grain.
            let count: i64 = db.with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM sturdy_refs WHERE provider_id = 'source'
                     AND interface = 'wave.v1' AND owner_subject = 'target'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
            });
            assert_eq!(count, 1);
        });
    }

    /// Offered caps of an interface with a registered caretaker
    /// (llm.chat.v1) now arrive wrapped: the receiver can call
    /// cap.save() to mint a SturdyRef, and per-call audit applies.
    /// Pre-this-change those caps were raw hooks and save() hit the
    /// raw provider's default "unimplemented."
    #[test]
    fn offered_llm_cap_supports_save() {
        use capnp::capability::FromClientHook;
        use capnp_rpc::new_client;
        use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
        use darude_wire::persistent_capnp::persistent;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;
        use tokio::task::LocalSet;

        struct ChatStub;
        impl llm_chat_v1::Server for ChatStub {}
        impl darude_wire::persistent_capnp::persistent::Server for ChatStub {}

        // AcceptCap stub that grabs the offered cap into a RefCell
        // (as an LlmChatV1 client — get_as_capability needs a typed
        // FromClientHook target). The test re-casts to Persistent
        // afterward to call save().
        struct Capture(Rc<RefCell<Option<llm_chat_v1::Client>>>);
        impl darude_wire::accept_cap_capnp::accept_cap::Server for Capture {
            fn accept(
                &mut self,
                params: darude_wire::accept_cap_capnp::accept_cap::AcceptParams,
                _: darude_wire::accept_cap_capnp::accept_cap::AcceptResults,
            ) -> capnp::capability::Promise<(), capnp::Error> {
                let oc = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_cap());
                let inner: llm_chat_v1::Client =
                    capnp_rpc::pry!(oc.get_cap().get_as_capability());
                *self.0.borrow_mut() = Some(inner);
                capnp::capability::Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = LocalSet::new();
        local.block_on(&rt, async {
            // Manifest for the source advertises llm.chat.v1.
            let tmp = std::env::temp_dir()
                .join(format!("darude-offer-save-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            std::fs::write(
                tmp.join("darude.app.yaml"),
                "id: src\nname: Source\nversion: 0.0.0\n\
                 runtime:\n  type: command\n  command: [/bin/true]\n\
                 provides:\n  - interface: llm.chat.v1\n    rights: []\n",
            )
            .unwrap();

            let db = darude_broker::Db::memory().unwrap();
            db.with(|c| {
                c.execute(
                    "INSERT INTO app_packages (id, source_url, source_ref,
                       resolved_commit, manifest_json, created_at)
                     VALUES ('pkg', ?1, 'local', 'local', '{}', 0)",
                    rusqlite::params![format!("file://{}", tmp.display())],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name,
                       state_path, route_path, status, created_at)
                     VALUES ('source', 'pkg', 'src',
                       '/tmp', '/x/', 'ready', 0)",
                    [],
                )
                .unwrap();
                for id in ["source", "target"] {
                    c.execute(
                        "INSERT INTO objects (id, type, name, created_at)
                         VALUES (?1, 'instance', ?1, 0)",
                        rusqlite::params![id],
                    )
                    .unwrap();
                }
            });
            let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());

            let providers = ProvidersRegistry::new();
            let chat: llm_chat_v1::Client = new_client(ChatStub);
            providers.register("source", "llm.chat.v1", chat.into_client_hook());
            let captured: Rc<RefCell<Option<llm_chat_v1::Client>>> =
                Rc::new(RefCell::new(None));
            let target_cap: darude_wire::accept_cap_capnp::accept_cap::Client =
                new_client(Capture(captured.clone()));
            providers.register(
                "target",
                "accept_cap.v1",
                target_cap.into_client_hook(),
            );

            offer_cap(
                OfferParams {
                    target: "target".into(),
                    source: "source".into(),
                    interface: None,
                    label: None,
                    parent_id: None,
                    offerer_username: None,
                },
                &db,
                &broker,
                &providers,
                Rc::new(crate::rpc::session_pool::SessionPool::new(std::env::temp_dir())),
                Rc::new(crate::rpc::lazy_provider::NoopStarter)
                    as Rc<dyn crate::rpc::lazy_provider::InstanceStarter>,
            )
            .await
            .expect("offer should succeed");

            // The receiver got a CARETAKER-wrapped cap. Cast to
            // Persistent and call save(); the caretaker mints a
            // SturdyRef. With raw delivery this would have errored
            // with "unimplemented" because ChatStub's default save
            // returns that.
            let received = captured.borrow().clone().expect("accept fired");
            let persistent_view: persistent::Client =
                FromClientHook::new(received.into_client_hook());
            let save_resp = persistent_view
                .save_request()
                .send()
                .promise
                .await
                .expect("save on offered cap should succeed");
            let token = save_resp.get().unwrap().get_token().unwrap().to_vec();
            assert!(!token.is_empty());
        });
    }
}

/// Pull the human display name for a username out of the users
/// table. Threaded into the SessionBootstrap handshake so the grain
/// can render a sensible label without a second roundtrip. Returns
/// None on any error or missing row — the principal still works,
/// it just falls back to the username for display.
fn lookup_display_name(db: &Db, username: &str) -> Option<String> {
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
