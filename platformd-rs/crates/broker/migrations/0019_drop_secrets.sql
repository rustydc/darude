-- Drop the `secrets` table.
--
-- The platform no longer holds any secret. An LLM provider's API key is
-- grain-private state, entered through the provider grain's own web UI
-- and stored in that grain's private state dir — it never reaches the
-- control DB. The env-seed path that wrote this table (the admin-only
-- `secrets` launch field → set_instance_secret → supervisor env
-- injection) has been removed, leaving the table unused.

DROP TABLE IF EXISTS secrets;

UPDATE schema_meta SET value = '19' WHERE key = 'version';
