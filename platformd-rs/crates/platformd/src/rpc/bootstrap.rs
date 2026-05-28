use std::sync::Arc;
// BootstrapApi server impl — direct port of class BootstrapApi in
// supervisor.ts.
//
// Apps call handshake(provides) → receives requires. Provides go into
// ProvidersRegistry keyed by (instance_id, interface). Requires are
// built by walking the capabilities table for this subject; every row
// with a logical name and a known interface yields a caretaker
// pointing at the provider cap.
//
// As of the wake-on-call slice, the handshake no longer resolves the
// provider's hook eagerly — it just hands back a LazyProvider-backed
// caretaker. The first method call on that caretaker is what starts
// the provider grain (if needed) and resolves the live hook. This
// means a consumer can complete its handshake before its providers
// have ever booted, which is what makes hibernation + lazy-restore
// work.

use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_broker::{Broker, CapabilityRow};
use darude_wire::bootstrap_capnp::bootstrap_api;
use std::rc::Rc;

use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::providers::ProvidersRegistry;

pub struct BootstrapApiImpl {
    pub broker: Arc<Broker>,
    pub providers: ProvidersRegistry,
    /// Wake-on-call hook. Caretakers minted in this session hold a
    /// clone of this and call ensure_running before every forwarded
    /// method.
    pub starter: Rc<dyn InstanceStarter>,
    /// Data dir root. Spawn caps need this to materialize new
    /// instances' state/run directories via install::create_instance.
    pub data_dir: std::path::PathBuf,
    pub instance_id: String,
    /// Random per-connection id; threaded into the audit log so we can
    /// later cross-reference a chain of calls back to the HTTP session
    /// that triggered them.
    pub session_id: String,
}

impl bootstrap_api::Server for BootstrapApiImpl {
    fn handshake(
        &mut self,
        params: bootstrap_api::HandshakeParams,
        mut results: bootstrap_api::HandshakeResults,
    ) -> Promise<(), capnp::Error> {
        // 1. Stash provided caps. The capnp `Capability` field is an
        //    AnyPointer; extract via get_as_capability::<Client>
        //    (capability::Client is the neutral wrapper) and pull the
        //    hook out of the resulting Client.
        let provides = pry!(pry!(params.get()).get_provides());
        for i in 0..provides.len() {
            let entry = provides.get(i);
            let name = pry!(pry!(entry.get_name()).to_str()).to_string();
            // Extract the cap via any generated Client (the carrier
            // type doesn't matter — we immediately unwrap to the
            // underlying hook). We use bootstrap_api::Client because
            // we already import it.
            let client: bootstrap_api::Client =
                pry!(entry.get_cap().get_as_capability());
            let hook: Box<dyn ClientHook> = client.into_client_hook();
            self.providers.register(&self.instance_id, &name, hook);
        }

        // 2. Find this subject's bootstrap caps. Each (interface,
        //    logical) row becomes a caretaker wrapping a LazyProvider
        //    — resolution happens on first method call, not here.
        let caps = match self.broker.list_capabilities_for_subject(&self.instance_id) {
            Ok(v) => v,
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };

        let mut out: Vec<(String, Box<dyn ClientHook>)> = Vec::new();
        for cap in caps {
            let Some(logical) = cap.logical.clone() else {
                continue;
            };
            // Egress is sandbox-enforced, not caretaker-mediated.
            if cap.interface == "egress" {
                continue;
            }
            // Platform-vended Spawn cap. Recognized by interface
            // name; bypasses the providers-registry path because
            // there's no upstream grain — SpawnImpl is hosted by
            // platformd itself.
            if cap.interface == "spawn.v1" {
                use darude_wire::spawn_capnp::spawn;
                let allow_packages =
                    super::spawner::parse_spawn_allowlist(&cap.rights_json);
                let spawn_impl = super::spawner::SpawnImpl {
                    db: self.broker.db(),
                    broker: self.broker.clone(),
                    providers: self.providers.clone(),
                    starter: self.starter.clone(),
                    data_dir: self.data_dir.clone(),
                    spawner_instance_id: self.instance_id.clone(),
                    authority_cap_id: cap.id.clone(),
                    allow_packages,
                    session_id: self.session_id.clone(),
                };
                let client: spawn::Client = capnp_rpc::new_client(spawn_impl);
                out.push((logical, client.into_client_hook()));
                continue;
            }
            let provider = LazyProvider::new(
                cap.object_id.clone(),
                cap.interface.clone(),
                self.providers.clone(),
                self.starter.clone(),
            );
            if let Some(hook) = mint_caretaker(
                &self.broker,
                &cap,
                &self.instance_id,
                &self.session_id,
                provider,
            ) {
                out.push((logical, hook));
            }
        }

        let mut requires = results.get().init_requires(out.len() as u32);
        for (i, (name, hook)) in out.into_iter().enumerate() {
            let mut entry = requires.reborrow().get(i as u32);
            entry.set_name(&name);
            entry.get_cap().set_as_capability(hook);
        }
        Promise::ok(())
    }

