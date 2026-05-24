// Caretaker server impls — one per interface. Direct port of
// packages/platformd/src/caretakers.ts.
//
// A caretaker is the server side of a capnp interface that wraps a
// remote Client (the actual provider's cap). Every method:
//   1. Calls broker.is_severed(cap_id); throws CapabilityRevoked if so.
//   2. Resolves the upstream via LazyProvider (waking the provider
//      grain if needed) and forwards.
//   3. Audits the call (ok / error / revoked).
//   4. Re-wraps any Capability returned, so the membrane stays
//      transitive — apps never see a raw provider cap.
//
// As of the wake-on-call slice the caretaker no longer caches the
// provider's ClientHook. Each forwarded method calls
// `self.ctx.provider.resolve().await` to get a fresh hook, so a
// hibernated/restarted provider re-binds transparently. The cost is
// one hashmap lookup per call (the ProvidersRegistry is in-process).
//
// New interfaces get a new file/impl; never bypass step 4.

use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_broker::{AuditInput, AuditStatus, Broker};
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use darude_wire::persistent_capnp::persistent;
use std::sync::Arc;

use super::lazy_provider::LazyProvider;

/// Live context shared by every method on a caretaker. The capability
/// id identifies the durable cap row this caretaker stands in for;
/// the broker uses it for sever checks + audit attribution.
pub struct CaretakerCtx {
    pub broker: Arc<Broker>,
    pub capability_id: String,
    pub subject_id: String,
    pub session_id: Option<String>,
    pub display_tag: Option<String>,
    /// Lazy reference to the upstream provider's cap. Resolved per
    /// call so provider restarts don't dangle the caretaker.
    pub provider: LazyProvider,
}

impl CaretakerCtx {
    fn clone_for_child(&self, capability_id: String, display_tag: Option<String>) -> Self {
        Self {
            broker: self.broker.clone(),
            capability_id,
            subject_id: self.subject_id.clone(),
            session_id: self.session_id.clone(),
            display_tag,
            provider: self.provider.clone(),
        }
    }
}

pub struct LlmChatV1Caretaker {
    ctx: CaretakerCtx,
}

impl LlmChatV1Caretaker {
    pub fn new(ctx: CaretakerCtx) -> Self {
        Self { ctx }
    }

    fn audit(
        &self,
        operation: &str,
        status: AuditStatus,
        error: Option<String>,
        model: Option<String>,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
    ) {
        let _ = self.ctx.broker.audit(&AuditInput {
            caretaker_id: self.ctx.capability_id.clone(),
            subject_id: self.ctx.subject_id.clone(),
            session_id: self.ctx.session_id.clone(),
            interface: Some("llm.chat.v1".into()),
            operation: operation.into(),
            model,
            input_tokens,
            output_tokens,
            status,
            error,
        });
    }
}

/// Helper: convert a LazyProvider-resolution Result into a capnp Error
/// shape so caretaker bodies can `?` on it.
fn lazy_err(e: anyhow::Error) -> capnp::Error {
    capnp::Error::failed(format!("provider resolution failed: {e}"))
}

/// LlmChatV1 extends(Persistent), so every LlmChatV1::Server impl
/// must also be a persistent::Server. The caretaker's save() is the
/// one place this actually does work: it asks the broker to mint a
/// SturdyRef pointing at THIS caretaker's underlying (provider,
/// interface) pair, parented to this caretaker's broker capability
/// row. Restore via `BootstrapApi.restore(token)` walks the same
/// path as `saveBy`-minted tokens — both end up in the sturdy_refs
/// table, both honor the parent-chain sever check.
impl persistent::Server for LlmChatV1Caretaker {
    fn save(
        &mut self,
        _params: persistent::SaveParams,
        mut results: persistent::SaveResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            return Promise::err(capnp::Error::failed(format!(
                "save: capability {} has been revoked",
                self.ctx.capability_id
            )));
        }
        match self.ctx.broker.mint_sturdy_ref(
            &self.ctx.provider.provider_id,
            &self.ctx.provider.interface,
            // Carry through the sub-object marker if this caretaker
            // is itself a sub-object cap (Phase 3). Re-saving a
            // restored sub-object cap yields a token that points at
            // the same (grain, objectId), not a new top-level one.
            self.ctx
                .provider
                .object_id
                .as_ref()
                .map(|b| {
                    use base64::Engine;
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
                })
                .as_deref(),
            &self.ctx.subject_id,
            Some(&self.ctx.capability_id),
        ) {
            Ok(token) => {
                results.get().set_token(token.as_bytes());
                Promise::ok(())
            }
            Err(e) => Promise::err(capnp::Error::failed(e.to_string())),
        }
    }
}

