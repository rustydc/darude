-- Existing launcher credentials covered named shelves only.
ALTER TABLE launcher_devices ADD COLUMN include_home INTEGER NOT NULL DEFAULT 0;

-- Only the browser session can authorize a device to receive calls.
-- Bind consent to the user's grant. Re-sharing doesn't reactivate an old grant.
CREATE TABLE launcher_call_grants (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL REFERENCES launcher_devices(id) ON DELETE CASCADE,
    instance_id TEXT NOT NULL REFERENCES app_instances(id) ON DELETE CASCADE,
    grant_id TEXT NOT NULL REFERENCES capabilities(id) ON DELETE CASCADE,
    UNIQUE(device_id, instance_id)
);
UPDATE schema_meta SET value = '65' WHERE key = 'version';
