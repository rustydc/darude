// Re-exports of the generated capnp modules. Downstream crates use
// `darude_wire::bootstrap_capnp::bootstrap_api::Client` etc.
//
// Each schema file additionally exposes its serialized
// `CodeGeneratorRequest` bytes as a `pub const` (e.g.
// WAVE_V1_SCHEMA). darude-runtime::SchemaCache uses these to ship a
// cap's schema inline with the OpaqueCap struct on first per-
// connection send. See platformd-rs/schemas/introspectable.capnp
// for the protocol.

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
/// workspace, one constant per file. SchemaCache consumers grab the
/// constant matching the schema that defines their cap's interface
/// (e.g. WAVE_V1_SCHEMA for any cap implementing `wave.v1.WaveV1`)
/// and pass it to `pack_send` / use it for parsing the SchemaProto.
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
