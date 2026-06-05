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
// Returned caps from forwarded methods ARE wrapped: after the
// upstream call settles, the response struct is walked via
// schema-driven reflection (darude_wire's registered CGR for the
// called interface) and every capability it carries — top-level,
// nested in a struct, or inside a list-of-structs — is re-wrapped in
// a child caretaker before the response reaches the caller. The child
// is a broker cap row parented to this caretaker's cap, so a
// transitive sever of the parent reaches the returned cap, and each
// of its calls audits and sever-checks like any other. This makes the
// membrane transitive across returns, not just opaque per-call.
//
// Known limitations (documented for follow-ups):
//   - The wrapped returned cap is "captured": valid only for the
//     provider session that produced it (see LazyProvider::captured).
//     A returned cap that must survive provider hibernation has to be
//     Persistent — its save() forwards to the provider.
//   - Caps the CALLER passes IN (method params) are still forwarded
//     raw: ParamsHook is read-only, so wrapping them means rebuilding
//     the request, and the audit-subject for a provider→caller
//     callback is its own design question. Left as a follow-up.
//   - Caps inside a List(Capability) result field aren't rewrapped
//     (the dynamic-list API has no cap accessor); no current schema
//     returns one. Caps in a List(Struct) ARE handled.
//   - Returned caps are only rewrapped for interfaces the platform
//     can introspect (a registered CGR). Non-introspectable / raw
//     grains return their caps unwrapped, as before.
//   - Audit records only method-id + status; interface-specific
//     extracts (token counts, model name) stay with the typed
//     LlmChatV1Caretaker that overrides for that interface.

use capnp::capability::Promise;
use capnp::dynamic_struct;
use capnp::dynamic_value;
use capnp::introspect::TypeVariant;
use capnp::private::capability::{ClientHook, ParamsHook, ResultsHook};
use capnp::schema::{Field, StructSchema};
use capnp::Error;
use capnp_rpc::local;
use darude_broker::{AuditInput, AuditStatus, Broker, GrantParams};
use darude_runtime::introspect::SchemaCache;
use std::rc::Rc;
use std::sync::Arc;

use super::lazy_provider::LazyProvider;

thread_local! {
    /// Per-thread schema cache for walking forwarded responses. The
    /// caretaker runs on a single LocalSet, so a thread-local cache is
    /// shared by every caretaker on that thread; each interface's CGR
    /// is loaded at most once. !Send (RefCell inside), which suits the
    /// LocalSet world.
    static SCHEMA_CACHE: SchemaCache = SchemaCache::new();
}

/// Resolve the result struct schema for `(interface_id, method_id)`,
/// loading the interface's CGR from the wire registry on first use.
/// Returns None for interfaces the platform can't introspect — those
/// responses are forwarded with their caps unwrapped (documented).
fn result_struct_schema(interface_id: u64, method_id: u16) -> Option<StructSchema> {
    SCHEMA_CACHE.with(|cache| {
        if !cache.is_loaded(interface_id) {
            let bytes = darude_wire::schema_for_interface_id(interface_id)?;
            cache.load(bytes).ok()?;
            cache.mark_loaded(interface_id);
        }
        let info = cache.interface(interface_id).ok()?;
        let method = info.methods.iter().find(|m| m.ordinal == method_id)?;
        cache.struct_schema(method.result_type_id)
    })
}

