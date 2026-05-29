// GenericCaretaker — interface-agnostic broker-membrane wrapper.
//
// Hand-rolled ClientHook impl that forwards any (interface_id,
// method_id) to an upstream cap resolved lazily through
// LazyProvider, while interposing:
//   - sever check (broker.is_severed before every call)
//   - audit emission (one row per forwarded call, method id +
//     status). Anything richer — token counts, model attribution,
//     budget tracking — is the job of an enforcer grain in front
//     of the provider, NOT of platformd. The platform stays
//     interface-blind.
//   - Persistent.save dispatch (mints a SturdyRef instead of
//     forwarding) so cap.save() works on every saveable interface
//     without per-interface plumbing
//
// This is what removes platformd's hardcoded knowledge of specific
// interfaces. The old `mint_caretaker` had a `match cap.interface
// { "llm.chat.v1" => ... }` — and the typed branch existed solely
// to record llm-flavored audit fields (model name, token counts).
// That's grain business, not platform business; it's gone now.
//
// new_call is allocated via capnp-rpc's local::Request (exposed by
// the workspace fork at vendor/capnp-rpc) so we don't have to
// re-implement the Request/Params/Results machinery — local does
// the right thing and routes send() back through our `call`.
//
// Known limitations (documented for follow-ups):
//   - Returned caps from forwarded methods are NOT wrapped — they
//     come back raw from the upstream. The membrane is opaque per-
//     call but not transitive across returned caps. Schema-driven
//     reflection on responses could close this; out of scope here.
//   - Audit records only method-id + status; interface-specific
//     extracts (token counts, model name) stay with the typed
//     LlmChatV1Caretaker that overrides for that interface.

use capnp::capability::Promise;
use capnp::private::capability::{ClientHook, ParamsHook, ResultsHook};
use capnp::Error;
use capnp_rpc::local;
use darude_broker::{AuditInput, AuditStatus, Broker};
use std::rc::Rc;
use std::sync::Arc;

use super::lazy_provider::LazyProvider;

/// Persistent type id, looked up at runtime once so we can route
/// save() calls without typed dispatch.
fn persistent_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::persistent_capnp::persistent::Client as HasTypeId>::TYPE_ID
}

/// Taggable type id. The generic caretaker intercepts
/// Taggable.withTag (method 0) for any wrapped interface — the
/// platform delegation-tagging primitive, handled exactly like
/// Persistent.save. No interface-specific knowledge.
fn taggable_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::taggable_capnp::taggable::Client as HasTypeId>::TYPE_ID
}

pub struct GenericCaretaker {
    pub broker: Arc<Broker>,
    pub capability_id: String,
    pub subject_id: String,
    pub session_id: Option<String>,
    pub interface: String,
    pub provider: LazyProvider,
}

impl GenericCaretaker {
    pub fn into_client_hook(self) -> Box<dyn ClientHook> {
        Box::new(GenericCaretakerHook {
            inner: Rc::new(self),
        })
    }
}

#[derive(Clone)]
struct GenericCaretakerHook {
    inner: Rc<GenericCaretaker>,
}

impl GenericCaretakerHook {
    fn audit(&self, method_id: u16, status: AuditStatus, error: Option<String>) {
        let _ = self.inner.broker.audit(&AuditInput {
            caretaker_id: self.inner.capability_id.clone(),
            subject_id: self.inner.subject_id.clone(),
            session_id: self.inner.session_id.clone(),
            interface: Some(self.inner.interface.clone()),
            // <interface>#<method_id> — interface-blind (just data
            // the caretaker already holds) but more legible in the
            // audit log than a bare method id. We don't resolve the
            // method NAME because that would require schema
            // reflection, i.e. interface-specific knowledge.
            operation: format!("{}#{method_id}", self.inner.interface),
            model: None,
            input_tokens: None,
            output_tokens: None,
            status,
            error,
        });
    }

