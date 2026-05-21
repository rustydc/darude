@0xa3f1e2c7d8b94f03;
# Introspectable + SchemaRegistry — the bridge between the cap world and
# anything that wants to consume cap interfaces dynamically (most
# obviously: LLM agents that need a tool-use schema).
#
# Every cap that wants to be agent-callable extends Introspectable. The
# `whatAmI` method returns its main-interface type ID. The caller looks
# the ID up against a SchemaRegistry to get the serialized schema bytes,
# loads them into a capnp::schema::SchemaLoader, and can then call any
# method on the cap via the dynamic dispatch API without compile-time
# knowledge.
#
# The same registry also serves a "tool-use schema" projection of any
# registered interface — capnp method signatures lowered to the JSON
# Schema shape LLM tool-calling APIs consume. That makes the registry
# the single seam between the two worlds.

interface Introspectable {
  whatAmI @0 () -> (interfaceId :UInt64);
}

interface SchemaRegistry {
  # Serialized capnp::schema::CodeGeneratorRequest containing the
  # interface and every type it transitively references. Caller
  # SchemaLoader::load()s this and is done.
  lookup @0 (interfaceId :UInt64) -> (schema :Data);

  # Same interface lowered to LLM tool-use JSON Schema (OpenAI /
  # Anthropic-compatible). Each method becomes one tool definition.
  # The registry caches this projection so the lowering only runs once
  # per (interfaceId, dialect) pair.
  toolSchema @1 (interfaceId :UInt64, dialect :ToolDialect) -> (json :Text);

  enum ToolDialect {
    openai    @0;
    anthropic @1;
  }
}

# A capability paired with enough info to interpret it dynamically.
# Used as the return type of shelf.list() and anywhere else a method
# wants to hand back a cap whose interface the caller doesn't know
# at compile time. Cheaper than embedding the schema bytes in every
# entry: caller falls through to SchemaRegistry.lookup when needed.
struct OpaqueCap {
  cap         @0 :Capability;
  interfaceId @1 :UInt64;
  # Optional human-readable hint; not authoritative — agents should
  # rely on the registry's tool schema for actual call construction.
  label       @2 :Text;
}
