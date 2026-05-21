use std::sync::Arc;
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

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{AuditInput, AuditStatus, Broker};
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use std::rc::Rc;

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
    /// registry.
    wrapped: llm_chat_v1::Client,
}

impl LlmChatV1Caretaker {
    pub fn new(ctx: CaretakerCtx, wrapped: llm_chat_v1::Client) -> Self {
        Self { ctx, wrapped }
    }

    fn audit(&self, status: AuditStatus, error: Option<String>, model: Option<String>) {
        let _ = self.ctx.broker.audit(&AuditInput {
            caretaker_id: self.ctx.capability_id.clone(),
            subject_id: self.ctx.subject_id.clone(),
            session_id: self.ctx.session_id.clone(),
            interface: Some("llm.chat.v1".into()),
            operation: "chat".into(),
            model,
            input_tokens: None,
            output_tokens: None,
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
            self.audit(AuditStatus::Revoked, Some("capability severed".into()), None);
            return Promise::err(capnp::Error::failed(format!(
                "capability {} has been revoked",
                self.ctx.capability_id
            )));
        }
        // Forward: copy request struct into a new chat() call on the
        // wrapped client; copy the response back.
        let mut req = self.wrapped.chat_request();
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
                    results.get().set_resp(inner)?;
                    let _ = broker.audit(&AuditInput {
                        caretaker_id: cap_id,
                        subject_id: subject,
                        session_id: session,
                        interface: Some("llm.chat.v1".into()),
                        operation: "chat".into(),
                        model: Some(model_str),
                        input_tokens: Some(inner.get_input_tokens()),
                        output_tokens: Some(inner.get_output_tokens()),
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
                        operation: "chat".into(),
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