    fn save_by(
        &mut self,
        params: bootstrap_api::SaveByParams,
        mut results: bootstrap_api::SaveByResults,
    ) -> Promise<(), capnp::Error> {
        let logical = pry!(pry!(pry!(params.get()).get_logical()).to_str()).to_string();
        // Look up the capability row keyed by (subject, logical).
        // saveBy is intentionally restricted to handshake-time caps —
        // those are the ones with a non-null `logical` column.
        let cap = match self.broker.list_capabilities_for_subject(&self.instance_id) {
            Ok(caps) => caps.into_iter().find(|c| c.logical.as_deref() == Some(&logical)),
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };
        let Some(cap) = cap else {
            return Promise::err(capnp::Error::failed(format!(
                "saveBy: no cap with logical '{logical}' for instance {}",
                self.instance_id
            )));
        };
        if self.broker.is_severed(&cap.id) {
            return Promise::err(capnp::Error::failed(format!(
                "saveBy: cap '{logical}' has been revoked"
            )));
        }
        match self.broker.mint_sturdy_ref(
            &cap.object_id,
            &cap.interface,
            None,
            &self.instance_id,
            Some(&cap.id),
        ) {
            Ok(token) => {
                results.get().set_token(token.as_bytes());
                Promise::ok(())
            }
            Err(e) => Promise::err(capnp::Error::failed(e.to_string())),
        }
    }

    fn save_sub_object(
        &mut self,
        params: bootstrap_api::SaveSubObjectParams,
        mut results: bootstrap_api::SaveSubObjectResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let interface = pry!(pry!(p.get_interface()).to_str()).to_string();
        let object_id_bytes = pry!(p.get_object_id());
        // Encode object_id as base64 so it fits cleanly in the
        // sturdy_refs table's TEXT column. The grain hands us
        // arbitrary bytes; restore decodes back before passing to
        // restorable.restore.
        use base64::Engine;
        let object_id_str =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(object_id_bytes);
        // Provider for sub-object refs is the calling grain itself.
        // No parent_cap_id: the grain is saving its own data, not a
        // delegated cap. (If the cap was acquired via grant, future
        // phases can thread the receiving grant's id here.)
        match self.broker.mint_sturdy_ref(
            &self.instance_id,
            &interface,
            Some(&object_id_str),
            &self.instance_id,
            None,
        ) {
            Ok(token) => {
                results.get().set_token(token.as_bytes());
                Promise::ok(())
            }
            Err(e) => Promise::err(capnp::Error::failed(e.to_string())),
        }
    }

    fn restore(
        &mut self,
        params: bootstrap_api::RestoreParams,
        mut results: bootstrap_api::RestoreResults,
    ) -> Promise<(), capnp::Error> {
        let token_bytes = pry!(pry!(params.get()).get_token());
        let token = match std::str::from_utf8(token_bytes) {
            Ok(s) => s.to_string(),
            Err(_) => return Promise::err(capnp::Error::failed("restore: token not utf-8".into())),
        };
        let row = match self.broker.restore_sturdy_ref(&token, &self.instance_id) {
            Ok(Some(r)) => r,
            Ok(None) => {
                return Promise::err(capnp::Error::failed(
                    "restore: unknown token, sever, or owner mismatch".into(),
                ));
            }
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };
        // Sub-object refs go down a different path: ask the owning
        // grain's restorable.v1 cap to reconstruct. The platform
        // wraps the resulting cap in a caretaker (for audit/sever).
        if let Some(obj_b64) = row.object_id.clone() {
            return self.restore_sub_object(row, obj_b64, results);
        }
        // Mint a fresh broker capability row to back the restored
        // caretaker. parent_id chains to the original grant so a
        // sever upstream cascades to this restored cap too.
        let new_cap_id = match self.broker.grant_capability(&darude_broker::GrantParams {
            subject_id: self.instance_id.clone(),
            object_id: row.provider_id.clone(),
            interface: row.interface.clone(),
            rights: vec![],
            parent_id: row.parent_cap_id.clone(),
            logical: None,
            display_tag: Some(format!("restore:{}", &token[..8.min(token.len())])),
            offerer_username: None,
        }) {
            Ok(id) => id,
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };
        let cap_row = darude_broker::CapabilityRow {
            id: new_cap_id,
            subject_id: self.instance_id.clone(),
            object_id: row.provider_id.clone(),
            interface: row.interface.clone(),
            rights_json: "[]".into(),
            parent_id: row.parent_cap_id.clone(),
            logical: None,
            display_tag: None,
            offerer_username: None,
            created_at: 0,
            expires_at: None,
            revoked_at: None,
        };
        let provider = LazyProvider::new(
            row.provider_id.clone(),
            row.interface.clone(),
            self.providers.clone(),
            self.starter.clone(),
        );
        let hook = match mint_caretaker(
            &self.broker,
            &cap_row,
            &self.instance_id,
            &self.session_id,
            provider,
        ) {
            Some(h) => h,
            None => {
                return Promise::err(capnp::Error::failed(format!(
                    "restore: no caretaker registered for interface {}",
                    row.interface
                )));
            }
        };
        results.get().get_cap().set_as_capability(hook);
        Promise::ok(())
    }
}

