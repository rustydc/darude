-- Drop the LLM-flavored columns from audit_events.
--
-- model / input_tokens / output_tokens were reserved for a typed,
-- per-interface caretaker that recorded token usage. The platform's
-- audit is interface-blind (GenericCaretaker records only method-id +
-- status), so these columns have always been NULL. Token/model
-- accounting is an enforcer-grain concern, kept in the enforcer's own
-- private state — not the platform audit log. None of the three is
-- indexed, so the drops are cheap.

ALTER TABLE audit_events DROP COLUMN model;
ALTER TABLE audit_events DROP COLUMN input_tokens;
ALTER TABLE audit_events DROP COLUMN output_tokens;

UPDATE schema_meta SET value = '20' WHERE key = 'version';
