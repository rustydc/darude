// Re-exports of the generated capnp modules. Downstream crates use
// `darude_wire::bootstrap_capnp::bootstrap_api::Client` etc.

// capnpc-generated code triggers various style lints. We don't own it,
// so silence the lints rather than patch generated output.
#![allow(clippy::all, clippy::pedantic, missing_docs, unused_parens)]

pub mod bootstrap_capnp {
    include!(concat!(env!("OUT_DIR"), "/bootstrap_capnp.rs"));
}
pub mod llm_chat_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/llm_chat_v1_capnp.rs"));
}
pub mod introspectable_capnp {
    include!(concat!(env!("OUT_DIR"), "/introspectable_capnp.rs"));
}
pub mod shelf_capnp {
    include!(concat!(env!("OUT_DIR"), "/shelf_capnp.rs"));
}
pub mod wave_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/wave_v1_capnp.rs"));
}