impl BootstrapApiImpl {
    /// Sub-object restore: mint a caretaker whose LazyProvider knows
    /// how to call back into the owning grain's `restorable.v1` cap.
    /// Every method on the returned caretaker triggers a fresh
    /// `restorable.restore(objectId)` round-trip — that's what makes
    /// the cap survive grain restarts. Cost: one extra call per
    /// forwarded method, on top of the usual caretaker overhead.
    fn restore_sub_object(
        &mut self,
        row: darude_broker::SturdyRefRow,
        object_id_b64: String,
        mut results: bootstrap_api::RestoreResults,
    ) -> Promise<(), capnp::Error> {
        use base64::Engine;
        let object_id = match base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&object_id_b64)
        {
            Ok(b) => b,
            Err(e) => {
                return Promise::err(capnp::Error::failed(format!(
                    "restore_sub_object: bad object_id encoding: {e}"
                )));
            }
        };
        let new_cap_id = match self.broker.grant_capability(&darude_broker::GrantParams {
            subject_id: self.instance_id.clone(),
            object_id: row.provider_id.clone(),
            interface: row.interface.clone(),
            rights: vec![],
            parent_id: row.parent_cap_id.clone(),
            logical: None,
            display_tag: Some(format!(
                "restore-sub:{}",
                &object_id_b64[..8.min(object_id_b64.len())]
            )),
            offerer_username: None,
        }) {
            Ok(id) => id,
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };
        let cap_row = CapabilityRow {
            id: new_cap_id,
            subject_id: self.instance_id.clone(),
            object_id: row.provider_id.clone(),
            interface: row.interface.clone(),
            rights_json: "[]".into(),
            parent_id: row.parent_cap_id.clone(),
            logical: None,
            display_tag: None,
            offerer_username: None,
            created_at: 0,
            expires_at: None,
            revoked_at: None,
        };
        let lp = LazyProvider::sub_object(
            row.provider_id.clone(),
            row.interface.clone(),
            object_id,
            self.providers.clone(),
            self.starter.clone(),
        );
        let hook = match mint_caretaker(
            &self.broker,
            &cap_row,
            &self.instance_id,
            &self.session_id,
            lp,
        ) {
            Some(h) => h,
            None => {
                return Promise::err(capnp::Error::failed(format!(
                    "restore_sub_object: no caretaker for interface {}",
                    row.interface
                )));
            }
        };
        results.get().get_cap().set_as_capability(hook);
        Promise::ok(())
    }
}

/// Build a server-side caretaker for one (interface, capability_row).
/// Always returns a GenericCaretaker — interface-agnostic broker-
/// membrane forwarding. Audit records method_id + status; rich
/// per-interface accounting (token counts, budget tracking) is the
/// responsibility of dedicated enforcer grains in front of the
/// provider, not of platformd. Keeping the platform interface-blind
/// is the architectural property worth preserving here.
pub fn mint_caretaker(
    broker: &Arc<Broker>,
    cap: &CapabilityRow,
    subject: &str,
    session: &str,
    provider: LazyProvider,
) -> Option<Box<dyn ClientHook>> {
    let g = super::generic_caretaker::GenericCaretaker {
        broker: broker.clone(),
        capability_id: cap.id.clone(),
        subject_id: subject.into(),
        session_id: Some(session.into()),
        interface: cap.interface.clone(),
        provider,
    };
    Some(g.into_client_hook())
}
