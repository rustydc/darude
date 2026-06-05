-- Audit coalescing columns.
--
-- Repeated identical events — same (caretaker, subject, session,
-- interface, operation, status, error) — are collapsed at flush time
-- into a single row carrying a count and a [ts, last_ts] time range,
-- instead of one row per call. `event_count` is how many calls the row
-- represents; `last_ts` is the most recent occurrence (NULL on legacy
-- rows and singletons — readers treat it as == ts).

ALTER TABLE audit_events ADD COLUMN event_count INTEGER NOT NULL DEFAULT 1;
ALTER TABLE audit_events ADD COLUMN last_ts INTEGER;

UPDATE schema_meta SET value = '21' WHERE key = 'version';
