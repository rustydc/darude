-- Device passwords only authenticate the reserved client endpoint on one
-- grain host. A replacement share must never reactivate an old password.
CREATE TABLE device_passwords (
    id TEXT PRIMARY KEY,
    digest BLOB NOT NULL UNIQUE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    instance_id TEXT NOT NULL REFERENCES app_instances(id) ON DELETE CASCADE,
    cap_id TEXT NOT NULL REFERENCES capabilities(id) ON DELETE CASCADE,
    rights_json TEXT NOT NULL,
    label TEXT NOT NULL
);
CREATE INDEX device_passwords_by_user ON device_passwords(user_id, instance_id);
UPDATE schema_meta SET value = '61' WHERE key = 'version';
