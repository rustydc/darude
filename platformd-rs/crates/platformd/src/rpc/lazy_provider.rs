// LazyProvider — lazy resolution of a cross-grain capability.
//
// Caretakers don't bake in the provider's ClientHook at handshake
// time; that doesn't survive provider hibernation/restart. Instead a
// LazyProvider holds just the identity (provider_id, interface)
// plus a SessionBinding (pool + principal + rights). Every call
// goes through .resolve(), which dials a fresh session against the
// (possibly restarted) grain on the next use and pulls the right
// cap out of its provides.
//
// Two flavors:
//   - Direct: a provided interface on the grain's session
//     handshake. `resolve` opens (or reuses) the session and reads
//     `interface` from its provides map.
//   - SubObject: a sub-object reconstituted via the grain's
//     restorable.v1 cap. `resolve` opens the session, pulls
//     restorable.v1 from provides, and calls `restore(objectId)`
//     to mint a fresh sub-cap. One extra round-trip per call until
//     we add a cache layer keyed by (provider_id, object_id).
//   - Captured: a live hook handed back from a forwarded method
//     (a returned cap the generic caretaker is wrapping so it too
//     crosses the membrane). `resolve` returns the captured hook
//     directly without dialing the session pool. Unlike the other
//     two flavors it does NOT survive provider hibernation — the
//     hook is only valid for the provider session that produced it.
//     A returned cap that needs durability must be `Persistent`
//     (its save() forwards to the provider), the same opt-in story
//     as everywhere else.
//
// !Send by design — lives on the same LocalSet as everything else
// capnp-rpc.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::{anyhow, Result};
use capnp::capability::FromClientHook;
use capnp::private::capability::ClientHook;

