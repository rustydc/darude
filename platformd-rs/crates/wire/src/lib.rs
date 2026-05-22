// Re-exports of the generated capnp modules. Downstream crates use
// `darude_wire::bootstrap_capnp::bootstrap_api::Client` etc.
//
// Each schema file additionally exposes its serialized
// `CodeGeneratorRequest` bytes as a `pub const` (e.g.
// WAVE_V1_SCHEMA). Rust apps populating an OpaqueCap grab the matching
// constant for the schema that defines their cap's interface.
// See platformd-rs/schemas/introspectable.capnp for the protocol.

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

/// Raw `CodeGeneratorRequest` bytes for each .capnp file in the
/// workspace, one constant per file. To send a cap as an OpaqueCap,
/// the sender drops the matching constant into `OpaqueCap.schema`
/// (e.g. WAVE_V1_SCHEMA for any cap implementing `wave.v1.WaveV1`).
/// The receiver's SchemaLoader parses it once and dispatches calls
/// dynamically — see platformd-rs/cpp/llm-openai-provider/src/agent.cc.
///
/// Each blob is the file's transitive closure: e.g. wave-v1 imports
/// introspectable, so WAVE_V1_SCHEMA's CodeGeneratorRequest contains
/// both interfaces' nodes — one parse gives the loader everything
/// the receiver needs to dispatch.
pub const BOOTSTRAP_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/bootstrap.schema.bin"));
pub const LLM_CHAT_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/llm-chat-v1.schema.bin"));
pub const INTROSPECTABLE_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/introspectable.schema.bin"));
pub const SHELF_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/shelf.schema.bin"));
pub const WAVE_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wave-v1.schema.bin"));
