-- Powerbox consent requests (docs/powerbox.md). A grain files a
-- request for an interface it was never wired with; the grain's owner
-- resolves it in the shell. Approval mints nothing here — it rides the
-- ordinary offer machinery (a broker grant chained under the
-- approver's own source access) — so this table is a QUEUE plus an
-- audit trail of consent decisions, never a source of authority.
CREATE TABLE powerbox_requests (
    id          TEXT PRIMARY KEY,
    instance_id TEXT NOT NULL REFERENCES app_instances(id),
    interface   TEXT NOT NULL,
    reason      TEXT NOT NULL DEFAULT '',
    label       TEXT NOT NULL DEFAULT '',
    slot        TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'approved', 'denied')),
    -- Filled at resolution: which grain the approver picked, and who
    -- decided.
    source_instance_id TEXT,
    resolved_by        TEXT,
    created_at  INTEGER NOT NULL,
    resolved_at INTEGER
);
CREATE INDEX powerbox_requests_instance ON powerbox_requests(instance_id);

UPDATE schema_meta SET value = '32' WHERE key = 'version';
