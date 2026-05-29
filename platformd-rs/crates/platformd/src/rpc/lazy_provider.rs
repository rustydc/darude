// LazyProvider — lazy resolution of a cross-grain capability.
//
// Caretakers used to bake in the provider's ClientHook at handshake
// time. That doesn't survive provider hibernation/restart: if the
// provider grain shuts down and comes back, every existing caretaker
// holds a dead hook.
//
// A LazyProvider doesn't hold the hook at all. It holds the identity
// (provider_id, interface) plus the registry to look it up and a
// starter to wake the provider if it's not running. Every caretaker
// call goes through .resolve(), so a hibernated provider transparently
// comes back up.
//
// Two flavors:
//   - Direct: a handshake-time cap. `resolve` does ensure_running on
//     the provider grain and looks up (provider_id, interface) in
//     the providers registry.
//   - SubObject: a Phase-3 sub-object cap reconstituted via the
//     owning grain's restorable.v1 callback. `resolve` does the same
//     ensure_running, fetches the grain's restorable cap, and calls
//     `restore(objectId)` to get a fresh sub-object cap. This means
//     every caretaker call costs one extra round-trip to the grain
//     — acceptable for now; future work can cache the
//     reconstituted cap until the grain restarts.
//
// !Send by design — lives on the same LocalSet as everything else
// capnp-rpc.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use capnp::capability::FromClientHook;
use capnp::private::capability::ClientHook;

use super::providers::ProvidersRegistry;
use super::session_pool::{PrincipalKey, SessionPool};

/// How long to wait for a freshly-woken provider to register its
/// interface in the providers registry before we give up and surface
/// a call error.
const PROVIDER_RESOLVE_TIMEOUT: Duration = Duration::from_secs(15);

/// Abstracts "wake a grain if it's not running". The Supervisor
/// implements this in production; tests use a no-op impl that just
/// trusts the provider is already there.
pub trait InstanceStarter {
    fn ensure_running<'a>(
        &'a self,
        instance_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>>;

    /// Mark an in-flight RPC call against `instance_id`. The returned
    /// guard's Drop releases the mark. The hibernation sweep skips
    /// instances with any outstanding marks, so long-running calls
    /// (e.g. agent_stream) hold their provider alive for as long as
    /// the caller is awaiting.
    fn note_call_start(&self, instance_id: &str) -> Box<dyn CallGuard>;
}

/// RAII marker for "this instance has an in-flight call." Caretakers
/// keep one alive across `req.send().promise.await` so the
/// hibernation sweep won't kill the provider mid-call.
pub trait CallGuard {}

/// Public no-op guard for callers that want to satisfy a CallGuard
/// return shape without participating in the busy bookkeeping. Tests
/// use this; production InstanceStarter impls return their own type.
pub struct NoopGuard;
impl CallGuard for NoopGuard {}

/// Test/standalone seam: never tries to start anything, just succeeds.
pub struct NoopStarter;

impl InstanceStarter for NoopStarter {
    fn ensure_running<'a>(
        &'a self,
        _instance_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn note_call_start(&self, _instance_id: &str) -> Box<dyn CallGuard> {
        Box::new(NoopGuard)
    }
}

#[derive(Clone)]
pub struct LazyProvider {
    pub provider_id: String,
    pub interface: String,
    pub providers: ProvidersRegistry,
    pub starter: Rc<dyn InstanceStarter>,
    /// Sub-object marker. None = direct handshake cap (Phase 1/2).
    /// Some(bytes) = Phase-3 sub-object — `resolve` reconstitutes via
    /// the provider's restorable.v1 cap on every call.
    pub object_id: Option<Vec<u8>>,
    /// Optional per-user identity binding. When set, `resolve` casts
    /// the post-lookup hook to Personable.withIdentity(user) and uses
    /// the returned child cap instead of the raw one. Costs one
    /// extra round-trip per call (no caching today — keeps the bind
    /// restart-safe when the source grain hibernates and comes back
    /// with a fresh provider hook). For caps whose interface doesn't
    /// extend Personable the call returns "unimplemented" and we
    /// silently fall back to the raw hook.
    ///
    /// Superseded by `session` once a grain is migrated to serve
    /// SessionBootstrap — `session.is_some()` short-circuits the
    /// Personable path entirely.
    pub bind_as_user: Option<String>,
    /// Per-session resolution. When set, every call routes through
    /// `SessionPool::get_or_open(provider_id, principal, rights)`
    /// and the interface is fished out of the session's provides
    /// map. Replaces both `bind_as_user` and the raw providers
    /// registry lookup for grains that have been migrated to
    /// SessionBootstrap.
    pub session: Option<SessionBinding>,
}

/// What `resolve` needs to talk to the session pool: the pool
/// itself plus the (principal, rights) tuple to scope the session.
#[derive(Clone)]
pub struct SessionBinding {
    pub pool: Rc<SessionPool>,
    pub principal: PrincipalKey,
    pub rights: Vec<String>,
}

