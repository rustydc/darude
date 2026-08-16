// self.v1 — the reflective self-discovery handle (docs/self-discovery.md,
// "The `Self` metacap", migration step 2). The READ half:
//
//   held() — enumerate the caps this principal holds, as cap-detail entries
//            (rpc::discovery::enumerate_held over Broker::held_caps), each
//            with an INLINE live-but-lazy cap (vend_entry): a grant forwards
//            to its provider, a saved cap restores its sub-object at its real
//            interface on first CALL. Vending dials nothing, so listing wakes
//            no provider — for either kind.
//   get(label) — the same vend addressed by one label (schema packaged for
//            lowering), for a caller that wants one cap without the list.
//
// HELD, not rooted (docs/self-discovery.md, "Hold vs. rooted"): held()
// enumerates `subject`'s holdings — the shelf — never the delegation
// subtree, which drives sever/observe. Constructed per-session in
// SupervisorRequiresResolver and sever-anchored on the grant that delivered
// it (authority_cap_id), like the other platform-served caps.
//
// Deferred (later migration steps): watch() (needs broker listener handles —
// a grain re-enumerates per turn until then), the operations half
// (observe/sever/spawn/attenuate), and vending platform-synthesized caps
// through get() (those still arrive via requires).

use std::rc::Rc;
use std::sync::Arc;

use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_broker::{Broker, CapSource, Db};

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};
use capnp::private::capability::ClientHook;
use darude_wire::self_v1_capnp::self_;
use darude_wire::trigger_v1_capnp::trigger;

pub struct SelfImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    /// Whose authority this handle reflects — the principal whose held caps
    /// `held()` enumerates and `get()` vends. The discovery root.
    pub subject_id: String,
    /// The session principal, used to dial a provider for a grant that
    /// carries no offerer (mirrors the requires resolver's fallback).
    pub principal: PrincipalKey,
    /// Broker row anchoring sever for this handle.
    pub authority_cap_id: String,
    pub session_id: String,
    /// The rights vocabulary this Self grant carries (from its rights_json):
    /// `sever` / `observe` / … gate the matching operation. Empty = a
    /// read-only Self (discovery works; no operations).
    pub rights: Vec<String>,
    /// Supervisor context for vending the HEAVY platform-synthesized
    /// caps (spawn/shelf/user-notify/powerbox_request/self) through
    /// this handle — the pieces the resolver reads off the Supervisor
    /// that a bare SelfImpl doesn't otherwise carry. None (tests,
    /// attenuated vends) leaves those interfaces requires-only, the
    /// pre-context behavior.
    pub synth: Option<SynthCtx>,
}

/// See [`SelfImpl::synth`]. Cheap to clone: handles and small strings.
#[derive(Clone)]
pub struct SynthCtx {
    pub data_dir: std::path::PathBuf,
    pub cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>>,
    pub events: Option<crate::events::EventBus>,
    pub public_scheme: String,
    pub public_host: String,
    /// The platform's host-side fs.v1 watch registry, so a vended
    /// VolumeFsImpl's watch() can register (docs/fs-caps.md). None on
    /// context-less handles (tests).
    pub volume_watch: Option<std::rc::Rc<crate::rpc::volume_watch::VolumeWatchRegistry>>,
}

impl SelfImpl {
    fn check_severed(&self) -> Result<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Err(capnp::Error::failed(format!(
                "self: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        Ok(())
    }

    /// Gate an operation on the Self grant carrying its right (attenuation:
    /// "a Self without `sever` can't sever" — docs/self-discovery.md).
    fn require_right(&self, right: &str) -> Result<(), capnp::Error> {
        if self.rights.iter().any(|r| r == right) {
            Ok(())
        } else {
            Err(capnp::Error::failed(format!(
                "self: this handle lacks the `{right}` right"
            )))
        }
    }

    /// Recover the broker cap id behind a caller-passed cap and verify it is
    /// in the caller's ROOTED subtree — the shared targeting + authorization
    /// gate for every operation (docs/self-discovery.md). A raw (non-membrane)
    /// cap, or one outside the caller's subtree, is refused.
    fn target_cap_id(
        &self,
        hook: &dyn capnp::private::capability::ClientHook,
    ) -> Result<String, capnp::Error> {
        let cap_id = super::spawner::caretaker_row_id(hook).ok_or_else(|| {
            capnp::Error::failed("self: target is not a platform caretaker".into())
        })?;
        let rooted = self
            .broker
            .is_rooted_by(&self.subject_id, &cap_id)
            .map_err(|e| capnp::Error::failed(format!("self: rooted check: {e}")))?;
        if !rooted {
            return Err(capnp::Error::failed(format!(
                "self: {cap_id} is not in your rooted subtree — you can only act on \
                 authority you granted"
            )));
        }
        Ok(cap_id)
    }

    /// Vend the live-but-LAZY cap for a discovered entry — the shared core of
    /// held()'s inline cap and get(). A grant becomes a caretaker over its
    /// provider; a SAVED cap becomes a caretaker over a *restore-backed*
    /// provider (LazyProvider::sub_object), so calling it wakes the provider
    /// and restore()s the sub-object at its REAL interface. Neither dials
    /// anything until called — enumerating wakes nothing. None for a
    /// platform-synthesized cap (served by platformd, acquired via requires,
    /// not vendable through Self) or a vend failure.
    fn vend_entry(&self, entry: &darude_broker::CapDetail) -> Option<Box<dyn ClientHook>> {
        let interface = entry.interface.as_deref()?;
        match entry.source {
            CapSource::Saved => self.vend_saved(entry, interface),
            CapSource::Grant => {
                if interface == crate::shelves::SHELVES_IFACE {
                    // A NAMED shelf shared with this grain (docs/shelves.md,
                    // agent leg): platform-served like a synth, but ordinary
                    // shareable authority — deliberately NOT in
                    // is_platform_synth, so it lands in the stash and
                    // lowers as a tool.
                    self.vend_named_shelf(entry)
                } else if interface == crate::volumes::FS_IFACE {
                    // An fs.v1 share (docs/fs-caps.md), lowered as an agent
                    // tool. Two providers wear the SAME interface, so split
                    // by the object — exactly as the mount plane does:
                    //   - a platform VOLUME (object is a volumes row):
                    //     platform-served, like shelves.v1 — build a
                    //     VolumeFsImpl over its directory.
                    //   - a GRAIN-served face (object is a provider grain,
                    //     e.g. remote-host's fs.v1 second face): dial the
                    //     provider like any cross-grain grant. Routing it to
                    //     vend_volume_fs would build a VolumeFsImpl over a
                    //     nonexistent volume dir — the multiple-faces tension.
                    if crate::volumes::get_volume(&self.db, &entry.object_id)
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        self.vend_volume_fs(entry)
                    } else {
                        self.vend_grant(entry, interface)
                    }
                } else if super::is_platform_synth(interface) {
                    // Platform-served: vend the same impl the resolver does
                    // (for the caps this handle can build); the rest stay
                    // requires-only (None).
                    self.vend_synth(entry, interface)
                } else {
                    self.vend_grant(entry, interface)
                }
            }
        }
    }

    /// Vend the shelf-scoped server for a `shelves.v1` share grant
    /// (object = the shelf id). Needs the SynthCtx for ShelfCtx's
    /// supervisor half — a context-less handle lists it capless.
    fn vend_named_shelf(&self, entry: &darude_broker::CapDetail) -> Option<Box<dyn ClientHook>> {
        let ctx = self.synth.as_ref()?;
        let c: darude_wire::shelf_capnp::shelf::Client =
            capnp_rpc::new_client(super::shelf::NamedShelfImpl {
                ctx: super::shelf::ShelfCtx {
                    db: self.db.clone(),
                    broker: self.broker.clone(),
                    sessions: self.sessions.clone(),
                    starter: self.starter.clone(),
                    data_dir: ctx.data_dir.clone(),
                    cmd_tx: ctx.cmd_tx.clone(),
                    events: ctx.events.clone(),
                    public_scheme: ctx.public_scheme.clone(),
                    public_host: ctx.public_host.clone(),
                },
                shelf_id: entry.object_id.clone(),
                holder_instance_id: self.subject_id.clone(),
                authority_cap_id: entry.cap_id.clone(),
                session_id: self.session_id.clone(),
            });
        Some(c.into_client_hook())
    }

    /// Vend the volume-rooted fs.v1 server for an `fs.v1` share grant
    /// (object = the volume id). Needs the SynthCtx for data_dir — a
    /// context-less handle lists the entry capless, like shelves.
    fn vend_volume_fs(&self, entry: &darude_broker::CapDetail) -> Option<Box<dyn ClientHook>> {
        let ctx = self.synth.as_ref()?;
        let root = crate::volumes::volume_dir(&ctx.data_dir, &entry.object_id);
        let c: darude_wire::fs_v1_capnp::fs_v1::Client =
            capnp_rpc::new_client(super::volume::VolumeFsImpl {
                db: self.db.clone(),
                broker: self.broker.clone(),
                root,
                volume_id: entry.object_id.clone(),
                authority_cap_id: entry.cap_id.clone(),
                watch_reg: ctx.volume_watch.clone(),
            });
        Some(c.into_client_hook())
    }

    fn vend_grant(&self, entry: &darude_broker::CapDetail, interface: &str) -> Option<Box<dyn ClientHook>> {
        let row = self.broker.get_capability(&entry.cap_id).ok().flatten()?;
        // Dial as the offerer for an offered cap, else as the session
        // principal — the requires resolver's exact rule.
        let source_principal = match row.offerer_username.as_deref() {
            Some(u) if !u.is_empty() => PrincipalKey {
                username: u.to_string(),
                display_name: super::offer::lookup_display_name(&self.db, u).unwrap_or_default(),
            },
            _ => self.principal.clone(),
        };
        // A crossing-minted row with an eager recreate key (its own, or
        // an ancestor's — the delegation chain wraps ONE underlying cap)
        // is a complete rebuild recipe: vend it RESTORE-BACKED, exactly
        // like a saved cap, so the holder gets the sub-object back after
        // either side's restart (docs/membrane-completion.md, stage 3
        // holder-side re-vend). row.object_id is the cap's hosting vat.
        let provider = match self.broker.restore_key_for(&entry.cap_id).ok().flatten() {
            Some(key) => LazyProvider::sub_object(
                row.object_id.clone(),
                interface.to_string(),
                key,
                self.starter.clone(),
                self.sessions.clone(),
                source_principal,
                entry.rights.clone(),
            ),
            None => LazyProvider::direct(
                row.object_id.clone(),
                interface.to_string(),
                self.starter.clone(),
                self.sessions.clone(),
                source_principal,
                entry.rights.clone(),
            ),
        };
        mint_caretaker(&self.broker, &row, interface, &self.subject_id, &self.session_id, provider)
    }

    fn vend_saved(&self, entry: &darude_broker::CapDetail, interface: &str) -> Option<Box<dyn ClientHook>> {
        self.vend_token(entry.token.as_deref()?, interface)
    }

    /// The token-addressed core of vend_saved: re-derive a live cap from
    /// a saved-cap token at `interface`. Also serves `restore(token)`.
    fn vend_token(&self, token: &str, interface: &str) -> Option<Box<dyn ClientHook>> {
        use base64::Engine;
        // The SturdyRef backs the restore: (provider, real interface,
        // sub-object key, sever anchor). Live-filtered — a severed ref is
        // gone. The provider is NOT dialed here; the caretaker restores on
        // first call, so listing wakes nothing.
        let row = self.broker.restore_sturdy_ref_privileged(token).ok().flatten()?;
        let anchor = self.broker.get_capability(row.parent_cap_id.as_deref()?).ok().flatten()?;
        let provider = match row.object_id.as_deref() {
            Some(b64) => {
                let obj = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64).ok()?;
                LazyProvider::sub_object(
                    row.provider_id.clone(),
                    interface.to_string(),
                    obj,
                    self.starter.clone(),
                    self.sessions.clone(),
                    self.principal.clone(),
                    Vec::new(),
                )
            }
            // A whole-bootstrap saved ref (no sub-object): dial its interface.
            None => LazyProvider::direct(
                row.provider_id.clone(),
                interface.to_string(),
                self.starter.clone(),
                self.sessions.clone(),
                self.principal.clone(),
                Vec::new(),
            ),
        };
        mint_caretaker(&self.broker, &anchor, interface, &self.subject_id, &self.session_id, provider)
    }

