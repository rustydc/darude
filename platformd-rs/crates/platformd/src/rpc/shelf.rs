// ShelfImpl + FactoryImpl — platform-side servers for shelf.v1 and
// factory.v1 (schemas/shelf.capnp).
//
// Platform-served like SpawnImpl/ScheduleImpl: the shelf is a
// projection of the capability lattice (see crate::shelf), so there is
// no shelf grain process — the interface is the contract, and where it
// is served is an implementation detail nobody across the membrane can
// observe. A grain declares `requires: { home: { interface: shelf.v1 } }`
// and receives its OWNER's shelf: list() hands back the same entries
// the shell renders, each cap either a broker-minted caretaker (grain
// entries — audited, severable, the usual membrane product) or a
// platform-local FactoryImpl (factory entries — sever-checked against
// the holder's authority row on every call, like every platform cap).
//
// Both impls anchor on `authority_cap_id`: severing that row (or any
// ancestor — the owner's root cap, for suspension) kills the surface.

use capnp::capability::Promise;
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_broker::{Broker, Db};
use darude_wire::introspectable_capnp::introspectable;
use darude_wire::shelf_capnp::{factory, shelf};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};

/// Everything both servers need to mint caps and spawn instances.
/// Cloned per vended cap (all fields are cheap handles).
#[derive(Clone)]
pub struct ShelfCtx {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    pub data_dir: PathBuf,
    /// Command channel to the supervisor loop (StartInstance /
    /// OfferCap after a factory spawn). None only in tests.
    pub cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::state::SupervisorCmd>>,
    /// Live-update bus; shelf mutations poke the shell.
    pub events: Option<crate::events::EventBus>,
    pub public_scheme: String,
    pub public_host: String,
}

impl ShelfCtx {
    fn route_url(&self, route_host: &Option<String>) -> Option<String> {
        route_host
            .as_ref()
            .map(|h| format!("{}://{}.{}/", self.public_scheme, h, self.public_host))
    }

    fn poke(&self) {
        if let Some(bus) = &self.events {
            bus.send(crate::events::BusEvent::Shelf);
        }
    }
}

pub struct ShelfImpl {
    pub ctx: ShelfCtx,
    /// Whose home this is — the shelf grant row's object_id.
    pub user_id: String,
    /// Broker row anchoring sever/suspension for this surface.
    pub authority_cap_id: String,
    pub session_id: String,
}

impl ShelfImpl {
    fn user(&self) -> Result<crate::users::UserRow, capnp::Error> {
        crate::users::get_user_by_id(&self.ctx.db, &self.user_id)
            .ok()
            .flatten()
            .ok_or_else(|| capnp::Error::failed(format!("shelf: no such user {}", self.user_id)))
    }