    /// Persistent.save: mint a SturdyRef pointing at the caretaker's
    /// underlying (provider, interface, [object_id]) and stuff the
    /// token bytes into the result builder at the standard
    /// SaveResults shape (a single Data field at ordinal 0).
    fn handle_save(&self, results: Box<dyn ResultsHook>) -> Promise<(), Error> {
        if self.inner.broker.is_severed(&self.inner.capability_id) {
            return Promise::err(Error::failed(format!(
                "save: capability {} has been revoked",
                self.inner.capability_id
            )));
        }
        let object_id_b64 = self.inner.provider.object_id.as_ref().map(|b| {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
        });
        let token = match self.inner.broker.mint_sturdy_ref(
            &self.inner.provider.provider_id,
            &self.inner.provider.interface,
            object_id_b64.as_deref(),
            &self.inner.subject_id,
            Some(&self.inner.capability_id),
        ) {
            Ok(t) => t,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        // Build the SaveResults shape. We use the typed Builder
        // even though we're operating untyped — easier than poking
        // raw AnyPointer field offsets. init_as<Builder> allocates
        // the struct in the response message, then set_token writes
        // the field.
        use darude_wire::persistent_capnp::persistent::save_results;
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        let mut typed: save_results::Builder = any.init_as();
        typed.set_token(token.as_bytes());
        Promise::ok(())
    }

    /// Taggable.withTag(tag) -> Capability — a platform delegation-
    /// tagging primitive, NOT a provider call. Mints a broker
    /// tagged-child cap (parent = this caretaker) and returns a
    /// child caretaker bound to it, so calls through the child audit
    /// under the tag (per-user attribution like "alice [agent]").
    /// Works for any wrapped interface — no interface knowledge —
    /// the same way handle_save handles Persistent.save.
    ///
    /// The returned cap is an opaque Capability; the caller casts it
    /// back to whatever interface it holds. The child wraps the same
    /// provider, so it speaks the same interface (plus Taggable +
    /// Persistent) via the same generic caretaker.
    fn handle_with_tag(
        &self,
        params: Box<dyn ParamsHook>,
        results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        use darude_wire::taggable_capnp::taggable;
        let tag: String = {
            let read = (|| -> Result<String, Error> {
                let p = params.get()?;
                let typed: taggable::with_tag_params::Reader = p.get_as()?;
                Ok(typed.get_tag()?.to_str()?.to_string())
            })();
            match read {
                Ok(t) => t,
                Err(e) => return Promise::err(e),
            }
        };
        let child_cap_id = match self.inner.broker.find_or_create_tagged_child(
            &self.inner.capability_id,
            &tag,
            &self.inner.subject_id,
            &self.inner.provider.provider_id,
            &self.inner.interface,
        ) {
            Ok(id) => id,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        // Child caretaker: same provider/interface, new capability
        // id so its calls audit under the tagged-child grant.
        let child = GenericCaretaker {
            broker: self.inner.broker.clone(),
            capability_id: child_cap_id,
            subject_id: self.inner.subject_id.clone(),
            session_id: self.inner.session_id.clone(),
            interface: self.inner.interface.clone(),
            provider: self.inner.provider.clone(),
        };
        let child_hook = child.into_client_hook();
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        // taggable::withTag returns `cap :Capability` — set the child
        // hook into the result's capability slot.
        let mut typed = any.init_as::<taggable::with_tag_results::Builder>();
        typed.get_cap().set_as_capability(child_hook);
        Promise::ok(())
    }
}

impl ClientHook for GenericCaretakerHook {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        Box::new(self.clone())
    }

    fn new_call(
        &self,
        interface_id: u64,
        method_id: u16,
        size_hint: Option<capnp::MessageSize>,
    ) -> capnp::capability::Request<capnp::any_pointer::Owned, capnp::any_pointer::Owned> {
        // Allocate via local::Request and pass self as the target;
        // local::Request::send routes back into our call() with the
        // populated params and a fresh ResultsHook. This is the
        // whole reason we forked capnp-rpc — local::Request::new
        // is the cheapest legal way to mint a Request<any,any>
        // bound to a custom ClientHook.
        capnp::capability::Request::new(Box::new(local::Request::new(
            interface_id,
            method_id,
            size_hint,
            self.add_ref(),
        )))
    }

    fn call(
        &self,
        interface_id: u64,
        method_id: u16,
        params: Box<dyn ParamsHook>,
        results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        // Sever check first — applies uniformly to save() and
        // forwards. A revoked cap can't be saved or used.
        if self.inner.broker.is_severed(&self.inner.capability_id) {
            self.audit(method_id, AuditStatus::Revoked, Some("capability severed".into()));
            return Promise::err(Error::failed(format!(
                "capability {} has been revoked",
                self.inner.capability_id
            )));
        }
        // Persistent.save (the only Persistent method) intercepted
        // and handled in-broker. Everything else forwards upstream.
        if interface_id == persistent_type_id() && method_id == 0 {
            return self.handle_save(results);
        }
        // Taggable.withTag — platform delegation tagging, handled
        // here (not forwarded) for any wrapped interface. See
        // handle_with_tag.
        if interface_id == taggable_type_id() && method_id == 0 {
            return self.handle_with_tag(params, results);
        }

        let me = self.clone();
        Promise::from_future(async move {
            let (upstream, _busy) = me
                .inner
                .provider
                .resolve()
                .await
                .map_err(|e| Error::failed(format!("provider resolution failed: {e}")))?;
            // Forward by handing the same params+results boxes to
            // the upstream hook's call. The upstream is responsible
            // for filling `results` from its side of the wire.
            let result = upstream
                .call(interface_id, method_id, params, results)
                .await;
            match &result {
                Ok(()) => me.audit(method_id, AuditStatus::Ok, None),
                Err(e) => me.audit(method_id, AuditStatus::Error, Some(e.to_string())),
            }
            result
        })
    }

    fn get_brand(&self) -> usize {
        0
    }

    fn get_ptr(&self) -> usize {
        // Identity is the Rc's address; clones share it.
        Rc::as_ptr(&self.inner) as usize
    }

    fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
        // We're a settled local cap — not a promise.
        None
    }

    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
        None
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        Promise::ok(())
    }
}

/// Build a caretaker-wrapped ClientHook for a broker capability row.
/// `provider` knows how to (re-)resolve the upstream cap (typically
/// session-bound to a principal); the caretaker layered on top
/// handles audit, sever check, save, and taggable. Returns the
/// boxed ClientHook ready to ship to a caller.
pub fn mint_caretaker(
    broker: &Arc<Broker>,
    cap: &darude_broker::CapabilityRow,
    subject: &str,
    session: &str,
    provider: LazyProvider,
) -> Option<Box<dyn ClientHook>> {
    let g = GenericCaretaker {
        broker: broker.clone(),
        capability_id: cap.id.clone(),
        subject_id: subject.into(),
        session_id: Some(session.into()),
        interface: cap.interface.clone(),
        provider,
    };
    Some(g.into_client_hook())
}
