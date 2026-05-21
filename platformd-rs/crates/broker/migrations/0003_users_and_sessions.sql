-- Multi-user auth + per-user grains + sharing.
--
-- Sandstorm's model: the shell owns all authentication. Apps see no
-- credentials, no login pages. Per-request identity is delivered to apps
-- as opaque, per-instance HTTP headers; richer info (email, etc.) goes
-- through a separately-granted capability.
--
-- Grains are per-user: each instance has exactly one owner. Sharing is a
-- capability: subject = user, object = instance, interface = http.route.v1.
-- Sever an http.route.v1 capability and the user can no longer reach the
-- shared instance — same broker/audit machinery as the app-to-app caps.

-- A user is just another row in the unified objects table (type='user').
-- We mirror identity-relevant fields here for indexing.
CREATE TABLE users (
  id            TEXT PRIMARY KEY REFERENCES objects(id),
  handle        TEXT NOT NULL UNIQUE,    -- short username, used to log in
  display_name  TEXT NOT NULL,
  is_admin      INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL
);

-- One row per credential. A user may have multiple (password +
-- future OAuth identities) — keyed by (user_id, kind, identifier).
CREATE TABLE user_credentials (
  user_id      TEXT NOT NULL REFERENCES users(id),
  kind         TEXT NOT NULL,             -- 'password' | 'oauth-github' | ...
  identifier   TEXT NOT NULL DEFAULT '',  -- e.g. external user id for OAuth
  secret_blob  TEXT,                      -- scrypt encoding for password kind
  created_at   INTEGER NOT NULL,
  PRIMARY KEY (user_id, kind, identifier)
);

-- Cookie-based sessions. The cookie value IS the session id; revoke by
-- deleting the row. A real deployment would store sha256(cookie) here so
-- a DB read does not hand over live sessions; noted as an open item.
CREATE TABLE sessions (
  id            TEXT PRIMARY KEY,
  user_id       TEXT NOT NULL REFERENCES users(id),
  created_at    INTEGER NOT NULL,
  last_used_at  INTEGER NOT NULL,
  expires_at    INTEGER NOT NULL,
  user_agent    TEXT
);
CREATE INDEX sessions_user ON sessions(user_id);

-- Single-use setup tokens for bootstrapping the first admin.
-- platformd prints one on stdout when no admin exists.
CREATE TABLE setup_tokens (
  token       TEXT PRIMARY KEY,
  created_at  INTEGER NOT NULL,
  expires_at  INTEGER NOT NULL,
  used_at     INTEGER
);

-- Per-user grain ownership. Provider/enforcer remain "platform-owned"
-- (no row here); chat and any future per-user apps have exactly one owner.
CREATE TABLE instance_owners (
  instance_id  TEXT NOT NULL REFERENCES app_instances(id),
  user_id      TEXT NOT NULL REFERENCES users(id),
  created_at   INTEGER NOT NULL,
  PRIMARY KEY (instance_id, user_id)
);
CREATE INDEX instance_owners_user ON instance_owners(user_id);

-- Per-instance per-permission consent. When an app calls
-- user.identity.v1.getUserInfo() asking for the user's email, the platform
-- checks here. The shell prompts and writes to this table on grant.
CREATE TABLE user_consents (
  user_id      TEXT NOT NULL REFERENCES users(id),
  instance_id  TEXT NOT NULL REFERENCES app_instances(id),
  scope        TEXT NOT NULL,    -- e.g. 'email', 'picture'
  granted_at   INTEGER NOT NULL,
  revoked_at   INTEGER,
  PRIMARY KEY (user_id, instance_id, scope)
);

UPDATE schema_meta SET value = '3' WHERE key = 'version';
