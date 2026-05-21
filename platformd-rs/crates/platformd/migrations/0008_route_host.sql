-- Per-grain hostname slug. Each instance with HTTP routes gets a stable
-- subdomain (e.g. wave-c1eb8f9a.localhost) which the platform listens
-- on for that grain's traffic. Cookie isolation falls out for free:
-- the shell's session cookie is host-only on `localhost` and never sent
-- to `*.localhost`, so a malicious grain cannot read it.
--
-- We keep `route_port` (added in 0007) around but stop using it — port-
-- routing was the previous shortcut; subdomain-routing supersedes it.

ALTER TABLE app_instances ADD COLUMN route_host TEXT;
CREATE INDEX IF NOT EXISTS app_instances_route_host ON app_instances(route_host);

UPDATE schema_meta SET value = '8' WHERE key = 'version';
