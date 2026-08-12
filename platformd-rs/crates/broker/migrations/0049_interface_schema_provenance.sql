-- Registration provenance for grain-declared interface schemas: which
-- grain instance registered each interface at handshake. The offer
-- path uses this to accept a PINNED interface a grain actually serves
-- without requiring a manifest export (capscript's synthesized
-- per-project interfaces, docs/capscript.md) — replacing the brief
-- manifest `dynamic_api:` flag. '' = unknown (pre-migration rows,
-- platform-seeded built-ins); those keep working for rehydration but
-- never satisfy a provenance check.

ALTER TABLE interface_schemas ADD COLUMN registered_by TEXT NOT NULL DEFAULT '';

UPDATE schema_meta SET value = '49' WHERE key = 'version';
