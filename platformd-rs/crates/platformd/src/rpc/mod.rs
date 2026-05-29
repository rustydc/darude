// capnp-rpc bridge — platformd's side of every grain-to-grain link.
//
// Each app instance binds its own UDS at <run_dir>/session.sock and
// serves a `SessionBootstrap` server. platformd dials per
// (principal, rights) tuple; the grain returns provides scoped to
// that session and receives requires (caps the platform supplies)
// pre-bound to the same principal.
//
// capnp-rpc-rust runs on tokio's LocalSet because Client / RpcSystem
// are !Send. HTTP (axum) is fine alongside — its handlers are Send,
// so they run on the same current-thread tokio runtime.

pub mod generic_caretaker;
pub mod lazy_provider;
pub mod offer;
pub mod providers;
pub mod session_pool;
pub mod spawner;

#[allow(unused_imports)]
pub use offer::{offer_cap, OfferParams};
#[allow(unused_imports)]
pub use lazy_provider::{
    CallGuard, InstanceStarter, LazyProvider, NoopGuard, NoopStarter, SessionBinding,
};
#[allow(unused_imports)]
pub use session_pool::{PrincipalKey, SessionPool};
#[allow(unused_imports)]
pub use providers::ProvidersRegistry;
#[allow(unused_imports)]
pub use generic_caretaker::mint_caretaker;
