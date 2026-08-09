-- Platform volumes — named, shareable trees of files (docs/fs-caps.md).
--
-- A volume is a platform object, not a grain: a plain directory under
-- data/volumes/<id>, served as fs.v1 platform-side (the ShelfImpl
-- pattern), with an owner capability parented to the owner's root cap
-- so account suspension cascades. Sharing — to a user or to a grain —
-- is an ordinary capability row on the volume object chained under the
-- granter's own cap; a grain-share (offer_interface = 'fs.v1') lands
-- in the grain's Self.held() stash, and, when its logical names a
-- manifest requires slot with `mount:`, becomes a bind mount in the
-- grain's sandbox (ro unless the grant carries 'write').
--
-- No item table and no access leg: unlike shelves, a volume conducts
-- access to nothing but itself, so ordinary cap rows + is_severed are
-- the whole story.
CREATE TABLE volumes (
    id          TEXT PRIMARY KEY,
    owner_id    TEXT NOT NULL REFERENCES users(id),
    name        TEXT NOT NULL,
    -- The owner's capability row on this volume (subject = owner,
    -- object = volume, logical = 'owner'). Every share chains under a
    -- holder's cap, so severing this suspends the whole volume.
    owner_cap   TEXT NOT NULL REFERENCES capabilities(id),
    -- Storage ceiling in bytes; 0 = no quota configured. Enforcement
    -- is deferred (docs/fs-caps.md, quotas ladder) — the column exists
    -- so fs.v1 quota() has an answer from day one.
    quota_bytes INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

UPDATE schema_meta SET value = '46' WHERE key = 'version';
