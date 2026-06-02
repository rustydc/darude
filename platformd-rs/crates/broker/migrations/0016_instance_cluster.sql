-- Multi-grain apps + multiple launches: each instance records the
-- instance that "parents" it within its launch — derived from the
-- package wiring (the sibling that consumes this grain via `from:` /
-- `offer_to`), falling back to the package's default grain. A launch's
-- face grain (and a standalone single-grain app) has NULL parent_id, so
-- it's a ROOT. A spawned subagent's parent is its spawner.
--
-- The shell renders the forest: roots are top-level apps, descendants
-- nest under them. Two launches of the same package are two roots, so
-- they no longer collapse together. Legacy rows are NULL (roots).

ALTER TABLE app_instances ADD COLUMN parent_id TEXT;

UPDATE schema_meta SET value = '16' WHERE key = 'version';
