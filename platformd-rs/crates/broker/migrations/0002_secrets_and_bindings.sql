-- Wiring extensions: per-instance secret bindings and per-capability target
-- specification. Capabilities can target either another app instance (the
-- common case for interface capabilities) or a platform resource (e.g. the
-- net egress capability, whose target is the platform's egress object).
--
-- For the MVP we record secret bindings as ordinary rows in the secrets
-- table with `name = <instance_id>:<env_var>`; the supervisor matches that
-- prefix when building the spawn environment.

UPDATE schema_meta SET value = '2' WHERE key = 'version';
