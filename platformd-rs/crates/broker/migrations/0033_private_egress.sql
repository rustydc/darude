-- Admin-granted private-range egress. The per-grain forward proxy refuses
-- targets in private ranges (RFC1918/CGNAT/ULA) no matter what the
-- manifest allowlists — a manifest is author/installer-controlled, so it
-- must never be able to open the LAN. A row here is the only thing that
-- can: an admin authorizes ONE INSTANCE to reach ONE private IP literal.
-- Keyed on the instance (not the package — different users' instances
-- target different LAN hosts, and a package-wide grant would leak one
-- user's authorization to every install). Mirrors the capabilities-grant
-- shape: soft-revoke `revoked_at`, audited both ways. The proxy consults
-- live rows per connection, so a revoke cuts the next connection — no
-- restart, same discipline as severing a capability.
-- No FK on instance_id (the capabilities/privileged_isolation shape):
-- the admin HTTP layer validates the instance exists at grant time, and
-- a dangling row after instance deletion is inert — the proxy only ever
-- looks up by a live instance's id.
CREATE TABLE private_egress (
  id           TEXT PRIMARY KEY,
  instance_id  TEXT NOT NULL,
  host         TEXT NOT NULL,        -- a private-range IP literal ("192.168.1.10")
  reason       TEXT NOT NULL,        -- admin's justification (UI + audit)
  granted_by   TEXT NOT NULL,        -- admin user id
  created_at   INTEGER NOT NULL,
  revoked_at   INTEGER               -- set on revoke
);

-- Fast "what may this instance reach?" lookup per proxied connection.
CREATE INDEX idx_private_egress_live
  ON private_egress(instance_id)
  WHERE revoked_at IS NULL;

UPDATE schema_meta SET value = '33' WHERE key = 'version';
