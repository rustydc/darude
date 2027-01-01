-- A widget can list the launcher metadata of one shelf. It cannot exercise
-- the holder's shelf capability or authorize access to any of its grains.
CREATE TABLE shelf_widgets (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    shelf_id TEXT NOT NULL REFERENCES shelves(id) ON DELETE CASCADE,
    cap_id TEXT NOT NULL REFERENCES capabilities(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    digest BLOB NOT NULL UNIQUE,
    pair_until INTEGER
);
CREATE INDEX shelf_widgets_holder ON shelf_widgets(user_id, shelf_id);
UPDATE schema_meta SET value = '62' WHERE key = 'version';