    /// Vend a PLATFORM-SYNTHESIZED cap (served by platformd, not a provider
    /// grain) the same way the requires resolver does, so a grain can pull
    /// its platform managers through Self instead of only receiving them as
    /// pushed requires (docs/self-discovery.md, retiring the requires push).
    /// The simple caps (delegate/saver/…) need only broker + holder + the
    /// grant's own cap id; the HEAVY ones (spawn/shelf/user-notify/self/
    /// powerbox_request) additionally need the supervisor context in
    /// `self.synth` — a handle minted without a SynthCtx (tests, attenuated
    /// re-vends) leaves them requires-only (None). `entry.cap_id` is the
    /// grant each impl anchors on; scopes/rights come from that grant row,
    /// exactly as the resolver reads them.
    fn vend_synth(&self, entry: &darude_broker::CapDetail, interface: &str) -> Option<Box<dyn ClientHook>> {
        let auth = entry.cap_id.clone();
        let hook = match interface {
            "delegate.v1" => {
                let c: darude_wire::delegate_v1_capnp::delegate::Client =
                    capnp_rpc::new_client(super::delegate::DelegateImpl {
                        broker: self.broker.clone(),
                        holder_instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                    });
                c.into_client_hook()
            }
            "schedule.v1" => {
                let c: darude_wire::schedule_v1_capnp::schedule::Client =
                    capnp_rpc::new_client(super::schedule::ScheduleImpl {
                        broker: self.broker.clone(),
                        holder_instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                    });
                c.into_client_hook()
            }
            "saver.v1" => {
                let c: darude_wire::saver_capnp::saver::Client =
                    capnp_rpc::new_client(super::schedule::SaverImpl {
                        broker: self.broker.clone(),
                        holder_instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                    });
                c.into_client_hook()
            }
            "deliver.v1" => {
                let c: darude_wire::schedule_v1_capnp::deliver::Client =
                    capnp_rpc::new_client(super::triggers::DeliverImpl {
                        db: self.db.clone(),
                        broker: self.broker.clone(),
                        sessions: self.sessions.clone(),
                        starter: self.starter.clone(),
                        authority_cap_id: auth,
                    });
                c.into_client_hook()
            }
            // -- The HEAVY synths: need supervisor context (SynthCtx).
            // Each mirrors the requires resolver's construction exactly,
            // anchored on THIS grant's cap id and rights.
            "spawn.v1" => {
                let ctx = self.synth.as_ref()?;
                let scope = super::spawner::SpawnScope::from_rights(
                    entry.rights.iter().map(|s| s.as_str()),
                );
                let c: darude_wire::spawn_capnp::spawn::Client =
                    capnp_rpc::new_client(super::spawner::SpawnImpl {
                        db: self.db.clone(),
                        broker: self.broker.clone(),
                        sessions: self.sessions.clone(),
                        starter: self.starter.clone(),
                        data_dir: ctx.data_dir.clone(),
                        spawner_instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                        scope,
                        session_id: self.session_id.clone(),
                    });
                c.into_client_hook()
            }
            "user-notify.v1" => {
                let ctx = self.synth.as_ref()?;
                let push = std::sync::Arc::new(crate::push::PushCtx::from_parts(
                    &ctx.data_dir,
                    &ctx.public_scheme,
                    &ctx.public_host,
                ));
                let c: darude_wire::user_notify_v1_capnp::user_notify_v1::Client =
                    capnp_rpc::new_client(super::notify::NotifyImpl {
                        db: self.db.clone(),
                        broker: self.broker.clone(),
                        instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                        push,
                        limiter: super::notify::global_limiter(),
                    });
                c.into_client_hook()
            }
            "powerbox_request.v1" => {
                let ctx = self.synth.as_ref()?;
                let c: darude_wire::powerbox_request_capnp::powerbox_request::Client =
                    capnp_rpc::new_client(super::powerbox::PowerboxRequestImpl {
                        db: self.db.clone(),
                        broker: self.broker.clone(),
                        instance_id: self.subject_id.clone(),
                        authority_cap_id: auth,
                        events: ctx.events.clone(),
                    });
                c.into_client_hook()
            }
            "shelf.v1" => {
                let ctx = self.synth.as_ref()?;
                let c: darude_wire::shelf_capnp::shelf::Client =
                    capnp_rpc::new_client(super::shelf::ShelfImpl {
                        ctx: super::shelf::ShelfCtx {
                            db: self.db.clone(),
                            broker: self.broker.clone(),
                            sessions: self.sessions.clone(),
                            starter: self.starter.clone(),
                            data_dir: ctx.data_dir.clone(),
                            cmd_tx: ctx.cmd_tx.clone(),
                            events: ctx.events.clone(),
                            public_scheme: ctx.public_scheme.clone(),
                            public_host: ctx.public_host.clone(),
                        },
                        // The shelf grant's object_id names WHOSE shelf
                        // (the grain's owner at grant time).
                        user_id: entry.object_id.clone(),
                        authority_cap_id: auth,
                        session_id: self.session_id.clone(),
                    });
                c.into_client_hook()
            }
            "self.v1" => {
                // A Self can vend a Self: same subject, anchored on the
                // enumerated grant and carrying ITS rights (which may be
                // narrower than this handle's).
                let c: self_::Client = capnp_rpc::new_client(SelfImpl {
                    db: self.db.clone(),
                    broker: self.broker.clone(),
                    sessions: self.sessions.clone(),
                    starter: self.starter.clone(),
                    subject_id: self.subject_id.clone(),
                    principal: self.principal.clone(),
                    authority_cap_id: auth,
                    session_id: self.session_id.clone(),
                    rights: entry.rights.clone(),
                    synth: self.synth.clone(),
                });
                c.into_client_hook()
            }
            _ => return None,
        };
        Some(hook)
    }

