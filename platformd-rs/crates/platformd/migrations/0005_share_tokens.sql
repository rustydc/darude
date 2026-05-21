-- URL-based sharing (Sandstorm-style).
--
-- A share token is an unguessable URL suffix that grants access to a grain.
-- When the owner creates one, we INSERT a capabilities row (subject=creator,
-- object=instance, interface=http.route.v1) and a share_tokens row pointing
-- at it. When a recipient visits the URL, we INSERT a CHILD capabilities
-- row with subject=recipient and parent_id=the-token-cap. The recipient
-- now has access through their own per-user cap row, and the membrane's
-- existing transitive sever kills every redemption when the token is
-- revoked. No new policy code; same broker.

CREATE TABLE share_tokens (
  token          TEXT PRIMARY KEY,                  -- unguessable URL suffix
  capability_id  TEXT NOT NULL REFERENCES capabilities(id),
  created_by     TEXT NOT NULL REFERENCES users(id),
  expires_at     INTEGER,                            -- null = no expiry
  max_uses       INTEGER,                            -- null = unlimited
  uses           INTEGER NOT NULL DEFAULT 0,
  created_at     INTEGER NOT NULL,
  revoked_at     INTEGER                             -- sever-the-link
);
CREATE INDEX share_tokens_cap ON share_tokens(capability_id);
CREATE INDEX share_tokens_creator ON share_tokens(created_by);

UPDATE schema_meta SET value = '5' WHERE key = 'version';