impl llm_chat_v1::Server for LlmChatV1Caretaker {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            self.audit(
                "complete",
                AuditStatus::Revoked,
                Some("capability severed".into()),
                None,
                None,
                None,
            );
            return Promise::err(capnp::Error::failed(format!(
                "capability {} has been revoked",
                self.ctx.capability_id
            )));
        }

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        let provider = self.ctx.provider.clone();

        Promise::from_future(async move {
            let (hook, _busy) = provider.resolve().await.map_err(lazy_err)?;
            let upstream: llm_chat_v1::Client = FromClientHook::new(hook);
            let mut req = upstream.chat_request();
            let in_req = params.get()?.get_req()?;
            req.get().set_req(in_req)?;
            match req.send().promise.await {
                Ok(resp) => {
                    let r = resp.get()?;
                    let inner = r.get_resp()?;
                    let model_str = inner.get_model()?.to_str()?.to_string();
                    let input_tokens = inner.get_input_tokens();
                    let output_tokens = inner.get_output_tokens();
                    results.get().set_resp(inner)?;
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "complete".into(),
                        model: Some(model_str),
                        input_tokens: Some(input_tokens),
                        output_tokens: Some(output_tokens),
                        status: AuditStatus::Ok,
                        error: None,
                    });
                    Ok(())
                }
                Err(e) => {
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "complete".into(),
                        model: None,
                        input_tokens: None,
                        output_tokens: None,
                        status: AuditStatus::Error,
                        error: Some(e.to_string()),
                    });
                    Err(e)
                }
            }
        })
    }

    fn with_tag(
        &mut self,
        params: llm_chat_v1::WithTagParams,
        mut results: llm_chat_v1::WithTagResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            return Promise::err(capnp::Error::failed(format!(
                "capability {} has been revoked",
                self.ctx.capability_id
            )));
        }
        let tag = pry!(pry!(pry!(params.get()).get_tag()).to_str()).to_string();
        // Find-or-create the tagged-child cap row in the broker, so
        // the parent_id chain captures the delegation. Reusing the
        // existing one (when alive) lets the per-user tagging in
        // basic-chat avoid spamming the DB.
        let child_cap_id = match self.ctx.broker.find_or_create_tagged_child(
            &self.ctx.capability_id,
            &tag,
            &self.ctx.subject_id,
            &self.ctx.capability_id,
            "llm.chat.v1",
        ) {
            Ok(id) => id,
            Err(e) => return Promise::err(capnp::Error::failed(e.to_string())),
        };
        let child_ctx = self.ctx.clone_for_child(child_cap_id, Some(tag));
        let child = LlmChatV1Caretaker::new(child_ctx);
        let client: llm_chat_v1::Client = capnp_rpc::new_client(child);
        results.get().set_cap(client);
        Promise::ok(())
    }

    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            self.audit(
                "agentStream",
                AuditStatus::Revoked,
                Some("capability severed".into()),
                None,
                None,
                None,
            );
            return Promise::err(capnp::Error::failed(format!(
                "capability {} has been revoked",
                self.ctx.capability_id
            )));
        }

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        let provider = self.ctx.provider.clone();

        Promise::from_future(async move {
            let (hook, _busy) = provider.resolve().await.map_err(lazy_err)?;
            let upstream: llm_chat_v1::Client = FromClientHook::new(hook);
            let mut req = upstream.agent_stream_request();
            let p = params.get()?;
            let in_req = p.get_req()?;
            let sink = p.get_sink()?;
            req.get().set_req(in_req)?;
            req.get().set_sink(sink);

            match req.send().promise.await {
                Ok(resp) => {
                    let r = resp.get()?;
                    let inner = r.get_resp()?;
                    let mut total_in: u32 = 0;
                    let mut total_out: u32 = 0;
                    for s in inner.get_steps()?.iter() {
                        total_in = total_in.saturating_add(s.get_input_tokens());
                        total_out = total_out.saturating_add(s.get_output_tokens());
                    }
                    results.get().set_resp(inner)?;
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "agentStream".into(),
                        model: None,
                        input_tokens: Some(total_in),
                        output_tokens: Some(total_out),
                        status: AuditStatus::Ok,
                        error: None,
                    });
                    Ok(())
                }
                Err(e) => {
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "agentStream".into(),
                        model: None,
                        input_tokens: None,
                        output_tokens: None,
                        status: AuditStatus::Error,
                        error: Some(e.to_string()),
                    });
                    Err(e)
                }
            }
        })
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            self.audit(
                "agent",
                AuditStatus::Revoked,
                Some("capability severed".into()),
                None,
                None,
                None,
            );
            return Promise::err(capnp::Error::failed(format!(
                "capability {} has been revoked",
                self.ctx.capability_id
            )));
        }

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        let provider = self.ctx.provider.clone();

        Promise::from_future(async move {
            let (hook, _busy) = provider.resolve().await.map_err(lazy_err)?;
            let upstream: llm_chat_v1::Client = FromClientHook::new(hook);
            let mut req = upstream.agent_request();
            // set_req on the auto-generated wrapper copies the
            // AgentRequest struct including the tools list of OpaqueCap
            // — capnp's pointer copy threads each cap reference through
            // to the upstream call, so tools the user offered to the
            // chat (via /api/powerbox/offer) reach the provider intact.
            let in_req = params.get()?.get_req()?;
            req.get().set_req(in_req)?;

            match req.send().promise.await {
                Ok(resp) => {
                    let r = resp.get()?;
                    let inner = r.get_resp()?;
                    // Sum input/output tokens across the loop's
                    // model-turn steps; the agent loop already
                    // recorded them per turn.
                    let mut total_in: u32 = 0;
                    let mut total_out: u32 = 0;
                    for s in inner.get_steps()?.iter() {
                        total_in = total_in.saturating_add(s.get_input_tokens());
                        total_out = total_out.saturating_add(s.get_output_tokens());
                    }
                    results.get().set_resp(inner)?;
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "agent".into(),
                        model: None,
                        input_tokens: Some(total_in),
                        output_tokens: Some(total_out),
                        status: AuditStatus::Ok,
                        error: None,
                    });
                    Ok(())
                }
                Err(e) => {
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "agent".into(),
                        model: None,
                        input_tokens: None,
                        output_tokens: None,
                        status: AuditStatus::Error,
                        error: Some(e.to_string()),
                    });
                    Err(e)
                }
            }
        })
    }
}
