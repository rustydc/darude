-- Launch authority. Until now "what can I launch" was ambient: any
-- logged-in user could instantiate any catalog package. This makes it
-- a policy + per-principal capability, mirroring the privileged-
-- isolation model (default tier + per-digest grant exceptions):
--
--   launch_policy = 'published'  → any real (non-anonymous) user may
--                                  launch. The explicit, admin-togglable
--                                  form of today's default — zero per-user
--                                  rows, so existing catalogs are unchanged.
--   launch_policy = 'restricted' → only principals holding a 'launch'
--                                  capability (subject = principal, object
--                                  = package, logical = 'launch', parented
--                                  to the principal's root) may launch.
--
-- Grain-to-grain spawn.v1 is unaffected — it has its own allowlist.

ALTER TABLE app_packages ADD COLUMN launch_policy TEXT NOT NULL DEFAULT 'published';

UPDATE schema_meta SET value = '28' WHERE key = 'version';
