// Caretaker server impls — one per interface. Direct port of
// packages/platformd/src/caretakers.ts.
//
// A caretaker is the server side of a capnp interface that wraps a
// remote Client (the actual provider's cap, stashed in
// ProvidersRegistry). Every method:
//   1. Calls broker.is_severed(cap_id); throws CapabilityRevoked if so.
//   2. Forwards to the wrapped client.
//   3. Audits the call (ok / error / revoked).
//   4. Re-wraps any Capability returned, so the membrane stays
//      transitive — apps never see a raw provider cap.
//
// New interfaces get a new file/impl; never bypass step 4.

use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_broker::{AuditInput, AuditStatus, Broker};
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use std::sync::Arc;

/// Live context shared by every method on a caretaker. The capability
/// id identifies the durable cap row this caretaker stands in for;
/// the broker uses it for sever checks + audit attribution.
pub struct CaretakerCtx {
    pub broker: Arc<Broker>,
    pub capability_id: String,
    pub subject_id: String,
    pub session_id: Option<String>,
    pub display_tag: Option<String>,
}

pub struct LlmChatV1Caretaker {
    ctx: CaretakerCtx,
    /// The wrapped target — typed Client to the actual provider's
    /// llm.chat.v1 export, stashed by the platform's providers
    /// registry. We hold the raw hook so with_tag can clone it
    /// (capnp::capability::Client itself is !Clone).
    wrapped_hook: Box<dyn ClientHook>,
}

impl LlmChatV1Caretaker {
    pub fn new(ctx: CaretakerCtx, wrapped: llm_chat_v1::Client) -> Self {
        Self {
            ctx,
            wrapped_hook: wrapped.into_client_hook(),
        }
    }

    fn wrapped(&self) -> llm_chat_v1::Client {
        FromClientHook::new(self.wrapped_hook.add_ref())
    }

    fn audit(
        &self,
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
            // Operation name matches the TS side ("complete") so the
            // same e2e queries work against both implementations.
            operation: "complete".into(),
            model,
            input_tokens,
            output_tokens,
            status,
            error,
        });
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
        let upstream = self.wrapped();
        let mut req = upstream.chat_request();
        let in_req = pry!(pry!(params.get()).get_req());
        pry!(req.get().set_req(in_req));

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        Promise::from_future(async move {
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
        let child_ctx = CaretakerCtx {
            broker: self.ctx.broker.clone(),
            capability_id: child_cap_id,
            subject_id: self.ctx.subject_id.clone(),
            session_id: self.ctx.session_id.clone(),
            display_tag: Some(tag),
        };
        let child = LlmChatV1Caretaker {
            ctx: child_ctx,
            wrapped_hook: self.wrapped_hook.add_ref(),
        };
        let client: llm_chat_v1::Client = capnp_rpc::new_client(child);
        results.get().set_cap(client);
        Promise::ok(())
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            self.audit(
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
        let upstream = self.wrapped();
        let mut req = upstream.agent_request();
        // set_req on the auto-generated wrapper copies the
        // AgentRequest struct including the tools list of OpaqueCap
        // — capnp's pointer copy threads each cap reference through
        // to the upstream call, so tools the user offered to the
        // chat (via /api/powerbox/offer) reach the provider intact.
        let in_req = pry!(pry!(params.get()).get_req());
        pry!(req.get().set_req(in_req));

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        Promise::from_future(async move {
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

    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        if self.ctx.broker.is_severed(&self.ctx.capability_id) {
            self.audit(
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
        let upstream = self.wrapped();
        let mut req = upstream.agent_stream_request();
        let params = pry!(params.get());
        let in_req = pry!(params.get_req());
        // Forward the caller's events cap unchanged — provider pushes
        // step events directly to the chat's subscriber. The broker
        // doesn't interpose on the events cap (it's a caller-supplied
        // sink, not a platform-issued caretaker), so per-step pushes
        // skip the audit log; only the surrounding agent_stream call
        // is audited, mirroring agent().
        let events = pry!(params.get_events());
        {
            let mut b = req.get();
            pry!(b.reborrow().set_req(in_req));
            b.set_events(events);
        }

        let broker = self.ctx.broker.clone();
        let cap_id = self.ctx.capability_id.clone();
        let subject = self.ctx.subject_id.clone();
        let session = self.ctx.session_id.clone();
        Promise::from_future(async move {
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
}
