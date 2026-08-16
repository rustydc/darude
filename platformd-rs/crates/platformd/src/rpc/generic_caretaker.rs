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
// Caps crossing a forwarded call ARE re-wrapped, in BOTH directions.
// Because ParamsHook is read-only we can't both forward `results` and
// inspect it after, so the forward interposes: it issues a fresh call
// on the upstream, copies the caller's params across, and awaits, then
// copies the response into the caller's results. Both messages are
// walked via schema-driven reflection (darude_wire's registered CGR
// for the called interface) and every capability they carry — top-
// level, nested in a struct, or inside a list-of-structs — is wrapped
// in a child caretaker. The child is a broker cap row parented to this
// caretaker's cap, so a transitive sever of the parent reaches it, and
// each of its calls audits and sever-checks like any other. This makes
// the membrane transitive across both returns and passed-in caps, not
// just opaque per-call.
//
// A cap that is ALREADY a caretaker is recognized via the
// ClientHook::darude_caretaker_id extension and never double-wrapped —
// but it is not always passed as-is. A branded cap handed on to a THIRD
// grain mints a DELEGATION row (parent = the passed cap's own row,
// subject = the destination, rights verbatim, `membrane-pass` tag) and
// crosses as a sibling caretaker on that row forwarding to the same
// upstream — one interposition, correctly-attributed audit, severable
// hand-off (see delegate_branded, docs/membrane-completion.md). A cap
// returning HOME to its hosting grain, or landing back with its current
// holder (the loop-back shape), passes as-is: nothing to mediate,
// nothing new to record.
//
// Introspection is REQUIRED, not best-effort: a forwarded call on an
// interface with no registered schema can't be checked for caps, so
// the membrane refuses it (non_introspectable). Every real grain
// declares its schema at handshake, so this only bites a grain that
// failed to self-describe.
//
// A cap that crosses the same caretaker more than once is deduped by
// identity (its hook's get_ptr, a stable allocation address): the first
// crossing mints a child caretaker / broker row, later crossings of the
// same cap reuse it, so audit and sever stay coherent and a hot path that
// returns the same handle every call no longer grows the table. The cache
// pins the raw cap alive, so its address can't be recycled under us (no
// ABA). Distinct caps still each mint a row, as they must.
//
// Caps inside a List(Capability) ARE re-wrapped, element by element, via
// the vendored dynamic-list cap accessors (capnp/src/dynamic_list.rs) —
// the same treatment as a scalar cap field or a List(Struct).
//
// Known limitations (documented for follow-ups):
//   - A wrapped cap is "captured": valid only for the provider session
//     that produced it (see LazyProvider::captured). A returned cap
//     that must survive provider hibernation has to be Persistent — its
//     save() forwards to the provider.
//   - A List(AnyPointer) carrying caps still can't be re-wrapped (the
//     dynamic API can't distinguish a cap pointer from any other), so
//     such a call is refused rather than leaked. No current schema uses
//     one.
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
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::SessionPool;
use capnp::capability::FromClientHook;
use darude_wire::observer_v1_capnp::{exercise, observer};

