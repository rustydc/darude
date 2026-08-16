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

pub mod console;
pub mod delegate;
pub mod discovery;
pub mod generic_caretaker;
pub mod grain_v2;
pub mod lazy_provider;
pub mod offer;
pub mod notify;
pub mod powerbox;
pub mod session_pool;
pub mod schedule;
pub mod principal;
pub mod self_cap;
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
/// all key off it.
pub fn is_platform_synth(interface: &str) -> bool {
    matches!(
        interface,
        "spawn.v1"
            | "schedule.v1"
            | "saver.v1"
            | "delegate.v1"
            | "self.v1"
            | "deliver.v1"
            | "shelf.v1"
            | "factory.v1"
            | "powerbox_request.v1"
            | "user-notify.v1"
    )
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
    match (
        darude_wire::schema_for_interface(a),
        darude_wire::schema_for_interface(b),
    ) {
        (Some((ia, _)), Some((ib, _))) => ia == ib,
        _ => false,
    }
}

#[allow(unused_imports)]
pub use offer::{offer_cap, OfferParams};
#[allow(unused_imports)]
pub use lazy_provider::{
    CallGuard, InstanceStarter, LazyProvider, NoopGuard, NoopStarter, SessionBinding,
};
#[allow(unused_imports)]
pub use session_pool::{PrincipalKey, SessionPool};
#[allow(unused_imports)]
pub use generic_caretaker::mint_caretaker;
