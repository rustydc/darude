-- The minimal persona (docs/grain-abi-v2.md, "Agents under v2"): the
-- durable identity bits live on the PRINCIPAL row, not in grain
-- state, so the agent survives its bodies. Two small text fields by
-- design — persona is OWNER-controlled (injected as a system prompt),
-- notes is AGENT-controlled ("Humor setting: 75%"). The full memory
-- apparatus stays grain territory (a memory grain shared like any
-- other), reading and writing nothing here.
CREATE TABLE principal_profiles (
  principal_id TEXT PRIMARY KEY,   -- instance id (grain) or user id
  persona      TEXT NOT NULL DEFAULT '',
  notes        TEXT NOT NULL DEFAULT '',
  updated_at   INTEGER NOT NULL
);

UPDATE schema_meta SET value = '52' WHERE key = 'version';
