-- Drop the `interface` column from capabilities.
--
-- Grants are now grain-level: a row records "subject S has access
-- to grain G under logical name L with rights R", and the grain
-- decides at SessionBootstrap.handshake time which interfaces to
-- expose based on R. The interface is no longer load-bearing in
-- the broker, so we drop the column entirely.
--
-- The audit_log + sturdy_refs tables keep their own `interface`
-- columns — those describe runtime call/restore targets, not
-- grant metadata.

ALTER TABLE capabilities DROP COLUMN interface;

UPDATE schema_meta SET value = '12' WHERE key = 'version';