/// The interface id a capability-typed field declares in the schema,
/// or `None` for a bare `Capability` slot. Mirrors the helper in
/// `darude_runtime::introspect` (kept local to avoid widening that
/// module's public surface for one accessor).
fn field_interface_id(field: Field) -> Option<u64> {
    use capnp::schema_capnp::{field as f, type_};
    let f::Slot(slot) = field.get_proto().which().ok()? else {
        return None;
    };
    if let type_::Interface(i) = slot.get_type().ok()?.which().ok()? {
        let id = i.get_type_id();
        if id != 0 {
            return Some(id);
        }
    }
    None
}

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

    /// Walk a forwarded method's populated result struct and re-wrap
    /// every capability it carries in a child caretaker, so returned
    /// caps cross the membrane like the caretaker they came from.
    /// No-op when the interface isn't introspectable (caps stay raw).
    fn rewrap_results(
        &self,
        interface_id: u64,
        method_id: u16,
        results: &mut dyn ResultsHook,
    ) -> Result<(), Error> {
        let Some(schema) = result_struct_schema(interface_id, method_id) else {
            return Ok(());
        };
        let builder = results.get()?;
        let mut dyn_builder = builder.get_dynamic(schema)?;
        self.rewrap_struct(&mut dyn_builder)
    }

    /// Recursively re-wrap caps in a dynamic struct: cap fields get a
    /// child caretaker; struct/list fields are descended into.
    fn rewrap_struct(&self, builder: &mut dynamic_struct::Builder) -> Result<(), Error> {
        let schema = builder.get_schema();
        let non_union = schema.get_non_union_fields()?;
        for i in 0..non_union.len() {
            self.rewrap_field(builder, non_union.get(i))?;
        }
        if let Some(active) = builder.which()? {
            self.rewrap_field(builder, active)?;
        }
        Ok(())
    }

    fn rewrap_field(
        &self,
        builder: &mut dynamic_struct::Builder,
        field: Field,
    ) -> Result<(), Error> {
        // Unset / inactive-union fields hold nothing to wrap.
        if !builder.reborrow_as_reader().has(field)? {
            return Ok(());
        }
        match field.get_type().which() {
            TypeVariant::Capability => {
                let hook = builder.reborrow_as_reader().get_capability(field)?;
                let wrapped = self.wrap_returned_cap(hook, field_interface_id(field).unwrap_or(0))?;
                builder.set_capability(field, wrapped)?;
            }
            // capnp's introspect layer reports an untyped `:Capability`
            // slot as AnyPointer (e.g. shelf Entry.cap, spawn cap). Try
            // reading it as a cap; if the pointer isn't one, leave it.
            TypeVariant::AnyPointer => {
                if let Ok(hook) = builder.reborrow_as_reader().get_capability(field) {
                    let wrapped = self.wrap_returned_cap(hook, 0)?;
                    if let dynamic_value::Builder::AnyPointer(mut ap) = builder.reborrow().init(field)? {
                        ap.set_as_capability(wrapped);
                    }
                }
            }
            TypeVariant::Struct(_) => {
                if let dynamic_value::Builder::Struct(mut sub) = builder.reborrow().get(field)? {
                    self.rewrap_struct(&mut sub)?;
                }
            }
            TypeVariant::List(_) => {
                if let dynamic_value::Builder::List(list) = builder.reborrow().get(field)? {
                    self.rewrap_list(list)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn rewrap_list(&self, mut list: capnp::dynamic_list::Builder) -> Result<(), Error> {
        match list.element_type().which() {
            TypeVariant::Struct(_) => {
                for i in 0..list.len() {
                    if let dynamic_value::Builder::Struct(mut sub) = list.reborrow().get(i)? {
                        self.rewrap_struct(&mut sub)?;
                    }
                }
            }
            TypeVariant::List(_) => {
                for i in 0..list.len() {
                    if let dynamic_value::Builder::List(sub) = list.reborrow().get(i)? {
                        self.rewrap_list(sub)?;
                    }
                }
            }
            // List(Capability) has no dynamic cap accessor in this capnp
            // and no current schema returns one; flag rather than leak
            // silently if that ever changes.
            TypeVariant::Capability | TypeVariant::AnyPointer => {
                tracing::warn!(
                    interface = %self.inner.interface,
                    "rewrap: List(Capability) result left unwrapped (unsupported)"
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// Mint a child caretaker for a cap returned from a forwarded call.
    /// The broker child row is parented to this caretaker's cap (so a
    /// transitive sever reaches it) and the caretaker wraps the live
    /// `raw` hook via LazyProvider::with_captured.
    fn wrap_returned_cap(
        &self,
        raw: Box<dyn ClientHook>,
        cap_interface_id: u64,
    ) -> Result<Box<dyn ClientHook>, Error> {
        let interface = (cap_interface_id != 0)
            .then(|| darude_wire::interface_name_for_id(cap_interface_id))
            .flatten()
            .unwrap_or_else(|| self.inner.interface.clone());
        let child_id = self
            .inner
            .broker
            .grant_capability(&GrantParams {
                subject_id: self.inner.subject_id.clone(),
                // Best-effort object label: the grain that vended it.
                object_id: self.inner.provider.provider_id.clone(),
                rights: Vec::new(),
                parent_id: Some(self.inner.capability_id.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
            })
            .map_err(|e| Error::failed(format!("wrap returned cap: {e}")))?;
        let provider = self.inner.provider.with_captured(interface.clone(), raw);
        let child = GenericCaretaker {
            broker: self.inner.broker.clone(),
            capability_id: child_id,
            subject_id: self.inner.subject_id.clone(),
            session_id: self.inner.session_id.clone(),
            interface,
            provider,
        };
        Ok(child.into_client_hook())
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
        // Persistent.save (the only Persistent method): the broker
        // mints a SturdyRef from (provider, interface, object_id). For
        // a CAPTURED cap (one we wrapped on return) there's no stable
        // object_id, so the generic ref would point at the wrong
        // object — instead let save() forward to the provider, which
        // mints a real token iff it implemented Persistent on that cap
        // (the tiered, opt-in durability story). Direct caretakers keep
        // the in-broker save.
        if interface_id == persistent_type_id()
            && method_id == 0
            && self.inner.provider.captured.is_none()
        {
            return self.handle_save(results);
        }
        // Taggable.withTag — platform delegation tagging, handled
        // here (not forwarded) for any wrapped interface, captured or
        // not. See handle_with_tag.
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
            // We can't forward `results` straight through and still
            // inspect it afterwards (the box is consumed by the call),
            // so we interpose: issue a fresh call on the upstream, copy
            // the caller's params across (inbound caps forwarded raw —
            // see module note), await, then copy the response into the
            // caller's `results` and re-wrap any caps it carries.
            let mut req =
                upstream.new_call(interface_id, method_id, None);
            req.get().set_as(params.get()?)?;
            let response = match req.send().promise.await {
                Ok(r) => {
                    me.audit(method_id, AuditStatus::Ok, None);
                    r
                }
                Err(e) => {
                    me.audit(method_id, AuditStatus::Error, Some(e.to_string()));
                    return Err(e);
                }
            };
            let mut results = results;
            results.get()?.set_as(response.get()?)?;
            me.rewrap_results(interface_id, method_id, &mut *results)?;
            Ok(())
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
    interface: &str,
    subject: &str,
    session: &str,
    provider: LazyProvider,
) -> Option<Box<dyn ClientHook>> {
    let g = GenericCaretaker {
        broker: broker.clone(),
        capability_id: cap.id.clone(),
        subject_id: subject.into(),
        session_id: Some(session.into()),
        interface: interface.into(),
        provider,
    };
    Some(g.into_client_hook())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{NoopStarter, PrincipalKey, SessionPool};
    use capnp::capability::FromClientHook;
    use darude_broker::Db;
    use darude_wire::cap_echo_v1_capnp::cap_echo;
    use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
    use darude_wire::persistent_capnp::persistent;
    use std::path::PathBuf;

    // A minimal llm.chat.v1 grain whose chat() returns fixed text. It's
    // the cap cap-echo hands back, so we can prove the RETURNED cap is
    // itself a caretaker (audited + transitively severable).
    struct FakeLlm;
    impl persistent::Server for FakeLlm {}
    impl llm_chat_v1::Server for FakeLlm {
        fn chat(
            &mut self,
            _params: llm_chat_v1::ChatParams,
            mut results: llm_chat_v1::ChatResults,
        ) -> Promise<(), Error> {
            results.get().init_resp().set_text("fake-llm-reply");
            Promise::ok(())
        }
    }

    // cap-echo's passthru: hand the passed-in cap straight back.
    struct Echo;
    impl persistent::Server for Echo {}
    impl cap_echo::Server for Echo {
        fn passthru(
            &mut self,
            params: cap_echo::PassthruParams,
            mut results: cap_echo::PassthruResults,
        ) -> Promise<(), Error> {
            let llm: llm_chat_v1::Client =
                capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_llm());
            results.get().set_llm(llm);
            Promise::ok(())
        }
    }

    fn caretaker_over(
        broker: &Arc<Broker>,
        cap_id: &str,
        captured: Box<dyn ClientHook>,
    ) -> Box<dyn ClientHook> {
        // resolve() short-circuits on the captured hook, so the session
        // binding is never dialed — a temp-dir pool is fine here.
        let base = LazyProvider::direct(
            "echo-grain",
            "cap_echo.v1",
            Rc::new(NoopStarter),
            Rc::new(SessionPool::new(PathBuf::from(std::env::temp_dir()))),
            PrincipalKey::anonymous(),
            Vec::new(),
        );
        let provider = base.with_captured("cap_echo.v1", captured);
        GenericCaretaker {
            broker: broker.clone(),
            capability_id: cap_id.to_string(),
            subject_id: "alice".into(),
            session_id: Some("sess".into()),
            interface: "cap_echo.v1".into(),
            provider,
        }
        .into_client_hook()
    }

    fn root_cap(broker: &Arc<Broker>) -> String {
        broker
            .grant_capability(&GrantParams {
                subject_id: "alice".into(),
                object_id: "echo-grain".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
            })
            .unwrap()
    }

    #[test]
    fn returned_cap_is_wrapped_and_transitively_severable() {
        // cap_echo.v1 isn't platform-seeded; register it so the
        // caretaker can introspect passthru's result struct.
        let (id, bytes) = darude_wire::compiled_schema_for_interface("cap_echo.v1").unwrap();
        darude_wire::register_schema("cap_echo.v1", id, bytes.to_vec());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            // The cap-echo grain, behind our caretaker.
            let echo_client: cap_echo::Client = capnp_rpc::new_client(Echo);
            let caretaker = caretaker_over(&broker, &root, echo_client.into_client_hook());
            let echo: cap_echo::Client = FromClientHook::new(caretaker);

            // Pass an llm cap through passthru; get the cap back.
            let llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = echo.passthru_request();
            req.get().set_llm(llm);
            let resp = req.send().promise.await.unwrap();
            let returned: llm_chat_v1::Client = resp.get().unwrap().get_llm().unwrap();

            // The returned cap minted a child broker row under `root`.
            let child = broker
                .list_capabilities()
                .unwrap()
                .into_iter()
                .find(|c| c.parent_id.as_deref() == Some(root.as_str()))
                .expect("returned cap should mint a child broker row");

            // Invoking the returned cap works AND audits under the child.
            let mut creq = returned.chat_request();
            creq.get().init_req().set_model("");
            let cresp = creq.send().promise.await.unwrap();
            assert_eq!(
                cresp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "fake-llm-reply"
            );
            let child_audits: i64 = broker.db().with(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM audit_events WHERE caretaker_id = ?1",
                    [child.id.as_str()],
                    |r| r.get(0),
                )
                .unwrap()
            });
            assert!(child_audits >= 1, "returned-cap call must audit under its child cap");

            // Transitive sever: revoking the parent kills the returned cap.
            broker.sever(&root, "test").unwrap();
            let mut creq2 = returned.chat_request();
            creq2.get().init_req().set_model("");
            assert!(
                creq2.send().promise.await.is_err(),
                "severing the parent must revoke the returned cap"
            );
        });
    }

    // A direct (non-captured) caretaker still handles save() in-broker;
    // only captured returned-cap caretakers forward it. Guards the
    // conditional in call().
    #[test]
    fn direct_caretaker_still_saves_in_broker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            // A *direct* caretaker (captured = None): handle_save mints a
            // sturdyref straight from the broker, no upstream needed.
            let provider = LazyProvider::direct(
                "llm-grain",
                "llm.chat.v1",
                Rc::new(NoopStarter),
                Rc::new(SessionPool::new(PathBuf::from(std::env::temp_dir()))),
                PrincipalKey::anonymous(),
                Vec::new(),
            );
            let hook = GenericCaretaker {
                broker: broker.clone(),
                capability_id: root.clone(),
                subject_id: "alice".into(),
                session_id: Some("sess".into()),
                interface: "llm.chat.v1".into(),
                provider,
            }
            .into_client_hook();
            let cap: persistent::Client = FromClientHook::new(hook);
            let token = cap
                .save_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_token()
                .unwrap()
                .to_vec();
            assert!(!token.is_empty(), "in-broker save() should mint a sturdyref token");
        });
    }
}
