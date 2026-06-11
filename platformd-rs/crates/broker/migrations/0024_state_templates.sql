-- Grain state templates (docs/grain-templates.md): a sealed snapshot of a
-- grain's package-generic first-boot state, keyed by the package content
-- digest + grain id, cloned into new instances so they skip cold init
-- (initdb, migration chains). Status machine: 'building' (single-flight
-- claim) -> 'ready' (sealed; state_path is the immutable template dir) |
-- 'failed' (reclaimable: the next launch attempt re-claims and retries —
-- launches block on builds and fail loudly on a build failure, so there
-- is no cold-boot fallback). Rows for superseded digests are GC-able at
-- any time — clones never reference the template after creation (copy,
-- not overlay).
CREATE TABLE state_templates (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- package version this template is of
  grain_id        TEXT NOT NULL,        -- which grain within the package
  state_path      TEXT NOT NULL,        -- sealed template dir ('' until sealed)
  status          TEXT NOT NULL,        -- 'building' | 'ready' | 'failed'
  created_at      INTEGER NOT NULL,
  UNIQUE (content_digest, grain_id)
);

UPDATE schema_meta SET value = '24' WHERE key = 'version';
