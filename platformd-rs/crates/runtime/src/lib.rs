// Grain-side runtime helpers.
//
// Every grain serves a `SessionBootstrap` listener on
// `DARUDE_SESSION_SOCKET`; platformd dials per (principal, rights)
// and the handshake delivers both directions (requires from
// platformd → grain, provides from grain → platformd). See the
// `sessions` module for the helper that wraps that loop and the
// `introspect` module for the OpaqueCap receive-side dispatcher.

/// Introspectable-cap dispatch: load an interface's schema at runtime
/// and call its methods dynamically. Built on the vendored capnp's
/// `schema_loader`; this is the receiver side of the OpaqueCap protocol.
pub mod introspect;

/// trigger.v1 payload conversion: `TriggerValue` <-> the neutral
/// `introspect::Value` tree, so a fire-and-forget `trigger()` payload
/// lowers to JSON (with cap-refs for any embedded caps) through the
/// same machinery as OpaqueCap tool arguments.
pub mod trigger;

/// Lower a capnp param/result struct to JSON Schema. Shared by the LLM
/// provider (OpenAI tool defs) and the platform console (HTML forms).
pub mod tool_schema;

/// Shared tool-naming: turns a cap's (label, interface) into a stable,
/// identifier-safe handle, so the agent, Monty scripts, and Grist
/// formulas all name the same cap the same way. See `tool_names`.
pub mod tool_names;

/// JSON <-> neutral `Value` conversion. `json_to_value` is schema-
/// directed (JSON flattens int/uint/float); `value_to_json` renders a
/// result tree (caps become a placeholder). Used by the platform console
/// to marshal form input and render results.
pub mod json_value;

/// Grain-side SessionBootstrap server. Listens on
/// `DARUDE_SESSION_SOCKET` and runs an RpcSystem per accepted
/// connection, calling a grain-supplied factory to build the
/// per-session provides from a `SessionContext`.
pub mod sessions;

pub use darude_wire::accept_cap_capnp::accept_cap;
pub use darude_wire::code_exec_v1_capnp::code_exec_v1;
pub use darude_wire::introspectable_capnp::opaque_cap;
pub use darude_wire::grist_v1_capnp::grist_v1;
pub use darude_wire::hedgedoc_v1_capnp::hedgedoc_v1;
pub use darude_wire::change_listener_capnp::{change_listener, subscription};
pub use darude_wire::text_writer_capnp::text_writer;
pub use darude_wire::byte_writer_capnp::byte_writer;
pub use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
pub use darude_wire::memos_v1_capnp::memos_v1;
pub use darude_wire::miniflux_v1_capnp::miniflux_v1;
pub use darude_wire::forgejo_v1_capnp::forgejo_v1;
pub use darude_wire::nodered_v1_capnp::nodered_v1;
pub use darude_wire::persistent_capnp::persistent;
pub use darude_wire::photoprism_v1_capnp::photoprism_v1;
pub use darude_wire::taggable_capnp::taggable;
pub use darude_wire::trigger_v1_capnp::trigger as trigger_iface;
pub use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
pub use darude_wire::web_search_v1_capnp::web_search_v1;
pub use darude_wire::workspace_v1_capnp::workspace_v1;
