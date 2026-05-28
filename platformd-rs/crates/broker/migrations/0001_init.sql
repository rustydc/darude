-- Control-plane schema. platformd-owned. No app ever opens this file.

-- Rule: every capability subject and object has an objects row;
-- typed tables hang off it.
CREATE TABLE objects (
  id            TEXT PRIMARY KEY,
  type          TEXT NOT NULL,
  name          TEXT,
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at    INTEGER NOT NULL
);

CREATE TABLE app_packages (
  id              TEXT PRIMARY KEY,
  source_url      TEXT NOT NULL,
  source_ref      TEXT NOT NULL,
  resolved_commit TEXT NOT NULL,
  manifest_json   TEXT NOT NULL,
  created_at      INTEGER NOT NULL
);

CREATE TABLE app_instances (
  id          TEXT PRIMARY KEY,
  package_id  TEXT NOT NULL REFERENCES app_packages(id),
  name        TEXT NOT NULL,
  state_path  TEXT NOT NULL,
  route_path  TEXT NOT NULL,
  status      TEXT NOT NULL,
  created_at  INTEGER NOT NULL
);

-- The durable bootstrap-grant record. A caretaker is its live session-time
-- embodiment. parent_id tracks the delegation tree so severing a parent
-- transitively cuts its descendants (see broker.isSevered).
CREATE TABLE capabilities (
  id               TEXT PRIMARY KEY,
  subject_id       TEXT NOT NULL,        -- instance the caretaker was minted for
  object_id        TEXT NOT NULL,        -- resource it wraps (provider instance, etc.)
  interface        TEXT NOT NULL,
  rights_json      TEXT NOT NULL DEFAULT '[]',
  parent_id        TEXT REFERENCES capabilities(id),
  logical          TEXT,                 -- subject-local name (the `requires:` key)
  -- Username of the user whose powerbox offer minted this row, if
  -- any. Read back by the replay-on-Ready path so caps whose
  -- interface extends Personable get re-bound to the same identity
  -- after the receiver hibernates and restarts. NULL for grants
  -- not initiated by a specific user (auto-offers at launch,
  -- cluster-wire from: bindings, etc.).
  offerer_username TEXT,
  created_at       INTEGER NOT NULL,
  expires_at       INTEGER,
  revoked_at       INTEGER               -- set on sever
);

CREATE INDEX capabilities_subject ON capabilities(subject_id);
CREATE INDEX capabilities_parent  ON capabilities(parent_id);

CREATE TABLE audit_events (
  id            TEXT PRIMARY KEY,
  ts            INTEGER NOT NULL,
  caretaker_id  TEXT NOT NULL,
  subject_id    TEXT NOT NULL,      -- instance the caretaker was minted for
  session_id    TEXT,               -- session the call actually arrived on
  interface     TEXT,
  operation     TEXT NOT NULL,
  model         TEXT,
  input_tokens  INTEGER,
  output_tokens INTEGER,
  status        TEXT NOT NULL,
  error         TEXT
);

CREATE INDEX audit_events_ts          ON audit_events(ts);
CREATE INDEX audit_events_caretaker   ON audit_events(caretaker_id);
CREATE INDEX audit_events_subject     ON audit_events(subject_id);

CREATE TABLE secrets (
  -- See "secret sealing" open item in docs/plan.md: at present this column
  -- is OS-keychain-or-rename. For the MVP the file lives in the data dir
  -- with restrictive perms and we call it `encrypted_value` honestly.
  id              TEXT PRIMARY KEY,
  name            TEXT NOT NULL,
  kind            TEXT NOT NULL,
  encrypted_value BLOB NOT NULL,
  created_at      INTEGER NOT NULL
);

CREATE TABLE schema_meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
INSERT INTO schema_meta(key, value) VALUES ('version', '1');
