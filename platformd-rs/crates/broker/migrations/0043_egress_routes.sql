-- Egress routing: point one grain's outbound through another grain that
-- provides egress (docs/egress-providers.md). Where `private_egress`
-- grants a consumer a private HOST, an egress route binds a consumer to a
-- provider GRAIN — the consumer's per-grain egress socket is spliced to
-- the provider's `egress-out.sock` instead of the platform's direct
-- forward proxy, so the provider (a tailnet node, a filter, a VPN gateway)
-- decides how the bytes actually leave.
--
-- Owner-scoped, NOT admin: a route names two of the OWNER'S OWN grains and
-- reaches only what the provider reaches, so there's no shared-resource /
-- LAN foothold that the admin gate on `private_egress` exists to prevent.
-- The HTTP layer checks the caller owns both instances at set time.
--
-- One live route per consumer (a consumer routes through at most one
-- provider); setting a new one revokes the old. Soft-revoke via
-- `revoked_at`, audited both ways, no FK (the private_egress shape) — a
-- dangling row after instance deletion is inert, since the supervisor only
-- ever looks up by a live consumer's id at launch.
CREATE TABLE egress_routes (
  id            TEXT PRIMARY KEY,
  consumer_id   TEXT NOT NULL,   -- the grain whose egress is routed
  provider_id   TEXT NOT NULL,   -- the grain providing egress (serves egress-out.sock)
  set_by        TEXT NOT NULL,   -- the owner (user id) who set the route
  created_at    INTEGER NOT NULL,
  revoked_at    INTEGER          -- set on revoke/replace
);

-- At most one live route per consumer, and the launch-time lookup.
CREATE UNIQUE INDEX idx_egress_routes_live
  ON egress_routes(consumer_id)
  WHERE revoked_at IS NULL;

UPDATE schema_meta SET value = '43' WHERE key = 'version';
