-- Durable fs.v1 watch registrations on platform volumes (docs/fs-caps.md).
--
-- The pull half (changesSince) is stateless; this is the push half. A
-- consumer grain calls fs.v1 watch(notifyMe) on a volume cap; the
-- platform save()s the Trigger (creating a sturdy_ref + saved_cap like
-- any durable subscription) and records the registration here so a
-- host-side poller can fire it on change and re-arm across a platform
-- restart. `token` is the sturdy_ref token from save(); `root_path` is
-- the absolute path of the watched subtree (the cap's root — a subtree
-- cap from openDir watches only beneath it). Deleting the row (Watch.stop
-- or the volume's deletion) ends the watch; the sturdy_ref/saved_cap are
-- forgotten alongside it.
CREATE TABLE volume_watches (
    token      TEXT PRIMARY KEY,
    volume_id  TEXT NOT NULL,
    root_path  TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX volume_watches_volume ON volume_watches(volume_id);

UPDATE schema_meta SET value = '47' WHERE key = 'version';
