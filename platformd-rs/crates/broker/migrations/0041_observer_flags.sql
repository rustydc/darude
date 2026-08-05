-- Per-grant observer flags (docs/audit.md). Both default off, so an
-- observer attached before this migration keeps the lean fire-only behavior.
--
--   observer_capture: include a redacted JSON snapshot of the call's params
--   and results in the fired Exercise. Caps are always rendered as
--   placeholders — never live references — so capture enriches the
--   descriptor without ever handing the observer authority.
--
--   observer_gate: consult the observer BEFORE the forward (observer.v1
--   gate) and refuse the call if it vetoes. Puts the observer grain in the
--   synchronous call path, so it is opt-in and separate from fire.
ALTER TABLE capabilities ADD COLUMN observer_capture INTEGER NOT NULL DEFAULT 0;
ALTER TABLE capabilities ADD COLUMN observer_gate INTEGER NOT NULL DEFAULT 0;

UPDATE schema_meta SET value = '41' WHERE key = 'version';
