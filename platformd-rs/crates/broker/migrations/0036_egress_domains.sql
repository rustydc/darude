-- Per-grain egress domain ledger. The forward proxy records every
-- distinct host a grain asks to reach — a deduplicated, always-on
-- summary of the audit stream's per-connection rows. Contact is
-- auto-approved (whatever the manifest allowlist already permits keeps
-- working; nothing new is opened), but the ledger makes the grain's
-- real egress surface visible per instance, and any row can be flipped
-- to blocked: the proxy consults blocked rows live per connection, so
-- a block cuts the next connection — the same sever discipline as
-- private_egress grants. A block may also be created pre-emptively,
-- before the grain ever contacts the host.
-- No FK on instance_id (the private_egress shape): a dangling row after
-- instance deletion is inert — the proxy only looks up live instances.
CREATE TABLE egress_domains (
  instance_id  TEXT NOT NULL,
  host         TEXT NOT NULL,        -- lowercased hostname or IP literal, as requested by the grain
  first_seen   INTEGER NOT NULL,
  last_seen    INTEGER NOT NULL,
  ok_count     INTEGER NOT NULL DEFAULT 0,   -- connections allowed
  denied_count INTEGER NOT NULL DEFAULT 0,   -- connections refused (allowlist/SSRF/block)
  blocked_at   INTEGER,              -- set when an admin blocks this host for this grain
  blocked_by   TEXT,                 -- admin user id
  PRIMARY KEY (instance_id, host)
);

-- Fast "what is blocked for this instance?" lookup per proxied connection.
CREATE INDEX idx_egress_domains_blocked
  ON egress_domains(instance_id)
  WHERE blocked_at IS NOT NULL;

UPDATE schema_meta SET value = '36' WHERE key = 'version';