    fn check_severed(&self) -> Result<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.authority_cap_id) {
            return Err(capnp::Error::failed(format!(
                "shelf: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        Ok(())
    }
}

/// The caretaker-wrapped hook for a grain entry: resolved through the
/// user's own access cap (owner or share), dialed under that grant's
/// rights — the shelf never widens what the lattice already says.
fn grain_entry_hook(
    ctx: &ShelfCtx,
    user: &crate::users::UserRow,
    instance_id: &str,
    interface: &str,
    session_id: &str,
) -> Option<Box<dyn ClientHook>> {
    let access =
        crate::owners::check_app_access_full(&ctx.broker, &ctx.db, &user.id, instance_id)
            .ok()
            .flatten()?;
    let cap_id = access.cap_id?;
    let row = ctx.broker.get_capability(&cap_id).ok().flatten()?;
    let rights: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
    let provider = LazyProvider::direct(
        instance_id.to_string(),
        interface.to_string(),
        ctx.starter.clone(),
        ctx.sessions.clone(),
        PrincipalKey { username: user.handle.clone(), display_name: user.display_name.clone() },
        rights,
    );
    mint_caretaker(&ctx.broker, &row, interface, &user.id, session_id, provider)
}

impl introspectable::Server for ShelfImpl {
    fn what_am_i(
        &mut self,
        _: introspectable::WhatAmIParams,
        mut results: introspectable::WhatAmIResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::traits::HasTypeId;
        results.get().set_interface_id(shelf::Client::TYPE_ID);
        Promise::ok(())
    }
}

impl shelf::Server for ShelfImpl {
    fn list(
        &mut self,
        _: shelf::ListParams,
        mut results: shelf::ListResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let user = pry!(self.user());
        let entries = pry!(crate::shelf::list_shelf(&self.ctx.db, &self.ctx.broker, &user)
            .map_err(|e| capnp::Error::failed(format!("shelf list: {e:#}"))));
        let visible: Vec<_> = entries.into_iter().filter(|e| !e.hidden).collect();
        let mut list = results.get().init_entries(visible.len() as u32);
        for (i, e) in visible.iter().enumerate() {
            let mut ent = list.reborrow().get(i as u32);
            ent.set_id(e.entry_id.as_str());
            ent.set_label(e.label.as_str());
            ent.set_app_id(e.app_id.as_str());
            ent.set_icon_url("");
            if let Some(url) = self.ctx.route_url(&e.route_host) {
                ent.set_url(url.as_str());
            }
            match e.kind {
                crate::shelf::EntryKind::Factory => {
                    use capnp::capability::FromClientHook;
                    if let Some((iface_id, _)) = darude_wire::schema_for_interface("factory.v1") {
                        ent.set_interface_id(iface_id);
                    }
                    let client: factory::Client = capnp_rpc::new_client(FactoryImpl {
                        ctx: self.ctx.clone(),
                        user_id: self.user_id.clone(),
                        package_id: e.ref_id.clone(),
                        authority_cap_id: self.authority_cap_id.clone(),
                        session_id: self.session_id.clone(),
                    });
                    let mut oc = ent.init_cap();
                    oc.set_label(e.label.as_str());
                    if let Some((iface_id, schema)) = darude_wire::schema_for_interface("factory.v1") {
                        oc.set_interface_id(iface_id);
                        oc.set_schema(schema);
                    }
                    oc.init_cap().set_as_capability(client.into_client_hook());
                }
                crate::shelf::EntryKind::Grain => {
                    let Some(iface) = e.interface.as_deref() else { continue };
                    if let Some((iface_id, _)) = darude_wire::schema_for_interface(iface) {
                        ent.set_interface_id(iface_id);
                    }
                    if let Some(hook) =
                        grain_entry_hook(&self.ctx, &user, &e.ref_id, iface, &self.session_id)
                    {
                        let mut oc = ent.init_cap();
                        oc.set_label(e.label.as_str());
                        if let Some((iface_id, schema)) = darude_wire::schema_for_interface(iface) {
                            oc.set_interface_id(iface_id);
                            oc.set_schema(schema);
                        }
                        oc.init_cap().set_as_capability(hook);
                    }
                }
            }
        }
        Promise::ok(())
    }

    fn add(
        &mut self,
        params: shelf::AddParams,
        mut results: shelf::AddResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let p = pry!(params.get());
        let label = pry!(pry!(p.get_label()).to_str()).to_string();
        // Recover the broker row behind the passed cap — the same
        // membrane rule as SpawnGrants: only caps that are platform
        // caretakers are addressable; a raw cap is refused.
        let carrier: shelf::Client = pry!(pry!(p.get_cap()).get_cap().get_as_capability());
        let hook = capnp::capability::FromClientHook::into_client_hook(carrier);
        let Some(cap_row_id) = super::spawner::caretaker_row_id(&*hook) else {
            return Promise::err(capnp::Error::failed(
                "shelf add: cap is not a platform caretaker".into(),
            ));
        };
        let row = match self.ctx.broker.get_capability(&cap_row_id) {
            Ok(Some(r)) => r,
            _ => return Promise::err(capnp::Error::failed("shelf add: unknown cap row".into())),
        };
        if row.subject_id != self.user_id {
            return Promise::err(capnp::Error::failed(format!(
                "shelf add: cap {} belongs to {}, not this shelf's user",
                row.id, row.subject_id
            )));
        }
        // Only instance-backed caps make shelf entries (factories are
        // projected from the catalog, never added by cap).
        let is_instance: bool = self
            .ctx
            .db
            .with(|c| {
                c.query_row(
                    "SELECT 1 FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                    rusqlite::params![row.object_id],
                    |_| Ok(true),
                )
                .unwrap_or(false)
            });
        if !is_instance {
            return Promise::err(capnp::Error::failed(
                "shelf add: cap does not point at a live instance".into(),
            ));
        }
        let label_override = (!label.is_empty()).then_some(label.clone());
        pry!(crate::shelf::set_entry(
            &self.ctx.db,
            &self.user_id,
            crate::shelf::EntryKind::Grain,
            &row.object_id,
            Some(label_override),
            Some(false),
        )
        .map_err(|e| capnp::Error::failed(format!("shelf add: {e:#}"))));
        self.ctx.poke();
        let mut ent = results.get().init_entry();
        ent.set_id(crate::shelf::entry_id(crate::shelf::EntryKind::Grain, &row.object_id).as_str());
        ent.set_label(label.as_str());
        Promise::ok(())
    }

    fn remove(
        &mut self,
        params: shelf::RemoveParams,
        _: shelf::RemoveResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let p = pry!(params.get());
        let entry_id = pry!(pry!(p.get_entry_id()).to_str()).to_string();
        let (kind, ref_id) = pry!(crate::shelf::parse_entry_id(&entry_id)
            .map_err(|e| capnp::Error::failed(e.to_string())));
        // Remove hides the entry — presentation state only. The cap
        // behind it stays live; severing is the capabilities tab's job.
        pry!(crate::shelf::set_entry(&self.ctx.db, &self.user_id, kind, ref_id, None, Some(true))
            .map_err(|e| capnp::Error::failed(format!("shelf remove: {e:#}"))));
        self.ctx.poke();
        Promise::ok(())
    }

    fn reorder(
        &mut self,
        params: shelf::ReorderParams,
        _: shelf::ReorderResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let p = pry!(params.get());
        let mut order = Vec::new();
        for id in pry!(p.get_entry_ids()).iter() {
            order.push(pry!(pry!(id).to_str()).to_string());
        }
        pry!(crate::shelf::reorder(&self.ctx.db, &self.user_id, &order)
            .map_err(|e| capnp::Error::failed(format!("shelf reorder: {e:#}"))));
        self.ctx.poke();
        Promise::ok(())
    }
}

pub struct FactoryImpl {
    pub ctx: ShelfCtx,
    /// Who spawns through this factory — instances land owned by them.
    pub user_id: String,
    pub package_id: String,
    pub authority_cap_id: String,
    pub session_id: String,
}

impl introspectable::Server for FactoryImpl {
    fn what_am_i(
        &mut self,
        _: introspectable::WhatAmIParams,
        mut results: introspectable::WhatAmIResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::traits::HasTypeId;
        results.get().set_interface_id(factory::Client::TYPE_ID);
        Promise::ok(())
    }
}

impl factory::Server for FactoryImpl {
    fn describe(
        &mut self,
        _: factory::DescribeParams,
        mut results: factory::DescribeResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed("factory: capability revoked".into()));
        }
        let manifest =
            pry!(crate::rpc::offer::read_manifest_for_package(&self.ctx.db, &self.package_id)
                .map_err(|e| capnp::Error::failed(e.to_string())));
        let grain = &manifest.grain;
        let mut info = results.get().init_info();
        info.set_app_id(self.package_id.as_str());
        info.set_app_name(manifest.name.as_str());
        info.set_version(manifest.version.as_str());
        info.set_icon_url("");
        {
            let mut perms = info.reborrow().init_permissions(grain.rights.len() as u32);
            for (i, r) in grain.rights.iter().enumerate() {
                perms.set(i as u32, r.as_str());
            }
        }
        {
            let ifaces: Vec<(&String, &crate::manifest::Requirement)> = grain
                .requires
                .iter()
                .filter(|(_, r)| {
                    matches!(r, crate::manifest::Requirement::Interface { interface, .. }
                        if !crate::rpc::is_platform_synth(interface))
                })
                .collect();
            let mut reqs = info.reborrow().init_requires(ifaces.len() as u32);
            for (i, (logical, req)) in ifaces.iter().enumerate() {
                let crate::manifest::Requirement::Interface { interface, .. } = req else {
                    continue;
                };
                let mut r = reqs.reborrow().get(i as u32);
                r.set_logical(logical.as_str());
                r.set_description(interface.as_str());
                if let Some((id, _)) = darude_wire::schema_for_interface(interface) {
                    r.set_interface_id(id);
                }
            }
        }
        // (The wire's configSchema stays empty: first-run config forms
        // are retired — a grain serves its own config page, and a
        // spawner seeds a child via spawn.v1 params.)
        Promise::ok(())
    }

    fn spawn(
        &mut self,
        params: factory::SpawnParams,
        mut results: factory::SpawnResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed("factory: capability revoked".into()));
        }
        let p = pry!(params.get());
        let display_name = pry!(pry!(p.get_display_name()).to_str()).to_string();
        // The wire's initialConfig is ignored (retired with the
        // first-run form); a spawner that wants to seed a child uses
        // spawn.v1 params instead.
        let ctx = self.ctx.clone();
        let user_id = self.user_id.clone();
        let package_id = self.package_id.clone();
        let session_id = self.session_id.clone();
        Promise::from_future(async move {
            let user = crate::users::get_user_by_id(&ctx.db, &user_id)
                .ok()
                .flatten()
                .ok_or_else(|| capnp::Error::failed(format!("factory: no such user {user_id}")))?;
            let launched = crate::shelf::spawn_from_package(
                &ctx.db,
                &ctx.broker,
                &ctx.data_dir,
                ctx.cmd_tx.as_ref(),
                &user,
                &package_id,
                (!display_name.is_empty()).then_some(display_name.as_str()),
                &std::collections::BTreeMap::new(),
            )
            .await
            .map_err(|e| capnp::Error::failed(format!("factory spawn: {e}")))?;
            ctx.poke();

            // The returned cap: the user-facing (default) grain's primary
            // interface, caretaker-wrapped through the fresh owner cap —
            // same shape as any handshake- or spawn-returned cap. An
            // HTTP-only app has nothing callable; the entry is its URL,
            // and the cap stays null.
            let manifest = crate::rpc::offer::read_manifest_for_package(&ctx.db, &package_id)
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let primary = &launched[0];
            results.get().set_instance_id(primary.instance.instance_id.as_str());
            let iface = manifest.grain.api.clone();
            if let Some(iface) = iface {
                if let Some(hook) = grain_entry_hook(
                    &ctx,
                    &user,
                    &primary.instance.instance_id,
                    &iface,
                    &session_id,
                ) {
                    results.get().get_grain().set_as_capability(hook);
                }
            }
            Ok(())
        })
    }
}

