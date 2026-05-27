-- Soft-delete tombstone for grains.
--
-- delete_instance flips `deleted_at` (and purges the grain's on-disk
-- state + secrets) instead of removing the row, so the membrane's
-- append-only audit + capability history keeps resolving the grain's
-- name. Read paths that list or boot instances filter
-- `deleted_at IS NULL`; /api/instances additionally surfaces
-- tombstones (flagged) to owner/admin for name resolution.
ALTER TABLE app_instances ADD COLUMN deleted_at INTEGER;

UPDATE schema_meta SET value = '11' WHERE key = 'version';
