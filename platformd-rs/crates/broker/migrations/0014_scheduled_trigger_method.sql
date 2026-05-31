-- Generalize scheduled triggers from "fire trigger.v1.Trigger.trigger"
-- to "invoke an arbitrary saved method".
--
-- The token already names (provider grain, interface, object_id) via
-- its sturdy_ref; adding `method` says which method of that interface to
-- call, with the stored `payload` now meaning "params for that method".
--
-- NULL `method` keeps the original behavior: call trigger.v1's
-- fire-and-forget `trigger(payload)`. Rows written before this migration
-- have NULL and stay correct.

ALTER TABLE scheduled_triggers ADD COLUMN method TEXT;

UPDATE schema_meta SET value = '14' WHERE key = 'version';