use super::session_pool::{PrincipalKey, SessionPool};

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
    pub starter: Rc<dyn InstanceStarter>,
    /// Sub-object marker. None = direct cap on the session's
    /// provides. Some(bytes) = sub-object — `resolve` pulls
    /// restorable.v1 from provides and calls restore(objectId).
    pub object_id: Option<Vec<u8>>,
    /// SessionPool binding. Every LazyProvider routes through a
    /// session: there is no longer a fallback path.
    pub session: SessionBinding,
    /// Captured live hook (a returned cap being wrapped). When Some,
    /// `resolve` hands it back directly and never touches the session
    /// pool. None for the re-resolvable direct/sub_object flavors.
    /// Ephemeral: tied to the provider session that produced it.
    pub captured: Option<Box<dyn ClientHook>>,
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
    /// Direct provided-cap LazyProvider. `resolve` opens a session
    /// to `provider_id` scoped to `(principal, rights)` and pulls
    /// `interface` out of its provides map.
    pub fn direct(
        provider_id: impl Into<String>,
        interface: impl Into<String>,
        starter: Rc<dyn InstanceStarter>,
        pool: Rc<SessionPool>,
        principal: PrincipalKey,
        rights: Vec<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            interface: interface.into(),
            starter,
            object_id: None,
            session: SessionBinding { pool, principal, rights },
            captured: None,
        }
    }

    /// Sub-object LazyProvider. `resolve` opens a session, pulls
    /// restorable.v1 from provides, and calls
    /// `restore(object_id)` to mint a fresh sub-cap on every call.
    pub fn sub_object(
        provider_id: impl Into<String>,
        interface: impl Into<String>,
        object_id: Vec<u8>,
        starter: Rc<dyn InstanceStarter>,
        pool: Rc<SessionPool>,
        principal: PrincipalKey,
        rights: Vec<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            interface: interface.into(),
            starter,
            object_id: Some(object_id),
            session: SessionBinding { pool, principal, rights },
            captured: None,
        }
    }

    /// Derive a "captured" LazyProvider from this one: same provider
    /// identity and session binding, but `resolve` returns the supplied
    /// live `hook` directly. Used by the generic caretaker to wrap a cap
    /// returned from a forwarded method so it crosses the membrane too.
    /// `interface` labels the returned cap's interface for audit.
    pub fn with_captured(&self, interface: impl Into<String>, hook: Box<dyn ClientHook>) -> Self {
        Self {
            provider_id: self.provider_id.clone(),
            interface: interface.into(),
            starter: self.starter.clone(),
            object_id: None,
            session: self.session.clone(),
            captured: Some(hook),
        }
    }

    /// Ensure the provider grain is running, then resolve the cap.
    /// Direct refs pull the interface straight out of the session's
    /// provides. Sub-object refs grab restorable.v1 from the
    /// session and call `restore(objectId)` to mint a fresh
    /// sub-cap. Returns a fresh ClientHook plus an in-flight guard;
    /// callers MUST hold the guard until the upstream call settles
    /// or the provider may hibernate mid-call.
    pub async fn resolve(&self) -> Result<(Box<dyn ClientHook>, Box<dyn CallGuard>)> {
        // Captured flavor: the cap is already live. Hand it back and
        // mark the provider busy so it won't hibernate mid-call. No
        // session dial — there's nothing to re-resolve.
        if let Some(hook) = &self.captured {
            let guard = self.starter.note_call_start(&self.provider_id);
            return Ok((hook.add_ref(), guard));
        }
        // get_or_open already runs ensure_running internally on a
        // cache miss; piggyback on that rather than wake the grain
        // twice. The call guard goes up *after* the session is
        // open, so it stays held across the upstream method call.
        let entry = self
            .session
            .pool
            .get_or_open(
                &self.provider_id,
                &self.session.principal,
                &self.session.rights,
                &self.starter,
            )
            .await?;
        let guard = self.starter.note_call_start(&self.provider_id);
        let hook = match &self.object_id {
            None => entry.get(&self.interface).ok_or_else(|| {
                anyhow!(
                    "session for grain {} as `{}` didn't provide `{}`; available: {:?}",
                    self.provider_id,
                    self.session.principal.username,
                    self.interface,
                    entry.interface_names().collect::<Vec<_>>(),
                )
            })?,
            Some(obj) => self.resolve_sub_object(&entry, obj).await?,
        };
        Ok((hook, guard))
    }

    async fn resolve_sub_object(
        &self,
        entry: &super::session_pool::SessionEntry,
        object_id: &[u8],
    ) -> Result<Box<dyn ClientHook>> {
        use darude_wire::restorable_capnp::restorable;
        let restorable_hook = entry.get("restorable.v1").ok_or_else(|| {
            anyhow!(
                "session for grain {} as `{}` didn't provide restorable.v1 — \
                 sub-object SturdyRef can't be restored",
                self.provider_id,
                self.session.principal.username,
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
        // Carrier type only — we immediately strip to the hook.
        let cap: restorable::Client = resp.get()?.get_cap().get_as_capability()?;
        Ok(cap.into_client_hook())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// Counts ensure_running calls to confirm `resolve` wakes the
    /// provider even on its session-bound path.
    struct CountingStarter {
        calls: RefCell<usize>,
    }

    impl InstanceStarter for CountingStarter {
        fn ensure_running<'a>(
            &'a self,
            _instance_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            *self.calls.borrow_mut() += 1;
            Box::pin(async { Ok(()) })
        }
        fn note_call_start(&self, _instance_id: &str) -> Box<dyn CallGuard> {
            Box::new(NoopGuard)
        }
    }

    /// Direct LazyProvider with no session.sock bound surfaces a
    /// clean error instead of hanging. Proves the resolve flow
    /// reaches the SessionPool dial and bubbles its failure.
    #[test]
    fn resolve_errors_when_session_sock_missing() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let starter = Rc::new(CountingStarter { calls: RefCell::new(0) });
            let counted = starter.clone();
            // SessionPool over a temp dir with no instances/.../session.sock
            // present, so get_or_open's poll loop will time out.
            let pool = Rc::new(SessionPool::new(PathBuf::from(std::env::temp_dir())));
            let lp = LazyProvider::direct(
                "missing-grain",
                "llm.chat.v1",
                starter as Rc<dyn InstanceStarter>,
                pool,
                PrincipalKey::anonymous(),
                Vec::new(),
            );
            let err = match lp.resolve().await {
                Ok(_) => panic!("expected session.sock-missing error, got Ok"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("session.sock"),
                "unexpected error: {err}"
            );
            assert_eq!(*counted.calls.borrow(), 1, "ensure_running fired");
        });
    }
}
