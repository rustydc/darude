-- Delegation tags: a human-readable label attached to a delegated subcap.
--
-- The tag rides on a capability row. When that capability (or any
-- descendant) is invoked, the audit log shows the chain of tags — so
-- "alice → [agent] → [planning subagent] → complete" is what you actually
-- see in the audit UI, not just "alice complete".
--
-- Tags are first-class capability metadata, severable independently:
-- alice can revoke just the [agent] subcap and keep her direct access.

ALTER TABLE capabilities ADD COLUMN display_tag TEXT;

UPDATE schema_meta SET value = '4' WHERE key = 'version';
