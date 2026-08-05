-- Provider-offered name for a saved cap (docs/self-discovery.md).
--
-- When a holder saves a cap it received, the caretaker forwards save() to
-- the provider, which now returns a suggested display NAME for the
-- sub-object alongside its recreate key + wakeup policy. We record it here
-- so the discovery walk (Self.held) can label the entry meaningfully
-- instead of falling back to the bare interface. Advisory only — a display
-- label, never authority; empty for an unnamed/legacy save.
ALTER TABLE saved_caps ADD COLUMN name TEXT;

UPDATE schema_meta SET value = '42' WHERE key = 'version';
