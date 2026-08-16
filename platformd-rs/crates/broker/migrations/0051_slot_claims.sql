-- Slot CLAIMS — the needs-side of the registry (docs/grain-abi-v2.md,
-- "Slots"; migration bite four). A grain declares at runtime which
-- slots others may wire (GrainCtl.declareSlot), mirroring the
-- serves-claims: written only by the grain, read as rows so the
-- powerbox renders and validates offers while the grain sleeps.
-- Slots are typed PURPOSES; interface '' = untyped (accepts anything,
-- explicit-pick only). Bindings are never gated on declarations —
-- rows tolerate skew (pre-boot spawn wiring, orphans on retraction).

CREATE TABLE slot_claims (
  grain_id    TEXT NOT NULL,
  name        TEXT NOT NULL,
  interface   TEXT NOT NULL DEFAULT '',
  rights_json TEXT NOT NULL DEFAULT '[]',
  many        INTEGER NOT NULL DEFAULT 0,
  doc         TEXT NOT NULL DEFAULT '',
  updated_at  INTEGER NOT NULL,
  PRIMARY KEY (grain_id, name)
);

UPDATE schema_meta SET value = '51' WHERE key = 'version';