thread_local! {
    /// Per-thread schema cache for walking forwarded responses. The
    /// caretaker runs on a single LocalSet, so a thread-local cache is
    /// shared by every caretaker on that thread; each interface's CGR
    /// is loaded at most once. !Send (RefCell inside), which suits the
    /// LocalSet world.
    static SCHEMA_CACHE: SchemaCache = SchemaCache::new();

    /// Count of caps wrapped by the in-progress `rewrap_pointer` walk, for
    /// the forward diagnostic. Reset at the start of each walk; the walk is
    /// synchronous so a thread-local needs no nesting guard.
    static WRAP_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What the eager crossing-time save learns from the provider
/// (docs/membrane-completion.md, stage 3): the recreate key plus the
/// wakeup policy and display name the provider's `save()` response
/// carries. Armed on the caretaker so (a) a failed captured forward can
/// restore-and-retry, and (b) a later holder-side `save()` is served
/// locally — no provider round trip, and it works even after the
/// captured session died.
#[derive(Clone)]
struct EagerSave {
    key: Vec<u8>,
    policy_kind: darude_wire::persistent_capnp::wakeup_policy::Kind,
    interval_ms: u32,
    name: String,
}

/// Field name for diagnostics; empty on any error.
fn field_label(field: Field) -> String {
    field
        .get_proto()
        .get_name()
        .ok()
        .and_then(|n| n.to_str().ok().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// Which side of a method's signature to introspect.
#[derive(Clone, Copy)]
enum Side {
    Params,
    Results,
}

/// Which side of a forwarded call a cap crossed on. Used to propagate
/// the wrapping caretaker's VAT bookkeeping to the child (see the
/// `upstream_vat`/`caller_vat` fields): a results cap comes from the
/// parent's upstream vat and lands with the parent's caller; a params
/// cap comes from the parent's caller and lands with the parent's
/// upstream. Getting this wrong points a captured save's restore at a
/// grain that can't rebuild the object (the watch/notify shape — a Sink
/// handing its Trigger to a Source — is a params crossing, and a
/// self_notify callback is a results crossing nested under one).
#[derive(Clone, Copy, PartialEq)]
pub enum CapOrigin {
    Provider,
    Caller,
}

/// Resolve the param-or-result struct schema for a forwarded
/// `(interface_id, method_id)`. `caretaker_interface` is the name the
/// caretaker was minted for; its CGR closure contains the called
/// interface plus every superinterface and nested return-type the
/// method can reference, so loading it once makes superinterface and
/// returned-sub-cap calls introspectable too.
///
/// Returns None only when the platform genuinely can't introspect the
/// interface (no registered CGR anywhere). Callers treat that as a hard
/// error — the membrane refuses to forward a call it can't mediate
/// (see the module note on requiring introspectability).
fn method_struct_schema(
    caretaker_interface: &str,
    interface_id: u64,
    method_id: u16,
    side: Side,
) -> Option<StructSchema> {
    SCHEMA_CACHE.with(|cache| {
        // The thread-local cache accumulates: once any caretaker has
        // loaded a CGR closure containing this interface, get_node finds
        // it without reloading. Otherwise load the called interface's own
        // CGR, falling back to the caretaker interface's (whose closure
        // includes superinterfaces + nested return types).
        if cache.loader().get_node(interface_id).is_none() {
            let bytes = darude_wire::schema_for_interface_id(interface_id)
                .or_else(|| darude_wire::schema_for_interface(caretaker_interface).map(|(_, b)| b))?;
            cache.load(bytes).ok()?;
        }
        let info = cache.interface(interface_id).ok()?;
        let method = info.methods.iter().find(|m| m.ordinal == method_id)?;
        let type_id = match side {
            Side::Params => method.param_type_id,
            Side::Results => method.result_type_id,
        };
        cache.struct_schema(type_id)
    })
}

/// Error for a forwarded call the membrane can't introspect, hence
/// can't guarantee is cap-free, hence won't forward (fail closed).
fn non_introspectable(interface: &str, interface_id: u64, method_id: u16) -> Error {
    Error::failed(format!(
        "caretaker for `{interface}` can't introspect interface {interface_id:#x} \
         method {method_id} to mediate its capabilities; refusing to forward. \
         The grain must declare this interface's schema at handshake."
    ))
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

/// Map a wire WakeupPolicy to the `(policy_kind, policy_interval_ms)` pair
/// the `saved_caps` table stores. interval applies only to debounce/digest.
fn policy_to_db(
    p: darude_wire::persistent_capnp::wakeup_policy::Reader<'_>,
) -> Result<(&'static str, Option<i64>), Error> {
    let kind = p
        .get_kind()
        .map_err(|_| Error::failed("save: unknown wakeup policy kind".into()))?;
    Ok(kind_to_db(kind, p.get_interval_ms()))
}

/// The value-form core of `policy_to_db`, shared with the armed-cell
/// save path (which stores the kind, not a reader).
fn kind_to_db(
    kind: darude_wire::persistent_capnp::wakeup_policy::Kind,
    interval_ms: u32,
) -> (&'static str, Option<i64>) {
    use darude_wire::persistent_capnp::wakeup_policy::Kind;
    match kind {
        Kind::Immediate => ("immediate", None),
        Kind::Debounce => ("debounce", Some(interval_ms as i64)),
        Kind::Digest => ("digest", Some(interval_ms as i64)),
        Kind::Piggyback => ("piggyback", None),
    }
}

/// trigger.v1 Trigger type id, for the durable flip: a fire on a
/// captured-then-saved Trigger routes through the saved-cap policy
/// instead of the ephemeral captured hook.
fn trigger_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::trigger_v1_capnp::trigger::Client as HasTypeId>::TYPE_ID
}

/// Taggable type id. The generic caretaker intercepts
/// Taggable.withTag (method 0) for any wrapped interface — the
/// platform delegation-tagging primitive, handled exactly like
/// Persistent.save. No interface-specific knowledge.
fn taggable_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::taggable_capnp::taggable::Client as HasTypeId>::TYPE_ID
}

/// cap.v1 type id — the membrane-implemented per-cap surface every
/// wrapped cap answers (docs/grain-abi-v2.md).
fn cap_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::cap_v1_capnp::cap::Client as HasTypeId>::TYPE_ID
}

pub struct GenericCaretaker {
    pub broker: Arc<Broker>,
    pub capability_id: String,
    pub subject_id: String,
    pub session_id: Option<String>,
    pub interface: String,
    pub provider: LazyProvider,
    /// Identity dedup for caps re-wrapped as they cross this caretaker.
    /// Keyed by the raw hook's `get_ptr()` — a stable allocation address
    /// for the cap's lifetime (capnp-rpc resolves the same import to the
    /// same `ImportClient`, so the same remote cap yields the same key).
    /// The stored child hook pins the raw cap alive (the child caretaker
    /// captures it), so the address can't be recycled under us — no ABA —
    /// and a cap that crosses repeatedly reuses one child caretaker /
    /// broker row instead of minting a fresh one each crossing. Shared
    /// across hook clones via the enclosing `Rc<GenericCaretaker>`.
    wrap_cache: RefCell<HashMap<usize, Box<dyn ClientHook>>>,
    /// Dedup for BRANDED caps crossing this caretaker (the delegation
    /// arm — `delegate_branded`, docs/membrane-completion.md): keyed by
    /// (passed row id, destination subject), so the same handed-on cap
    /// reuses one delegation caretaker per crossing direction. Row ids
    /// are UUIDs, so unlike `wrap_cache` there is no allocation-address
    /// ABA to guard against; the broker row itself dedups durably
    /// across sessions (`find_or_create_membrane_delegation`).
    delegation_cache: RefCell<HashMap<(String, String), Box<dyn ClientHook>>>,
    /// Stage 3 (docs/membrane-completion.md): the eagerly-fetched
    /// recreate key (+ policy/name) for a CAPTURED cap — armed by the
    /// background `Persistent.save()` the crossing fires at mint.
    /// Consulted when a captured forward fails (restore the sub-object
    /// at its host and retry — provider hibernation becomes transparent
    /// without the save dance) and by `handle_captured_save` (a
    /// holder-side save is served locally, no provider round trip).
    /// `Rc` because the arming task runs after the hook is built, and
    /// because a delegation/re-mint sibling of the same underlying cap
    /// shares the same key. None = ephemeral (today's captured
    /// semantics).
    eager_restore_key: Rc<RefCell<Option<EagerSave>>>,
    /// The durable flip (docs/durable-held-caps.md): once a CAPTURED cap
    /// has been save()d, this holds a `DurableTriggerHook` for the minted
    /// token, and `call` routes trigger.v1 fires + Persistent calls
    /// through it instead of the ephemeral captured hook. Fires then go
    /// through the saved-cap wakeup policy and restore-based delivery —
    /// which survives the provider's hibernation/eviction — exactly like
    /// the wrapper the holder would get re-vended at its next handshake.
    /// None until save(); always None for direct (non-captured) caretakers.
    durable: RefCell<Option<Box<dyn ClientHook>>>,
    /// The grain vat this caretaker's raw upstream actually lives in —
    /// the cap's HOST. For a direct caretaker that's the provider; for a
    /// captured cap it's wherever the raw hook points, tracked across
    /// nested crossings (a params cap points back into the caller's vat;
    /// a results cap points wherever the parent's upstream pointed). A
    /// captured save mints its sturdy ref against this vat — it's the
    /// grain restore must dial to rebuild the sub-object.
    upstream_vat: String,
    /// The vat that calls THROUGH this caretaker — the cap's HOLDER for
    /// saved-cap bookkeeping (the re-vend key at that grain's handshake).
    /// Best-effort: a caretaker handed onward across vats without a
    /// re-wrap (already-membraned caps aren't double-wrapped) keeps the
    /// label of its first holder.
    caller_vat: String,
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
            status,
            error,
        });
    }

    /// Report a completed exercise to this grant's Observer, if it has one
    /// (docs/audit.md). Detached + best-effort — see `fire_observer`.
    /// Skipped for fire-delivery caretakers (the recursion guard) so an
    /// observer's own `fire` is not itself observed. The per-call token
    /// lookup is a primary-key read, negligible beside the schema walks
    /// `call` already runs for rewrapping.
    #[allow(clippy::too_many_arguments)]
    fn spawn_observer_fire(
        &self,
        obs: Option<darude_broker::ObserverConfig>,
        method_id: u16,
        ok: bool,
        error: String,
        started_ms: i64,
        ended_ms: i64,
        cap_count: usize,
        params_json: String,
        results_json: String,
    ) {
        // `obs` was resolved before the forward (so the gate could use it);
        // None = no observer / fire-delivery caretaker → nothing to report.
        let Some(obs) = obs else {
            return;
        };
        let data = ExerciseData {
            authority_cap_id: self.inner.capability_id.clone(),
            // Absent an acts-as persona (resolved only at the HTTP proxy),
            // actor and subject are both the holder. The acts-as split is a
            // later refinement.
            actor: self.inner.subject_id.clone(),
            subject: self.inner.subject_id.clone(),
            interface: self.inner.interface.clone(),
            method: method_id,
            phase: if ok {
                exercise::Phase::Ok
            } else {
                exercise::Phase::Failed
            },
            error,
            started_ms,
            ended_ms,
            cap_count: cap_count as u32,
            params_json,
            results_json,
        };
        let broker = self.inner.broker.clone();
        let sessions = self.inner.provider.session.pool.clone();
        let starter = self.inner.provider.starter.clone();
        tokio::task::spawn_local(fire_observer(obs.token, data, broker, sessions, starter));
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
        // Register the holder<->token link so the platform can re-vend a
        // durable wrapper at this holder's handshake and route deliveries.
        // A direct caretaker has no upstream provider to choose a policy,
        // so it defaults to `immediate`. (The captured path forwards save()
        // to the provider, which returns its own policy — recorded there.)
        if let Err(e) = self
            .inner
            .broker
            // A direct save doesn't consult a provider, so there's no
            // provider-offered name (unnamed -> the interface labels it).
            .record_saved_cap(&self.inner.subject_id, &token, "immediate", None, "")
        {
            return Promise::err(Error::failed(format!("save: record_saved_cap: {e}")));
        }
        // Build the SaveResults shape (token + policy). We use the typed
        // Builder even though we're operating untyped — easier than poking
        // raw AnyPointer field offsets.
        use darude_wire::persistent_capnp::persistent::save_results;
        use darude_wire::persistent_capnp::wakeup_policy;
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        let mut typed: save_results::Builder = any.init_as();
        typed.set_token(token.as_bytes());
        typed.init_policy().set_kind(wakeup_policy::Kind::Immediate);
        Promise::ok(())
    }

    /// Persistent.forget(token): delete the sturdy_refs row this caller
    /// owns, ending the token's durable lifetime. Authorized by ownership
    /// (the grain that saved it) — `forget_sturdy_ref` is the gate.
    /// Idempotent: an unknown / already-forgotten / not-owned token is a
    /// no-op success, so a crash-retry is safe. `forget()` returns nothing,
    /// so the empty result builder is left as-is.
    fn handle_forget(&self, params: Box<dyn ParamsHook>) -> Promise<(), Error> {
        if self.inner.broker.is_severed(&self.inner.capability_id) {
            return Promise::err(Error::failed(format!(
                "forget: capability {} has been revoked",
                self.inner.capability_id
            )));
        }
        use darude_wire::persistent_capnp::persistent::forget_params;
        let token = {
            let read = (|| -> Result<String, Error> {
                let p = params.get()?;
                let typed: forget_params::Reader = p.get_as()?;
                let bytes = typed.get_token()?;
                std::str::from_utf8(bytes)
                    .map(|s| s.to_string())
                    .map_err(|e| Error::failed(format!("forget: token not utf8: {e}")))
            })();
            match read {
                Ok(t) => t,
                Err(e) => return Promise::err(e),
            }
        };
        match self
            .inner
            .broker
            .forget_sturdy_ref(&token, &self.inner.subject_id)
        {
            Ok(_) => {
                // Also drop the holder<->token registry row (idempotent), so
                // a forgotten cap isn't re-vended at the next handshake.
                if let Err(e) = self
                    .inner
                    .broker
                    .delete_saved_cap(&self.inner.subject_id, &token)
                {
                    return Promise::err(Error::failed(format!("forget: delete_saved_cap: {e}")));
                }
                Promise::ok(())
            }
            Err(e) => Promise::err(Error::failed(format!("forget: {e}"))),
        }
    }

    /// Persistent.save on a CAPTURED (received) cap: forward to the
    /// provider's own save() — which hands back the **objectId** (recreate
    /// key) for its sub-object and the wakeup policy it wants — then the
    /// PLATFORM mints the SturdyRef (exactly like the direct `handle_save`,
    /// only with the provider-supplied objectId), records the holder<->token
    /// saved_cap with that policy, and copies (token, policy) back to the
    /// holder. The provider needs no `Saver`: it returns opaque recreate bytes,
    /// and the caretaker — which holds the broker — does the minting. This is
    /// Mechanism 1a of docs/durable-held-caps.md.
    fn handle_captured_save(&self, results: Box<dyn ResultsHook>) -> Promise<(), Error> {
        use base64::Engine;
        use capnp::capability::FromClientHook;
        use darude_wire::persistent_capnp::persistent;
        let me = self.clone();
        Promise::from_future(async move {
            // The armed eager save serves the whole request LOCALLY: the
            // crossing already asked the provider for (key, policy, name),
            // so a holder-side save needs no provider round trip — and
            // succeeds even after the captured session died, which the
            // forward below cannot. This is the "save() becomes free"
            // half of docs/membrane-completion.md stage 3.
            let armed = me.inner.eager_restore_key.borrow().clone();
            let (key_bytes, kind_enum, interval_ms, offered_name) = match armed {
                Some(es) => (es.key, es.policy_kind, es.interval_ms, es.name),
                None => {
                    let (upstream, _busy) = me.inner.provider.resolve().await.map_err(|e| {
                        Error::failed(format!("captured save: provider resolution failed: {e}"))
                    })?;
                    let client: persistent::Client = FromClientHook::new(upstream);
                    let resp = client.save_request().send().promise.await?;
                    let r = resp.get()?;
                    // The provider returns its sub-object's RECREATE KEY
                    // (objectId) in the `token` Data field — NOT a SturdyRef
                    // token. The platform mints the real token below, binding
                    // (provider, interface, objectId).
                    let key = r.get_token()?.to_vec();
                    let policy = r.get_policy()?;
                    let kind = policy.get_kind().map_err(|_| {
                        Error::failed("captured save: unknown policy kind".into())
                    })?;
                    // The provider's suggested display name for this
                    // sub-object (advisory; empty if it offered none).
                    let name = r
                        .get_name()
                        .ok()
                        .and_then(|t| t.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    (key, kind, policy.get_interval_ms(), name)
                }
            };
            let (kind, interval) = kind_to_db(kind_enum, interval_ms);
            let object_id_b64 =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key_bytes);
            // Who HOSTS the captured cap (the grain restore dials, and the
            // token's owner) is the vat the raw hook actually points into,
            // tracked across nested crossings; who HOLDS it (the saved_caps
            // re-vend key) is the vat calling through this caretaker.
            let host = me.inner.upstream_vat.clone();
            let holder = me.inner.caller_vat.clone();
            let token = me
                .inner
                .broker
                .mint_sturdy_ref(
                    &host,
                    &me.inner.provider.interface,
                    Some(&object_id_b64),
                    // The sub-object's owner is its host (1a); the durable
                    // wrapper's forget()/restore use the privileged paths, so
                    // owner_subject only gates a non-privileged forget.
                    &host,
                    // Parent = the membrane cap row of the shared cap (the
                    // offer), so a sever of the offer kills the token.
                    Some(&me.inner.capability_id),
                )
                .map_err(|e| Error::failed(format!("captured save: mint: {e}")))?;
            me.inner
                .broker
                .record_saved_cap(&holder, &token, kind, interval, &offered_name)
                .map_err(|e| Error::failed(format!("captured save: record_saved_cap: {e}")))?;
            // THE DURABLE FLIP: from here on, trigger.v1 fires (and
            // Persistent calls) on this caretaker route through the durable
            // wrapper — policy-routed, restore-based delivery keyed by the
            // token — instead of the captured live hook, which dies with the
            // provider session that produced it. Without this, a fire after
            // the recipient hibernates (or its user session is idle-evicted)
            // fails even though the holder did everything right by saving.
            *me.inner.durable.borrow_mut() = Some(super::triggers::DurableTriggerHook::new(
                holder,
                token.clone(),
                Some(me.inner.capability_id.clone()),
                me.inner.broker.db(),
                me.inner.broker.clone(),
                me.inner.provider.session.pool.clone(),
                me.inner.provider.starter.clone(),
            ));
            // Copy (token, policy) through to the holder.
            use darude_wire::persistent_capnp::persistent::save_results;
            let mut results = results;
            let any = results.get()?;
            let mut out: save_results::Builder = any.init_as();
            out.set_token(token.as_bytes());
            // The provider's offered name, so the holder learns the label the
            // platform recorded for its discovery walk.
            out.set_name(&offered_name);
            let mut pout = out.reborrow().init_policy();
            pout.set_kind(kind_enum);
            pout.set_interval_ms(interval_ms);
            Ok(())
        })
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
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            eager_restore_key: Rc::new(RefCell::new(None)),
            durable: RefCell::new(None),
            // A tagged child wraps the same underlying cap, so it keeps
            // the parent's vat bookkeeping.
            upstream_vat: self.inner.upstream_vat.clone(),
            caller_vat: self.inner.caller_vat.clone(),
        };
        let child_hook = child.into_client_hook();
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        // taggable::withTag returns `cap :Capability` — set the child
        // hook into the result's capability slot.
        let typed = any.init_as::<taggable::with_tag_results::Builder>();
        typed.get_cap().set_as_capability(child_hook);
        Promise::ok(())
    }

    /// cap.v1 describe — the edge's self-description, answered from
    /// the grant row + the schema registry. No grain wakes; a bare cap
    /// on any wire is enough for its holder to learn what it is.
    fn handle_describe(&self, results: Box<dyn ResultsHook>) -> Promise<(), Error> {
        use darude_wire::cap_v1_capnp::cap::{describe_results, Source};
        let desc = match self.inner.broker.grant_desc(&self.inner.capability_id) {
            Ok(Some(d)) => d,
            Ok(None) => {
                return Promise::err(Error::failed("describe: grant row not found".into()))
            }
            Err(e) => return Promise::err(Error::failed(format!("describe: {e}"))),
        };
        // The caretaker's own interface is the authority for a live
        // edge (the row's offer_interface is a durable hint that may be
        // absent on older rows). Schema bytes: the live registry
        // (compiled + announced claims, rehydrated at boot).
        let iface_name = if desc.interface.is_empty() {
            self.inner.interface.clone()
        } else {
            desc.interface.clone()
        };
        let (iface_id, bytes) = darude_wire::schema_for_interface(&iface_name)
            .map(|(id, b)| (id, b))
            .unwrap_or((0, &[]));
        let label = if !desc.offer_label.is_empty() {
            desc.offer_label.clone()
        } else if !desc.logical.is_empty() {
            desc.logical.clone()
        } else {
            iface_name.clone()
        };
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        let mut out: describe_results::Builder = any.init_as();
        out.set_schema(bytes);
        let mut d = out.init_desc();
        d.set_label(&label);
        d.set_interface(&iface_name);
        d.set_interface_id(iface_id);
        d.set_source(Source::Grant);
        d.set_offerer(&desc.offerer);
        d.set_tag(&desc.tag);
        d.set_slot(&desc.logical);
        let mut rl = d.init_rights(desc.rights.len() as u32);
        for (i, r) in desc.rights.iter().enumerate() {
            rl.set(i as u32, r.as_str());
        }
        Promise::ok(())
    }

    /// cap.v1 attenuate — mint a narrowed child of THIS edge: rights a
    /// subset of the grant's own (its interface's vocabulary — never
    /// translated), tag for attribution. Generalizes handle_with_tag;
    /// the child wraps the same provider through a new row parented
    /// here, so audit brands and sever chains exactly like a tagged
    /// child.
    fn handle_attenuate(
        &self,
        params: Box<dyn ParamsHook>,
        results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        use darude_wire::cap_v1_capnp::cap::attenuate_params;
        let (rights, tag) = {
            let read = (|| -> Result<(Vec<String>, String), Error> {
                let p = params.get()?;
                let typed: attenuate_params::Reader = p.get_as()?;
                let mut rights = Vec::new();
                for r in typed.get_rights()?.iter() {
                    rights.push(r?.to_str()?.to_string());
                }
                let tag = typed.get_tag()?.to_str()?.to_string();
                Ok((rights, tag))
            })();
            match read {
                Ok(v) => v,
                Err(e) => return Promise::err(e),
            }
        };
        let parent = match self.inner.broker.grant_desc(&self.inner.capability_id) {
            Ok(Some(d)) => d,
            Ok(None) => {
                return Promise::err(Error::failed("attenuate: grant row not found".into()))
            }
            Err(e) => return Promise::err(Error::failed(format!("attenuate: {e}"))),
        };
        // Empty = inherit; anything else must subset the parent's own
        // rights vocabulary.
        let child_rights = if rights.is_empty() {
            parent.rights.clone()
        } else {
            if let Some(bad) = rights.iter().find(|r| !parent.rights.contains(r)) {
                return Promise::err(Error::failed(format!(
                    "attenuate: right `{bad}` is not among this grant's rights {:?}",
                    parent.rights
                )));
            }
            rights
        };
        let child_cap_id = match self.inner.broker.find_or_create_attenuated_child(
            &self.inner.capability_id,
            &tag,
            &child_rights,
            &self.inner.subject_id,
            &self.inner.provider.provider_id,
        ) {
            Ok(id) => id,
            Err(e) => return Promise::err(Error::failed(e.to_string())),
        };
        let child = GenericCaretaker {
            broker: self.inner.broker.clone(),
            capability_id: child_cap_id,
            subject_id: self.inner.subject_id.clone(),
            session_id: self.inner.session_id.clone(),
            interface: self.inner.interface.clone(),
            provider: self.inner.provider.clone(),
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            eager_restore_key: Rc::new(RefCell::new(None)),
            durable: RefCell::new(None),
            upstream_vat: self.inner.upstream_vat.clone(),
            caller_vat: self.inner.caller_vat.clone(),
        };
        let child_hook = child.into_client_hook();
        use darude_wire::cap_v1_capnp::cap::attenuate_results;
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        let typed = any.init_as::<attenuate_results::Builder>();
        typed.get_cap().set_as_capability(child_hook);
        Promise::ok(())
    }

    /// cap.v1 drop — renounce the edge the CALLER holds: revoked_at on
    /// this caretaker's own row, taking everything minted under it
    /// along (the ancestry sever-check). Always safe — authority only
    /// shrinks — so no right gates it.
    fn handle_drop(&self) -> Promise<(), Error> {
        match self.inner.broker.sever(&self.inner.capability_id, "drop") {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(format!("drop: {e}"))),
        }
    }

    /// Walk a populated message (a forwarded call's params or results)
    /// laid out per `schema` and re-wrap every capability it carries in
    /// a child caretaker, so caps that cross the membrane in either
    /// direction stay inside it. Caps already inside the membrane are
    /// left untouched (see rewrap_field).
    /// Re-wrap every cap in `builder` (laid out per `schema`). Returns the
    /// number of caps actually wrapped (for the forward diagnostic).
    fn rewrap_pointer(
        &self,
        builder: capnp::any_pointer::Builder,
        schema: StructSchema,
        origin: CapOrigin,
    ) -> Result<usize, Error> {
        WRAP_COUNT.with(|c| c.set(0));
        let mut dyn_builder = builder.get_dynamic(schema)?;
        self.rewrap_struct(&mut dyn_builder, origin)?;
        Ok(WRAP_COUNT.with(|c| c.get()))
    }

    /// Recursively re-wrap caps in a dynamic struct: cap fields get a
    /// child caretaker; struct/list fields are descended into.
    fn rewrap_struct(
        &self,
        builder: &mut dynamic_struct::Builder,
        origin: CapOrigin,
    ) -> Result<(), Error> {
        let schema = builder.get_schema();
        let non_union = schema.get_non_union_fields()?;
        for i in 0..non_union.len() {
            self.rewrap_field(builder, non_union.get(i), origin)?;
        }
        if let Some(active) = builder.which()? {
            self.rewrap_field(builder, active, origin)?;
        }
        Ok(())
    }

    fn rewrap_field(
        &self,
        builder: &mut dynamic_struct::Builder,
        field: Field,
        origin: CapOrigin,
    ) -> Result<(), Error> {
        // Unset / inactive-union fields hold nothing to wrap.
        if !builder.reborrow_as_reader().has(field)? {
            return Ok(());
        }
        match field.get_type().which() {
            TypeVariant::Capability => {
                let hook = builder.reborrow_as_reader().get_capability(field)?;
                let has_ct = hook.darude_caretaker_id().is_some();
                tracing::debug!(
                    target: "darude::membrane",
                    field = %field_label(field), kind = "Capability",
                    brand = hook.get_brand(), has_caretaker = has_ct,
                    "rewrap: cap field"
                );
                // Already inside the membrane (e.g. a delegated cap a
                // caller passed back, or a platform cap a provider
                // returned): never double-wrap — but a hand-off to a
                // THIRD party mints a delegation row (delegate_branded);
                // None = pass as-is (return-home / same-holder / foreign
                // branded hook).
                if has_ct {
                    if let Some(delegated) = self.delegate_branded(&hook, origin)? {
                        builder.set_capability(field, delegated)?;
                    }
                    return Ok(());
                }
                let wrapped =
                    self.wrap_cap(hook, field_interface_id(field).unwrap_or(0), origin)?;
                builder.set_capability(field, wrapped)?;
            }
            // capnp's introspect layer reports an untyped `:Capability`
            // slot as AnyPointer (e.g. shelf Entry.cap, spawn cap). Try
            // reading it as a cap; if the pointer isn't one, leave it.
            TypeVariant::AnyPointer => {
                if let Ok(hook) = builder.reborrow_as_reader().get_capability(field) {
                    let has_ct = hook.darude_caretaker_id().is_some();
                    tracing::debug!(
                        target: "darude::membrane",
                        field = %field_label(field), kind = "AnyPointer",
                        brand = hook.get_brand(), has_caretaker = has_ct,
                        "rewrap: cap field"
                    );
                    let replacement = if has_ct {
                        // Branded: a third-party hand-off mints a
                        // delegation row; None = pass as-is.
                        match self.delegate_branded(&hook, origin)? {
                            Some(d) => d,
                            None => return Ok(()),
                        }
                    } else {
                        self.wrap_cap(hook, 0, origin)?
                    };
                    // Any variant other than the one the field's type
                    // promises would drop the wrapper on the floor and
                    // leave the raw cap in the message — a silent
                    // membrane bypass. Fail closed, like List(AnyPointer).
                    match builder.reborrow().init(field)? {
                        dynamic_value::Builder::AnyPointer(mut ap) => {
                            ap.set_as_capability(replacement);
                        }
                        _ => {
                            return Err(Error::failed(format!(
                                "{}: AnyPointer field {} yielded a non-AnyPointer \
                                 builder; refusing to forward the raw cap",
                                self.inner.interface,
                                field_label(field)
                            )));
                        }
                    }
                }
            }
            TypeVariant::Struct(_) => match builder.reborrow().get(field)? {
                dynamic_value::Builder::Struct(mut sub) => {
                    self.rewrap_struct(&mut sub, origin)?;
                }
                _ => {
                    return Err(Error::failed(format!(
                        "{}: struct field {} yielded a non-struct builder; \
                         refusing to forward un-rewrapped contents",
                        self.inner.interface,
                        field_label(field)
                    )));
                }
            },
            TypeVariant::List(_) => match builder.reborrow().get(field)? {
                dynamic_value::Builder::List(list) => {
                    self.rewrap_list(list, origin)?;
                }
                _ => {
                    return Err(Error::failed(format!(
                        "{}: list field {} yielded a non-list builder; \
                         refusing to forward un-rewrapped contents",
                        self.inner.interface,
                        field_label(field)
                    )));
                }
            },
            _ => {}
        }
        Ok(())
    }

    fn rewrap_list(
        &self,
        mut list: capnp::dynamic_list::Builder,
        origin: CapOrigin,
    ) -> Result<(), Error> {
        match list.element_type().which() {
            TypeVariant::Struct(_) => {
                for i in 0..list.len() {
                    if let dynamic_value::Builder::Struct(mut sub) = list.reborrow().get(i)? {
                        self.rewrap_struct(&mut sub, origin)?;
                    }
                }
            }
            TypeVariant::List(_) => {
                for i in 0..list.len() {
                    if let dynamic_value::Builder::List(sub) = list.reborrow().get(i)? {
                        self.rewrap_list(sub, origin)?;
                    }
                }
            }
            // List(Capability): re-wrap each element through a child
            // caretaker, exactly like a scalar cap field, via the vendored
            // dynamic-list cap accessors. The element type carries no
            // declared interface (a cap list erases it in the schema), so
            // we wrap with interface id 0 — the caretaker's own interface
            // name is used as the child's label, matching the bare-cap /
            // AnyPointer scalar path.
            TypeVariant::Capability => {
                for i in 0..list.len() {
                    let hook = list.get_capability(i)?;
                    let has_ct = hook.darude_caretaker_id().is_some();
                    tracing::debug!(
                        target: "darude::membrane",
                        elem = i, kind = "List(Capability)",
                        brand = hook.get_brand(), has_caretaker = has_ct,
                        "rewrap: cap list element"
                    );
                    // Already inside the membrane: never double-wrap, but
                    // a third-party hand-off mints a delegation row.
                    if has_ct {
                        if let Some(delegated) = self.delegate_branded(&hook, origin)? {
                            list.set_capability(i, delegated)?;
                        }
                        continue;
                    }
                    let wrapped = self.wrap_cap(hook, 0, origin)?;
                    list.set_capability(i, wrapped)?;
                }
            }
            // A List(AnyPointer) carrying caps has no usable element
            // accessor (the dynamic API can't tell a cap pointer from any
            // other), and no current schema uses one. Fail closed rather
            // than leak raw caps (consistent with requiring introspection).
            TypeVariant::AnyPointer => {
                return Err(Error::failed(format!(
                    "{}: List(AnyPointer) crosses the membrane but can't be \
                     re-wrapped (unsupported); refusing to forward",
                    self.inner.interface
                )));
            }
            _ => {}
        }
        Ok(())
    }

    /// Mint a child caretaker for a raw cap crossing the membrane — one
    /// returned from a forwarded call, or one a caller passed in. The
    /// broker child row is parented to this caretaker's cap (so a
    /// transitive sever reaches it) and the caretaker wraps the live
    /// `raw` hook via LazyProvider::with_captured.
    fn wrap_cap(
        &self,
        raw: Box<dyn ClientHook>,
        cap_interface_id: u64,
        origin: CapOrigin,
    ) -> Result<Box<dyn ClientHook>, Error> {
        // Dedup by identity: a cap that crosses this caretaker more than
        // once (e.g. a provider returning the same handle every call) gets
        // the same child caretaker — one broker row, coherent audit/sever —
        // rather than a fresh mint per crossing. The cached child pins the
        // raw cap alive, so `get_ptr` stays a unique, non-recycled key.
        WRAP_COUNT.with(|c| c.set(c.get() + 1));
        let key = raw.get_ptr();
        if let Some(existing) = self.inner.wrap_cache.borrow().get(&key) {
            return Ok(existing.add_ref());
        }
        // Name the crossing cap's interface: compiled registry, then
        // the CLAIMS table (a runtime-registered interface a grain
        // announced — a capscript closure/function interface), then
        // fall back to this caretaker's own interface for bare caps.
        // Getting a real name here is what makes a saved sub-cap
        // introspect as ITSELF later (the claim's bytes describe it),
        // not as its parent.
        let interface = (cap_interface_id != 0)
            .then(|| {
                darude_wire::interface_name_for_id(cap_interface_id).or_else(|| {
                    self.inner
                        .broker
                        .claim_name_for_interface_id(cap_interface_id)
                        .ok()
                        .flatten()
                })
            })
            .flatten()
            .unwrap_or_else(|| self.inner.interface.clone());
        // A cap declared as a platform-synth interface must not cross:
        // those are launch-granted, scope-carrying managers
        // (spawn/shelf/self/…), never legitimately handed grain-to-grain.
        // Only a DECLARED interface id can trip this — the bare-cap
        // fallback (id 0) names the crossing caretaker's own interface.
        if cap_interface_id != 0 && super::is_platform_synth(&interface) {
            return Err(Error::failed(format!(
                "{}: refusing to pass platform interface {interface} across the membrane",
                self.inner.interface
            )));
        }
        // Vat propagation (see the field docs): a results cap comes from
        // this caretaker's upstream vat and is held by its caller; a
        // params cap is the mirror image. Computed before the mint so the
        // row can record the cap's true HOST.
        let (upstream_vat, caller_vat) = match origin {
            CapOrigin::Provider => {
                (self.inner.upstream_vat.clone(), self.inner.caller_vat.clone())
            }
            CapOrigin::Caller => {
                (self.inner.caller_vat.clone(), self.inner.upstream_vat.clone())
            }
        };
        let child_id = self
            .inner
            .broker
            .grant_capability(&GrantParams {
                subject_id: self.inner.subject_id.clone(),
                // The cap's HOSTING vat — the grain a restore must dial
                // (NOT the crossing channel's provider, which differs for
                // a params-crossed cap). What makes the row a complete
                // rebuild recipe once the eager save lands its key.
                object_id: upstream_vat.clone(),
                rights: Vec::new(),
                parent_id: Some(self.inner.capability_id.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                // A cap re-wrapped as it crosses the membrane carries no
                // powerbox offer label (it isn't a user-driven offer).
                offer_label: None,
                // What the row vends, so the holder's discovery walk can
                // list and re-vend it after a restart.
                offer_interface: Some(interface.clone()),
            })
            .map_err(|e| Error::failed(format!("wrap returned cap: {e}")))?;
        let raw_for_eager = raw.add_ref();
        let provider = self.inner.provider.with_captured(interface.clone(), raw);
        // Stage 3 (docs/membrane-completion.md): eagerly ask the crossing
        // cap for its recreate key via the provider's own
        // Persistent.save(), detached so the crossing never waits on it.
        // On success the key is armed in-memory (the caretaker can
        // restore-and-retry after its captured session dies) and recorded
        // on the row (the durable rebuild recipe). A cap that doesn't
        // implement Persistent stays captured — the honest escape hatch
        // for genuinely session-bound objects (sinks, cursors).
        let eager_cell: Rc<RefCell<Option<EagerSave>>> = Rc::new(RefCell::new(None));
        {
            let broker = self.inner.broker.clone();
            let row = child_id.clone();
            let cell = eager_cell.clone();
            tokio::task::spawn_local(async move {
                use darude_wire::persistent_capnp::persistent;
                use darude_wire::persistent_capnp::wakeup_policy::Kind;
                let p: persistent::Client = FromClientHook::new(raw_for_eager);
                let Ok(resp) = p.save_request().send().promise.await else {
                    return; // unimplemented / refused → ephemeral
                };
                let Ok(reader) = resp.get() else { return };
                let Ok(tok) = reader.get_token() else { return };
                if tok.is_empty() {
                    return;
                }
                let (policy_kind, interval_ms) = reader
                    .get_policy()
                    .ok()
                    .map(|p| (p.get_kind().unwrap_or(Kind::Immediate), p.get_interval_ms()))
                    .unwrap_or((Kind::Immediate, 0));
                let name = reader
                    .get_name()
                    .ok()
                    .and_then(|t| t.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                *cell.borrow_mut() = Some(EagerSave {
                    key: tok.to_vec(),
                    policy_kind,
                    interval_ms,
                    name,
                });
                if let Err(e) = broker.set_restore_key(&row, tok) {
                    tracing::warn!(error = %e, "eager restore key: record failed");
                }
            });
        }
        let child = GenericCaretaker {
            broker: self.inner.broker.clone(),
            capability_id: child_id,
            subject_id: self.inner.subject_id.clone(),
            session_id: self.inner.session_id.clone(),
            interface,
            provider,
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            eager_restore_key: eager_cell,
            durable: RefCell::new(None),
            upstream_vat,
            caller_vat,
        };
        let child_hook = child.into_client_hook();
        // Store a ref under the raw cap's identity. This both serves the
        // next crossing of the same cap and keeps `raw` (captured inside
        // the child) alive, so its `get_ptr` key can't be recycled.
        self.inner
            .wrap_cache
            .borrow_mut()
            .insert(key, child_hook.add_ref());
        Ok(child_hook)
    }

    /// A caretaker-branded cap crossing this caretaker. The membrane
    /// used to pass these AS-IS ("never double-wrap"), which kept the
    /// ORIGINAL row — calls at the destination audited under the
    /// passer's subject, no severable record of the hand-off, and
    /// nothing for the destination's `Self.held()` to list
    /// (docs/membrane-completion.md). Instead: mint (or reuse) a
    /// DELEGATION row — parent = the passed cap's OWN row
    /// ("re-sharing chains under the sharer"), subject = where the cap
    /// lands, rights verbatim — and return a sibling caretaker on that
    /// row that forwards to the SAME upstream as the passed caretaker.
    /// One interposition and one audit row per call; the delegation
    /// TREE records the chain, and a sever anywhere on it bites.
    ///
    /// Returns Ok(None) to pass the cap as-is, which stays correct for:
    /// a branded hook that isn't a GenericCaretakerHook (durable
    /// trigger wrappers, typed caretakers); a cap returning HOME to the
    /// grain that hosts it (destination == its upstream vat — a grain
    /// handed its own object has nothing to mediate — the membrane
    /// unwrap-on-return rule); and a cap landing back with its current
    /// holder (destination == its caller vat / subject — it already IS
    /// that holder's handle; the loop-back shape the cross-connection
    /// tests pin).
    fn delegate_branded(
        &self,
        hook: &Box<dyn ClientHook>,
        origin: CapOrigin,
    ) -> Result<Option<Box<dyn ClientHook>>, Error> {
        let Some(passed) = hook
            .darude_as_any()
            .and_then(|a| a.downcast_ref::<GenericCaretakerHook>())
        else {
            return Ok(None);
        };
        // Where the cap lands: params go to this caretaker's host,
        // results come back to its caller (the CapOrigin vat rule).
        let destination = match origin {
            CapOrigin::Caller => self.inner.upstream_vat.clone(),
            CapOrigin::Provider => self.inner.caller_vat.clone(),
        };
        if destination == passed.inner.upstream_vat // returning home
            || destination == passed.inner.caller_vat // already the holder
        {
            return Ok(None);
        }
        // Platform-synth machinery is launch-granted, scope-carrying,
        // and never legitimately handed grain-to-grain. Refuse loudly
        // rather than record a delegation of a platform manager.
        if super::is_platform_synth(&passed.inner.interface) {
            return Err(Error::failed(format!(
                "{}: refusing to pass platform interface {} across the membrane",
                self.inner.interface, passed.inner.interface
            )));
        }
        let key = (passed.inner.capability_id.clone(), destination.clone());
        if let Some(existing) = self.inner.delegation_cache.borrow().get(&key) {
            return Ok(Some(existing.add_ref()));
        }
        // Generalized unwrap: hand the destination the nearest node of
        // the passed cap's delegation chain it already IS. The passed
        // row itself (the loop-back shape) → pass as-is. An ANCESTOR
        // (the ping-pong shape — a delegated copy flowing back toward
        // its granter) → re-mint on THAT row, so the destination gets
        // its own grant back instead of a copy chained under the
        // intermediary — whose sever would otherwise entangle the
        // destination's own authority with routing history. Safe by
        // construction: an ancestor-subject match hands the destination
        // only authority it already holds. Return-home is the limiting
        // case (the host "holds" the object beneath every chain) and
        // was answered above without a lookup.
        let own_row = self
            .inner
            .broker
            .nearest_ancestor_with_subject(&passed.inner.capability_id, &destination)
            .map_err(|e| Error::failed(format!("delegate crossing cap: {e}")))?;
        if let Some(own_row) = own_row {
            if own_row == passed.inner.capability_id {
                return Ok(None);
            }
            let remint = GenericCaretaker {
                broker: self.inner.broker.clone(),
                capability_id: own_row,
                subject_id: destination.clone(),
                session_id: self.inner.session_id.clone(),
                interface: passed.inner.interface.clone(),
                provider: passed.inner.provider.clone(),
                wrap_cache: RefCell::new(HashMap::new()),
                delegation_cache: RefCell::new(HashMap::new()),
                // Same underlying cap → same recreate key.
                eager_restore_key: passed.inner.eager_restore_key.clone(),
                durable: RefCell::new(None),
                upstream_vat: passed.inner.upstream_vat.clone(),
                caller_vat: destination,
            };
            let hook = remint.into_client_hook();
            self.inner.delegation_cache.borrow_mut().insert(key, hook.add_ref());
            return Ok(Some(hook));
        }
        WRAP_COUNT.with(|c| c.set(c.get() + 1));
        let child_id = self
            .inner
            .broker
            .find_or_create_membrane_delegation(
                &passed.inner.capability_id,
                &destination,
                &passed.inner.upstream_vat,
                Some(&passed.inner.interface),
            )
            .map_err(|e| Error::failed(format!("delegate crossing cap: {e}")))?;
        let child = GenericCaretaker {
            broker: self.inner.broker.clone(),
            capability_id: child_id,
            subject_id: destination.clone(),
            session_id: self.inner.session_id.clone(),
            interface: passed.inner.interface.clone(),
            // The SAME LazyProvider: the delegation forwards straight to
            // the upstream the passed caretaker resolves — never through
            // the passed caretaker object — so the call path stays one
            // hop and one audit row (on the delegation's own row).
            provider: passed.inner.provider.clone(),
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            // Same underlying cap → same recreate key.
            eager_restore_key: passed.inner.eager_restore_key.clone(),
            durable: RefCell::new(None),
            // Same underlying cap: the host is unchanged; the holder is
            // the destination.
            upstream_vat: passed.inner.upstream_vat.clone(),
            caller_vat: destination,
        };
        let child_hook = child.into_client_hook();
        self.inner
            .delegation_cache
            .borrow_mut()
            .insert(key, child_hook.add_ref());
        Ok(Some(child_hook))
    }

    /// Rebuild a keyed captured cap at its host and re-issue the call
    /// (the stage-3 retry): dial the cap's HOSTING vat (`upstream_vat` —
    /// the grain restore must reach, which is not the crossing channel's
    /// provider for a params-crossed cap), `restorable.restore(key)` the
    /// sub-object, copy the caller's params onto a fresh request, and
    /// re-run the re-wrap (idempotent — crossing caps resolve through
    /// the dedup caches to the same children).
    async fn restore_retry(
        &self,
        interface_id: u64,
        method_id: u16,
        params: &dyn ParamsHook,
        param_schema: StructSchema,
        restore_key: &[u8],
    ) -> Result<capnp::capability::Response<capnp::any_pointer::Owned>, Error> {
        let p = &self.inner.provider;
        let lp = LazyProvider::sub_object(
            self.inner.upstream_vat.clone(),
            self.inner.interface.clone(),
            restore_key.to_vec(),
            p.starter.clone(),
            p.session.pool.clone(),
            p.session.principal.clone(),
            p.session.rights.clone(),
        );
        let (target, _busy) = lp
            .resolve()
            .await
            .map_err(|e| Error::failed(format!("restore-retry resolution failed: {e}")))?;
        let mut req = target.new_call(interface_id, method_id, None);
        req.get().set_as(params.get()?)?;
        self.rewrap_pointer(req.get(), param_schema, CapOrigin::Caller)?;
        req.send().promise.await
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
        // Durable flip active (captured cap that has been save()d): route
        // trigger.v1 fires and Persistent calls through the durable wrapper,
        // whose delivery re-derives the target from the token (surviving the
        // provider's hibernation/eviction) and honours the wakeup policy.
        // Calls on the cap's own interface still forward live — durability
        // is a trigger.v1 delivery concern, and this matches the wrapper the
        // holder gets re-vended at its next handshake (DurableTriggerHook
        // speaks exactly trigger.v1 + Persistent).
        if interface_id == trigger_type_id() || interface_id == persistent_type_id() {
            let durable = self.inner.durable.borrow().as_ref().map(|h| h.add_ref());
            if let Some(hook) = durable {
                return hook.call(interface_id, method_id, params, results);
            }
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
        // Persistent.save on a CAPTURED cap: forward to the provider (which
        // mints the token + chooses the wakeup policy for its own
        // sub-object), then record the holder<->token saved_cap with that
        // policy so the platform can re-vend + route deliveries. This is the
        // durable-held-caps path (docs/durable-held-caps.md).
        if interface_id == persistent_type_id()
            && method_id == 0
            && self.inner.provider.captured.is_some()
        {
            return self.handle_captured_save(results);
        }
        // Persistent.forget (method 1): the explicit end of a token's
        // durable lifetime. Delete the sturdy_refs row iff the caller owns
        // it. Same captured/non-captured split as save: a CAPTURED cap
        // (saved via the provider's own save()) forwards forget() to the
        // provider; a direct caretaker forgets in-broker here.
        if interface_id == persistent_type_id()
            && method_id == 1
            && self.inner.provider.captured.is_none()
        {
            return self.handle_forget(params);
        }
        // Taggable.withTag — platform delegation tagging, handled
        // here (not forwarded) for any wrapped interface, captured or
        // not. See handle_with_tag.
        if interface_id == taggable_type_id() && method_id == 0 {
            return self.handle_with_tag(params, results);
        }
        // cap.v1 — the membrane-implemented per-cap surface
        // (docs/grain-abi-v2.md): every wrapped cap answers it, no
        // schema declares it. describe/attenuate answer locally from
        // the row + registry; save/forget route through the existing
        // Persistent machinery (same captured/direct split); drop
        // renounces the caller's own edge.
        if interface_id == cap_type_id() {
            return match method_id {
                0 => self.handle_describe(results),
                1 => self.handle_attenuate(params, results),
                2 => {
                    if self.inner.provider.captured.is_some() {
                        self.handle_captured_save(results)
                    } else {
                        self.handle_save(results)
                    }
                }
                3 => self.handle_forget(params),
                4 => self.handle_drop(),
                _ => Promise::err(Error::unimplemented(format!(
                    "cap.v1 has no method {method_id}"
                ))),
            };
        }

        let me = self.clone();
        Promise::from_future(async move {
            let (upstream, _busy) = me
                .inner
                .provider
                .resolve()
                .await
                .map_err(|e| Error::failed(format!("provider resolution failed: {e}")))?;
            // A grain that's mid-call THROUGH the membrane is not idle:
            // mark the SUBJECT busy too, for as long as the forward is in
            // flight. Without this, a grain awaiting a long outbound call
            // (an agent loop driving its llm, a parent blocking on a
            // subagent run) looks idle to the hibernation sweep and gets
            // killed mid-await. A non-instance subject (a user session)
            // yields a no-op guard.
            let _subject_busy = me
                .inner
                .provider
                .starter
                .note_call_start(&me.inner.subject_id);
            // The membrane only mediates interfaces it can introspect:
            // without the schema we can't tell whether a message carries
            // caps, so we refuse rather than risk forwarding one raw.
            // resolve() opened the session, whose handshake registered
            // the grain's schema, so this resolves for any real grain.
            let iface = me.inner.interface.as_str();
            let param_schema =
                method_struct_schema(iface, interface_id, method_id, Side::Params)
                    .ok_or_else(|| non_introspectable(iface, interface_id, method_id))?;
            let result_schema =
                method_struct_schema(iface, interface_id, method_id, Side::Results)
                    .ok_or_else(|| non_introspectable(iface, interface_id, method_id))?;

            // We can't forward `results` straight through and still
            // inspect it afterwards (the box is consumed by the call),
            // so we interpose: issue a fresh call on the upstream, copy
            // the caller's params across, re-wrap any caps they carry,
            // await, then copy the response into the caller's `results`
            // and re-wrap its caps too.
            let mut req = upstream.new_call(interface_id, method_id, None);
            req.get().set_as(params.get()?)?;
            // Params direction: caps here were passed in BY THE CALLER, so
            // their captured children are Caller-origin (the caller hosts
            // them; the provider will hold them).
            let wrapped = me.rewrap_pointer(req.get(), param_schema, CapOrigin::Caller)?;
            // Diagnostic: name the forward and how many caps the rewrap
            // actually wrapped, right before the export. If a leak fires in
            // write_descriptors for this send, this line (immediately prior,
            // same target) identifies the interface/method and whether the
            // wrap count matches the caps the schema says are present —
            // pinning a missed wrapping site. Debug so it's off by default;
            // enable with RUST_LOG=darude::membrane=debug.
            tracing::debug!(
                target: "darude::membrane",
                iface = %me.inner.interface,
                interface_id,
                method_id,
                wrapped_caps = wrapped,
                "caretaker: forwarding call (about to export params to upstream)"
            );
            // Resolve the grant's Observer once, up front — the gate (below)
            // needs it before the forward, and the fire reuses it after.
            let obs = observer_config(
                &me.inner.broker,
                &me.inner.capability_id,
                me.inner.session_id.as_deref(),
            );
            let capture = obs.as_ref().is_some_and(|o| o.capture);
            // Content capture (docs/audit.md), opt-in: a redacted JSON snapshot
            // of the params, taken from the caller's inbound message. Caps are
            // rendered as "«cap»" placeholders, so this is inert.
            let params_json = if capture {
                params
                    .get()
                    .map(|r| capture_json(r, param_schema))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // Gate (docs/audit.md), opt-in: consult the Observer BEFORE the
            // forward and refuse on veto. Fail-closed — see `gate_observer`.
            if obs.as_ref().is_some_and(|o| o.gate) {
                let token = obs.as_ref().unwrap().token.clone();
                let gate_data = ExerciseData {
                    authority_cap_id: me.inner.capability_id.clone(),
                    actor: me.inner.subject_id.clone(),
                    subject: me.inner.subject_id.clone(),
                    interface: me.inner.interface.clone(),
                    method: method_id,
                    phase: exercise::Phase::Invoked,
                    error: String::new(),
                    started_ms: now_millis(),
                    ended_ms: 0,
                    cap_count: wrapped as u32,
                    params_json: params_json.clone(),
                    results_json: String::new(),
                };
                let sessions = me.inner.provider.session.pool.clone();
                let starter = me.inner.provider.starter.clone();
                if let Err(reason) =
                    gate_observer(&token, &gate_data, &me.inner.broker, sessions, starter).await
                {
                    me.audit(method_id, AuditStatus::Error, Some(format!("gate: {reason}")));
                    return Err(Error::failed(format!("refused by observer gate: {reason}")));
                }
            }
            // Two-phase record (docs/audit.md): write-ahead the invocation
            // *before* the forward, so a call that hangs or dies mid-forward
            // still leaves a durable trace (an `invoked` with no matching
            // completion). The paired `ok`/`error` below closes it out.
            let started_ms = now_millis();
            me.audit(method_id, AuditStatus::Invoked, None);
            let mut send_result = req.send().promise.await;
            // Stage 3 (docs/membrane-completion.md): an eagerly-keyed
            // CAPTURED cap survives its provider session. On a failed
            // forward with a recreate key armed, rebuild the sub-object
            // at its host (restorable.restore(key), waking it if needed)
            // and retry once. Direct caretakers never take this path —
            // their resolve() already re-dials fresh sessions.
            if send_result.is_err() && me.inner.provider.captured.is_some() {
                let armed = me.inner.eager_restore_key.borrow().clone();
                if let Some(es) = armed {
                    match me
                        .restore_retry(interface_id, method_id, &*params, param_schema, &es.key)
                        .await
                    {
                        Ok(resp) => {
                            tracing::debug!(
                                target: "darude::membrane",
                                iface = %me.inner.interface,
                                "captured forward failed; restore-retry succeeded"
                            );
                            send_result = Ok(resp);
                        }
                        Err(e) => tracing::debug!(
                            target: "darude::membrane",
                            iface = %me.inner.interface,
                            error = %e,
                            "restore-retry failed; keeping the original error"
                        ),
                    }
                }
            }
            let ended_ms = now_millis();
            let ok = send_result.is_ok();
            let err_text = send_result
                .as_ref()
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            if ok {
                me.audit(method_id, AuditStatus::Ok, None);
            } else {
                me.audit(method_id, AuditStatus::Error, Some(err_text.clone()));
            }
            // Results content capture (on a successful forward only).
            let results_json = if capture && ok {
                send_result
                    .as_ref()
                    .ok()
                    .and_then(|r| r.get().ok())
                    .map(|rd| capture_json(rd, result_schema))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // Observation (docs/audit.md): report the completed exercise to
            // this grant's Observer, if it has one — detached, so the
            // observer grain never sits in the observed call's latency path,
            // and best-effort, so a dead observer can't fail the call. Fires
            // for both outcomes; `wrapped` is the count of caps that crossed,
            // surfaced only as inert placeholders.
            me.spawn_observer_fire(
                obs, method_id, ok, err_text, started_ms, ended_ms, wrapped, params_json,
                results_json,
            );
            let response = match send_result {
                Ok(r) => r,
                Err(e) => return Err(e),
            };
            let mut results = results;
            results.get()?.set_as(response.get()?)?;
            // Results direction: caps here came FROM THE PROVIDER.
            me.rewrap_pointer(results.get()?, result_schema, CapOrigin::Provider)?;
            Ok(())
        })
    }

    fn get_brand(&self) -> usize {
        0
    }

    fn darude_caretaker_id(&self) -> Option<String> {
        Some(self.inner.capability_id.clone())
    }

    fn darude_as_any(&self) -> Option<&dyn std::any::Any> {
        // Lets `delegate_branded` recover the concrete caretaker when a
        // branded cap crosses another caretaker, so the delegation child
        // can forward to the same upstream (one interposition).
        Some(self)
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
        upstream_vat: provider.provider_id.clone(),
        caller_vat: subject.into(),
        provider,
        wrap_cache: RefCell::new(HashMap::new()),
        delegation_cache: RefCell::new(HashMap::new()),
        eager_restore_key: Rc::new(RefCell::new(None)),
        durable: RefCell::new(None),
    };
    Some(g.into_client_hook())
}

/// Session name `restore_for_fire` mints its caretakers under. A caretaker
/// carrying this session is a fire-delivery hook (a trigger or observer
/// being fired), so it must NOT itself spawn an observation — otherwise an
/// observer's own `fire` call would be observed, recursing. Firing is
/// skipped for it (the recursion guard in `call`).
const FIRE_DELIVERY_SESSION: &str = "trigger-fire";

/// The Observer governing this caretaker's calls, or None to skip. Skips
/// fire-delivery caretakers (the recursion guard: an observer's own `fire`
/// must not itself be observed) and grants with no observer. A lookup error
/// is treated as "no observer" — observation is best-effort and never fails
/// the observed call. Free function so the decision is unit-testable without
/// standing up a caretaker.
fn observer_config(
    broker: &Broker,
    cap_id: &str,
    session_id: Option<&str>,
) -> Option<darude_broker::ObserverConfig> {
    if session_id == Some(FIRE_DELIVERY_SESSION) {
        return None;
    }
    // Walk to the nearest observer on the chain: the caretaker forwarding a
    // call is usually a child of the observed grant, so an exact lookup on
    // `cap_id` would miss the observer attached to its parent.
    broker.observer_for(cap_id).ok().flatten()
}

/// Redact a runtime `Value` to JSON for content capture (docs/audit.md). The
/// only non-mechanical arm is `Cap`: a captured capability is rendered as an
/// inert `"«cap»"` string, NEVER the live reference — this is what keeps
/// content capture inert. `Data` becomes a size marker rather than bytes.
fn value_to_redacted_json(v: &darude_runtime::introspect::Value) -> serde_json::Value {
    use darude_runtime::introspect::Value as V;
    use serde_json::Value as J;
    match v {
        V::Null => J::Null,
        V::Bool(b) => J::Bool(*b),
        V::Int(i) => J::from(*i),
        V::UInt(u) => J::from(*u),
        V::Float(f) => serde_json::Number::from_f64(*f).map(J::Number).unwrap_or(J::Null),
        V::Text(s) => J::String(s.clone()),
        V::Data(d) => J::String(format!("«data:{} bytes»", d.len())),
        V::Enum(e) => J::String(e.clone()),
        V::List(xs) => J::Array(xs.iter().map(value_to_redacted_json).collect()),
        V::Struct(fs) => J::Object(
            fs.iter()
                .map(|(k, v)| (k.clone(), value_to_redacted_json(v)))
                .collect(),
        ),
        V::Cap(_) => J::String("«cap»".to_string()),
    }
}

/// Lower a capnp message (params or results) to a redacted JSON string for
/// content capture. Best-effort: any failure (unintrospectable field, bad
/// pointer) yields an empty string rather than faulting the observed call.
/// Caps are redacted by `value_to_redacted_json`, so the output never
/// contains a live reference.
fn capture_json(reader: capnp::any_pointer::Reader, schema: StructSchema) -> String {
    let attempt = || -> Option<String> {
        let dyn_reader = reader.get_dynamic(schema).ok()?;
        let val = darude_runtime::introspect::struct_to_value(dyn_reader).ok()?;
        Some(value_to_redacted_json(&val).to_string())
    };
    attempt().unwrap_or_default()
}

/// Wall-clock millis since the epoch, for exercise timing.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A capability exercise, reduced to plain data. This is the ONLY input to
/// `build_exercise`, and it is the crux of the inertness guarantee
/// (docs/audit.md): every field is a `String`/number, so the Rust type
/// system makes it impossible for a live capability to reach an observer
/// through this path. Caps that crossed the observed call survive only as a
/// count, rendered as inert `CapRef` placeholders.
struct ExerciseData {
    authority_cap_id: String,
    actor: String,
    subject: String,
    interface: String,
    method: u16,
    phase: exercise::Phase,
    error: String,
    started_ms: i64,
    ended_ms: i64,
    /// How many caps crossed in the observed params — surfaced as this many
    /// placeholder `CapRef`s, never the caps themselves.
    cap_count: u32,
    /// Redacted JSON of params / results — empty unless content capture is on
    /// for this grant. Caps within are already rendered as `"«cap»"`, so these
    /// are plain strings and carry no live reference.
    params_json: String,
    results_json: String,
}

/// Populate an `Exercise` from plain data. No capability can enter here:
/// `ExerciseData` carries none, and the `Exercise` schema has no capability
/// field. Caps become empty-interface `CapRef` placeholders.
fn build_exercise(mut b: exercise::Builder, d: &ExerciseData) {
    b.set_authority_cap_id(&d.authority_cap_id);
    b.set_actor(&d.actor);
    b.set_subject(&d.subject);
    b.set_interface(&d.interface);
    b.set_method(d.method);
    b.set_method_name("");
    b.set_phase(d.phase);
    b.set_error(&d.error);
    b.set_started_at_millis(d.started_ms);
    b.set_ended_at_millis(d.ended_ms);
    b.set_params_json(&d.params_json);
    b.set_results_json(&d.results_json);
    let mut caps = b.init_caps(d.cap_count);
    for i in 0..d.cap_count {
        caps.reborrow().get(i).set_interface("");
    }
}

/// Report one completed exercise to a grant's Observer, fire-and-forget.
/// Restores the saved observer from its token (the same saved-cap path
/// `deliver` uses for triggers) and calls `fire` with a single inert
/// `Exercise`. Errors are swallowed — a dead/severed observer or an
/// unreachable observer grain must never fail the observed call. Spawned
/// detached, so the observer grain is not in the observed call's latency
/// path.
async fn fire_observer(
    token: String,
    data: ExerciseData,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) {
    let db = broker.db();
    let hook = match super::triggers::restore_for_fire(&token, &db, &broker, sessions, starter).await
    {
        Ok(Some(h)) => h,
        // Dead token (unknown/severed/forgotten) or restore failure: drop
        // the fire. Observation is best-effort by construction.
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("observer fire: restore failed: {e}");
            return;
        }
    };
    let client: observer::Client = FromClientHook::new(hook);
    let mut req = client.fire_request();
    let events = req.get().init_events(1);
    build_exercise(events.get(0), &data);
    if let Err(e) = req.send().promise.await {
        tracing::warn!("observer fire: fire() failed: {e}");
    }
}

/// Consult a grant's Observer BEFORE forwarding (observer.v1 `gate`). Returns
/// Ok(()) to allow, Err(reason) to refuse. Awaited — the observer grain sits
/// in the call's latency path, which is why gate is opt-in.
///
/// **Fail-closed** (docs/audit.md): a gate you attached is a security control,
/// so anything short of an explicit `allow = true` refuses the call — a dead
/// token, an unreachable/again-hibernating observer, or an errored gate call
/// all deny. `restore_for_fire` wakes a merely-hibernated observer, so the
/// common case consults a live gate; the deny path is genuine unreachability.
async fn gate_observer(
    token: &str,
    data: &ExerciseData,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<(), String> {
    let db = broker.db();
    let hook = match super::triggers::restore_for_fire(token, &db, broker, sessions, starter).await {
        Ok(Some(h)) => h,
        Ok(None) => return Err("observer gate unavailable".into()),
        Err(e) => return Err(format!("observer gate unreachable: {e}")),
    };
    let client: observer::Client = FromClientHook::new(hook);
    let mut req = client.gate_request();
    build_exercise(req.get().init_event(), data);
    match req.send().promise.await {
        Ok(resp) => {
            let r = resp.get().map_err(|e| e.to_string())?;
            if r.get_allow() {
                Ok(())
            } else {
                let reason = r
                    .get_reason()
                    .ok()
                    .and_then(|t| t.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("denied by gate")
                    .to_string();
                Err(reason)
            }
        }
        Err(e) => Err(format!("observer gate call failed: {e}")),
    }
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

    /// Adversarial: an Exercise carries no live capability, ever. The fire
    /// path's ONLY input is `ExerciseData` — plain strings/numbers with no
    /// `ClientHook` field — so the Rust type system makes it impossible for
    /// a cap to reach an observer through it. Caps that crossed the observed
    /// call survive solely as a count, rendered as handle-less `CapRef`
    /// placeholders. This test locks in that mapping (the type-level
    /// guarantee is enforced by `ExerciseData`'s definition).
    #[test]
    fn exercise_descriptor_is_inert() {
        let data = ExerciseData {
            authority_cap_id: "cap-1".into(),
            actor: "grain-a".into(),
            subject: "grain-a".into(),
            interface: "llm.chat.v1".into(),
            method: 3,
            phase: exercise::Phase::Failed,
            error: "boom".into(),
            started_ms: 1000,
            ended_ms: 1200,
            cap_count: 2,
            params_json: r#"{"model":"x","tool":"«cap»"}"#.into(),
            results_json: String::new(),
        };
        let mut msg = capnp::message::Builder::new_default();
        build_exercise(msg.init_root::<exercise::Builder>(), &data);

        let r: exercise::Reader = msg.get_root_as_reader().unwrap();
        assert_eq!(r.get_authority_cap_id().unwrap().to_str().unwrap(), "cap-1");
        assert_eq!(r.get_interface().unwrap().to_str().unwrap(), "llm.chat.v1");
        assert_eq!(r.get_method(), 3);
        assert!(matches!(r.get_phase().unwrap(), exercise::Phase::Failed));
        assert_eq!(r.get_error().unwrap().to_str().unwrap(), "boom");
        assert_eq!(r.get_started_at_millis(), 1000);
        assert_eq!(r.get_ended_at_millis(), 1200);
        // Captured content round-trips as an opaque string — and any cap in
        // it is already the "«cap»" placeholder, never a live reference.
        assert_eq!(
            r.get_params_json().unwrap().to_str().unwrap(),
            r#"{"model":"x","tool":"«cap»"}"#
        );
        // Two caps crossed → two placeholders, each with NO interface name
        // and — structurally, since Exercise has no capability field — no
        // handle. A live cap cannot be represented here.
        let caps = r.get_caps().unwrap();
        assert_eq!(caps.len(), 2);
        for c in caps.iter() {
            assert_eq!(c.get_interface().unwrap().to_str().unwrap(), "");
        }
    }

    #[test]
    fn value_to_redacted_json_shapes_content() {
        // Content capture is inert by return type: value_to_redacted_json
        // produces a serde_json::Value, which structurally cannot hold a
        // ClientHook, so a Value::Cap can only ever become the "«cap»"
        // string. Here we lock in the data-shape mapping; the type system
        // guarantees the cap case.
        use darude_runtime::introspect::Value as V;
        let v = V::Struct(vec![
            ("model".into(), V::Text("gpt".into())),
            ("n".into(), V::Int(3)),
            ("blob".into(), V::Data(vec![0u8; 10])),
            ("list".into(), V::List(vec![V::Bool(true), V::Null])),
        ]);
        let j = value_to_redacted_json(&v);
        assert_eq!(j["model"], serde_json::json!("gpt"));
        assert_eq!(j["n"], serde_json::json!(3));
        assert_eq!(j["blob"], serde_json::json!("«data:10 bytes»"));
        assert_eq!(j["list"], serde_json::json!([true, null]));
    }

    #[test]
    fn observer_config_gates_on_token_and_recursion_guard() {
        let db = Db::memory().unwrap();
        let broker = Broker::new(db).unwrap();
        let cap = broker
            .grant_capability(&GrantParams {
                subject_id: "grain-a".into(),
                object_id: "grain-b".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        // No observer attached → nothing to report.
        assert!(observer_config(&broker, &cap, Some("sess")).is_none());

        // Attach an observer with capture on → the resolved config carries
        // its token and flags.
        broker.set_observer_config(&cap, "obs-token", true, false).unwrap();
        let c = observer_config(&broker, &cap, Some("sess")).unwrap();
        assert_eq!(c.token, "obs-token");
        assert!(c.capture && !c.gate);

        // Recursion guard: a fire-delivery caretaker never observes its own
        // fire, even with an observer attached.
        assert!(observer_config(&broker, &cap, Some(FIRE_DELIVERY_SESSION)).is_none());
    }

    // An llm.chat.v1 grain whose agent() pulls the FIRST tool's cap out of
    // the `tools :List(OpaqueCap)` param and calls chat() on it. The tool
    // cap is a bare `:Capability` inside an OpaqueCap struct inside a list —
    // exactly the shape the real agent uses, and the one the membrane must
    // re-wrap. If the inbound rewrap misses it, the provider here calls a
    // RAW cap (no child caretaker, no audit).
    struct ToolCaller;
    impl persistent::Server for ToolCaller {}
    impl llm_chat_v1::Server for ToolCaller {
        fn agent(
            &mut self,
            params: llm_chat_v1::AgentParams,
            mut results: llm_chat_v1::AgentResults,
        ) -> Promise<(), Error> {
            let tool: llm_chat_v1::Client = capnp_rpc::pry!((|| {
                let req = params.get()?.get_req()?;
                let tools = req.get_tools()?;
                let oc = tools.get(0);
                oc.get_cap().get_as_capability::<llm_chat_v1::Client>()
            })());
            Promise::from_future(async move {
                let mut creq = tool.chat_request();
                creq.get().init_req().set_model("");
                let _ = creq.send().promise.await?;
                results.get().init_resp().set_text("tool-called");
                Ok(())
            })
        }
    }

    // Spin up a real twoparty RPC connection: a server vat hosting
    // `bootstrap`, and a client vat that imports it. Returns the client-side
    // import hook (brand != 0 — a genuine cross-connection cap, unlike the
    // brand-0 locals `new_client` produces). Both RpcSystems are spawned on
    // the current LocalSet.
    fn connect_vat(bootstrap: Box<dyn ClientHook>) -> Box<dyn ClientHook> {
        use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        let (server_io, client_io) = tokio::io::duplex(1 << 16);

        let (sr, sw) = tokio::io::split(server_io);
        let server_net = twoparty::VatNetwork::new(
            sr.compat(),
            sw.compat_write(),
            rpc_twoparty_capnp::Side::Server,
            Default::default(),
        );
        let server_rpc = RpcSystem::new(
            Box::new(server_net),
            Some(capnp::capability::Client { hook: bootstrap }),
        );
        tokio::task::spawn_local(server_rpc);

        let (cr, cw) = tokio::io::split(client_io);
        let client_net = twoparty::VatNetwork::new(
            cr.compat(),
            cw.compat_write(),
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        );
        let mut client_rpc = RpcSystem::new(Box::new(client_net), None);
        // Both bootstraps in this test are llm.chat.v1-shaped (the provider
        // grain, and the caretaker that wraps it), so import as that type and
        // peel off the hook.
        let imported: llm_chat_v1::Client =
            client_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(client_rpc);
        imported.client.hook
    }

    static LEAK_COUNT: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    fn install_leak_counter() {
        capnp_rpc::set_membrane_auditor(|_| {
            LEAK_COUNT.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        });
    }

    // Reproduce the reported leak EXACTLY: an agentStream forward over a real
    // connection carrying a List(OpaqueCap) of FOREIGN tool caps AND a foreign
    // sink — the shape the diagnostics showed (wrapped_caps=5, all
    // has_caretaker=false). A counting auditor asserts the rewrap doesn't leak
    // a raw cap into the upstream.
    #[test]
    fn cross_connection_agent_stream_tools_and_sink_no_leak() {
        use core::sync::atomic::Ordering;
        install_leak_counter();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let provider_srv: llm_chat_v1::Client = capnp_rpc::new_client(StreamToolCaller);
            let provider_import = connect_vat(provider_srv.into_client_hook());
            let caretaker =
                caretaker_over(&broker, &root, "llm.chat.v1", provider_import);
            let chat_import = connect_vat(caretaker);
            let agent: llm_chat_v1::Client = FromClientHook::new(chat_import);

            let before = LEAK_COUNT.load(Ordering::SeqCst);
            let appended = Rc::new(RefCell::new(Vec::<String>::new()));
            let raw_sink: darude_wire::text_writer_capnp::text_writer::Client =
                capnp_rpc::new_client(RecordingSink { log: appended.clone() });
            // Four distinct foreign tool caps, like the real agent's tools.
            let mut req = agent.agent_stream_request();
            {
                let mut rb = req.get().init_req();
                let mut tools = rb.reborrow().init_tools(4);
                for i in 0..4 {
                    let t: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
                    let mut oc = tools.reborrow().get(i);
                    oc.set_interface_id(
                        <llm_chat_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                    );
                    oc.reborrow().init_cap().set_as_capability(t.into_client_hook());
                }
            }
            req.get().set_sink(raw_sink);
            req.send().promise.await.expect("agentStream must not fail");
            assert_eq!(
                LEAK_COUNT.load(Ordering::SeqCst) - before,
                0,
                "agentStream with foreign tools + sink must not leak a raw cap"
            );
        });
    }

    // The decisive cross-connection repro. The provider grain lives across a
    // REAL connection (brand != 0), wrapped in a caretaker; that caretaker is
    // exported across a SECOND real connection to a "chat" caller that calls
    // agent() with a caller-hosted tool cap. This is the chat -> platformd ->
    // provider handoff with genuine cross-vat brands — the shape the
    // in-process tests can't model. If any cap crosses unwrapped, the
    // membrane tripwire substitutes a broken cap and agent() fails.
    #[test]
    fn cross_connection_agent_tool_does_not_leak() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            // Provider grain across a real connection -> platformd import.
            let provider_srv: llm_chat_v1::Client = capnp_rpc::new_client(ToolCaller);
            let provider_import = connect_vat(provider_srv.into_client_hook());

            // Caretaker over the remote provider, exported across a 2nd
            // real connection to the "chat" caller.
            let caretaker =
                caretaker_over(&broker, &root, "llm.chat.v1", provider_import);
            let chat_import = connect_vat(caretaker);
            let agent: llm_chat_v1::Client = FromClientHook::new(chat_import);

            // chat calls agent() with a chat-hosted tool cap.
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = agent.agent_request();
            {
                let mut tools = req.get().init_req().init_tools(4);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(
                    <llm_chat_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                );
                oc.reborrow().init_cap().set_as_capability(raw_tool.into_client_hook());
            }
            let resp = req.send().promise.await;
            let resp = resp.expect("agent() across the membrane must not fail");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "tool-called",
                "provider must have called the (wrapped) tool cap"
            );
        });
    }

    // Repro for a caretaker-wrapped cap that the caller RECEIVED from the
    // membrane (like a tool offered via offer_to), then passes back in as a
    // param — across real connections. chat first calls passthru() to obtain a
    // membrane-wrapped cap, then feeds that very cap into echo(), which calls
    // it. The looped-back cap must be recognized as already-membraned (not
    // re-wrapped, not leaked).
    #[test]
    fn cross_connection_looped_back_caretaker_param() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            // echo grain across a real connection, behind a caretaker,
            // exported to the "chat" caller across a 2nd connection.
            let echo_srv: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo_import = connect_vat(echo_srv.into_client_hook());
            let caretaker = caretaker_over(&broker, &root, "cap_echo.v1", echo_import);
            // connect_vat extracts the remote bootstrap hook (the typed
            // wrapper it uses is irrelevant to the actual cap), so cast the
            // returned hook to the interface we actually speak.
            let chat_import = connect_vat(caretaker);
            let echo: cap_echo::Client = FromClientHook::new(chat_import);

            // 1. Obtain a membrane-wrapped cap from the caretaker.
            let raw_llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut p = echo.passthru_request();
            p.get().set_llm(raw_llm);
            let returned: llm_chat_v1::Client =
                p.send().promise.await.unwrap().get().unwrap().get_llm().unwrap();

            // 2. Feed that wrapped cap back into echo(), which calls chat() on
            //    it. Must not fail (no raw cap crosses the membrane).
            let mut e = echo.echo_request();
            {
                let mut b = e.get();
                b.set_prompt("hi");
                b.set_llm(returned);
            }
            let resp = e.send().promise.await.expect("looped-back caretaker param must not leak");
            assert_eq!(
                resp.get().unwrap().get_text().unwrap().to_str().unwrap(),
                "cap-echo[fake-llm-reply]"
            );
        });
    }

    // A middle grain (like llm-enforcer) that forwards agent() to an upstream
    // by structurally copying the request (set_req) — preserving the tool
    // caps. Upstream is late-bound (set after we bootstrap it over the same
    // connection), matching how the real enforcer gets its `from: provider`
    // cap as a session requires.
    struct ForwardingEnforcer {
        upstream: Rc<RefCell<Option<llm_chat_v1::Client>>>,
    }
    impl persistent::Server for ForwardingEnforcer {}
    impl llm_chat_v1::Server for ForwardingEnforcer {
        fn agent(
            &mut self,
            params: llm_chat_v1::AgentParams,
            mut results: llm_chat_v1::AgentResults,
        ) -> Promise<(), Error> {
            let upstream = self.upstream.borrow().clone().expect("upstream bound");
            let mut req = upstream.agent_request();
            let in_req = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_req());
            capnp_rpc::pry!(req.get().set_req(in_req));
            Promise::from_future(async move {
                let resp = req.send().promise.await?;
                results.get().set_resp(resp.get()?.get_resp()?)?;
                Ok(())
            })
        }

        // Mirror llm-enforcer::agent_stream exactly: forward req (carrying the
        // tools) AND the sink, by structural copy, to the upstream caretaker.
        fn agent_stream(
            &mut self,
            params: llm_chat_v1::AgentStreamParams,
            mut results: llm_chat_v1::AgentStreamResults,
        ) -> Promise<(), Error> {
            let upstream = self.upstream.borrow().clone().expect("upstream bound");
            let mut req = upstream.agent_stream_request();
            let p = capnp_rpc::pry!(params.get());
            let in_req = capnp_rpc::pry!(p.get_req());
            let sink = capnp_rpc::pry!(p.get_sink());
            capnp_rpc::pry!(req.get().set_req(in_req));
            req.get().set_sink(sink);
            Promise::from_future(async move {
                let resp = req.send().promise.await?;
                results.get().set_resp(resp.get()?.get_resp()?)?;
                Ok(())
            })
        }
    }

    // A provider whose agent_stream reads BOTH the sink and the first tool:
    // appends to the sink, calls the tool, and returns — the real provider's
    // streaming loop in miniature. Proves the full agentStream payload (tools
    // list + sink, in one message) survives the chain.
    struct StreamToolCaller;
    impl persistent::Server for StreamToolCaller {}
    impl llm_chat_v1::Server for StreamToolCaller {
        fn agent_stream(
            &mut self,
            params: llm_chat_v1::AgentStreamParams,
            mut results: llm_chat_v1::AgentStreamResults,
        ) -> Promise<(), Error> {
            let (sink, tool): (
                darude_wire::text_writer_capnp::text_writer::Client,
                llm_chat_v1::Client,
            ) = capnp_rpc::pry!((|| {
                let p = params.get()?;
                let sink = p.get_sink()?;
                let tool = p
                    .get_req()?
                    .get_tools()?
                    .get(0)
                    .get_cap()
                    .get_as_capability::<llm_chat_v1::Client>()?;
                Ok::<_, Error>((sink, tool))
            })());
            Promise::from_future(async move {
                let mut ar = sink.append_request();
                ar.get().set_text("chunk");
                ar.send().promise.await?;
                let mut cr = tool.chat_request();
                cr.get().init_req().set_model("");
                cr.send().promise.await?;
                results.get().init_resp().set_text("streamed+tooled");
                Ok(())
            })
        }
    }

    // The full chat -> enforcer -> provider chain across real connections:
    // the tool cap is wrapped at the enforcer caretaker (hop 1), exported to
    // the enforcer grain, copied via set_req, then re-crosses the provider
    // caretaker (hop 2) before reaching the provider — which calls it. This
    // is the double-caretaker loopback the single-hop tests don't exercise.
    #[test]
    fn chat_enforcer_provider_chain_does_not_leak() {
        use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root_enf = root_cap(&broker);
            let root_prov = root_cap(&broker);

            // Provider grain -> platformd import -> provider caretaker.
            let provider_srv: llm_chat_v1::Client = capnp_rpc::new_client(ToolCaller);
            let provider_import = connect_vat(provider_srv.into_client_hook());
            let c_provider =
                caretaker_over(&broker, &root_prov, "llm.chat.v1", provider_import);
            let c_provider_client: llm_chat_v1::Client =
                FromClientHook::new(c_provider);

            // Enforcer grain on a bidirectional connection: platformd serves
            // c_provider to it (its `from: provider` requires); it serves its
            // forwarding llm.chat.v1 back to platformd.
            let upstream_slot: Rc<RefCell<Option<llm_chat_v1::Client>>> =
                Rc::new(RefCell::new(None));
            let enforcer_srv: llm_chat_v1::Client = capnp_rpc::new_client(ForwardingEnforcer {
                upstream: upstream_slot.clone(),
            });
            let (pf_io, enf_io) = tokio::io::duplex(1 << 16);
            // platformd side: serves c_provider, imports the enforcer.
            let (pr, pw) = tokio::io::split(pf_io);
            let pf_net = twoparty::VatNetwork::new(
                pr.compat(),
                pw.compat_write(),
                rpc_twoparty_capnp::Side::Server,
                Default::default(),
            );
            let mut pf_rpc = RpcSystem::new(
                Box::new(pf_net),
                Some(capnp::capability::Client { hook: c_provider_client.into_client_hook() }),
            );
            let enforcer_import: llm_chat_v1::Client =
                pf_rpc.bootstrap(rpc_twoparty_capnp::Side::Client);
            tokio::task::spawn_local(pf_rpc);
            // enforcer side: serves the forwarder, imports c_provider, binds it.
            let (er, ew) = tokio::io::split(enf_io);
            let enf_net = twoparty::VatNetwork::new(
                er.compat(),
                ew.compat_write(),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut enf_rpc = RpcSystem::new(
                Box::new(enf_net),
                Some(capnp::capability::Client { hook: enforcer_srv.into_client_hook() }),
            );
            let prov_for_enf: llm_chat_v1::Client =
                enf_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            *upstream_slot.borrow_mut() = Some(prov_for_enf);
            tokio::task::spawn_local(enf_rpc);

            // Enforcer caretaker over the imported enforcer grain, exported to
            // the chat caller across a 3rd connection.
            let c_enforcer = caretaker_over(
                &broker,
                &root_enf,
                "llm.chat.v1",
                enforcer_import.into_client_hook(),
            );
            let chat_import = connect_vat(c_enforcer);
            let agent: llm_chat_v1::Client = FromClientHook::new(chat_import);

            // chat calls agent() with a chat-hosted tool cap.
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = agent.agent_request();
            {
                let mut tools = req.get().init_req().init_tools(4);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(
                    <llm_chat_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                );
                oc.reborrow().init_cap().set_as_capability(raw_tool.into_client_hook());
            }
            let resp = req.send().promise.await.expect("chain agent() must not fail");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "tool-called",
                "provider must have called the tool cap through the full chain"
            );
        });
    }

    // The FULL streaming chain: chat -> enforcer -> provider via agentStream,
    // carrying BOTH a chat-hosted sink AND a tool in one message, with the
    // enforcer copying via set_req + set_sink. This is the exact shape that
    // delivers the agent's tools to the provider; if any cap in that payload
    // crosses unwrapped, the provider gets broken tool caps and every later
    // dispatch fails — the reported "it's all tools" symptom.
    #[test]
    fn chat_enforcer_provider_stream_chain_does_not_leak() {
        use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root_enf = root_cap(&broker);
            let root_prov = root_cap(&broker);

            let provider_srv: llm_chat_v1::Client = capnp_rpc::new_client(StreamToolCaller);
            let provider_import = connect_vat(provider_srv.into_client_hook());
            let c_provider =
                caretaker_over(&broker, &root_prov, "llm.chat.v1", provider_import);
            let c_provider_client: llm_chat_v1::Client = FromClientHook::new(c_provider);

            let upstream_slot: Rc<RefCell<Option<llm_chat_v1::Client>>> =
                Rc::new(RefCell::new(None));
            let enforcer_srv: llm_chat_v1::Client = capnp_rpc::new_client(ForwardingEnforcer {
                upstream: upstream_slot.clone(),
            });
            let (pf_io, enf_io) = tokio::io::duplex(1 << 16);
            let (pr, pw) = tokio::io::split(pf_io);
            let pf_net = twoparty::VatNetwork::new(
                pr.compat(),
                pw.compat_write(),
                rpc_twoparty_capnp::Side::Server,
                Default::default(),
            );
            let mut pf_rpc = RpcSystem::new(
                Box::new(pf_net),
                Some(capnp::capability::Client { hook: c_provider_client.into_client_hook() }),
            );
            let enforcer_import: llm_chat_v1::Client =
                pf_rpc.bootstrap(rpc_twoparty_capnp::Side::Client);
            tokio::task::spawn_local(pf_rpc);
            let (er, ew) = tokio::io::split(enf_io);
            let enf_net = twoparty::VatNetwork::new(
                er.compat(),
                ew.compat_write(),
                rpc_twoparty_capnp::Side::Client,
                Default::default(),
            );
            let mut enf_rpc = RpcSystem::new(
                Box::new(enf_net),
                Some(capnp::capability::Client { hook: enforcer_srv.into_client_hook() }),
            );
            let prov_for_enf: llm_chat_v1::Client =
                enf_rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
            *upstream_slot.borrow_mut() = Some(prov_for_enf);
            tokio::task::spawn_local(enf_rpc);

            let c_enforcer = caretaker_over(
                &broker,
                &root_enf,
                "llm.chat.v1",
                enforcer_import.into_client_hook(),
            );
            let chat_import = connect_vat(c_enforcer);
            let agent: llm_chat_v1::Client = FromClientHook::new(chat_import);

            // chat calls agentStream with a chat-hosted sink AND a tool.
            let appended = Rc::new(RefCell::new(Vec::<String>::new()));
            let raw_sink: darude_wire::text_writer_capnp::text_writer::Client =
                capnp_rpc::new_client(RecordingSink { log: appended.clone() });
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = agent.agent_stream_request();
            {
                let mut rb = req.get().init_req();
                let mut tools = rb.reborrow().init_tools(4);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(
                    <llm_chat_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                );
                oc.reborrow().init_cap().set_as_capability(raw_tool.into_client_hook());
            }
            req.get().set_sink(raw_sink);
            let resp = req.send().promise.await.expect("stream chain must not fail");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "streamed+tooled"
            );
            assert_eq!(&*appended.borrow(), &["chunk".to_string()]);
        });
    }

    // Cross-connection streaming repro: the provider grain (across a real
    // connection, behind a caretaker) reads the caller-hosted `sink` and
    // calls back into it (append) WHILE agent_stream() is still in flight —
    // the real chat UI's SSE path. The sink is a genuine cross-vat cap
    // (brand != 0) flowing caller -> caretaker -> provider, then a reverse
    // call provider -> caretaker -> caller. If the sink crosses unwrapped in
    // either direction the membrane substitutes a broken cap and the
    // provider's append() fails.
    #[test]
    fn cross_connection_agent_stream_sink_does_not_leak() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            let provider_srv: llm_chat_v1::Client = capnp_rpc::new_client(SinkCaller);
            let provider_import = connect_vat(provider_srv.into_client_hook());
            let caretaker =
                caretaker_over(&broker, &root, "llm.chat.v1", provider_import);
            let chat_import = connect_vat(caretaker);
            let agent: llm_chat_v1::Client = FromClientHook::new(chat_import);

            let appended = Rc::new(RefCell::new(Vec::<String>::new()));
            let raw_sink: darude_wire::text_writer_capnp::text_writer::Client =
                capnp_rpc::new_client(RecordingSink { log: appended.clone() });
            let mut req = agent.agent_stream_request();
            req.get().init_req();
            req.get().set_sink(raw_sink);
            let resp = req.send().promise.await.expect("agentStream must not fail");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "streamed"
            );
            assert_eq!(
                &*appended.borrow(),
                &["hi".to_string()],
                "provider's reverse append() through the wrapped sink must land"
            );
        });
    }

    // A TextWriter that records appended text (chat-side sink).
    struct RecordingSink {
        log: Rc<RefCell<Vec<String>>>,
    }
    impl darude_wire::persistent_capnp::persistent::Server for RecordingSink {}
    impl darude_wire::text_writer_capnp::text_writer::Server for RecordingSink {
        fn append(
            &mut self,
            params: darude_wire::text_writer_capnp::text_writer::AppendParams,
            _: darude_wire::text_writer_capnp::text_writer::AppendResults,
        ) -> Promise<(), Error> {
            let t = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_text())
                .to_str()
                .unwrap_or("")
                .to_string();
            self.log.borrow_mut().push(t);
            Promise::ok(())
        }
    }

    // Streaming sibling of ToolCaller: agent_stream() reads `sink`
    // (TextWriter, a typed cap param alongside the tools) and appends to it.
    // Mirrors the real chat UI's streaming path. Used to prove the sink cap
    // is re-wrapped when agentStream() crosses the membrane.
    struct SinkCaller;
    impl persistent::Server for SinkCaller {}
    impl llm_chat_v1::Server for SinkCaller {
        fn agent_stream(
            &mut self,
            params: llm_chat_v1::AgentStreamParams,
            mut results: llm_chat_v1::AgentStreamResults,
        ) -> Promise<(), Error> {
            let sink: darude_wire::text_writer_capnp::text_writer::Client =
                capnp_rpc::pry!((|| { params.get()?.get_sink() })());
            Promise::from_future(async move {
                let mut areq = sink.append_request();
                areq.get().set_text("hi");
                let _ = areq.send().promise.await?;
                results.get().init_resp().set_text("streamed");
                Ok(())
            })
        }
    }

    // The chat UI uses agentStream(req, sink) where `sink` is a chat-hosted
    // TextWriter. Forward it through a caretaker and assert the sink is
    // re-wrapped (child broker row minted). This is the streaming-path
    // analogue of the tool-cap test; method 2 (not 1) and a typed cap param
    // sitting next to the tools list.
    #[test]
    fn agent_stream_sink_param_is_wrapped() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let provider_client: llm_chat_v1::Client = capnp_rpc::new_client(SinkCaller);
            let agent: llm_chat_v1::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "llm.chat.v1",
                provider_client.into_client_hook(),
            ));

            // Raw, caller-hosted TextWriter sink.
            let raw_sink: darude_wire::text_writer_capnp::text_writer::Client =
                capnp_rpc::new_client(FakeSink);
            let mut req = agent.agent_stream_request();
            req.get().init_req();
            req.get().set_sink(raw_sink);
            req.send().promise.await.unwrap();

            assert!(
                child_of(&broker, &root).is_some(),
                "agentStream sink param must be wrapped in a child caretaker"
            );
        });
    }

    // A no-op TextWriter for the sink tests.
    struct FakeSink;
    impl darude_wire::persistent_capnp::persistent::Server for FakeSink {}
    impl darude_wire::text_writer_capnp::text_writer::Server for FakeSink {
        fn append(
            &mut self,
            _: darude_wire::text_writer_capnp::text_writer::AppendParams,
            _: darude_wire::text_writer_capnp::text_writer::AppendResults,
        ) -> Promise<(), Error> {
            Promise::ok(())
        }
    }

    // Ground-truth repro for the multi-grain tool-cap leak: a raw cap rides
    // in `tools[0].cap` (a bare `:Capability` slot, which capnp introspect
    // reports as AnyPointer). Forward agent() through a caretaker and assert
    // the inbound tool cap is re-wrapped: a child broker row is minted and
    // the provider's call through it audits under that child. If the
    // AnyPointer-in-List(Struct) path misses it, no child row appears — the
    // raw cap would cross the membrane unwrapped.
    #[test]
    fn opaque_cap_tool_param_is_wrapped() {
        // llm.chat.v1 is platform-seeded, so its CGR (incl. OpaqueCap) is
        // introspectable without an explicit register.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let provider_client: llm_chat_v1::Client = capnp_rpc::new_client(ToolCaller);
            let agent: llm_chat_v1::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "llm.chat.v1",
                provider_client.into_client_hook(),
            ));

            // Call agent() with one tool: a raw llm cap in tools[0].cap.
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = agent.agent_request();
            {
                let mut tools = req.get().init_req().init_tools(4);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(
                    <llm_chat_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                );
                oc.reborrow().init_cap().set_as_capability(raw_tool.into_client_hook());
            }
            req.send().promise.await.unwrap();

            // The inbound tool cap was wrapped: a child row under `root`,
            // and the provider's chat() through it audited under it.
            let child = child_of(&broker, &root)
                .expect("inbound OpaqueCap tool cap should mint a child broker row");
            assert!(
                audit_count(&broker, &child.id, "llm.chat.v1") >= 1,
                "provider's call through the tool cap must audit under the child"
            );
        });
    }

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
        fn echo(
            &mut self,
            params: cap_echo::EchoParams,
            mut results: cap_echo::EchoResults,
        ) -> Promise<(), Error> {
            let p = capnp_rpc::pry!(params.get());
            let llm: llm_chat_v1::Client = capnp_rpc::pry!(p.get_llm());
            Promise::from_future(async move {
                let mut req = llm.chat_request();
                req.get().init_req().set_model("");
                let resp = req.send().promise.await?;
                let text = resp.get()?.get_resp()?.get_text()?.to_str()?.to_string();
                results.get().set_text(format!("cap-echo[{text}]"));
                Ok(())
            })
        }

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

        fn passthru_many(
            &mut self,
            params: cap_echo::PassthruManyParams,
            mut results: cap_echo::PassthruManyResults,
        ) -> Promise<(), Error> {
            // Hand the whole List(Capability) straight back.
            let llms = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_llms());
            capnp_rpc::pry!(results.get().set_llms(llms));
            Promise::ok(())
        }
    }

    fn caretaker_over(
        broker: &Arc<Broker>,
        cap_id: &str,
        interface: &str,
        captured: Box<dyn ClientHook>,
    ) -> Box<dyn ClientHook> {
        // resolve() short-circuits on the captured hook, so the session
        // binding is never dialed — a temp-dir pool is fine here.
        let base = LazyProvider::direct(
            "grain",
            interface,
            Rc::new(NoopStarter),
            Rc::new(SessionPool::new(std::env::temp_dir())),
            PrincipalKey::anonymous(),
            Vec::new(),
        );
        let provider = base.with_captured(interface, captured);
        GenericCaretaker {
            broker: broker.clone(),
            capability_id: cap_id.to_string(),
            subject_id: "alice".into(),
            session_id: Some("sess".into()),
            interface: interface.into(),
            provider,
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            eager_restore_key: Rc::new(RefCell::new(None)),
            durable: RefCell::new(None),
            upstream_vat: "grain".into(),
            caller_vat: "alice".into(),
        }
        .into_client_hook()
    }

    /// `caretaker_over` with explicit subject/host labels, for tests that
    /// need DISTINCT vats (the shared "grain"/"alice" labels make every
    /// crossing look like return-home / same-holder, which is exactly
    /// what the delegation tests must not do).
    fn caretaker_with(
        broker: &Arc<Broker>,
        cap_id: &str,
        interface: &str,
        captured: Box<dyn ClientHook>,
        subject: &str,
        upstream_vat: &str,
    ) -> Box<dyn ClientHook> {
        let base = LazyProvider::direct(
            upstream_vat,
            interface,
            Rc::new(NoopStarter),
            Rc::new(SessionPool::new(std::env::temp_dir())),
            PrincipalKey::anonymous(),
            Vec::new(),
        );
        let provider = base.with_captured(interface, captured);
        GenericCaretaker {
            broker: broker.clone(),
            capability_id: cap_id.to_string(),
            subject_id: subject.into(),
            session_id: Some("sess".into()),
            interface: interface.into(),
            provider,
            wrap_cache: RefCell::new(HashMap::new()),
            delegation_cache: RefCell::new(HashMap::new()),
            eager_restore_key: Rc::new(RefCell::new(None)),
            durable: RefCell::new(None),
            upstream_vat: upstream_vat.into(),
            caller_vat: subject.into(),
        }
        .into_client_hook()
    }

    // The delegation arm (docs/membrane-completion.md): a branded cap
    // handed onward to a THIRD grain is not passed as-is. The crossing
    // mints a delegation row — parent = the PASSED cap's own row (not
    // the channel it crossed), subject = the destination, rights
    // verbatim, tag "membrane-pass" — and the destination calls through
    // a sibling caretaker on that row: audit lands under the
    // destination's subject, repeat crossings reuse the row (durably,
    // across fresh caretakers), and severing the original grant kills
    // the delegation by chain.
    #[test]
    fn branded_cap_handed_to_third_grain_mints_delegation_row() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            // chat's tool grant: hosted by "toolhost", held by "chat".
            let tool_row = broker
                .grant_capability(&GrantParams {
                    subject_id: "chat".into(),
                    object_id: "toolhost".into(),
                    rights: vec!["write".into()],
                    parent_id: Some(root.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let tool_ct = caretaker_with(
                &broker,
                &tool_row,
                "llm.chat.v1",
                raw_tool.into_client_hook(),
                "chat",
                "toolhost",
            );

            // chat's channel to the third grain, "code-exec".
            let exec_row = broker
                .grant_capability(&GrantParams {
                    subject_id: "chat".into(),
                    object_id: "code-exec".into(),
                    rights: vec![],
                    parent_id: Some(root.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let echo_srv: cap_echo::Client = capnp_rpc::new_client(Echo);
            let exec: cap_echo::Client = FromClientHook::new(caretaker_with(
                &broker,
                &exec_row,
                "cap_echo.v1",
                echo_srv.into_client_hook(),
                "chat",
                "code-exec",
            ));

            // chat forwards its tool INTO code-exec, which calls it.
            let mut e = exec.echo_request();
            e.get().set_prompt("hi");
            e.get().set_llm(FromClientHook::new(tool_ct.add_ref()));
            let resp = e.send().promise.await.expect("echo with branded tool param");
            assert_eq!(
                resp.get().unwrap().get_text().unwrap().to_str().unwrap(),
                "cap-echo[fake-llm-reply]"
            );

            // Delegation row: under the PASSED cap's row, not the channel.
            let del = child_of(&broker, &tool_row)
                .expect("delegation row minted under the passed cap's row");
            assert_eq!(del.subject_id, "code-exec", "subject = where the cap landed");
            assert_eq!(del.display_tag.as_deref(), Some("membrane-pass"));
            assert_eq!(
                del.rights_json, r#"["write"]"#,
                "rights copy verbatim from the passed row"
            );
            assert!(
                child_of(&broker, &exec_row).is_none(),
                "the crossing channel gains no child — the delegation chains under the sharer"
            );
            // The tool call audited on the DELEGATION row, not the tool
            // row (2 = the invoked/ok pair one forward writes).
            assert_eq!(audit_count(&broker, &del.id, "llm.chat.v1#"), 2);
            assert_eq!(audit_count(&broker, &tool_row, "llm.chat.v1#"), 0);

            // A FRESH channel caretaker (cold cache — a rebuilt session)
            // reuses the same delegation row: the dedup is durable.
            let exec2: cap_echo::Client = FromClientHook::new(caretaker_with(
                &broker,
                &exec_row,
                "cap_echo.v1",
                capnp_rpc::new_client::<cap_echo::Client, _>(Echo).into_client_hook(),
                "chat",
                "code-exec",
            ));
            let mut e2 = exec2.echo_request();
            e2.get().set_prompt("again");
            e2.get().set_llm(FromClientHook::new(tool_ct.add_ref()));
            e2.send().promise.await.expect("second crossing");
            let children: Vec<_> = broker
                .list_capabilities()
                .unwrap()
                .into_iter()
                .filter(|c| c.parent_id.as_deref() == Some(tool_row.as_str()))
                .collect();
            assert_eq!(children.len(), 1, "repeat crossing reuses the delegation row");
            assert_eq!(audit_count(&broker, &del.id, "llm.chat.v1#"), 4);

            // Severing the tool grant kills the delegation by chain.
            broker.sever(&tool_row, "test").unwrap();
            assert!(broker.is_severed(&del.id));
        });
    }

    // The generalized unwrap (docs/membrane-completion.md): a delegated
    // copy flowing BACK toward its granter re-mints on the nearest
    // ancestor row the destination already owns, instead of minting a
    // fresh row chained under the intermediary. chat passes its tool to
    // code-exec (delegation row), code-exec echoes it back — chat must
    // get a caretaker on its OWN tool grant: calls audit there, no new
    // row appears, and code-exec's standing never entangles chat's
    // access to its own cap.
    #[test]
    fn cap_returning_to_its_granter_unwraps_to_the_ancestor_row() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let tool_row = broker
                .grant_capability(&GrantParams {
                    subject_id: "chat".into(),
                    object_id: "toolhost".into(),
                    rights: vec!["write".into()],
                    parent_id: Some(root.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let raw_tool: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let tool_ct = caretaker_with(
                &broker,
                &tool_row,
                "llm.chat.v1",
                raw_tool.into_client_hook(),
                "chat",
                "toolhost",
            );
            let exec_row = broker
                .grant_capability(&GrantParams {
                    subject_id: "chat".into(),
                    object_id: "code-exec".into(),
                    rights: vec![],
                    parent_id: Some(root.clone()),
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let echo_srv: cap_echo::Client = capnp_rpc::new_client(Echo);
            let exec: cap_echo::Client = FromClientHook::new(caretaker_with(
                &broker,
                &exec_row,
                "cap_echo.v1",
                echo_srv.into_client_hook(),
                "chat",
                "code-exec",
            ));

            // Out (params: delegation row minted) and straight back
            // (results: must unwrap to chat's own grant, not re-row).
            let raw_tool2: llm_chat_v1::Client = FromClientHook::new(tool_ct.add_ref());
            let mut p = exec.passthru_request();
            p.get().set_llm(raw_tool2);
            let returned: llm_chat_v1::Client = p
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_llm()
                .unwrap();

            let del = child_of(&broker, &tool_row).expect("outbound delegation row");
            assert_eq!(del.subject_id, "code-exec");
            assert!(
                child_of(&broker, &del.id).is_none(),
                "the echo back mints NO row under the delegation — it unwraps"
            );

            // The returned cap is chat's own grant again: a call through
            // it audits on tool_row (2 = one forward's invoked/ok pair).
            let mut req = returned.chat_request();
            req.get().init_req().set_model("");
            let resp = req.send().promise.await.expect("returned cap must work");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "fake-llm-reply"
            );
            assert_eq!(audit_count(&broker, &tool_row, "llm.chat.v1#"), 2);
            assert_eq!(audit_count(&broker, &del.id, "llm.chat.v1#"), 0);

            // And code-exec's delegation being severed does NOT touch
            // chat's returned handle — its authority is its own row.
            broker.sever(&del.id, "test").unwrap();
            let mut req2 = returned.chat_request();
            req2.get().init_req().set_model("");
            req2.send()
                .promise
                .await
                .expect("granter's own cap survives the intermediary's sever");
        });
    }

    // A tool that answers its provider-side Persistent.save() with a
    // recreate key — the stage-3 "eagerly durable" shape.
    struct KeyedTool;
    impl persistent::Server for KeyedTool {
        fn save(
            &mut self,
            _: persistent::SaveParams,
            mut results: persistent::SaveResults,
        ) -> Promise<(), Error> {
            results.get().set_token(b"rebuild:tool");
            Promise::ok(())
        }
    }
    impl llm_chat_v1::Server for KeyedTool {
        fn chat(
            &mut self,
            _: llm_chat_v1::ChatParams,
            mut results: llm_chat_v1::ChatResults,
        ) -> Promise<(), Error> {
            results.get().init_resp().set_text("keyed-reply");
            Promise::ok(())
        }
    }

    // Stage 3 (docs/membrane-completion.md): a raw cap crossing the
    // membrane is eagerly asked for its recreate key (the provider's own
    // Persistent.save(), fired detached at mint) and the key lands on
    // the crossing-minted row — the cap is born rehydratable, no save
    // dance. A cap whose save() is unimplemented stays keyless
    // (ephemeral), which every other test in this file already proves by
    // never arming a key.
    #[test]
    fn crossing_a_persistent_cap_eagerly_records_its_restore_key() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let echo_srv: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_srv.into_client_hook(),
            ));

            let raw: llm_chat_v1::Client = capnp_rpc::new_client(KeyedTool);
            let mut p = echo.passthru_request();
            p.get().set_llm(raw);
            p.send().promise.await.expect("passthru");

            let child = child_of(&broker, &root).expect("crossing minted a row");
            // The eager save is detached; give the LocalSet a moment.
            let mut key = None;
            for _ in 0..100 {
                key = broker.restore_key(&child.id).unwrap();
                if key.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                key.as_deref(),
                Some(b"rebuild:tool".as_slice()),
                "the provider's recreate key lands on the crossing row"
            );
        });
    }

    // A captured cap whose session has died: every call errors.
    struct DeadLlm;
    impl persistent::Server for DeadLlm {}
    impl llm_chat_v1::Server for DeadLlm {
        fn chat(
            &mut self,
            _: llm_chat_v1::ChatParams,
            _: llm_chat_v1::ChatResults,
        ) -> Promise<(), Error> {
            Promise::err(Error::disconnected("captured session died".into()))
        }
    }

    // What the host rebuilds from the recreate key.
    struct RevivedLlm;
    impl persistent::Server for RevivedLlm {}
    impl llm_chat_v1::Server for RevivedLlm {
        fn chat(
            &mut self,
            _: llm_chat_v1::ChatParams,
            mut results: llm_chat_v1::ChatResults,
        ) -> Promise<(), Error> {
            results.get().init_resp().set_text("revived-reply");
            Promise::ok(())
        }
    }

    struct Restorer;
    impl darude_wire::restorable_capnp::restorable::Server for Restorer {
        fn restore(
            &mut self,
            params: darude_wire::restorable_capnp::restorable::RestoreParams,
            mut results: darude_wire::restorable_capnp::restorable::RestoreResults,
        ) -> Promise<(), Error> {
            let key = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_object_id()).to_vec();
            if key != b"rebuild:tool" {
                return Promise::err(Error::failed(format!(
                    "unknown recreate key: {key:?}"
                )));
            }
            let revived: llm_chat_v1::Client = capnp_rpc::new_client(RevivedLlm);
            results.get().init_cap().set_as_capability(revived.into_client_hook());
            Promise::ok(())
        }
    }

    // Stage 3 end to end: a keyed captured cap survives its provider
    // session. The captured hook is dead (every call errors), but the
    // caretaker holds an armed recreate key, so the failed forward
    // restores the sub-object at the cap's HOSTING vat — through a real
    // session served on session.sock, restorable.restore(key) — and
    // retries. The caller sees one successful call and the audit shows
    // one clean invoked/ok pair; without the key this exact call is the
    // "captured caps die with the provider session" limitation.
    #[test]
    fn keyed_captured_cap_survives_dead_session_via_restore_retry() {
        use darude_runtime::sessions::{
            serve_sessions_at, SessionContext, SessionFactory, SessionProvides,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);

            // The host grain: serves restorable.v1 on a real session.sock.
            let data_dir = std::env::temp_dir()
                .join(format!("darude-retry-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("toolhost").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");
            let factory: SessionFactory = Rc::new(move |_ctx: SessionContext| {
                Box::pin(async move {
                    let restorer: darude_wire::restorable_capnp::restorable::Client =
                        capnp_rpc::new_client(Restorer);
                    Ok(SessionProvides::new()
                        .add("restorable.v1", restorer.into_client_hook()))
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

            // A caretaker over a DEAD captured hook, key already armed
            // (as the eager save would have left it).
            let dead: llm_chat_v1::Client = capnp_rpc::new_client(DeadLlm);
            let base = LazyProvider::direct(
                "toolhost",
                "llm.chat.v1",
                Rc::new(NoopStarter),
                Rc::new(SessionPool::new(data_dir)),
                PrincipalKey::anonymous(),
                Vec::new(),
            );
            let provider = base.with_captured("llm.chat.v1", dead.into_client_hook());
            let caretaker = GenericCaretaker {
                broker: broker.clone(),
                capability_id: root.clone(),
                subject_id: "chat".into(),
                session_id: Some("sess".into()),
                interface: "llm.chat.v1".into(),
                provider,
                wrap_cache: RefCell::new(HashMap::new()),
                delegation_cache: RefCell::new(HashMap::new()),
                eager_restore_key: Rc::new(RefCell::new(Some(EagerSave {
                    key: b"rebuild:tool".to_vec(),
                    policy_kind: darude_wire::persistent_capnp::wakeup_policy::Kind::Immediate,
                    interval_ms: 0,
                    name: String::new(),
                }))),
                durable: RefCell::new(None),
                upstream_vat: "toolhost".into(),
                caller_vat: "chat".into(),
            }
            .into_client_hook();
            let llm: llm_chat_v1::Client = FromClientHook::new(caretaker);

            let mut req = llm.chat_request();
            req.get().init_req().set_model("");
            let resp = req
                .send()
                .promise
                .await
                .expect("keyed captured cap must survive its dead session");
            assert_eq!(
                resp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "revived-reply"
            );
            // One clean invoked/ok pair — the retry is invisible to audit.
            assert_eq!(audit_count(&broker, &root, "llm.chat.v1#"), 2);

            // save() is served from the armed cell — no provider round
            // trip, so it succeeds even though the captured session is
            // dead AND DeadLlm never implemented save() ("save() becomes
            // free", docs/membrane-completion.md).
            let p: persistent::Client = FromClientHook::new(llm.into_client_hook());
            let saved = p
                .save_request()
                .send()
                .promise
                .await
                .expect("armed save must not need the provider");
            assert!(
                !saved.get().unwrap().get_token().unwrap().is_empty(),
                "armed save mints a real SturdyRef token"
            );
        });
    }

    // cap_echo.v1 isn't platform-seeded; register it so the caretaker
    // can introspect echo/passthru. Idempotent across tests.
    fn register_cap_echo() {
        let (id, bytes) = darude_wire::compiled_schema_for_interface("cap_echo.v1").unwrap();
        darude_wire::register_schema("cap_echo.v1", id, bytes.to_vec());
    }

    fn child_of(broker: &Arc<Broker>, parent: &str) -> Option<darude_broker::CapabilityRow> {
        broker
            .list_capabilities()
            .unwrap()
            .into_iter()
            .find(|c| c.parent_id.as_deref() == Some(parent))
    }

    fn audit_count(broker: &Arc<Broker>, caretaker_id: &str, op_prefix: &str) -> i64 {
        // audit() buffers; drain to disk before counting. Sum event_count
        // rather than counting rows, since identical calls coalesce into one
        // counted row — we want the number of calls, not rows.
        broker.flush_audit().unwrap();
        broker.db().with(|c| {
            c.query_row(
                "SELECT COALESCE(SUM(event_count), 0) FROM audit_events \
                 WHERE caretaker_id = ?1 AND operation LIKE ?2",
                rusqlite::params![caretaker_id, format!("{op_prefix}%")],
                |r| r.get(0),
            )
            .unwrap()
        })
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
                offer_label: None,
                offer_interface: None,
            })
            .unwrap()
    }

    // cap.v1 — the membrane-implemented per-cap surface: describe
    // answers from the row + registry (no provider involvement),
    // attenuate mints a narrowed+tagged child that still forwards,
    // and drop renounces the held edge (transitively, child included).
    #[test]
    fn cap_v1_surface_describe_attenuate_drop() {
        use darude_wire::cap_v1_capnp::cap;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let cap_id = broker
                .grant_capability(&GrantParams {
                    subject_id: "alice".into(),
                    object_id: "llm-grain".into(),
                    rights: vec!["call".into(), "read".into()],
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: Some("bob".into()),
                    offer_label: Some("llm".into()),
                    offer_interface: Some("llm.chat.v1".into()),
                })
                .unwrap();
            let raw: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let ct = caretaker_over(&broker, &cap_id, "llm.chat.v1", raw.into_client_hook());
            let edge: cap::Client = FromClientHook::new(ct.add_ref());

            // describe: the row + registry, no grain in the loop.
            let resp = edge.describe_request().send().promise.await.expect("describe");
            {
                let r = resp.get().unwrap();
                let d = r.get_desc().unwrap();
                assert_eq!(d.get_interface().unwrap().to_str().unwrap(), "llm.chat.v1");
                assert_ne!(d.get_interface_id(), 0);
                assert_eq!(d.get_label().unwrap().to_str().unwrap(), "llm");
                assert_eq!(d.get_offerer().unwrap().to_str().unwrap(), "bob");
                assert_eq!(d.get_rights().unwrap().len(), 2);
                assert!(!r.get_schema().unwrap().is_empty(), "compiled bytes ride along");
            }

            // attenuate refuses rights outside the grant's own vocabulary.
            {
                let mut a = edge.attenuate_request();
                a.get().init_rights(1).set(0, "write");
                let err = match a.send().promise.await {
                    Err(e) => e,
                    Ok(_) => panic!("write ⊄ {{call, read}} must refuse"),
                };
                assert!(err.to_string().contains("not among"), "{err}");
            }

            // attenuate to a narrowed, tagged child…
            let child_hook = {
                let mut a = edge.attenuate_request();
                {
                    let mut p = a.get();
                    p.set_tag("alice-agent");
                    p.init_rights(1).set(0, "read");
                }
                let resp = a.send().promise.await.expect("attenuate");
                let r = resp.get().unwrap();
                r.get_cap().get_as_capability::<llm_chat_v1::Client>().unwrap().into_client_hook()
            };
            // …whose describe shows the narrowing, and which still forwards.
            let child_edge: cap::Client = FromClientHook::new(child_hook.add_ref());
            {
                let resp = child_edge.describe_request().send().promise.await.unwrap();
                let r = resp.get().unwrap();
                let d = r.get_desc().unwrap();
                assert_eq!(d.get_tag().unwrap().to_str().unwrap(), "alice-agent");
                let rights = d.get_rights().unwrap();
                assert_eq!(rights.len(), 1);
                assert_eq!(rights.get(0).unwrap().to_str().unwrap(), "read");
                assert_eq!(d.get_interface().unwrap().to_str().unwrap(), "llm.chat.v1");
            }
            {
                let chat: llm_chat_v1::Client = FromClientHook::new(child_hook.add_ref());
                let mut req = chat.chat_request();
                req.get().init_req().set_model("");
                let resp = req.send().promise.await.expect("child forwards");
                let text = resp.get().unwrap().get_resp().unwrap().get_text().unwrap();
                assert_eq!(text.to_str().unwrap(), "fake-llm-reply");
            }

            // drop the PARENT edge: both parent and child die (ancestry).
            edge.drop_request().send().promise.await.expect("drop");
            let err = match child_edge.describe_request().send().promise.await {
                Err(e) => e,
                Ok(_) => panic!("child must be severed with its parent"),
            };
            assert!(err.to_string().contains("revoked"), "{err}");
        });
    }

    #[test]
    fn returned_cap_is_wrapped_and_transitively_severable() {
        register_cap_echo();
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
            let caretaker =
                caretaker_over(&broker, &root, "cap_echo.v1", echo_client.into_client_hook());
            let echo: cap_echo::Client = FromClientHook::new(caretaker);

            // Pass an llm cap through passthru; get the cap back.
            let llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = echo.passthru_request();
            req.get().set_llm(llm);
            let resp = req.send().promise.await.unwrap();
            let returned: llm_chat_v1::Client = resp.get().unwrap().get_llm().unwrap();

            // The returned cap minted a child broker row under `root`.
            let child = child_of(&broker, &root)
                .expect("returned cap should mint a child broker row");

            // Invoking the returned cap works AND audits under the child.
            let mut creq = returned.chat_request();
            creq.get().init_req().set_model("");
            let cresp = creq.send().promise.await.unwrap();
            assert_eq!(
                cresp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                "fake-llm-reply"
            );
            assert!(
                audit_count(&broker, &child.id, "llm.chat.v1") >= 1,
                "returned-cap call must audit under its child cap"
            );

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

    // Every element of a returned List(Capability) is re-wrapped in its
    // own child caretaker — the cap-list path, not the scalar/struct one.
    #[test]
    fn returned_cap_list_elements_are_each_wrapped() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let echo_client: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_client.into_client_hook(),
            ));

            // Pass a list of THREE distinct raw llm caps through passthruMany.
            let mut req = echo.passthru_many_request();
            {
                let mut llms = req.get().init_llms(3);
                for i in 0..3 {
                    let llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
                    llms.set(i, llm.into_client_hook());
                }
            }
            let resp = req.send().promise.await.unwrap();
            let returned = resp.get().unwrap().get_llms().unwrap();
            assert_eq!(returned.len(), 3);

            // Each of the three distinct caps minted its own child broker
            // row under `root` — the list was re-wrapped element by element.
            let children: Vec<_> = broker
                .list_capabilities()
                .unwrap()
                .into_iter()
                .filter(|c| c.parent_id.as_deref() == Some(root.as_str()))
                .collect();
            assert_eq!(
                children.len(),
                3,
                "each List(Capability) element should mint its own child row"
            );

            // Every returned element is a live, audited caretaker.
            for i in 0..3 {
                let elem: llm_chat_v1::Client = returned.get(i).unwrap();
                let mut creq = elem.chat_request();
                creq.get().init_req().set_model("");
                let cresp = creq.send().promise.await.unwrap();
                assert_eq!(
                    cresp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                    "fake-llm-reply"
                );
            }

            // Transitive sever of the parent revokes every element.
            broker.sever(&root, "test").unwrap();
            let mut creq = returned.get(0).unwrap().chat_request();
            creq.get().init_req().set_model("");
            assert!(
                creq.send().promise.await.is_err(),
                "severing the parent must revoke each cap-list element"
            );
        });
    }

    // A cap that crosses the same caretaker more than once is deduped by
    // identity: one child broker row, not one per crossing.
    #[test]
    fn same_cap_crossing_twice_is_deduped() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let echo_client: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_client.into_client_hook(),
            ));

            // ONE raw llm cap, passed through passthru twice.
            let llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);

            let mut r1 = echo.passthru_request();
            r1.get().set_llm(llm.clone());
            let resp1 = r1.send().promise.await.unwrap();
            let ret1: llm_chat_v1::Client = resp1.get().unwrap().get_llm().unwrap();

            let mut r2 = echo.passthru_request();
            r2.get().set_llm(llm.clone());
            let resp2 = r2.send().promise.await.unwrap();
            let ret2: llm_chat_v1::Client = resp2.get().unwrap().get_llm().unwrap();

            // Dedup: the same raw cap crossing twice mints exactly ONE
            // child row under root, not one per crossing.
            let children: Vec<_> = broker
                .list_capabilities()
                .unwrap()
                .into_iter()
                .filter(|c| c.parent_id.as_deref() == Some(root.as_str()))
                .collect();
            assert_eq!(
                children.len(),
                1,
                "the same cap crossing twice should dedup to one child row"
            );

            // Both returned references still work, auditing under that one
            // child (so both crossings resolved to the same caretaker).
            for ret in [ret1, ret2] {
                let mut creq = ret.chat_request();
                creq.get().init_req().set_model("");
                let cresp = creq.send().promise.await.unwrap();
                assert_eq!(
                    cresp.get().unwrap().get_resp().unwrap().get_text().unwrap().to_str().unwrap(),
                    "fake-llm-reply"
                );
            }
            assert!(
                audit_count(&broker, &children[0].id, "llm.chat.v1") >= 2,
                "both calls should audit under the single deduped child"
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
                Rc::new(SessionPool::new(std::env::temp_dir())),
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
                wrap_cache: RefCell::new(HashMap::new()),
                delegation_cache: RefCell::new(HashMap::new()),
                eager_restore_key: Rc::new(RefCell::new(None)),
                durable: RefCell::new(None),
                upstream_vat: "llm-grain".into(),
                caller_vat: "alice".into(),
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

    #[test]
    fn direct_caretaker_forget_deletes_the_token() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let provider = LazyProvider::direct(
                "llm-grain",
                "llm.chat.v1",
                Rc::new(NoopStarter),
                Rc::new(SessionPool::new(std::env::temp_dir())),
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
                wrap_cache: RefCell::new(HashMap::new()),
                delegation_cache: RefCell::new(HashMap::new()),
                eager_restore_key: Rc::new(RefCell::new(None)),
                durable: RefCell::new(None),
                upstream_vat: "llm-grain".into(),
                caller_vat: "alice".into(),
            }
            .into_client_hook();
            let cap: persistent::Client = FromClientHook::new(hook);
            // save() mints a token...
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
            let token_str = std::str::from_utf8(&token).unwrap().to_string();
            assert!(
                broker.restore_sturdy_ref(&token_str, "alice").unwrap().is_some(),
                "token should be restorable before forget"
            );
            // save() also registered the holder<->token link (immediate policy
            // for a direct caretaker).
            let saved = broker.list_saved_caps("alice").unwrap();
            assert_eq!(saved.len(), 1, "save() should register a saved_cap");
            assert_eq!(saved[0].token, token_str);
            assert_eq!(saved[0].policy_kind, "immediate");
            // ...and forget() deletes both the sturdy_ref and the saved_cap.
            let mut req = cap.forget_request();
            req.get().set_token(&token);
            req.send().promise.await.unwrap();
            assert!(
                broker.restore_sturdy_ref(&token_str, "alice").unwrap().is_none(),
                "token should be gone after forget"
            );
            assert!(
                broker.list_saved_caps("alice").unwrap().is_empty(),
                "forget() should drop the saved_cap too"
            );
        });
    }

    #[test]
    fn captured_save_forwards_to_provider_and_records_policy() {
        use darude_wire::persistent_capnp::wakeup_policy;

        // A provider whose persistable cap (llm.chat.v1 extends Persistent)
        // returns its sub-object's RECREATE KEY (objectId) + a debounce(5m)
        // wakeup policy from save(). It mints NO token — the platform does.
        struct PolicySink;
        impl llm_chat_v1::Server for PolicySink {}
        impl persistent::Server for PolicySink {
            fn save(
                &mut self,
                _params: persistent::SaveParams,
                mut results: persistent::SaveResults,
            ) -> Promise<(), Error> {
                let mut r = results.get();
                r.set_token(b"obj-key"); // the recreate key, NOT a SturdyRef
                let mut pol = r.init_policy();
                pol.set_kind(wakeup_policy::Kind::Debounce);
                pol.set_interval_ms(300_000);
                Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            use base64::Engine;
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let cap_id = root_cap(&broker);
            let sink: llm_chat_v1::Client = capnp_rpc::new_client(PolicySink);
            // A CAPTURED caretaker over the received cap (the holder is "alice").
            let hook = caretaker_over(&broker, &cap_id, "llm.chat.v1", sink.into_client_hook());
            let cap: persistent::Client = FromClientHook::new(hook);

            // save() forwards to the provider for its objectId, then the
            // PLATFORM mints the real token (not the provider's recreate key).
            let resp = cap.save_request().send().promise.await.unwrap();
            let r = resp.get().unwrap();
            let token = std::str::from_utf8(r.get_token().unwrap()).unwrap().to_string();
            assert_ne!(token, "obj-key", "platform mints a real token, not the recreate key");
            let pol = r.get_policy().unwrap();
            assert!(matches!(pol.get_kind().unwrap(), wakeup_policy::Kind::Debounce));
            assert_eq!(pol.get_interval_ms(), 300_000);

            // The holder<->token saved_cap is recorded with that policy...
            let saved = broker.list_saved_caps("alice").unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].token, token);
            assert_eq!(saved[0].policy_kind, "debounce");
            assert_eq!(saved[0].policy_interval_ms, Some(300_000));

            // ...and the minted SturdyRef binds (provider, interface, objectId)
            // and is restorable — proving the platform minted it (no Saver).
            let row = broker.restore_sturdy_ref_privileged(&token).unwrap().unwrap();
            assert_eq!(row.interface, "llm.chat.v1");
            assert_eq!(row.provider_id, "grain");
            let obj_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"obj-key");
            assert_eq!(row.object_id.as_deref(), Some(obj_b64.as_str()));
            // Parented to the membrane cap row of the offer -> sever kills it.
            assert_eq!(row.parent_cap_id.as_deref(), Some(cap_id.as_str()));
        });
    }

    // Params-direction captured save: a caller passes ITS OWN persistable
    // cap into a forwarded call (the watch/notify shape — a Sink handing
    // its Trigger to a Source); when the PROVIDER saves it, the platform
    // must record the CALLER as the cap's host (the sturdy ref's provider,
    // dialed on restore) and the PROVIDER as its holder (the saved_caps
    // key, re-vended at the provider's handshake). Getting either backwards
    // points restore at a grain that can't rebuild the object and re-vends
    // to a grain that never fires it.
    #[test]
    fn params_direction_captured_save_swaps_host_and_holder() {
        register_cap_echo();
        use darude_wire::persistent_capnp::wakeup_policy;

        // The caller-hosted persistable cap (llm.chat.v1 extends Persistent).
        struct CallerHosted;
        impl llm_chat_v1::Server for CallerHosted {}
        impl persistent::Server for CallerHosted {
            fn save(
                &mut self,
                _params: persistent::SaveParams,
                mut results: persistent::SaveResults,
            ) -> Promise<(), Error> {
                let mut r = results.get();
                r.set_token(b"memo-1");
                r.init_policy().set_kind(wakeup_policy::Kind::Immediate);
                Promise::ok(())
            }
        }

        // A provider that saves the cap it RECEIVES (a Source's register())
        // and returns the token as its text result.
        struct SavingEcho;
        impl persistent::Server for SavingEcho {}
        impl cap_echo::Server for SavingEcho {
            fn echo(
                &mut self,
                params: cap_echo::EchoParams,
                mut results: cap_echo::EchoResults,
            ) -> Promise<(), Error> {
                let llm: llm_chat_v1::Client =
                    capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_llm());
                Promise::from_future(async move {
                    let p: persistent::Client = FromClientHook::new(llm.client.hook);
                    let resp = p.save_request().send().promise.await?;
                    let token = std::str::from_utf8(resp.get()?.get_token()?)
                        .map_err(|e| Error::failed(format!("token not utf8: {e}")))?
                        .to_string();
                    results.get().set_text(&token);
                    Ok(())
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker); // subject "alice", provider "grain"
            let echo_client: cap_echo::Client = capnp_rpc::new_client(SavingEcho);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_client.into_client_hook(),
            ));

            let llm: llm_chat_v1::Client = capnp_rpc::new_client(CallerHosted);
            let mut req = echo.echo_request();
            {
                let mut p = req.get();
                p.set_prompt("register");
                p.set_llm(llm);
            }
            let resp = req.send().promise.await.unwrap();
            let token = resp.get().unwrap().get_text().unwrap().to_str().unwrap().to_string();

            // Host = the CALLER ("alice"): restore dials the caller's grain.
            let row = broker.restore_sturdy_ref_privileged(&token).unwrap().unwrap();
            assert_eq!(row.provider_id, "alice", "sturdy ref must point at the cap's host");
            // Holder = the PROVIDER ("grain"): its handshake re-vends the cap.
            let saved = broker.list_saved_caps("grain").unwrap();
            assert_eq!(saved.len(), 1, "saved_cap must be keyed by the receiving grain");
            assert_eq!(saved[0].token, token);
            assert!(
                broker.list_saved_caps("alice").unwrap().is_empty(),
                "the caller does not hold its own cap"
            );
        });
    }

    // The NESTED crossing (the self_notify shape, which shipped broken
    // first): the caller passes a minting cap in params (crossing 1,
    // params direction), the provider calls it and gets back a cap the
    // CALLER hosts (crossing 2, results direction on the params-captured
    // child), then saves that. The sturdy ref must point at the original
    // caller's vat — the parent's provider_id would send restore to a
    // grain that never hosted the object.
    #[test]
    fn nested_result_of_params_cap_saves_against_the_original_caller() {
        use darude_wire::persistent_capnp::wakeup_policy;
        use darude_wire::self_notify_v1_capnp::self_notify;
        use darude_wire::trigger_v1_capnp::trigger;

        // Caller-hosted callback: persistable Trigger (save -> memo key).
        struct CallerTrigger;
        impl trigger::Server for CallerTrigger {}
        impl persistent::Server for CallerTrigger {
            fn save(
                &mut self,
                _params: persistent::SaveParams,
                mut results: persistent::SaveResults,
            ) -> Promise<(), Error> {
                let mut r = results.get();
                r.set_token(b"memo-1");
                r.init_policy().set_kind(wakeup_policy::Kind::Immediate);
                Promise::ok(())
            }
        }
        // Caller-hosted minting tool: notifyMe returns the callback.
        struct TestNotify;
        impl self_notify::Server for TestNotify {
            fn notify_me(
                &mut self,
                _params: self_notify::NotifyMeParams,
                mut results: self_notify::NotifyMeResults,
            ) -> Promise<(), Error> {
                let t: trigger::Client = capnp_rpc::new_client(CallerTrigger);
                results.get().set_callback(t);
                Promise::ok(())
            }
        }
        // Provider: pulls tools[0] (the minting tool), calls notifyMe,
        // saves the returned callback, returns the token as resp.text —
        // the agent loop's exact shape.
        struct NotifySaver;
        impl persistent::Server for NotifySaver {}
        impl llm_chat_v1::Server for NotifySaver {
            fn agent(
                &mut self,
                params: llm_chat_v1::AgentParams,
                mut results: llm_chat_v1::AgentResults,
            ) -> Promise<(), Error> {
                let sn: self_notify::Client = capnp_rpc::pry!((|| {
                    params.get()?.get_req()?.get_tools()?.get(0).get_cap()
                        .get_as_capability::<self_notify::Client>()
                })());
                Promise::from_future(async move {
                    let resp = sn.notify_me_request().send().promise.await?;
                    let cb: trigger::Client = resp.get()?.get_callback()?;
                    let p: persistent::Client = FromClientHook::new(cb.client.hook);
                    let saved = p.save_request().send().promise.await?;
                    let token = std::str::from_utf8(saved.get()?.get_token()?)
                        .map_err(|e| Error::failed(format!("token not utf8: {e}")))?
                        .to_string();
                    results.get().init_resp().set_text(&token);
                    Ok(())
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker); // subject "alice", provider "grain"
            let provider_client: llm_chat_v1::Client = capnp_rpc::new_client(NotifySaver);
            let agent: llm_chat_v1::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "llm.chat.v1",
                provider_client.into_client_hook(),
            ));

            let raw_tool: self_notify::Client = capnp_rpc::new_client(TestNotify);
            let (sn_id, sn_schema) =
                darude_wire::compiled_schema_for_interface("self_notify.v1").unwrap();
            let mut req = agent.agent_request();
            {
                let mut tools = req.get().init_req().init_tools(1);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(sn_id);
                oc.set_schema(sn_schema);
                oc.reborrow().init_cap().set_as_capability(raw_tool.into_client_hook());
            }
            let resp = req.send().promise.await.expect("nested agent() must succeed");
            let token = resp
                .get().unwrap().get_resp().unwrap().get_text().unwrap()
                .to_str().unwrap().to_string();

            // Host = the ORIGINAL CALLER ("alice"), two crossings deep.
            let row = broker.restore_sturdy_ref_privileged(&token).unwrap().unwrap();
            assert_eq!(row.provider_id, "alice",
                "restore must dial the vat that hosts the callback");
            // Holder = the provider's vat (it received + saved the cap).
            let saved = broker.list_saved_caps("grain").unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].token, token);
        });
    }

    // The durable flip: after a captured save(), a trigger() fire on the
    // SAME caretaker routes through the saved-cap wakeup policy (here
    // debounce -> a deferred drain) instead of the captured live hook — so
    // a fire that lands after the recipient hibernates or its user session
    // is idle-evicted still delivers via restore. Before save() the fire is
    // live; after save() the live hook must NOT see it.
    #[test]
    fn captured_save_flips_trigger_fires_to_durable_routing() {
        use darude_wire::persistent_capnp::wakeup_policy;
        use darude_wire::trigger_v1_capnp::trigger;

        struct SavableTrigger {
            fired: Rc<RefCell<usize>>,
        }
        impl persistent::Server for SavableTrigger {
            fn save(
                &mut self,
                _params: persistent::SaveParams,
                mut results: persistent::SaveResults,
            ) -> Promise<(), Error> {
                let mut r = results.get();
                r.set_token(b"done-1"); // recreate key, NOT a SturdyRef
                let mut pol = r.init_policy();
                pol.set_kind(wakeup_policy::Kind::Debounce);
                pol.set_interval_ms(60_000);
                Promise::ok(())
            }
        }
        impl trigger::Server for SavableTrigger {
            fn trigger(
                &mut self,
                _params: trigger::TriggerParams,
                _results: trigger::TriggerResults,
            ) -> Promise<(), Error> {
                *self.fired.borrow_mut() += 1;
                Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let cap_id = root_cap(&broker);
            let fired = Rc::new(RefCell::new(0usize));
            let trig: trigger::Client =
                capnp_rpc::new_client(SavableTrigger { fired: fired.clone() });
            let hook = caretaker_over(&broker, &cap_id, "trigger.v1", trig.into_client_hook());

            // Fire BEFORE save: routes live through the captured hook.
            let tcap: trigger::Client = FromClientHook::new(hook.add_ref());
            let mut req = tcap.trigger_request();
            req.get().init_payloads(1).get(0).set_text("live");
            req.send().promise.await.unwrap();
            assert_eq!(*fired.borrow(), 1, "pre-save fire is live");

            // save(): captured path — platform mints the token AND flips.
            let pcap: persistent::Client = FromClientHook::new(hook.add_ref());
            let resp = pcap.save_request().send().promise.await.unwrap();
            let token = std::str::from_utf8(resp.get().unwrap().get_token().unwrap())
                .unwrap()
                .to_string();

            // Fire AFTER save: must route durably. Debounce -> a deferred
            // drain is scheduled; the live hook must not see the fire.
            let mut req2 = tcap.trigger_request();
            req2.get().init_payloads(1).get(0).set_text("post-save");
            req2.send().promise.await.unwrap();
            assert_eq!(
                *fired.borrow(),
                1,
                "post-save fire must not go through the captured live hook"
            );
            let sched = broker.list_scheduled_triggers_for_owner("alice").unwrap();
            assert_eq!(sched.len(), 1, "debounce fire should schedule one durable drain");
            assert_eq!(sched[0].token, token);

            // save() again on the flipped wrapper: idempotent, same token.
            let resp2 = pcap.save_request().send().promise.await.unwrap();
            let token2 = std::str::from_utf8(resp2.get().unwrap().get_token().unwrap())
                .unwrap()
                .to_string();
            assert_eq!(token2, token, "re-save on a flipped wrapper returns the same token");
        });
    }

    // A raw cap a CALLER passes in (here the llm arg to echo) gets
    // wrapped before reaching the provider, so the provider's calls
    // through it are mediated — audited under a child cap parented to
    // the caretaker's own cap.
    #[test]
    fn inbound_cap_param_is_wrapped() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let root = root_cap(&broker);
            let echo_client: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_client.into_client_hook(),
            ));

            // echo() calls chat() on the passed-in (raw) llm cap.
            let llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let mut req = echo.echo_request();
            {
                let mut p = req.get();
                p.set_prompt("hi");
                p.set_llm(llm);
            }
            let resp = req.send().promise.await.unwrap();
            assert_eq!(
                resp.get().unwrap().get_text().unwrap().to_str().unwrap(),
                "cap-echo[fake-llm-reply]"
            );

            // The inbound llm cap was wrapped: a child row under `root`,
            // and the provider's chat() through it audited under it.
            let child = child_of(&broker, &root)
                .expect("inbound cap should mint a child broker row");
            assert!(
                audit_count(&broker, &child.id, "llm.chat.v1") >= 1,
                "provider's call through the passed-in cap must audit under the child"
            );
        });
    }

    // A cap that is ALREADY a caretaker (a delegated cap) passes through
    // untouched: no new child row, and the call audits under the
    // pre-existing caretaker — never double-wrapped.
    #[test]
    fn already_wrapped_inbound_cap_is_not_double_wrapped() {
        register_cap_echo();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());

            // A pre-wrapped (delegated) llm caretaker.
            let llm_cap_id = broker
                .grant_capability(&GrantParams {
                    subject_id: "alice".into(),
                    object_id: "llm-grain".into(),
                    rights: vec![],
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let raw_llm: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
            let delegated: llm_chat_v1::Client = FromClientHook::new(caretaker_over(
                &broker,
                &llm_cap_id,
                "llm.chat.v1",
                raw_llm.into_client_hook(),
            ));

            // Hand the delegated cap to echo, behind its own caretaker.
            let root = root_cap(&broker);
            let echo_client: cap_echo::Client = capnp_rpc::new_client(Echo);
            let echo: cap_echo::Client = FromClientHook::new(caretaker_over(
                &broker,
                &root,
                "cap_echo.v1",
                echo_client.into_client_hook(),
            ));
            let mut req = echo.echo_request();
            {
                let mut p = req.get();
                p.set_prompt("hi");
                p.set_llm(delegated);
            }
            req.send().promise.await.unwrap();

            // No new child under `root`: the delegated cap was recognized
            // and passed through, not re-wrapped.
            assert!(
                child_of(&broker, &root).is_none(),
                "an already-wrapped inbound cap must not mint a new child row"
            );
            // The provider's call went through the EXISTING caretaker.
            assert!(
                audit_count(&broker, &llm_cap_id, "llm.chat.v1") >= 1,
                "call should audit under the pre-existing caretaker"
            );
        });
    }
}
