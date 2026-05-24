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

use super::caretakers::{CaretakerCtx, LlmChatV1Caretaker};
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::providers::ProvidersRegistry;

pub struct BootstrapApiImpl {
    pub broker: Arc<Broker>,
    pub providers: ProvidersRegistry,
    /// Wake-on-call hook. Caretakers minted in this session hold a
    /// clone of this and call ensure_running before every forwarded
    /// method.
    pub starter: Rc<dyn InstanceStarter>,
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

/// Build a server-side caretaker for one (interface, capability_row).
/// Returns the wrapped client as a ClientHook (untyped). None means
/// "no Rust caretaker registered for this interface" — currently
/// only llm.chat.v1 is implemented; the others land as we add them.
fn mint_caretaker(
    broker: &Arc<Broker>,
    cap: &CapabilityRow,
    subject: &str,
    session: &str,
    provider: LazyProvider,
) -> Option<Box<dyn ClientHook>> {
    let ctx = CaretakerCtx {
        broker: broker.clone(),
        capability_id: cap.id.clone(),
        subject_id: subject.into(),
        session_id: Some(session.into()),
        display_tag: cap.display_tag.clone(),
        provider,
    };
    match cap.interface.as_str() {
        "llm.chat.v1" => {
            use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
            let ct = LlmChatV1Caretaker::new(ctx);
            let client: llm_chat_v1::Client = capnp_rpc::new_client(ct);
            Some(client.into_client_hook())
        }
        other => {
            tracing::warn!(iface = %other, "bootstrap: no caretaker registered for interface");
            None
        }
    }
}
