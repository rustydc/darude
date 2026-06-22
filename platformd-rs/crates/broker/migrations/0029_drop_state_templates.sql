-- Drop the orphaned `state_templates` table (created in 0024). State templates
-- became package-build artifacts: `platformd build-state-template` seals a
-- grain's first-boot state into the package's shipped `template/` dir, and
-- instance creation clones that dir directly. There is no runtime build, so the
-- broker no longer holds any single-flight/seal/ready status for them — the
-- methods that read and wrote this table were removed, leaving it unused.
DROP TABLE IF EXISTS state_templates;

UPDATE schema_meta SET value = '29' WHERE key = 'version';
