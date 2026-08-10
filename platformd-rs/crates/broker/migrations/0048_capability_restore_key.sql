-- Eager durability keys (docs/membrane-completion.md, stage 3). When a
-- raw cap crosses the membrane, the caretaker eagerly asks its provider
-- for the recreate key (the provider's own Persistent.save() — the bytes
-- restorable.restore() rebuilds the sub-object from) and records it HERE,
-- on the crossing-minted row. A caretaker whose captured session has died
-- can then restore-and-retry instead of failing until someone runs the
-- save dance: the row is born knowing how to rebuild its cap.
-- Rebuild metadata, never authorization: the sever walk does not read it,
-- rights stay on the row, and a NULL key just means the cap is ephemeral
-- (its provider doesn't implement Persistent) — today's captured
-- semantics, the honest state for session-bound objects.
ALTER TABLE capabilities ADD COLUMN restore_key BLOB;

UPDATE schema_meta SET value = '48' WHERE key = 'version';