impl LazyProvider {
    pub fn direct(
        provider_id: impl Into<String>,
        interface: impl Into<String>,
        providers: ProvidersRegistry,
        starter: Rc<dyn InstanceStarter>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            interface: interface.into(),
            providers,
            starter,
            object_id: None,
            bind_as_user: None,
            session: None,
        }
    }

    pub fn sub_object(
        provider_id: impl Into<String>,
        interface: impl Into<String>,
        object_id: Vec<u8>,
        providers: ProvidersRegistry,
        starter: Rc<dyn InstanceStarter>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            interface: interface.into(),
            providers,
            starter,
            object_id: Some(object_id),
            bind_as_user: None,
            session: None,
        }
    }

    /// Builder: route every resolve through SessionPool keyed by
    /// `(provider_id, principal, rights)`. Takes precedence over
    /// `bind_as_user` and the legacy ProvidersRegistry lookup.
    pub fn with_session(
        mut self,
        pool: Rc<SessionPool>,
        principal: PrincipalKey,
        rights: Vec<String>,
    ) -> Self {
        self.session = Some(SessionBinding { pool, principal, rights });
        self
    }

    /// Backwards-compat constructor used by call sites that haven't
    /// been updated to pick a flavor explicitly. Defaults to direct.
    pub fn new(
        provider_id: impl Into<String>,
        interface: impl Into<String>,
        providers: ProvidersRegistry,
        starter: Rc<dyn InstanceStarter>,
    ) -> Self {
        Self::direct(provider_id, interface, providers, starter)
    }

    /// Builder: bind every call routed through this LazyProvider to
    /// `user` via Personable.withIdentity. The offer flow sets this
    /// from the offerer's username so a powerbox-offered cap acts
    /// as the offerer on the backend.
    pub fn bind_as(mut self, user: impl Into<String>) -> Self {
        self.bind_as_user = Some(user.into());
        self
    }

    /// Ensure the provider grain is running, then resolve the cap.
    /// For direct refs, look up (provider, interface) in the
    /// providers registry. For sub-object refs, fetch the provider's
    /// restorable.v1 cap and call `restore(objectId)` to get a fresh
    /// sub-cap. If `bind_as_user` is set, the resolved hook is then
    /// passed through Personable.withIdentity(user) so the call is
    /// attributed to that user on the backend. Returns a fresh
    /// ClientHook plus an in-flight guard; callers MUST hold the
    /// guard until the upstream call settles or the provider may
    /// hibernate mid-call.
    pub async fn resolve(&self) -> Result<(Box<dyn ClientHook>, Box<dyn CallGuard>)> {
        // Session-bound caretakers take a fast path: no providers
        // registry lookup, no Personable shim — the grain returns
        // the right cap already scoped to (principal, rights) on
        // the session handshake.
        if let Some(binding) = &self.session {
            return self
                .resolve_session(&binding.pool, &binding.principal, &binding.rights)
                .await;
        }
        self.starter.ensure_running(&self.provider_id).await?;
        let guard = self.starter.note_call_start(&self.provider_id);
        let hook = match &self.object_id {
            None => self
                .providers
                .resolve(&self.provider_id, &self.interface, PROVIDER_RESOLVE_TIMEOUT)
                .await
                .ok_or_else(|| {
                    anyhow!(
                        "provider {} did not register {} within {}s after wake",
                        self.provider_id,
                        self.interface,
                        PROVIDER_RESOLVE_TIMEOUT.as_secs(),
                    )
                })?,
            Some(obj) => self.resolve_sub_object(obj).await?,
        };
        let hook = match &self.bind_as_user {
            Some(user) => bind_personable(hook, user).await,
            None => hook,
        };
        Ok((hook, guard))
    }

    /// Session-based resolution: opens (or reuses) a SessionPool
    /// connection scoped to `(grain, principal, rights)`, then
    /// fishes the desired interface out of the session's provides
    /// map. Use this for caretakers that were minted with a known
    /// principal (powerbox offers, user shares). Legacy callers
    /// keep using `resolve()` which goes through ProvidersRegistry
    /// directly.
    pub async fn resolve_session(
        &self,
        pool: &super::session_pool::SessionPool,
        principal: &super::session_pool::PrincipalKey,
        rights: &[String],
    ) -> Result<(Box<dyn ClientHook>, Box<dyn CallGuard>)> {
        self.starter.ensure_running(&self.provider_id).await?;
        let guard = self.starter.note_call_start(&self.provider_id);
        let entry = pool
            .get_or_open(&self.provider_id, principal, rights, &self.starter)
            .await?;
        let hook = entry.get(&self.interface).ok_or_else(|| {
            anyhow!(
                "session for grain {} as `{}` didn't provide `{}`; available: {:?}",
                self.provider_id,
                principal.username,
                self.interface,
                entry.interface_names().collect::<Vec<_>>(),
            )
        })?;
        Ok((hook, guard))
    }

    async fn resolve_sub_object(&self, object_id: &[u8]) -> Result<Box<dyn ClientHook>> {
        use darude_wire::restorable_capnp::restorable;
        let restorable_hook = self
            .providers
            .resolve(&self.provider_id, "restorable.v1", PROVIDER_RESOLVE_TIMEOUT)
            .await
            .ok_or_else(|| {
                anyhow!(
                    "provider {} did not register restorable.v1 after wake — \
                     sub-object SturdyRef can't be restored",
                    self.provider_id,
                )
            })?;
        let restorable: restorable::Client = FromClientHook::new(restorable_hook);
        let mut req = restorable.restore_request();
        req.get().set_object_id(object_id);
        let resp = req
            .send()
            .promise
            .await
            .map_err(|e| anyhow!("grain restorable.restore failed: {e}"))?;
        // Use a typed Client (any will do — the hook carries the
        // dispatch) to extract the cap from the AnyPointer. We hand
        // the underlying ClientHook back; the caller wraps it in
        // whatever typed Client they expect.
        let cap: restorable::Client = resp.get()?.get_cap().get_as_capability()?;
        Ok(cap.into_client_hook())
    }
}