    /// Project one CapDetail into an Entry builder, vending its
    /// live-but-lazy inline cap. Shared by the slot-binding and stash
    /// halves of held(). Nothing is dialed here — the cap is a lazy
    /// caretaker (null when this handle can't vend it through Self: a
    /// heavy platform-synth manager on a handle without a SynthCtx).
    fn fill_entry(&self, mut ent: self_::entry::Builder<'_>, c: &darude_broker::CapDetail) {
        ent.set_label(c.label.as_deref().unwrap_or(""));
        if let Some(iface) = c.interface.as_deref() {
            ent.set_interface(iface);
            if let Some((iface_id, _)) = darude_wire::schema_for_interface(iface) {
                ent.set_interface_id(iface_id);
            }
        }
        let mut rights = ent.reborrow().init_rights(c.rights.len() as u32);
        for (j, r) in c.rights.iter().enumerate() {
            rights.set(j as u32, r.as_str());
        }
        ent.set_source(match c.source {
            CapSource::Grant => self_::Source::Grant,
            CapSource::Saved => self_::Source::Saved,
        });
        ent.set_offerer(c.offerer_username.as_deref().unwrap_or(""));
        ent.set_tag(c.display_tag.as_deref().unwrap_or(""));
        if let Some(hook) = self.vend_entry(c) {
            ent.init_cap().set_as_capability(hook);
        }
    }

