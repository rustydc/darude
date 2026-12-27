-- Packages grains have submitted through publish.v1, waiting for (or past)
-- an admin's decision (docs/grain-updates.md). The files of a pending one
-- are in <data>/submissions/<id>.
CREATE TABLE app_submissions (
  id           TEXT PRIMARY KEY,
  instance_id  TEXT NOT NULL,      -- the grain that submitted it
  package_id   TEXT,               -- the app it updates; NULL = a new app
  app_id       TEXT NOT NULL,      -- manifest id, as submitted
  note         TEXT NOT NULL,
  status       TEXT NOT NULL,      -- pending | publishing | published | denied | replaced
  resolved_by  TEXT,
  created_at   INTEGER NOT NULL,
  resolved_at  INTEGER
);
CREATE INDEX idx_app_submissions_status ON app_submissions(status, instance_id);
UPDATE schema_meta SET value = '54' WHERE key = 'version';
