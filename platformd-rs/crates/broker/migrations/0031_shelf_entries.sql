-- Shelf metadata. The shelf itself is a PROJECTION of the capability
-- lattice (the user's live caps over instances, plus the packages the
-- launch policy lets them instantiate) — this table stores only the
-- user's presentation state for entries in that projection: a label
-- override, an explicit position, or a hidden flag. Deleting a row
-- returns the entry to its derived defaults; no authority lives here.
--
-- Keyed by (user, kind, ref):
--   kind='grain'   ref_id = app_instances.id
--   kind='factory' ref_id = app_packages.id
CREATE TABLE shelf_entries (
    user_id    TEXT NOT NULL REFERENCES users(id),
    kind       TEXT NOT NULL CHECK (kind IN ('grain', 'factory')),
    ref_id     TEXT NOT NULL,
    label      TEXT,
    position   INTEGER,
    hidden     INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, kind, ref_id)
);

UPDATE schema_meta SET value = '31' WHERE key = 'version';
