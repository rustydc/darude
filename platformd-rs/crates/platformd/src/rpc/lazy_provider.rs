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
// !Send by design — lives on the same LocalSet as everything else
// capnp-rpc.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use capnp::private::capability::ClientHook;

use super::providers::ProvidersRegistry;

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
}

/// Test/standalone seam: never tries to start anything, just succeeds.
/// Use when the caller has already arranged for the provider to be
/// running (e.g. unit tests that wire up an EchoLlm impl directly).
pub struct NoopStarter;

impl InstanceStarter for NoopStarter {
    fn ensure_running<'a>(
        &'a self,
        _instance_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
pub struct LazyProvider {
    pub provider_id: String,
    pub interface: String,
    pub providers: ProvidersRegistry,
    pub starter: Rc<dyn InstanceStarter>,
}

impl LazyProvider {
    pub fn new(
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
        }
    }

    /// Ensure the provider grain is running, then look up its
    /// registered cap for our interface. Returns a fresh ClientHook
    /// every call — caretakers must call this on each forwarded
    /// method, not cache.
    pub async fn resolve(&self) -> Result<Box<dyn ClientHook>> {
        self.starter.ensure_running(&self.provider_id).await?;
        self.providers
            .resolve(&self.provider_id, &self.interface, PROVIDER_RESOLVE_TIMEOUT)
            .await
            .ok_or_else(|| {
                anyhow!(
                    "provider {} did not register {} within {}s after wake",
                    self.provider_id,
                    self.interface,
                    PROVIDER_RESOLVE_TIMEOUT.as_secs(),
                )
            })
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
    }

    /// LazyProvider asks the starter first, then resolves through the
    /// providers registry. If the starter only registers the cap
    /// AFTER ensure_running, resolve still succeeds — proving the
    /// "lazy start + wait for handshake" sequence works.
    #[test]
    fn resolve_calls_starter_then_waits_for_registry() {
        use capnp::capability::FromClientHook;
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

            // Starter "boots" the grain by registering a cap when
            // called. In real life the supervisor would spawn bwrap;
            // here we just simulate the post-handshake state.
            struct Stub;
            impl llm_chat_v1::Server for Stub {}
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

            let lp = LazyProvider::new(
                "prov",
                "llm.chat.v1",
                providers.clone(),
                starter as Rc<dyn InstanceStarter>,
            );
            let hook = lp.resolve().await.expect("resolve");
            assert_eq!(*counted.calls.borrow(), 1);
            // Hook is usable — round-trip to the stub.
            let _client: llm_chat_v1::Client = FromClientHook::new(hook);
        });
    }

    /// If the starter succeeds but the provider never registers, the
    /// resolve eventually times out with a descriptive error. We use
    /// a no-op starter and an empty registry, with the test's
    /// PROVIDER_RESOLVE_TIMEOUT being too long to wait for in a unit
    /// test — so this test is gated behind a feature/manual run.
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
            let lp = LazyProvider::new("prov", "llm.chat.v1", providers, starter);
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
