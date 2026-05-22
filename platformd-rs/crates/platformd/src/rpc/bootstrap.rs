use std::sync::Arc;
// BootstrapApi server impl — direct port of class BootstrapApi in
// supervisor.ts.
//
// Apps call handshake(provides) → receives requires. Provides go into
// ProvidersRegistry keyed by (instance_id, interface). Requires are
// built by walking the capabilities table for this subject; every row
// with a logical name and a known interface yields a caretaker
// pointing at the provider cap.

use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_broker::{Broker, CapabilityRow};
use darude_wire::bootstrap_capnp::bootstrap_api;
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use std::rc::Rc;
use std::time::Duration;

use super::caretakers::{CaretakerCtx, LlmChatV1Caretaker};
use super::powerbox::{PowerboxImpl, PowerboxState};
use super::providers::ProvidersRegistry;
use darude_wire::powerbox_capnp::powerbox;

const PROVIDER_RESOLVE_TIMEOUT: Duration = Duration::from_secs(15);

pub struct BootstrapApiImpl {
    pub broker: Arc<Broker>,
    pub providers: ProvidersRegistry,
    pub powerbox: PowerboxState,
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

        // 2. Find this subject's bootstrap caps and build one
        //    caretaker per (interface, logical) — same as
        //    supervisor.ts listBootstrapCaps + the iteration below.
        let caps = match self.broker.list_capabilities_for_subject(&self.instance_id) {
            Ok(v) => v,
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };

        let broker = self.broker.clone();
        let providers = self.providers.clone();
        let powerbox_state = self.powerbox.clone();
        let session = self.session_id.clone();
        let subject = self.instance_id.clone();

        Promise::from_future(async move {
            let mut out: Vec<(String, Box<dyn ClientHook>)> = Vec::new();
            for cap in caps {
                let Some(logical) = cap.logical.clone() else {
                    continue;
                };
                // Egress is sandbox-enforced, not caretaker-mediated.
                if cap.interface == "egress" {
                    continue;
                }
                // Powerbox is platform-synthesized: no upstream provider,
                // no caretaker wrapping. We mint a fresh PowerboxImpl
                // bound to this subject and hand it out.
                if cap.interface == "powerbox.v1" {
                    let impl_obj = PowerboxImpl {
                        subject_id: subject.clone(),
                        state: powerbox_state.clone(),
                        broker: broker.clone(),
                        providers: providers.clone(),
                    };
                    let client: powerbox::Client = capnp_rpc::new_client(impl_obj);
                    out.push((logical, client.into_client_hook()));
                    continue;
                }
                let provider = providers
                    .resolve(&cap.object_id, &cap.interface, PROVIDER_RESOLVE_TIMEOUT)
                    .await;
                let Some(provider) = provider else {
                    tracing::warn!(
                        instance = %subject,
                        object = %cap.object_id,
                        iface = %cap.interface,
                        "bootstrap: provider did not export interface in time"
                    );
                    continue;
                };
                if let Some(hook) =
                    mint_caretaker(&broker, &cap, &subject, &session, provider)
                {
                    out.push((logical, hook));
                }
            }

            let mut requires = results.get().init_requires(out.len() as u32);
            for (i, (name, hook)) in out.into_iter().enumerate() {
                let mut entry = requires.reborrow().get(i as u32);
                entry.set_name(&name);
                entry
                    .get_cap()
                    .set_as_capability(hook);
            }
            Ok(())
        })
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
    provider_hook: Box<dyn ClientHook>,
) -> Option<Box<dyn ClientHook>> {
    let ctx = CaretakerCtx {
        broker: broker.clone(),
        capability_id: cap.id.clone(),
        subject_id: subject.into(),
        session_id: Some(session.into()),
        display_tag: cap.display_tag.clone(),
    };
    match cap.interface.as_str() {
        "llm.chat.v1" => {
            let wrapped: llm_chat_v1::Client = FromClientHook::new(provider_hook);
            let ct = LlmChatV1Caretaker::new(ctx, wrapped);
            let client: llm_chat_v1::Client = capnp_rpc::new_client(ct);
            Some(client.into_client_hook())
        }
        other => {
            tracing::warn!(iface = %other, "bootstrap: no caretaker registered for interface");
            None
        }
    }
}
