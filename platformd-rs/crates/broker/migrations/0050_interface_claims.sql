-- Interface CLAIMS (docs/grain-abi-v2.md, migration bite one): the
-- serves-facts re-keyed per (grain, name). "Grain G serves interface
-- N" is an assertion BY G — many grains legitimately claim the same
-- name (every grain providing restorable.v1), so the old name-keyed
-- table's first-registrant-wins guard was wrong-shaped and is gone,
-- deleted rather than patched.
--
-- schema bytes may be empty: a claim for a wire-known (compiled)
-- interface carries the serving fact only — the compiled registry is
-- the better authority for those bytes. Legacy rows migrate with
-- their old registered_by as grain_id; ''-provenance rows (pre-0049)
-- stay readable for rehydration but satisfy no provenance check, as
-- before.

CREATE TABLE interface_claims (
  grain_id     TEXT NOT NULL,
  name         TEXT NOT NULL,
  interface_id INTEGER NOT NULL,   -- capnp type id (u64 as i64 bits)
  schema       BLOB NOT NULL,      -- serialized CGR; empty = wire-known
  updated_at   INTEGER NOT NULL,
  PRIMARY KEY (grain_id, name)
);
CREATE INDEX interface_claims_name ON interface_claims(name);

INSERT INTO interface_claims (grain_id, name, interface_id, schema, updated_at)
  SELECT registered_by, name, interface_id, schema, updated_at
  FROM interface_schemas;

DROP TABLE interface_schemas;

UPDATE schema_meta SET value = '50' WHERE key = 'version';
