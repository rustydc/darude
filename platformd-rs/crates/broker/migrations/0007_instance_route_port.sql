-- Per-grain HTTP port.
--
-- Apps with HTTP routes that use root-relative URLs (Wave's /auth/signin,
-- /static/...) need to serve at URL root rather than under /app/<id>/.
-- The cleanest fix matching Sandstorm's per-grain subdomain model is a
-- per-grain port: each instance binds its own TCP port on 127.0.0.1, the
-- platform's reverse proxy listens on that port and forwards to the
-- instance's UDS, injecting the same identity headers. Cookies are
-- host-scoped (not port-scoped) so single-sign-on works.

ALTER TABLE app_instances ADD COLUMN route_port INTEGER;

UPDATE schema_meta SET value = '7' WHERE key = 'version';
