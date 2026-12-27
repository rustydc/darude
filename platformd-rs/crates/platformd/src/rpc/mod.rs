// capnp-rpc bridge — platformd's side of every grain-to-grain link.
//
// platformd binds a per-grain UDS at <run_dir>/platform.sock; the
// grain dials it and REGISTERS a Grain cap when its init is done
// (docs/grain-abi-v2.md — registration is readiness). Sessions are
// objects: initSession per (principal, rights) tuple over the
// registered connection, interfaces pulled with Session.get.
//
// capnp-rpc-rust runs on tokio's LocalSet because Client / RpcSystem
// are !Send. HTTP (axum) is fine alongside — its handlers are Send,
// so they run on the same current-thread tokio runtime.

pub mod console;
pub mod delegate;
pub mod discovery;
pub mod generic_caretaker;
pub mod grain_v2;
pub mod lazy_provider;
pub mod notify;
pub mod offer;
pub mod powerbox;
pub mod principal;
pub mod publish;
pub mod schedule;
pub mod self_cap;
pub mod session_pool;
pub mod shelf;
pub mod spawner;
pub mod triggers;
pub mod volume;
pub mod volume_watch;

/// Platform-synthesized interfaces: served by platformd itself, never
/// by a grain. Their grant rows encode scopes (spawn allowlists), not
/// shareable rights; they are granted by the platform at launch, never
/// bound by a caller, and never delegated through a SpawnGrant (the
/// child's manifest gets its own, scoped by the platform). One list —
/// the supervisor's rights-coverage exemption, the launch handler's
/// unbound-requires exemption, and the spawner's delegation refusal
/// all key off it. The shell's launch dialog keeps a copy (main.js
/// `PLATFORM_SYNTH`), held in step by a platformd-http test.
pub const PLATFORM_SYNTH: &[&str] = &[
    "spawn.v1",
    "schedule.v1",
    "saver.v1",
    "delegate.v1",
    "self.v1",
    "deliver.v1",
    "shelf.v1",
    "factory.v1",
    "powerbox_request.v1",
    "publish.v1",
    "user-notify.v1",
];

pub fn is_platform_synth(interface: &str) -> bool {
    PLATFORM_SYNTH.contains(&interface)
}

/// Interface IDENTITY: the capnp type id is the authoritative key;
/// dotted names are display aliases (yaml ergonomics). Two declarations
/// name the same interface when their registered ids match — so an
/// alias (two names registered for one schema) wires, and two distinct
/// interfaces can never false-match however their names read. Names
/// with no registered schema fall back to verbatim string equality, so
/// unregistered/foreign interfaces still wire by name. Use this
/// wherever two interface DECLARATIONS are compared (slot matching,
/// binding validation) — transport/registry lookups keyed by name are
/// unchanged.
pub fn same_interface(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (darude_wire::schema_for_interface(a), darude_wire::schema_for_interface(b)) {
        (Some((ia, _)), Some((ib, _))) => ia == ib,
        _ => false,
    }
}

#[allow(unused_imports)]
pub use generic_caretaker::mint_caretaker;
#[allow(unused_imports)]
pub use lazy_provider::{
    CallGuard, InstanceStarter, LazyProvider, NoopGuard, NoopStarter, SessionBinding,
};
#[allow(unused_imports)]
pub use offer::{offer_cap, OfferParams};
#[allow(unused_imports)]
pub use session_pool::{PrincipalKey, SessionPool};

/// In-process fake v2 grain for unit tests (graveyard stage 3: the
/// old harness served a real v1 session.sock; the v2 pool holds
/// HOOKS, so tests register a local grain::Server directly — no
/// sockets, and the same object-session semantics production uses).
#[cfg(test)]
pub(crate) mod test_grain {
    use capnp::capability::Promise;
    use capnp::private::capability::ClientHook;
    use capnp_rpc::pry;
    use darude_wire::grain_v2_capnp::{grain, session};
    use std::collections::HashMap;
    use std::rc::Rc;

    /// What one initSession looked like, handed to the session fn.
    pub struct TestSessionArgs {
        pub username: String,
        pub rights: Vec<String>,
        pub is_platform: bool,
    }

    /// Builds the provides map for one session — the fake factory.
    pub type TestSessionFn = Rc<dyn Fn(TestSessionArgs) -> HashMap<String, Box<dyn ClientHook>>>;

    struct TestGrain {
        f: TestSessionFn,
    }

    impl grain::Server for TestGrain {
        fn init_session(
            &mut self,
            params: grain::InitSessionParams,
            mut results: grain::InitSessionResults,
        ) -> Promise<(), capnp::Error> {
            let p = pry!(params.get());
            let pr = pry!(p.get_principal());
            let username = pry!(pry!(pr.get_username()).to_str()).to_string();
            let mut rights = Vec::new();
            for r in pry!(p.get_rights()).iter() {
                rights.push(pry!(pry!(r).to_str()).to_string());
            }
            let provides =
                (self.f)(TestSessionArgs { username, rights, is_platform: p.get_is_platform() });
            let client: session::Client = capnp_rpc::new_client(TestSession { provides });
            results.get().set_session(client);
            Promise::ok(())
        }
    }

    struct TestSession {
        provides: HashMap<String, Box<dyn ClientHook>>,
    }

    impl session::Server for TestSession {
        fn get(
            &mut self,
            params: session::GetParams,
            mut results: session::GetResults,
        ) -> Promise<(), capnp::Error> {
            let name = pry!(pry!(pry!(params.get()).get_interface()).to_str()).to_string();
            let mut r = results.get();
            match self.provides.get(&name) {
                Some(hook) => {
                    r.set_found(true);
                    r.get_cap().set_as_capability(hook.add_ref());
                }
                None => r.set_found(false),
            }
            Promise::ok(())
        }
    }

    /// Register the fake grain into the pool under `grain_id`.
    pub fn register(pool: &super::session_pool::SessionPool, grain_id: &str, f: TestSessionFn) {
        use capnp::capability::FromClientHook;
        let client: grain::Client = capnp_rpc::new_client(TestGrain { f });
        pool.v2_register(grain_id, client.into_client_hook());
    }
}
