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

pub mod accept_cap_capnp {
    include!(concat!(env!("OUT_DIR"), "/accept_cap_capnp.rs"));
}
pub mod cap_echo_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/cap_echo_v1_capnp.rs"));
}
pub mod change_listener_capnp {
    include!(concat!(env!("OUT_DIR"), "/change_listener_capnp.rs"));
}
pub mod code_exec_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/code_exec_v1_capnp.rs"));
}
pub mod grist_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/grist_v1_capnp.rs"));
}
pub mod llm_chat_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/llm_chat_v1_capnp.rs"));
}
pub mod introspectable_capnp {
    include!(concat!(env!("OUT_DIR"), "/introspectable_capnp.rs"));
}
pub mod memos_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/memos_v1_capnp.rs"));
}
pub mod rustpad_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/rustpad_v1_capnp.rs"));
}
pub mod saver_capnp {
    include!(concat!(env!("OUT_DIR"), "/saver_capnp.rs"));
}
pub mod schedule_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/schedule_v1_capnp.rs"));
}
pub mod shelf_capnp {
    include!(concat!(env!("OUT_DIR"), "/shelf_capnp.rs"));
}
pub mod persistent_capnp {
    include!(concat!(env!("OUT_DIR"), "/persistent_capnp.rs"));
}
pub mod principal_capnp {
    include!(concat!(env!("OUT_DIR"), "/principal_capnp.rs"));
}
pub mod restorable_capnp {
    include!(concat!(env!("OUT_DIR"), "/restorable_capnp.rs"));
}
pub mod session_capnp {
    include!(concat!(env!("OUT_DIR"), "/session_capnp.rs"));
}
pub mod spawn_capnp {
    include!(concat!(env!("OUT_DIR"), "/spawn_capnp.rs"));
}
pub mod taggable_capnp {
    include!(concat!(env!("OUT_DIR"), "/taggable_capnp.rs"));
}
pub mod text_writer_capnp {
    include!(concat!(env!("OUT_DIR"), "/text_writer_capnp.rs"));
}
pub mod trigger_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/trigger_v1_capnp.rs"));
}
pub mod wave_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/wave_v1_capnp.rs"));
}
pub mod web_fetch_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/web_fetch_v1_capnp.rs"));
}
pub mod web_search_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/web_search_v1_capnp.rs"));
}

/// Raw `CodeGeneratorRequest` bytes for each .capnp file in the
/// workspace, one constant per file. To send a cap as an OpaqueCap,
/// the sender drops the matching constant into `OpaqueCap.schema`
/// (e.g. WAVE_V1_SCHEMA for any cap implementing `wave.v1.WaveV1`).
/// The receiver's SchemaLoader parses it once and dispatches calls
/// dynamically — see darude-runtime's `introspect` module and its use
/// in the llm-openai-provider agent loop.
///
/// Each blob is the file's transitive closure: e.g. wave-v1 imports
/// introspectable, so WAVE_V1_SCHEMA's CodeGeneratorRequest contains
/// both interfaces' nodes — one parse gives the loader everything
/// the receiver needs to dispatch.
pub const ACCEPT_CAP_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/accept-cap.schema.bin"));
pub const CAP_ECHO_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/cap-echo-v1.schema.bin"));
pub const CHANGE_LISTENER_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/change-listener.schema.bin"));
pub const CODE_EXEC_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/code-exec-v1.schema.bin"));
pub const GRIST_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/grist-v1.schema.bin"));
pub const LLM_CHAT_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/llm-chat-v1.schema.bin"));
pub const INTROSPECTABLE_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/introspectable.schema.bin"));
pub const MEMOS_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/memos-v1.schema.bin"));
pub const RUSTPAD_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/rustpad-v1.schema.bin"));
pub const SAVER_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/saver.schema.bin"));
pub const SCHEDULE_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/schedule-v1.schema.bin"));
pub const SHELF_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/shelf.schema.bin"));
pub const PERSISTENT_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/persistent.schema.bin"));
pub const RESTORABLE_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/restorable.schema.bin"));
pub const SPAWN_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/spawn.schema.bin"));
pub const TAGGABLE_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/taggable.schema.bin"));
pub const TEXT_WRITER_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/text-writer.schema.bin"));
pub const TRIGGER_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/trigger-v1.schema.bin"));
pub const WAVE_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wave-v1.schema.bin"));
pub const WEB_FETCH_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/web-fetch-v1.schema.bin"));
pub const WEB_SEARCH_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/web-search-v1.schema.bin"));

