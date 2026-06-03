-- Re-key interface_schemas on the canonical capnp type id — the identity
-- the wire and dynamic_call dispatch on — with `name` demoted to a
-- unique-indexed descriptor. interface_id is the correct dedup axis:
-- one type id is one schema. Pre-existing rows that shared an
-- interface_id under different names (the inversion this fixes) collapse
-- to the first per id; names stay unique (they were the old PK).

CREATE TABLE interface_schemas_new (
  interface_id INTEGER PRIMARY KEY,  -- capnp type id (u64 stored as i64 bits)
  name         TEXT NOT NULL,        -- platform interface name, e.g. "wave.v1"
  schema       BLOB NOT NULL,        -- serialized CodeGeneratorRequest
  updated_at   INTEGER NOT NULL
);

INSERT OR IGNORE INTO interface_schemas_new (interface_id, name, schema, updated_at)
  SELECT interface_id, name, schema, updated_at FROM interface_schemas;

DROP TABLE interface_schemas;
ALTER TABLE interface_schemas_new RENAME TO interface_schemas;

CREATE UNIQUE INDEX interface_schemas_name ON interface_schemas(name);

UPDATE schema_meta SET value = '17' WHERE key = 'version';