/// Optionally bind `hook` to a user via Personable.withIdentity.
/// Caps whose interface doesn't extend Personable return
/// "unimplemented" — we treat that as "not personable" and return
/// the original hook. Network / target failures also fall back to
/// the raw hook with a warning, so a flaky bind doesn't translate
/// into a hard call failure for the caller.
async fn bind_personable(hook: Box<dyn ClientHook>, user: &str) -> Box<dyn ClientHook> {
    use darude_wire::personable_capnp::personable;
    let personable: personable::Client = FromClientHook::new(hook.add_ref());
    let mut req = personable.with_identity_request();
    req.get().set_user_id(user);
    match req.send().promise.await {
        Ok(resp) => {
            // withIdentity returns `cap :Capability` — get_cap() yields
            // an untyped reader, then get_as_capability casts to a
            // Client whose hook we can use. We carry it through any
            // typed Client (bootstrap_api here is convenient — every
            // grain provides it and the cast is hook-level, so the
            // static type doesn't matter).
            let result = resp.get().and_then(|r| {
                r.get_cap()
                    .get_as_capability::<darude_wire::bootstrap_capnp::bootstrap_api::Client>()
            });
            match result {
                Ok(bound) => bound.into_client_hook(),
                Err(e) => {
                    tracing::warn!("bind_personable: bad response: {e}");
                    hook
                }
            }
        }
        Err(e) => {
            // Interfaces that don't extend Personable surface here
            // as "method not implemented"; logged at trace because
            // it's the expected non-personable case.
            tracing::trace!("bind_personable: skipping (not personable / failed): {e}");
            hook
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Counts ensure_running calls + lets the test drive when the
    /// "provider registers" so we can assert ordering.
    struct CountingStarter {
        calls: RefCell<usize>,
        on_call: Box<dyn Fn() -> Result<()>>,
    }

    impl InstanceStarter for CountingStarter {
        fn ensure_running<'a>(
            &'a self,
            _instance_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            *self.calls.borrow_mut() += 1;
            let r = (self.on_call)();
            Box::pin(async move { r })
        }
        fn note_call_start(&self, _instance_id: &str) -> Box<dyn CallGuard> {
            Box::new(NoopGuard)
        }
    }

    /// LazyProvider asks the starter first, then resolves through the
    /// providers registry. If the starter only registers the cap
    /// AFTER ensure_running, resolve still succeeds — proving the
    /// "lazy start + wait for handshake" sequence works.
    #[test]
    fn resolve_calls_starter_then_waits_for_registry() {
        use capnp_rpc::new_client;
        use darude_wire::llm_chat_v1_capnp::llm_chat_v1;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let providers = ProvidersRegistry::new();
            let providers_for_starter = providers.clone();

            struct Stub;
            impl llm_chat_v1::Server for Stub {}
            impl darude_wire::persistent_capnp::persistent::Server for Stub {}
            let starter = Rc::new(CountingStarter {
                calls: RefCell::new(0),
                on_call: Box::new(move || {
                    let stub: llm_chat_v1::Client = new_client(Stub);
                    providers_for_starter.register(
                        "prov",
                        "llm.chat.v1",
                        stub.into_client_hook(),
                    );
                    Ok(())
                }),
            });
            let counted = starter.clone();

            let lp = LazyProvider::direct(
                "prov",
                "llm.chat.v1",
                providers.clone(),
                starter as Rc<dyn InstanceStarter>,
            );
            let (hook, _guard) = lp.resolve().await.expect("resolve");
            assert_eq!(*counted.calls.borrow(), 1);
            let _client: llm_chat_v1::Client = FromClientHook::new(hook);
        });
    }

    /// Skipped by default to keep `cargo test` fast.
    #[test]
    #[ignore = "intentionally waits for PROVIDER_RESOLVE_TIMEOUT"]
    fn resolve_times_out_when_provider_never_registers() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let providers = ProvidersRegistry::new();
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            let lp = LazyProvider::direct("prov", "llm.chat.v1", providers, starter);
            let err = match lp.resolve().await {
                Ok(_) => panic!("expected timeout, got Ok"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("did not register"),
                "expected timeout error, got: {err}"
            );
        });
    }
}