/// Map a platform-known interface name (the same string used in
/// manifest `requires:` and `provides:`) to its capnp type id and
/// the CGR bytes for the .capnp file that defines it. Powerbox uses
/// this to fill in OpaqueCap.interfaceId + OpaqueCap.schema when
/// vending a cap.
///
/// Returns None for interfaces this platform doesn't know about.
/// Add new entries as new schemas land.
pub fn schema_for_interface(name: &str) -> Option<(u64, &'static [u8])> {
    use capnp::traits::HasTypeId;
    match name {
        "accept_cap.v1" => Some((
            <accept_cap_capnp::accept_cap::Client as HasTypeId>::TYPE_ID,
            ACCEPT_CAP_SCHEMA,
        )),
        "cap_echo.v1" => Some((
            <cap_echo_v1_capnp::cap_echo::Client as HasTypeId>::TYPE_ID,
            CAP_ECHO_V1_SCHEMA,
        )),
        "change_listener.v1" => Some((
            <change_listener_capnp::change_listener::Client as HasTypeId>::TYPE_ID,
            CHANGE_LISTENER_SCHEMA,
        )),
        "grist.v1" => Some((
            <grist_v1_capnp::grist_v1::Client as HasTypeId>::TYPE_ID,
            GRIST_V1_SCHEMA,
        )),
        "llm.chat.v1" => Some((
            <llm_chat_v1_capnp::llm_chat_v1::Client as HasTypeId>::TYPE_ID,
            LLM_CHAT_V1_SCHEMA,
        )),
        "memos.v1" => Some((
            <memos_v1_capnp::memos_v1::Client as HasTypeId>::TYPE_ID,
            MEMOS_V1_SCHEMA,
        )),
        "rustpad.v1" => Some((
            <rustpad_v1_capnp::rustpad_v1::Client as HasTypeId>::TYPE_ID,
            RUSTPAD_V1_SCHEMA,
        )),
        "saver.v1" => Some((
            <saver_capnp::saver::Client as HasTypeId>::TYPE_ID,
            SAVER_SCHEMA,
        )),
        "deliver.v1" => Some((
            <schedule_v1_capnp::deliver::Client as HasTypeId>::TYPE_ID,
            SCHEDULE_V1_SCHEMA,
        )),
        "schedule.v1" => Some((
            <schedule_v1_capnp::schedule::Client as HasTypeId>::TYPE_ID,
            SCHEDULE_V1_SCHEMA,
        )),
        "text_writer.v1" => Some((
            <text_writer_capnp::text_writer::Client as HasTypeId>::TYPE_ID,
            TEXT_WRITER_SCHEMA,
        )),
        "trigger.v1" => Some((
            <trigger_v1_capnp::trigger::Client as HasTypeId>::TYPE_ID,
            TRIGGER_V1_SCHEMA,
        )),
        "wave.v1" => Some((
            <wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID,
            WAVE_V1_SCHEMA,
        )),
        "web.fetch.v1" => Some((
            <web_fetch_v1_capnp::web_fetch_v1::Client as HasTypeId>::TYPE_ID,
            WEB_FETCH_V1_SCHEMA,
        )),
        "web.search.v1" => Some((
            <web_search_v1_capnp::web_search_v1::Client as HasTypeId>::TYPE_ID,
            WEB_SEARCH_V1_SCHEMA,
        )),
        "code.exec.v1" => Some((
            <code_exec_v1_capnp::code_exec_v1::Client as HasTypeId>::TYPE_ID,
            CODE_EXEC_V1_SCHEMA,
        )),
        _ => None,
    }
}

/// Every platform-known interface name, in a stable order. The single
/// source of truth for "which interfaces can the platform introspect";
/// `interface_name_for_id` walks this against `schema_for_interface`.
pub const KNOWN_INTERFACES: &[&str] = &[
    "accept_cap.v1",
    "cap_echo.v1",
    "change_listener.v1",
    "grist.v1",
    "llm.chat.v1",
    "memos.v1",
    "rustpad.v1",
    "saver.v1",
    "deliver.v1",
    "schedule.v1",
    "text_writer.v1",
    "trigger.v1",
    "wave.v1",
    "web.fetch.v1",
    "web.search.v1",
    "code.exec.v1",
];

