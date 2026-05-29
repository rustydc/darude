// capnp-rpc bridge — the cap.sock side of the platform.
//
// Each app instance gets its own UDS at <run_dir>/cap.sock. When the
// app subprocess connects, platformd serves a single bootstrap object
// (BootstrapApi from schemas/bootstrap.capnp). Apps call handshake()
// exactly once: their provided caps go into the providers registry,
// and the caps they require are returned wrapped in caretakers that
// audit + sever-check every call.
//
// capnp-rpc-rust runs on tokio's LocalSet because Client/RpcSystem are
// !Send. We park each cap-socket listener on a tokio::task::spawn_local
// inside the LocalSet built at main(). HTTP (axum) is fine alongside —
// its handlers are Send, so they run on the same current-thread tokio
// runtime.

pub mod bootstrap;
pub mod generic_caretaker;
pub mod lazy_provider;
pub mod offer;
pub mod providers;
pub mod server;
pub mod session_pool;
pub mod spawner;

#[allow(unused_imports)] // Will be used as the supervisor lands in slice 6.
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
pub use server::serve_cap_socket;
