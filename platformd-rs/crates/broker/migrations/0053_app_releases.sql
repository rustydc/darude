-- Releases: fixed versions of an app, and which one each grain runs
-- (docs/grain-updates.md).
--
-- An app_packages row is the APP: a stable identity that launch grants,
-- shelves and spawn scopes key on. What it ships over time is a series of
-- immutable releases, each named by a digest over the manifest AND the
-- image. Until now a grain ran whatever bytes happened to be on disk at
-- its next start, under a digest covering the manifest alone.
--
-- release_id / current_release_id are NULL until the first boot on this
-- schema records what is on disk (releases::adopt_all).

CREATE TABLE app_releases (
  id            TEXT PRIMARY KEY,
  package_id    TEXT NOT NULL,
  digest        TEXT NOT NULL,      -- release identity (manifest + image)
  image_digest  TEXT,               -- NULL: no image on disk when recorded
  manifest_yaml TEXT NOT NULL,      -- verbatim; what a grain on it runs
  version       TEXT NOT NULL,      -- display only
  app_dir       TEXT NOT NULL,      -- where its image archive was published
  published_by  TEXT,               -- user id; NULL = the platform's tree
  created_at    INTEGER NOT NULL,
  UNIQUE (package_id, digest)
);

-- 'workspace': shipped in the platform's own source tree. Its grains
--              take new releases automatically when they next start.
-- 'upload':    uploaded by an admin. Its grains wait for their owner.
ALTER TABLE app_packages ADD COLUMN origin TEXT NOT NULL DEFAULT 'upload';
ALTER TABLE app_packages ADD COLUMN current_release_id TEXT;
ALTER TABLE app_instances ADD COLUMN release_id TEXT;

-- One row per attempted update: the journal crash recovery reads, and the
-- record behind "last update failed" and "roll back".
CREATE TABLE instance_updates (
  id           TEXT PRIMARY KEY,
  instance_id  TEXT NOT NULL,
  from_release TEXT NOT NULL,
  to_release   TEXT NOT NULL,
  -- preparing   | the grain still has its old release and data
  -- starting    | switched; not yet seen healthy
  -- reverting   | being put back
  -- ok | failed (never switched) | rolled_back (switched, did not start)
  -- interrupted (platform stopped part-way) | reverted (owner undid it)
  status       TEXT NOT NULL,
  error        TEXT,
  started_at   INTEGER NOT NULL,
  finished_at  INTEGER
);
CREATE INDEX idx_instance_updates ON instance_updates(instance_id, started_at);

UPDATE schema_meta SET value = '53' WHERE key = 'version';
