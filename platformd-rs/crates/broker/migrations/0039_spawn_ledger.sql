-- Per-grain spawn ledger. The platform records every package a grain
-- asks to spawn — the egress_domains shape applied to spawning: a
-- deduplicated, always-on summary of the spawn audit stream. A spawn
-- within the cap's scope is auto-approved (nothing new is opened; the
-- scope already permitted it), but the ledger makes each grain's real
-- spawn surface visible per instance, and any row can be flipped to
-- blocked: SpawnImpl consults blocked rows live per call — on the
-- spawner AND every ancestor in the instance tree, so blocking a
-- package at the agent blocks its whole subagent subtree — and a
-- block cuts the next spawn. A block may also be created
-- pre-emptively, before the grain ever tries the package.
-- No FK on instance_id (the egress_domains shape): a dangling row
-- after instance deletion is inert.
CREATE TABLE spawn_ledger (
  instance_id  TEXT NOT NULL,       -- the spawning grain
  package_id   TEXT NOT NULL,
  first_at     INTEGER NOT NULL,
  last_at      INTEGER NOT NULL,
  ok_count     INTEGER NOT NULL DEFAULT 0,   -- spawns performed
  denied_count INTEGER NOT NULL DEFAULT 0,   -- spawns refused (scope/policy/block/limits)
  blocked_at   INTEGER,             -- set when an owner/admin blocks this package for this grain
  blocked_by   TEXT,                -- user id
  PRIMARY KEY (instance_id, package_id)
);

-- Fast "what is blocked for this instance?" lookup per spawn call.
CREATE INDEX idx_spawn_ledger_blocked
  ON spawn_ledger(instance_id)
  WHERE blocked_at IS NOT NULL;

UPDATE schema_meta SET value = '39' WHERE key = 'version';
