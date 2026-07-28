-- Named, shareable shelves — labeled collections of grains.
--
-- Distinct from `shelf_entries` (0031), which is per-user presentation
-- state over the DERIVED home shelf. A named shelf is an explicit
-- platform object: it has an owner, an owner capability (parented to
-- the owner's root cap, so account suspension cascades), and items that
-- each ride the authority the adder held at add time.
--
-- Access through a shelf is never materialized: the shelf leg of
-- owners::check_app_access_full evaluates, per request,
--   holder's live shelf cap ∧ item row present ∧ item's authority cap alive
-- so unsharing the shelf, removing an item, or the adder losing their
-- own grant each revoke with no per-holder bookkeeping (the same
-- live-walk discipline as sever chains and spawned-grain ancestors).
CREATE TABLE shelves (
    id         TEXT PRIMARY KEY,
    owner_id   TEXT NOT NULL REFERENCES users(id),
    name       TEXT NOT NULL,
    -- The owner's capability row on this shelf (subject = owner,
    -- object = shelf, logical = 'owner'). Every share chains under a
    -- holder's cap, so severing this suspends the whole shelf.
    owner_cap  TEXT NOT NULL REFERENCES capabilities(id),
    created_at INTEGER NOT NULL
);

CREATE TABLE shelf_items (
    id            TEXT PRIMARY KEY,
    shelf_id      TEXT NOT NULL REFERENCES shelves(id),
    instance_id   TEXT NOT NULL REFERENCES app_instances(id),
    -- The item's label — an edge name, frozen at add time (same
    -- doctrine as capabilities.offer_label). Grains have no name;
    -- every reference to one carries its own.
    label         TEXT NOT NULL,
    -- Rights this item conveys, chosen at add time as a subset of the
    -- adder's own (never 'owner'). Effective rights at check time are
    -- additionally intersected with the authority cap's live rights,
    -- so later attenuation of the adder's grant attenuates the shelf.
    rights_json   TEXT NOT NULL DEFAULT '[]',
    -- The adder's capability on the grain at add time. The item is
    -- live iff this cap survives is_severed — the adder losing their
    -- own access takes the item with it, transitively.
    authority_cap TEXT NOT NULL REFERENCES capabilities(id),
    position      INTEGER NOT NULL DEFAULT 0,
    added_by      TEXT NOT NULL REFERENCES users(id),
    created_at    INTEGER NOT NULL,
    UNIQUE (shelf_id, instance_id)
);

CREATE INDEX shelf_items_instance ON shelf_items(instance_id);

UPDATE schema_meta SET value = '38' WHERE key = 'version';
