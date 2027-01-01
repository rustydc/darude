-- Never widen an older, single-shelf credential into an account grant.
DROP TABLE IF EXISTS shelf_widgets;
CREATE TABLE launcher_devices (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    digest BLOB NOT NULL UNIQUE,
    challenge TEXT,
    expires_at INTEGER,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK ((challenge IS NULL) = (expires_at IS NULL))
);
CREATE INDEX launcher_devices_user ON launcher_devices(user_id);
UPDATE schema_meta SET value = '63' WHERE key = 'version';
