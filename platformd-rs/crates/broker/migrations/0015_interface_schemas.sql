-- Interface schemas declared by grains at SessionBootstrap handshake.
--
-- Each grain ships, per provided interface, its platform name + capnp
-- type id + serialized CGR schema bytes. The platform records them here
-- so the wire schema registry can be rehydrated at boot — making a
-- grain's interfaces introspectable/offerable without compiling them
-- into platformd, AND without having to contact the grain first (which
-- is why the earlier schema-warming "force-open" calls existed).
--
-- The map is grain-declared, not a platform-authored table: the source
-- of truth is what grains say about their own interfaces.

CREATE TABLE interface_schemas (
  name         TEXT PRIMARY KEY,  -- platform interface name, e.g. "wave.v1"
  interface_id INTEGER NOT NULL,  -- capnp type id (u64, stored as i64 bits)
  schema       BLOB NOT NULL,     -- serialized CodeGeneratorRequest
  updated_at   INTEGER NOT NULL
);

UPDATE schema_meta SET value = '15' WHERE key = 'version';
