-- Observation as a capability (docs/audit.md). A grant may carry an
-- Observer (observer.v1): the caretaker minted for the grant reports each
-- exercise to it. The Observer is passed in as a live cap at grant time;
-- the caretaker save()s it and stores the resulting durable SturdyRef token
-- HERE, on the grant row, so the same grant row that is replayed on
-- Ready re-vends the observer with no sidecar (contrast watch.rs's
-- watches.json). NULL for grants with no observer, and for every row minted
-- before this migration. Delivery/observation metadata, never authorization:
-- rights stay grain-level (migration 0012) and the sever walk does not read
-- it — severing the grant already tears down its observation with it.
ALTER TABLE capabilities ADD COLUMN observer_token TEXT;

UPDATE schema_meta SET value = '40' WHERE key = 'version';