// --- named shelves: the agent leg (docs/shelves.md) -------------------

/// A NAMED shelf served to a GRAIN — the agent leg of shelves. The
/// holder is an instance, not a user: its `shelves.v1` grant (subject =
/// the grain, object = the shelf) arrives via a share-with-grain and is
/// vended through `Self.held()`, where it lowers into the agent's tool
/// list like any offered cap.
///
/// list() projects `shelf_items` (live ones), each entry carrying a
/// live-but-lazy cap onto the item's grain at the item's EFFECTIVE
/// rights — item.rights ∩ the adder's authority-cap rights at call
/// time, never `owner` — dialed as the ADDER (whose authority
/// conducts). The vended item cap anchors on the adder's authority row,
/// so severing/attenuating the adder's own grant kills or narrows it
/// live (per-call is_severed). The holder-side chain — unsharing the
/// shelf — gates every method here via check_severed; an item cap
/// vended BEFORE the unshare survives until the holding session ends
/// (the documented conjunction can't ride one anchor row; the walk
/// re-runs on the next list()).
///
/// add()/remove()/reorder() require the grant's `edit` right, read
/// fresh per call so attenuation lands immediately. add() takes a cap
/// the GRAIN holds (caretaker recovery, the SpawnGrant membrane rule)
/// and conveys that row's rights minus `owner`.
pub struct NamedShelfImpl {
    pub ctx: ShelfCtx,
    pub shelf_id: String,
    /// The holding grain (audit actor; add() authority subject).
    pub holder_instance_id: String,
    /// The shelves.v1 share grant row — sever anchor + rights source.
    pub authority_cap_id: String,
    pub session_id: String,
}