    /// The declared SLOTS of this principal — manifest requires
    /// first (name-ordered via the BTreeMap, so held() is
    /// deterministic), then the RUNTIME claims (GrainCtl.declareSlot,
    /// name-ordered rows), manifest winning name collisions. Each is
    /// (name, interface, rights, many); a runtime-claimed untyped
    /// slot carries interface "". A principal with no manifest and no
    /// claims (a user) has none.
    fn declared_slots(&self) -> Vec<(String, String, Vec<String>, bool)> {
        use crate::manifest::Requirement;
        let mut out: Vec<(String, String, Vec<String>, bool)> =
            match super::offer::read_manifest_for_instance(&self.db, &self.subject_id) {
                Ok(manifest) => manifest
                    .grain
                    .requires
                    .iter()
                    .filter_map(|(logical, req)| match req {
                        Requirement::Interface { interface, rights, many, .. } => Some((
                            logical.clone(),
                            interface.clone(),
                            rights.clone(),
                            *many,
                        )),
                        Requirement::Egress { .. } => None,
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
        for c in self.broker.list_slot_claims(&self.subject_id).unwrap_or_default() {
            if !out.iter().any(|(name, ..)| *name == c.name) {
                out.push((c.name, c.interface, c.rights, c.many));
            }
        }
        out
    }
}

impl darude_wire::introspectable_capnp::introspectable::Server for SelfImpl {
    fn what_am_i(
        &mut self,
        _: darude_wire::introspectable_capnp::introspectable::WhatAmIParams,
        mut results: darude_wire::introspectable_capnp::introspectable::WhatAmIResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::traits::HasTypeId;
        results.get().set_interface_id(self_::Client::TYPE_ID);
        Promise::ok(())
    }
}

impl self_::Server for SelfImpl {
    fn held(
        &mut self,
        _: self_::HeldParams,
        mut results: self_::HeldResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        // The owner sees its whole shelf; rights-filtering is a query knob on
        // enumerate_held for attenuated sessions (unused here for now).
        let caps = pry!(super::discovery::enumerate_held(&self.db, &self.broker, &self.subject_id, &[])
            .map_err(|e| capnp::Error::failed(format!("self.held: {e:#}"))));

        // Partition: a grant whose `logical` names a DECLARED slot is that
        // slot's binding; everything else — offered tools, delegated and
        // displaced caps, saved caps, and orphaned bindings whose slot left
        // the manifest — is the stash. EXCEPT platform-synthesized grants:
        // those are slot machinery (spawn, shelf, notify, self …), visible
        // only as slot bindings. An undeclared one never falls into the
        // stash — consumers lower the stash into model-facing tools, and a
        // raw platform manager must not become an LLM tool by accident.
        // (get() by label still vends it; it's hidden, not revoked.)
        let declared = self.declared_slots();
        let mut bindings: std::collections::BTreeMap<&str, Vec<&darude_broker::CapDetail>> =
            std::collections::BTreeMap::new();
        let mut stash: Vec<&darude_broker::CapDetail> = Vec::new();
        for c in &caps {
            let slot = c
                .logical
                .as_deref()
                .filter(|l| declared.iter().any(|(name, ..)| name == l));
            match slot {
                Some(l) => bindings.entry(l).or_default().push(c),
                None if c.source == CapSource::Grant
                    && c.interface.as_deref().is_some_and(super::is_platform_synth) => {}
                None => stash.push(c),
            }
        }

        // TEMP-DIAG: budget-e2e spawn pull investigation.
        tracing::info!(
            subject = %self.subject_id,
            slots = ?declared.iter().map(|(n, ..)| n.as_str()).collect::<Vec<_>>(),
            bindings = ?bindings.iter().map(|(k, v)| (*k, v.len())).collect::<Vec<_>>(),
            stash = stash.len(),
            "held() projection"
        );
        let mut out = results.get();
        {
            let mut slots = out.reborrow().init_slots(declared.len() as u32);
            for (i, (name, interface, rights, many)) in declared.iter().enumerate() {
                let mut s = slots.reborrow().get(i as u32);
                s.set_name(name);
                s.set_interface(interface);
                if let Some((iface_id, _)) = darude_wire::schema_for_interface(interface) {
                    s.set_interface_id(iface_id);
                }
                let mut r = s.reborrow().init_rights(rights.len() as u32);
                for (j, right) in rights.iter().enumerate() {
                    r.set(j as u32, right.as_str());
                }
                s.set_many(*many);
                let bound = bindings.get(name.as_str()).map(|v| v.as_slice()).unwrap_or(&[]);
                let mut bl = s.init_bindings(bound.len() as u32);
                for (j, c) in bound.iter().enumerate() {
                    self.fill_entry(bl.reborrow().get(j as u32), c);
                }
            }
        }
        let mut list = out.init_entries(stash.len() as u32);
        for (i, c) in stash.iter().enumerate() {
            self.fill_entry(list.reborrow().get(i as u32), c);
        }
        Promise::ok(())
    }

    fn get(
        &mut self,
        params: self_::GetParams,
        mut results: self_::GetResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let label = pry!(pry!(pry!(params.get()).get_label()).to_str()).to_string();
        let caps = pry!(super::discovery::enumerate_held(&self.db, &self.broker, &self.subject_id, &[])
            .map_err(|e| capnp::Error::failed(format!("self.get: {e:#}"))));
        let Some(entry) = caps.into_iter().find(|c| c.label.as_deref() == Some(label.as_str())) else {
            results.get().set_found(false);
            return Promise::ok(());
        };
        let interface = entry.interface.clone().unwrap_or_default();
        // get() is held()'s inline vend, addressed by label — a caller that
        // wants one cap without the list (schema packaged for lowering).
        // found=false for a cap this handle can't vend (a heavy
        // platform-synth manager on a handle without a SynthCtx).
        let Some(hook) = self.vend_entry(&entry) else {
            results.get().set_found(false);
            return Promise::ok(());
        };
        let mut r = results.get();
        if let Some((iface_id, schema)) = darude_wire::schema_for_interface(&interface) {
            r.set_interface_id(iface_id);
            r.set_schema(schema);
        }
        r.set_found(true);
        r.init_cap().set_as_capability(hook);
        Promise::ok(())
    }

    fn announce(
        &mut self,
        params: self_::AnnounceParams,
        _results: self_::AnnounceResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let p = pry!(params.get());
        let name = pry!(pry!(p.get_name()).to_str()).to_string();
        let interface_id = p.get_interface_id();
        let schema = pry!(p.get_schema());
        if name.is_empty() || interface_id == 0 || schema.is_empty() {
            return Promise::err(capnp::Error::failed(
                "announce needs a name, a non-zero interface id, and schema bytes".into(),
            ));
        }
        // A CLAIM by this Self's subject (docs/grain-abi-v2.md): keyed
        // (grain, name), so re-announcing upserts and other grains'
        // claims on the same name coexist. Platform-SEEDED interfaces
        // claim the fact without the bytes — the boot registry is
        // their authority; merely-compiled app interfaces still ship
        // theirs. The live registry still replaces bytes only under
        // the same id (schema evolution on redeploy).
        let claim_bytes: &[u8] =
            if darude_wire::platform_seeded(&name) { &[] } else { schema };
        pry!(self
            .broker
            .record_interface_claim(&self.subject_id, &name, interface_id, claim_bytes)
            .map_err(|e| capnp::Error::failed(format!("announce: {e}"))));
        if !darude_wire::reregister_schema(&name, interface_id, schema.to_vec()) {
            return Promise::err(capnp::Error::failed(format!(
                "announce: {name} already names a different interface"
            )));
        }
        // Freshness nudge: evict + reopen this grain's cached sessions
        // (the RebindRequires machinery), so a session opened before
        // the announce can't keep serving a stale provides map. Only
        // this grain's sessions — self-inflicted, never cross-grain.
        if let Some(tx) = self.synth.as_ref().and_then(|c| c.cmd_tx.clone()) {
            let _ = tx.send(crate::state::SupervisorCmd::RebindRequires {
                instance_id: self.subject_id.clone(),
            });
        }
        tracing::info!(grain = %self.subject_id, interface = %name, "self.announce registered");
        Promise::ok(())
    }

    fn retract(
        &mut self,
        params: self_::RetractParams,
        _results: self_::RetractResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        if name.is_empty() {
            return Promise::err(capnp::Error::failed("retract needs a name".into()));
        }
        // Only the caller's OWN claim can be retracted — the key is
        // (subject, name), so this cannot touch another grain's claim
        // on the same name. Idempotent; live sessions keep serving
        // (the claim gates future pins, not existing grants).
        pry!(self
            .broker
            .retract_interface_claim(&self.subject_id, &name)
            .map_err(|e| capnp::Error::failed(format!("retract: {e}"))));
        tracing::info!(grain = %self.subject_id, interface = %name, "self.retract");
        Promise::ok(())
    }

    fn restore(
        &mut self,
        params: self_::RestoreParams,
        mut results: self_::RestoreResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let token = pry!(pry!(pry!(params.get()).get_token()).to_str()).to_string();
        // AUTHORITY: only the holder's OWN saved tokens restore. The
        // saved_caps registry is the source of truth for "who holds
        // this token" — anyone else's token is found=false, never an
        // oracle for whether it exists.
        let owned = self
            .broker
            .list_saved_caps(&self.subject_id)
            .ok()
            .map(|rows| rows.iter().any(|r| r.token == token))
            .unwrap_or(false);
        if !owned {
            results.get().set_found(false);
            return Promise::ok(());
        }
        // Dead SturdyRef (severed/forgotten provider side): GC the
        // registry row and report not-found — the same cleanup the
        // pushed re-vend performed.
        let Some(row) = self.broker.restore_sturdy_ref_privileged(&token).ok().flatten() else {
            let _ = self.broker.delete_saved_cap(&self.subject_id, &token);
            results.get().set_found(false);
            return Promise::ok(());
        };
        // A trigger token restores as the wakeup-policy-aware durable
        // trigger — fire() re-derives the live cap and lets the Sink's
        // policy decide queue-vs-wake — exactly what the handshake's
        // retired `restored` push handed back. Anything else restores at its
        // real interface via the generic restore-backed caretaker.
        let hook = if row.interface == "trigger.v1" {
            super::triggers::DurableTriggerHook::new(
                self.subject_id.clone(),
                token.clone(),
                row.parent_cap_id.clone(),
                self.db.clone(),
                self.broker.clone(),
                self.sessions.clone(),
                self.starter.clone(),
            )
        } else {
            let Some(h) = self.vend_token(&token, &row.interface) else {
                results.get().set_found(false);
                return Promise::ok(());
            };
            h
        };
        let mut r = results.get();
        r.set_found(true);
        r.init_cap().set_as_capability(hook);
        Promise::ok(())
    }

    fn watch(
        &mut self,
        params: self_::WatchParams,
        _results: self_::WatchResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let cb: trigger::Client = pry!(pry!(params.get()).get_cb());
        let subject = self.subject_id.clone();

        // A broker event listener (Send) can't hold the !Send Trigger cap or
        // await, so it bridges over an mpsc to a LocalSet task that owns the
        // cap and fires it. The Subscription lives in that task; when the cap
        // dies (grain gone/hibernated) the fire fails, the task ends, and the
        // Subscription drops — deregistering the listener. No leak, no wake.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let sub = self.broker.subscribe(move |ev| {
            let hit = match ev {
                // A cap granted TO me — a new tool/share appeared.
                darude_broker::BrokerEvent::Mint { subject_id, .. } => *subject_id == subject,
                // A revoke somewhere — coarse: re-enumerate to see if it was
                // mine (severs are rare; the poke is cheap).
                darude_broker::BrokerEvent::Sever { .. } => true,
                _ => false,
            };
            if hit {
                // Receiver gone (task ended) => ignore.
                let _ = tx.send(());
            }
        });

        tokio::task::spawn_local(async move {
            // Move the Subscription in so it lives exactly as long as the
            // firing loop; dropping it here deregisters the listener.
            let _sub = sub;
            while rx.recv().await.is_some() {
                // Coalesce a burst into one poke (a busy authority shouldn't
                // fire N re-enumerates).
                while rx.try_recv().is_ok() {}
                let mut req = cb.trigger_request();
                req.get().init_payloads(0);
                if req.send().promise.await.is_err() {
                    // The callback is dead (holder gone). Stop watching.
                    break;
                }
            }
        });
        Promise::ok(())
    }

    fn sever(
        &mut self,
        params: self_::SeverParams,
        _results: self_::SeverResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        pry!(self.require_right("sever"));
        let target: self_::Client =
            pry!(pry!(params.get()).get_target().get_as_capability());
        let hook = FromClientHook::into_client_hook(target);
        let cap_id = pry!(self.target_cap_id(&*hook));
        pry!(self
            .broker
            .sever(&cap_id, "self.sever")
            .map_err(|e| capnp::Error::failed(format!("self.sever: {e}"))));
        Promise::ok(())
    }

    fn observe(
        &mut self,
        params: self_::ObserveParams,
        _results: self_::ObserveResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        pry!(self.require_right("observe"));
        let p = pry!(params.get());
        let capture = p.get_capture();
        let gate = p.get_gate();
        // The target grant to observe (must be in my rooted subtree).
        let target: self_::Client = pry!(p.get_target().get_as_capability());
        let target_hook = FromClientHook::into_client_hook(target);
        let target_cap_id = pry!(self.target_cap_id(&*target_hook));
        // The observer grain, recovered from the passed observer cap.
        let observer = pry!(p.get_observer());
        let observer_hook = FromClientHook::into_client_hook(observer);
        let Some(observer_cap_id) = super::spawner::caretaker_row_id(&*observer_hook) else {
            return Promise::err(capnp::Error::failed(
                "self.observe: observer is not a platform caretaker".into(),
            ));
        };
        let observer_instance = match self.broker.get_capability(&observer_cap_id) {
            Ok(Some(row)) => row.object_id,
            _ => {
                return Promise::err(capnp::Error::failed(
                    "self.observe: observer cap row is gone".into(),
                ))
            }
        };

        let broker = self.broker.clone();
        let sessions = self.sessions.clone();
        let starter = self.starter.clone();
        Promise::from_future(async move {
            // Validate the observer actually exports observer.v1 before
            // minting a token that couldn't restore (the admin attach's rule).
            let session = sessions
                .get_or_open_platform(&observer_instance, &starter)
                .await
                .map_err(|e| capnp::Error::failed(format!("self.observe: open observer: {e}")))?;
            if session.get("observer.v1").is_none() {
                return Err(capnp::Error::failed(format!(
                    "self.observe: {observer_instance} does not export observer.v1"
                )));
            }
            // A durable ref chained under the target grant, so severing the
            // grant severs the observation too — then wire it on the grant.
            let token = broker
                .mint_sturdy_ref(
                    &observer_instance,
                    "observer.v1",
                    None,
                    &observer_instance,
                    Some(&target_cap_id),
                )
                .map_err(|e| capnp::Error::failed(format!("self.observe: mint: {e}")))?;
            broker
                .set_observer_config(&target_cap_id, &token, capture, gate)
                .map_err(|e| capnp::Error::failed(format!("self.observe: config: {e}")))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::GrantParams;

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn mk(
        b: &Broker,
        subject: &str,
        object: &str,
        rights: Vec<String>,
        logical: Option<&str>,
        offer_label: Option<&str>,
        offer_interface: Option<&str>,
        offerer: Option<&str>,
    ) -> String {
        b.grant_capability(&GrantParams {
            subject_id: subject.into(),
            object_id: object.into(),
            rights,
            parent_id: None,
            logical: logical.map(Into::into),
            display_tag: None,
            offerer_username: offerer.map(Into::into),
            offer_label: offer_label.map(Into::into),
            offer_interface: offer_interface.map(Into::into),
        })
        .unwrap()
    }

    fn self_impl(b: &Arc<Broker>, subject: &str, auth: &str) -> SelfImpl {
        self_impl_rights(b, subject, auth, &[])
    }

    fn self_impl_rights(b: &Arc<Broker>, subject: &str, auth: &str, rights: &[&str]) -> SelfImpl {
        let data_dir = std::env::temp_dir().join(format!("selftest-{}", uuid::Uuid::new_v4()));
        SelfImpl {
            db: b.db(),
            broker: b.clone(),
            sessions: Rc::new(SessionPool::new(data_dir)),
            starter: Rc::new(super::super::lazy_provider::NoopStarter),
            subject_id: subject.into(),
            principal: PrincipalKey::anonymous(),
            authority_cap_id: auth.into(),
            session_id: "test".into(),
            rights: rights.iter().map(|s| s.to_string()).collect(),
            synth: None,
        }
    }

    #[test]
    fn held_projects_grants_and_saved_and_get_vends_a_grant() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            // An offered tool (a leaf cap the agent would lower).
            let echo = mk(&b, "me", "toolgrain", vec!["use".into()], None, Some("echo"),
                Some("web.fetch.v1"), Some("alice"));
            // Platform-synth grants (one heavy, one simple). With no manifest
            // there's no declared slot to bind them to — and platform
            // machinery never falls into the stash, so held() shows NEITHER.
            // They stay reachable by label through get().
            mk(&b, "me", "me", vec![], Some("spawner"), Some("spawner"), Some("spawn.v1"), None);
            mk(&b, "me", "me", vec![], Some("delegate"), Some("delegate"), Some("delegate.v1"), None);
            // A durable saved cap the principal holds.
            let anchor = mk(&b, "me", "provider", vec![], None, None, None, None);
            let tok = b.mint_sturdy_ref("provider", "trigger.v1", Some("o"), "me", Some(&anchor)).unwrap();
            b.record_saved_cap("me", &tok, "immediate", None, "").unwrap();

            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &echo));

            // held(): with no manifest (this subject has no instance row),
            // there are no declared slots — everything NON-PLATFORM is stash.
            // The platform-synth grants (spawner, delegate) are slot machinery
            // with no slot to live in, so they're invisible here: the stash is
            // what consumers lower into model-facing tools, and a raw platform
            // manager must never end up there.
            let resp = client.held_request().send().promise.await.unwrap();
            assert_eq!(
                resp.get().unwrap().get_slots().unwrap().len(),
                0,
                "no manifest -> no declared slots"
            );
            let entries = resp.get().unwrap().get_entries().unwrap();
            let mut by_label = std::collections::HashMap::new();
            for e in entries.iter() {
                by_label.insert(
                    e.get_label().unwrap().to_str().unwrap().to_string(),
                    (
                        e.get_interface().unwrap().to_str().unwrap().to_string(),
                        e.get_source().unwrap(),
                    ),
                );
            }
            assert_eq!(by_label["echo"].0, "web.fetch.v1");
            assert_eq!(by_label["echo"].1, self_::Source::Grant);
            assert!(!by_label.contains_key("spawner"), "platform-synth grants stay out of the stash");
            assert!(!by_label.contains_key("delegate"), "platform-synth grants stay out of the stash");
            // The saved cap is labelled by its interface today.
            assert_eq!(by_label["trigger.v1"].1, self_::Source::Saved);
            // The live cap is inline for a grant — no follow-up get() needed.
            let echo_has_cap = entries
                .iter()
                .find(|e| e.get_label().unwrap().to_str().unwrap() == "echo")
                .map(|e| e.has_cap())
                .unwrap_or(false);
            assert!(echo_has_cap, "held() inlines the live cap for a grant");

            // get() vends a live cap for the offered tool (lazily — no dial).
            let mut req = client.get_request();
            req.get().set_label("echo");
            let got = req.send().promise.await.unwrap();
            let g = got.get().unwrap();
            assert!(g.get_found());
            assert_ne!(g.get_interface_id(), 0, "interfaceId packaged for lowering");
            assert!(g.has_cap(), "a live cap came back");

            // A simple platform-synth cap vends through Self.
            let mut dreq = client.get_request();
            dreq.get().set_label("delegate");
            let dgot = dreq.send().promise.await.unwrap();
            let dg = dgot.get().unwrap();
            assert!(dg.get_found(), "delegate.v1 vends via Self.get");
            assert!(dg.has_cap(), "a live synth cap came back");

            // A heavy platform-synth cap SelfImpl can't build is requires-only:
            // it surfaces in held() but get() reports found=false, not an error.
            let mut preq = client.get_request();
            preq.get().set_label("spawner");
            let pgot = preq.send().promise.await.unwrap();
            assert!(!pgot.get().unwrap().get_found(), "heavy synth stays requires-only");

            // Unknown label -> found=false, no cap.
            let mut mreq = client.get_request();
            mreq.get().set_label("nope");
            let miss = mreq.send().promise.await.unwrap();
            assert!(!miss.get().unwrap().get_found());
        });
    }

    #[test]
    fn held_partitions_declared_slots_from_the_stash() {
        // The slots/entries split: a manifest-backed grain sees its declared
        // requires as SLOTS (with fill state — empty is representable), and
        // everything held outside a slot as stash ENTRIES.
        run(async {
            let tmp = std::env::temp_dir().join(format!("darude-selfslots-{}", uuid::Uuid::new_v4()));
            let db = Db::memory().unwrap();
            let b = Arc::new(Broker::new(db.clone()).unwrap());
            let data_dir = tmp.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let mk_pkg = |id: &str, yaml: &str| {
                let dir = tmp.join(id);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
                crate::install::install_app(&db, &tmp, &dir).unwrap()
            };
            let provider_pkg = mk_pkg(
                "provider",
                "id: provider\nname: P\nversion: '0'\n\
                 runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
                 api: llm.chat.v1\n",
            );
            let chat_pkg = mk_pkg(
                "chat",
                "id: chat\nname: Chat\nversion: '0'\n\
                 runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
                 api: subagent.v1\n\
                 requires:\n\
                 \x20\x20llm: { interface: llm.chat.v1, rights: [complete] }\n\
                 \x20\x20web: { interface: web.fetch.v1, many: true }\n\
                 \x20\x20spawner: { interface: spawn.v1 }\n",
            );
            let provider_inst = crate::install::launch_auto_start_grains(&db, &b, &provider_pkg, &data_dir, "owner")
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();
            let chat_inst = crate::install::launch_auto_start_grains(&db, &b, &chat_pkg, &data_dir, "owner")
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();
            let bindings: std::collections::BTreeMap<String, String> =
                [("llm".to_string(), provider_inst.clone())].into();
            crate::install::grant_bindings(&db, &b, &chat_inst, &chat_pkg.manifest, &bindings, None)
                .unwrap();
            // An offered tool, held OUTSIDE any slot — the stash.
            mk(&b, &chat_inst, "toolgrain", vec!["use".into()], None, Some("echo"),
                Some("web.search.v1"), Some("alice"));
            // A RUNTIME slot claim (GrainCtl.declareSlot) with a
            // slot-targeted offer bound into it: projects as a slot
            // exactly like a manifest require.
            b.record_slot_claim(&chat_inst, &darude_broker::SlotClaim {
                name: "tools".into(),
                interface: String::new(),
                rights: Vec::new(),
                many: true,
                doc: String::new(),
            }).unwrap();
            mk(&b, &chat_inst, "toolgrain", vec!["use".into()], Some("tools"),
                Some("fetch"), Some("web.fetch.v1"), Some("alice"));

            let auth = mk(&b, &chat_inst, &chat_inst, vec![], None, None, None, None);
            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, &chat_inst, &auth));
            let resp = client.held_request().send().promise.await.unwrap();
            let r = resp.get().unwrap();

            // Slots: the three declared interface-requires plus the
            // runtime claim, by name.
            let slots = r.get_slots().unwrap();
            let mut by_name = std::collections::HashMap::new();
            for s in slots.iter() {
                by_name.insert(s.get_name().unwrap().to_str().unwrap().to_string(), s);
            }
            assert_eq!(by_name.len(), 4, "llm + web + spawner declared, tools claimed");
            // The runtime-claimed untyped many: slot holds its
            // slot-targeted binding.
            let tools = &by_name["tools"];
            assert!(tools.get_many());
            assert_eq!(tools.get_interface().unwrap().to_str().unwrap(), "");
            let tb = tools.get_bindings().unwrap();
            assert_eq!(tb.len(), 1, "the slot-targeted offer fills the claimed slot");
            assert_eq!(tb.get(0).get_label().unwrap().to_str().unwrap(), "fetch");
            assert!(tb.get(0).has_cap());
            // Bound singular slot: one binding, live inline cap.
            let llm = &by_name["llm"];
            assert_eq!(llm.get_interface().unwrap().to_str().unwrap(), "llm.chat.v1");
            assert!(!llm.get_many());
            let llm_bindings = llm.get_bindings().unwrap();
            assert_eq!(llm_bindings.len(), 1, "the launch binding fills the slot");
            assert!(llm_bindings.get(0).has_cap(), "a bound grant vends inline");
            // Declared-but-unbound many: slot: present, zero bindings.
            let web = &by_name["web"];
            assert!(web.get_many());
            assert_eq!(web.get_bindings().unwrap().len(), 0, "empty slot is representable");
            // Platform slot: bound (the platform granted it at launch). This
            // handle has no SynthCtx, so the heavy synth binding lists
            // without an inline cap.
            let spawner = &by_name["spawner"];
            let sb = spawner.get_bindings().unwrap();
            assert_eq!(sb.len(), 1, "platform granted the spawn cap at launch");
            assert!(!sb.get(0).has_cap(), "no SynthCtx -> heavy synth binding not vendable");

            // Stash: the offered tool only — no slot bindings leak in.
            let entries = r.get_entries().unwrap();
            let labels: Vec<String> = entries
                .iter()
                .map(|e| e.get_label().unwrap().to_str().unwrap().to_string())
                .collect();
            assert!(labels.contains(&"echo".to_string()), "offered tool is stash: {labels:?}");
            assert!(
                !labels.iter().any(|l| l == "llm" || l == "spawner" || l == "fetch"),
                "slot bindings (manifest or claimed) must not leak into the stash: {labels:?}"
            );

            // The SAME handle carrying a SynthCtx vends the heavy platform
            // binding inline — the resolver's construction, through Self.
            let mut with_synth = self_impl(&b, &chat_inst, &auth);
            with_synth.synth = Some(SynthCtx {
                data_dir: data_dir.clone(),
                cmd_tx: None,
                events: None,
                public_scheme: "http".into(),
                public_host: "localhost".into(),
                volume_watch: None,
            });
            let client2: self_::Client = capnp_rpc::new_client(with_synth);
            let resp2 = client2.held_request().send().promise.await.unwrap();
            let r2 = resp2.get().unwrap();
            let spawner2 = r2
                .get_slots()
                .unwrap()
                .iter()
                .find(|s| s.get_name().unwrap().to_str().unwrap() == "spawner")
                .unwrap();
            assert!(
                spawner2.get_bindings().unwrap().get(0).has_cap(),
                "with a SynthCtx the heavy synth binding vends through Self"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        });
    }

    // The agent leg of named shelves (docs/shelves.md): a shelf shared
    // WITH A GRAIN lands as a shelves.v1 grant in the grain's stash,
    // vends through Self as a shelf-scoped cap, and list() projects the
    // shelf's live items with live-but-lazy caps — while unsharing kills
    // the vended surface on the next call.
    #[test]
    fn named_shelf_share_vends_through_self_and_lists_items() {
        run(async {
            let tmp = std::env::temp_dir().join(format!("darude-selfshelf-{}", uuid::Uuid::new_v4()));
            let db = Db::memory().unwrap();
            let b = Arc::new(Broker::new(db.clone()).unwrap());
            let data_dir = tmp.join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let alice =
                crate::users::create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
            let mk_pkg = |id: &str, yaml: &str| {
                let dir = tmp.join(id);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("darude.app.yaml"), yaml).unwrap();
                crate::install::install_app(&db, &tmp, &dir).unwrap()
            };
            let tool_pkg = mk_pkg(
                "toolprov",
                "id: toolprov\nname: Tool\nversion: '0'\n\
                 runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
                 rights: [complete]\n\
                 api: llm.chat.v1\n",
            );
            let agent_pkg = mk_pkg(
                "agent",
                "id: agent\nname: Agent\nversion: '0'\n\
                 runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
                 api: subagent.v1\n",
            );
            let tool_inst = crate::install::launch_auto_start_grains(&db, &b, &tool_pkg, &data_dir, &alice.id)
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();
            let agent_inst = crate::install::launch_auto_start_grains(&db, &b, &agent_pkg, &data_dir, &alice.id)
                .await
                .unwrap()[0]
                .instance
                .instance_id
                .clone();

            // Alice curates a shelf and shares it with her agent grain.
            let shelf = crate::shelves::create_shelf(&b, &db, &alice, "agent tools").unwrap();
            crate::shelves::add_item(&b, &db, &alice, &shelf.id, &tool_inst, Some("echo tool"), None)
                .unwrap();
            let share_cap = crate::shelves::share_shelf_with_grain(
                &b, &db, &alice, &shelf, &agent_inst, &["view".to_string()],
            )
            .unwrap();

            // The agent's Self (with supervisor context): the share is a
            // STASH entry — ordinary shareable authority, not platform
            // plumbing — labeled by the shelf name, with an inline cap.
            let auth = mk(&b, &agent_inst, &agent_inst, vec![], None, None, None, None);
            let mut with_synth = self_impl(&b, &agent_inst, &auth);
            with_synth.synth = Some(SynthCtx {
                data_dir: data_dir.clone(),
                cmd_tx: None,
                events: None,
                public_scheme: "http".into(),
                public_host: "localhost".into(),
                volume_watch: None,
            });
            let sc: self_::Client = capnp_rpc::new_client(with_synth);
            let resp = sc.held_request().send().promise.await.unwrap();
            let r = resp.get().unwrap();
            let entries = r.get_entries().unwrap();
            let shelf_entry = entries
                .iter()
                .find(|e| e.get_label().unwrap().to_str().unwrap() == "agent tools")
                .expect("the shelf share is a stash entry");
            assert_eq!(
                shelf_entry.get_interface().unwrap().to_str().unwrap(),
                "shelves.v1",
                "granted at the shareable name, not the platform-synth one"
            );
            assert!(shelf_entry.has_cap(), "the shelf cap vends inline");

            // Round-trip: list() through the vended cap projects the item
            // with a live-but-lazy cap onto the tool grain.
            let shelf_cap = shelf_entry
                .get_cap()
                .get_as_capability::<darude_wire::shelf_capnp::shelf::Client>()
                .unwrap();
            let list = shelf_cap.list_request().send().promise.await.unwrap();
            let lr = list.get().unwrap();
            let items = lr.get_entries().unwrap();
            assert_eq!(items.len(), 1, "one live item");
            let item = items.get(0);
            assert_eq!(item.get_label().unwrap().to_str().unwrap(), "echo tool");
            assert_eq!(item.get_app_id().unwrap().to_str().unwrap(), tool_pkg.package_id);
            assert!(item.has_cap(), "the item vends a live-but-lazy grain cap");

            // view-only: mutation is refused.
            let mut rreq = shelf_cap.remove_request();
            rreq.get().set_entry_id("whatever");
            let refused = rreq.send().promise.await;
            assert!(
                refused.err().map(|e| e.to_string().contains("edit")).unwrap_or(false),
                "a view-only share must not edit"
            );

            // Unshare: the vended shelf surface dies on the next call.
            b.sever(&share_cap, "test unshare").unwrap();
            let dead = shelf_cap.list_request().send().promise.await;
            assert!(
                dead.err().map(|e| e.to_string().contains("revoked")).unwrap_or(false),
                "unsharing the shelf kills the vended cap"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        });
    }

    #[test]
    fn restore_rederives_own_tokens_and_refuses_foreign_ones() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let auth = mk(&b, "me", "me", vec![], None, None, None, None);
            // "me" holds a saved trigger; "other" holds a different one.
            let anchor = mk(&b, "me", "provider", vec![], None, None, None, None);
            let tok = b.mint_sturdy_ref("provider", "trigger.v1", Some("o"), "me", Some(&anchor)).unwrap();
            b.record_saved_cap("me", &tok, "immediate", None, "").unwrap();
            let other_anchor = mk(&b, "other", "provider", vec![], None, None, None, None);
            let other_tok = b
                .mint_sturdy_ref("provider", "trigger.v1", Some("x"), "other", Some(&other_anchor))
                .unwrap();
            b.record_saved_cap("other", &other_tok, "immediate", None, "").unwrap();

            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &auth));

            // Own token → found, with a live (durable-trigger) cap.
            let mut req = client.restore_request();
            req.get().set_token(&tok);
            let got = req.send().promise.await.unwrap();
            assert!(got.get().unwrap().get_found(), "own token restores");
            assert!(got.get().unwrap().has_cap(), "a live cap came back");

            // Someone ELSE's token → found=false (never an oracle).
            let mut req = client.restore_request();
            req.get().set_token(&other_tok);
            let got = req.send().promise.await.unwrap();
            assert!(!got.get().unwrap().get_found(), "a foreign token must not restore");

            // A DEAD token (anchor severed) → found=false AND the
            // registry row is GC'd, like the pushed re-vend did.
            b.sever(&anchor, "test").unwrap();
            let mut req = client.restore_request();
            req.get().set_token(&tok);
            let got = req.send().promise.await.unwrap();
            assert!(!got.get().unwrap().get_found(), "a severed token must not restore");
            assert!(
                b.list_saved_caps("me").unwrap().iter().all(|r| r.token != tok),
                "the dead saved-cap row is GC'd"
            );
        });
    }

    #[test]
    fn watch_fires_the_callback_on_a_grant_to_the_subject() {
        use std::cell::Cell;
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let auth = mk(&b, "me", "me", vec![], None, None, None, None);
            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &auth));

            // A recording callback that counts the pokes it receives.
            let hits = Rc::new(Cell::new(0usize));
            struct Rec {
                hits: Rc<Cell<usize>>,
            }
            impl darude_wire::persistent_capnp::persistent::Server for Rec {}
            impl trigger::Server for Rec {
                fn trigger(
                    &mut self,
                    _: trigger::TriggerParams,
                    _: trigger::TriggerResults,
                ) -> Promise<(), capnp::Error> {
                    self.hits.set(self.hits.get() + 1);
                    Promise::ok(())
                }
            }
            let cb: trigger::Client = capnp_rpc::new_client(Rec { hits: hits.clone() });

            let mut req = client.watch_request();
            req.get().set_cb(cb);
            req.send().promise.await.unwrap();

            // A grant TO "me" emits Mint -> the watch listener pokes the cb.
            let _g = mk(&b, "me", "toolgrain", vec![], None, Some("new-tool"), Some("web.fetch.v1"), None);

            // Let the bridged spawn_local task run the poke to completion.
            for _ in 0..100 {
                if hits.get() > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(hits.get() >= 1, "watch cb should have been poked on the grant");
        });
    }

    // Build a real caretaker hook for `cap_id` so caretaker_row_id recovers
    // it — the way a grain names an op target by passing a cap it holds.
    fn caretaker_for(si: &SelfImpl, cap_id: &str, interface: &str) -> Box<dyn capnp::private::capability::ClientHook> {
        let row = si.broker.get_capability(cap_id).unwrap().unwrap();
        let provider = LazyProvider::direct(
            row.object_id.clone(),
            interface.to_string(),
            si.starter.clone(),
            si.sessions.clone(),
            PrincipalKey::anonymous(),
            vec![],
        );
        mint_caretaker(&si.broker, &row, interface, &si.subject_id, "test", provider).unwrap()
    }

    #[test]
    fn sever_revokes_a_rooted_cap_and_gates_on_right_and_subtree() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            // "me" holds a root and delegates a child onward.
            let my_root = mk(&b, "me", "me", vec![], None, None, None, None);
            let delegated = b
                .grant_capability(&GrantParams {
                    subject_id: "sub".into(),
                    object_id: "toolgrain".into(),
                    rights: vec![],
                    parent_id: Some(my_root.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            // A cap "me" does NOT root.
            let foreign = mk(&b, "other", "x", vec![], None, None, None, None);

            // No `sever` right -> refused before touching the target.
            {
                let si = self_impl_rights(&b, "me", &my_root, &[]);
                let hook = caretaker_for(&si, &delegated, "web.fetch.v1");
                let client: self_::Client = capnp_rpc::new_client(si);
                let mut req = client.sever_request();
                req.get().init_target().set_as_capability(hook);
                let err = req.send().promise.await.err().expect("no right -> err");
                assert!(err.to_string().contains("`sever` right"), "got: {err}");
                assert!(!b.is_severed(&delegated));
            }
            // Out of subtree -> refused.
            {
                let si = self_impl_rights(&b, "me", &my_root, &["sever"]);
                let hook = caretaker_for(&si, &foreign, "web.fetch.v1");
                let client: self_::Client = capnp_rpc::new_client(si);
                let mut req = client.sever_request();
                req.get().init_target().set_as_capability(hook);
                let err = req.send().promise.await.err().expect("out of subtree -> err");
                assert!(err.to_string().contains("rooted subtree"), "got: {err}");
                assert!(!b.is_severed(&foreign));
            }
            // Rooted + right -> severs the target (and its subtree).
            {
                let si = self_impl_rights(&b, "me", &my_root, &["sever"]);
                let hook = caretaker_for(&si, &delegated, "web.fetch.v1");
                let client: self_::Client = capnp_rpc::new_client(si);
                let mut req = client.sever_request();
                req.get().init_target().set_as_capability(hook);
                req.send().promise.await.unwrap();
                assert!(b.is_severed(&delegated), "the rooted target is severed");
            }
        });
    }

    #[test]
    fn observe_gates_on_the_observe_right() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let my_root = mk(&b, "me", "me", vec![], None, None, None, None);
            let si = self_impl_rights(&b, "me", &my_root, &["sever"]); // has sever, NOT observe
            let hook = caretaker_for(&si, &my_root, "web.fetch.v1");
            let client: self_::Client = capnp_rpc::new_client(si);
            let mut req = client.observe_request();
            req.get().init_target().set_as_capability(hook);
            // observer left null — the right check fires first regardless.
            let err = req.send().promise.await.err().expect("no observe right -> err");
            assert!(err.to_string().contains("`observe` right"), "got: {err}");
        });
    }

    #[test]
    fn severed_self_refuses() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let auth = mk(&b, "me", "me", vec![], None, None, None, None);
            b.sever(&auth, "test").unwrap();
            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &auth));
            let err = match client.held_request().send().promise.await {
                Ok(_) => panic!("severed Self should refuse held()"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("revoked"), "got: {err}");
        });
    }

    // Stage-3 holder-side re-vend fixtures: what the host rebuilds from
    // the recreate key, and the restorable.v1 face that rebuilds it.
    struct RevendLlm;
    impl darude_wire::persistent_capnp::persistent::Server for RevendLlm {}
    impl darude_wire::llm_chat_v1_capnp::llm_chat_v1::Server for RevendLlm {
        fn chat(
            &mut self,
            _: darude_wire::llm_chat_v1_capnp::llm_chat_v1::ChatParams,
            mut results: darude_wire::llm_chat_v1_capnp::llm_chat_v1::ChatResults,
        ) -> capnp::capability::Promise<(), capnp::Error> {
            results.get().init_resp().set_text("revived-reply");
            capnp::capability::Promise::ok(())
        }
    }
    struct RevendRestorer;
    impl darude_wire::restorable_capnp::restorable::Server for RevendRestorer {
        fn restore(
            &mut self,
            params: darude_wire::restorable_capnp::restorable::RestoreParams,
            mut results: darude_wire::restorable_capnp::restorable::RestoreResults,
        ) -> capnp::capability::Promise<(), capnp::Error> {
            let key =
                capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_object_id()).to_vec();
            if key != b"rebuild:tool" {
                return capnp::capability::Promise::err(capnp::Error::failed(format!(
                    "unknown recreate key: {key:?}"
                )));
            }
            let revived: darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client =
                capnp_rpc::new_client(RevendLlm);
            results.get().init_cap().set_as_capability(revived.into_client_hook());
            capnp::capability::Promise::ok(())
        }
    }

    // Stage-3 holder-side re-vend (docs/membrane-completion.md): a
    // crossing-minted row with a recreate key is a complete rebuild
    // recipe — after the HOLDER's restart, the discovery walk lists it
    // (interface from offer_interface) and vend_grant returns a
    // RESTORE-BACKED cap: calling it dials the hosting vat recorded in
    // object_id, restores the sub-object, and answers. No push, no save
    // dance, both sides of hibernation symmetric.
    #[test]
    fn keyed_crossing_row_revends_restore_backed() {
        use capnp::capability::FromClientHook;
        use darude_runtime::sessions::{serve_sessions_at, SessionFactory, SessionProvides};
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());

            // The host grain serves restorable.v1 on a real session.sock.
            let data_dir =
                std::env::temp_dir().join(format!("darude-revend-{}", uuid::Uuid::new_v4()));
            let run_dir = data_dir.join("instances").join("toolhost").join("run");
            std::fs::create_dir_all(&run_dir).unwrap();
            let sock = run_dir.join("session.sock");
            let factory: SessionFactory = Rc::new(move |_ctx| {
                Box::pin(async move {
                    let restorer: darude_wire::restorable_capnp::restorable::Client =
                        capnp_rpc::new_client(RevendRestorer);
                    Ok(SessionProvides::new().add("restorable.v1", restorer.into_client_hook()))
                })
            });
            let sock_for_task = sock.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_sessions_at(&sock_for_task, factory).await;
            });
            for _ in 0..40 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }

            // The rows a stage-2/3 crossing leaves behind: the channel
            // grant and, chained under it, the keyed crossing child whose
            // object_id is the HOSTING vat and whose offer_interface says
            // what it vends.
            let chan = mk(&b, "code-exec", "chat", vec![], None, None, None, None);
            let crossing = b
                .grant_capability(&GrantParams {
                    subject_id: "code-exec".into(),
                    object_id: "toolhost".into(),
                    rights: vec![],
                    parent_id: Some(chan.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: Some("llm.chat.v1".into()),
                })
                .unwrap();
            b.set_restore_key(&crossing, b"rebuild:tool").unwrap();

            // A fresh SelfImpl over the same broker state — the holder's
            // first handshake after its restart.
            let si = SelfImpl {
                db: b.db(),
                broker: b.clone(),
                sessions: Rc::new(SessionPool::new(data_dir)),
                starter: Rc::new(super::super::lazy_provider::NoopStarter),
                subject_id: "code-exec".into(),
                principal: PrincipalKey::anonymous(),
                authority_cap_id: chan.clone(),
                session_id: "test".into(),
                rights: vec![],
                synth: None,
            };
            let caps = super::super::discovery::enumerate_held(&si.db, &si.broker, "code-exec", &[])
                .unwrap();
            let entry = caps
                .iter()
                .find(|c| c.cap_id == crossing)
                .expect("the keyed crossing row is listed by the walk");
            assert_eq!(entry.interface.as_deref(), Some("llm.chat.v1"));

            let hook = si.vend_entry(entry).expect("a keyed row vends restore-backed");
            let llm: darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client =
                FromClientHook::new(hook);
            let mut req = llm.chat_request();
            req.get().init_req().set_model("");
            let resp = req
                .send()
                .promise
                .await
                .expect("calling the re-vended cap restores at the host and answers");
            assert_eq!(
                resp.get()
                    .unwrap()
                    .get_resp()
                    .unwrap()
                    .get_text()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "revived-reply"
            );
        });
    }
}