/// Reverse of `schema_for_interface`'s id half: map a capnp interface
/// type id back to its platform-known name. Used when introspecting a
/// cap-typed method parameter — the form needs the interface NAME the
/// field wants so it can offer grains that provide it. None if the
/// platform doesn't know this interface.
pub fn interface_name_for_id(id: u64) -> Option<&'static str> {
    KNOWN_INTERFACES
        .iter()
        .copied()
        .find(|name| schema_for_interface(name).map(|(tid, _)| tid) == Some(id))
}

/// Reverse of `schema_for_interface`: look up the CGR bytes for a
/// known interface by its capnp type id. Used by callers that get a
/// cap back from a method (typed `:Capability` field) and need its
/// schema bytes to package it as an OpaqueCap for downstream peers.
/// Returns None if the platform doesn't know this interface.
pub fn schema_for_interface_id(id: u64) -> Option<&'static [u8]> {
    use capnp::traits::HasTypeId;
    if id == <accept_cap_capnp::accept_cap::Client as HasTypeId>::TYPE_ID {
        Some(ACCEPT_CAP_SCHEMA)
    } else if id == <cap_echo_v1_capnp::cap_echo::Client as HasTypeId>::TYPE_ID {
        Some(CAP_ECHO_V1_SCHEMA)
    } else if id == <change_listener_capnp::change_listener::Client as HasTypeId>::TYPE_ID {
        Some(CHANGE_LISTENER_SCHEMA)
    } else if id == <grist_v1_capnp::grist_v1::Client as HasTypeId>::TYPE_ID {
        Some(GRIST_V1_SCHEMA)
    } else if id == <llm_chat_v1_capnp::llm_chat_v1::Client as HasTypeId>::TYPE_ID {
        Some(LLM_CHAT_V1_SCHEMA)
    } else if id == <memos_v1_capnp::memos_v1::Client as HasTypeId>::TYPE_ID {
        Some(MEMOS_V1_SCHEMA)
    } else if id == <rustpad_v1_capnp::rustpad_v1::Client as HasTypeId>::TYPE_ID {
        Some(RUSTPAD_V1_SCHEMA)
    } else if id == <saver_capnp::saver::Client as HasTypeId>::TYPE_ID {
        Some(SAVER_SCHEMA)
    } else if id == <schedule_v1_capnp::deliver::Client as HasTypeId>::TYPE_ID {
        Some(SCHEDULE_V1_SCHEMA)
    } else if id == <schedule_v1_capnp::schedule::Client as HasTypeId>::TYPE_ID {
        Some(SCHEDULE_V1_SCHEMA)
    } else if id == <text_writer_capnp::text_writer::Client as HasTypeId>::TYPE_ID {
        Some(TEXT_WRITER_SCHEMA)
    } else if id == <trigger_v1_capnp::trigger::Client as HasTypeId>::TYPE_ID {
        Some(TRIGGER_V1_SCHEMA)
    } else if id == <wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID {
        Some(WAVE_V1_SCHEMA)
    } else if id == <web_fetch_v1_capnp::web_fetch_v1::Client as HasTypeId>::TYPE_ID {
        Some(WEB_FETCH_V1_SCHEMA)
    } else if id == <web_search_v1_capnp::web_search_v1::Client as HasTypeId>::TYPE_ID {
        Some(WEB_SEARCH_V1_SCHEMA)
    } else if id == <code_exec_v1_capnp::code_exec_v1::Client as HasTypeId>::TYPE_ID {
        Some(CODE_EXEC_V1_SCHEMA)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_fetch_interface_is_offerable() {
        // The powerbox offer path calls schema_for_interface to
        // package a cap as an OpaqueCap. web.fetch.v1 must resolve
        // to its type id + non-empty CGR so the agent can lower it.
        let (type_id, schema) = schema_for_interface("web.fetch.v1").expect("registered");
        use capnp::traits::HasTypeId;
        assert_eq!(
            type_id,
            <web_fetch_v1_capnp::web_fetch_v1::Client as HasTypeId>::TYPE_ID
        );
        assert!(!schema.is_empty(), "CGR bytes must ship in the OpaqueCap");
        // Unknown interfaces stay None.
        assert!(schema_for_interface("nope.v1").is_none());
    }
}