impl NamedShelfImpl {
    fn check_severed(&self) -> Result<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.authority_cap_id) {
            return Err(capnp::Error::failed(format!(
                "shelf: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        Ok(())
    }

    /// The share grant's rights, read fresh (live attenuation).
    fn grant_rights(&self) -> Vec<String> {
        self.ctx
            .broker
            .get_capability(&self.authority_cap_id)
            .ok()
            .flatten()
            .map(|c| serde_json::from_str(&c.rights_json).unwrap_or_default())
            .unwrap_or_default()
    }

    fn require_edit(&self) -> Result<(), capnp::Error> {
        if !self.grant_rights().iter().any(|r| r == crate::shelves::RIGHT_EDIT) {
            return Err(capnp::Error::failed(
                "shelf: this share does not include edit".into(),
            ));
        }
        Ok(())
    }
}

impl introspectable::Server for NamedShelfImpl {
    fn what_am_i(
        &mut self,
        _: introspectable::WhatAmIParams,
        mut results: introspectable::WhatAmIResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::traits::HasTypeId;
        results.get().set_interface_id(shelf::Client::TYPE_ID);
        Promise::ok(())
    }
}

impl shelf::Server for NamedShelfImpl {
    fn list(
        &mut self,
        _: shelf::ListParams,
        mut results: shelf::ListResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let items: Vec<_> = pry!(crate::shelves::list_items(&self.ctx.db, &self.shelf_id)
            .map_err(|e| capnp::Error::failed(format!("shelf list: {e:#}"))))
        .into_iter()
        .filter(|i| crate::shelves::item_is_live(&self.ctx.broker, &self.ctx.db, i))
        .collect();
        let mut list = results.get().init_entries(items.len() as u32);
        for (i, item) in items.iter().enumerate() {
            let mut ent = list.reborrow().get(i as u32);
            ent.set_id(item.id.as_str());
            ent.set_label(item.label.as_str());
            ent.set_icon_url("");
            let (app_id, route_host): (Option<String>, Option<String>) = self
                .ctx
                .db
                .with(|c| {
                    c.query_row(
                        "SELECT package_id, route_host FROM app_instances
                         WHERE id = ?1 AND deleted_at IS NULL",
                        rusqlite::params![item.instance_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok()
                })
                .map(|(p, h): (String, Option<String>)| (Some(p), h))
                .unwrap_or((None, None));
            if let Some(app) = app_id {
                ent.set_app_id(app.as_str());
            }
            if let Some(url) = self.ctx.route_url(&route_host) {
                ent.set_url(url.as_str());
            }
            // The item's callable interface: the grain's declared api.
            let Some(iface) = crate::rpc::offer::read_manifest_for_instance(
                &self.ctx.db,
                &item.instance_id,
            )
            .ok()
            .and_then(|m| m.grain.api.clone()) else {
                continue; // HTTP-only grain: entry stands, no cap
            };
            if let Some((iface_id, _)) = darude_wire::schema_for_interface(&iface) {
                ent.set_interface_id(iface_id);
            }
            // Effective rights TODAY: item ∩ adder's live authority.
            let rights = crate::shelves::item_effective_rights(&self.ctx.broker, item);
            // Dial as the ADDER when a user added the item (their
            // authority conducts); a grain-added item dials anonymous.
            let principal = crate::users::get_user_by_id(&self.ctx.db, &item.added_by)
                .ok()
                .flatten()
                .map(|u| PrincipalKey { username: u.handle, display_name: u.display_name })
                .unwrap_or_else(PrincipalKey::anonymous);
            let Some(row) =
                self.ctx.broker.get_capability(&item.authority_cap).ok().flatten()
            else {
                continue;
            };
            let provider = LazyProvider::direct(
                item.instance_id.clone(),
                iface.clone(),
                self.ctx.starter.clone(),
                self.ctx.sessions.clone(),
                principal,
                rights,
            );
            if let Some(hook) = mint_caretaker(
                &self.ctx.broker,
                &row,
                &iface,
                &self.holder_instance_id,
                &self.session_id,
                provider,
            ) {
                let mut oc = ent.init_cap();
                oc.set_label(item.label.as_str());
                if let Some((iface_id, schema)) = darude_wire::schema_for_interface(&iface) {
                    oc.set_interface_id(iface_id);
                    oc.set_schema(schema);
                }
                oc.init_cap().set_as_capability(hook);
            }
        }
        Promise::ok(())
    }

    fn add(
        &mut self,
        params: shelf::AddParams,
        mut results: shelf::AddResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        pry!(self.require_edit());
        let p = pry!(params.get());
        let label = pry!(pry!(p.get_label()).to_str()).to_string();
        // Caretaker recovery — the same membrane rule as SpawnGrants:
        // only a cap the GRAIN holds through the membrane is addable.
        let carrier: shelf::Client = pry!(pry!(p.get_cap()).get_cap().get_as_capability());
        let hook = capnp::capability::FromClientHook::into_client_hook(carrier);
        let Some(cap_row_id) = super::spawner::caretaker_row_id(&*hook) else {
            return Promise::err(capnp::Error::failed(
                "shelf add: cap is not a platform caretaker".into(),
            ));
        };
        let row = match self.ctx.broker.get_capability(&cap_row_id) {
            Ok(Some(r)) => r,
            _ => return Promise::err(capnp::Error::failed("shelf add: unknown cap row".into())),
        };
        if row.subject_id != self.holder_instance_id {
            return Promise::err(capnp::Error::failed(format!(
                "shelf add: cap {} belongs to {}, not this grain",
                row.id, row.subject_id
            )));
        }
        let conveyed: Vec<String> = serde_json::from_str(&row.rights_json).unwrap_or_default();
        let item = pry!(crate::shelves::add_item_with_authority(
            &self.ctx.db,
            &self.shelf_id,
            &row.object_id,
            (!label.is_empty()).then_some(label.as_str()),
            conveyed,
            &row.id,
            &self.holder_instance_id,
        )
        .map_err(|e| capnp::Error::failed(format!("shelf add: {e:#}"))));
        self.ctx.poke();
        let mut ent = results.get().init_entry();
        ent.set_id(item.id.as_str());
        ent.set_label(item.label.as_str());
        Promise::ok(())
    }

    fn remove(
        &mut self,
        params: shelf::RemoveParams,
        _: shelf::RemoveResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        pry!(self.require_edit());
        let p = pry!(params.get());
        let entry_id = pry!(pry!(p.get_entry_id()).to_str()).to_string();
        // Unlike the home shelf (presentation-only hide), removing a
        // named-shelf item removes the EDGE: every holder loses the
        // access it conducted.
        let removed = pry!(crate::shelves::remove_item(&self.ctx.db, &self.shelf_id, &entry_id)
            .map_err(|e| capnp::Error::failed(format!("shelf remove: {e:#}"))));
        if !removed {
            return Promise::err(capnp::Error::failed(format!(
                "shelf remove: no item {entry_id} on this shelf"
            )));
        }
        self.ctx.poke();
        Promise::ok(())
    }

    fn reorder(
        &mut self,
        params: shelf::ReorderParams,
        _: shelf::ReorderResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        pry!(self.require_edit());
        let p = pry!(params.get());
        let mut order = Vec::new();
        for id in pry!(p.get_entry_ids()).iter() {
            order.push(pry!(pry!(id).to_str()).to_string());
        }
        pry!(crate::shelves::reorder_items(&self.ctx.db, &self.shelf_id, &order)
            .map_err(|e| capnp::Error::failed(format!("shelf reorder: {e:#}"))));
        self.ctx.poke();
        Promise::ok(())
    }
}
