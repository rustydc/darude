-- A NULL port is an explicit denial, including for operator-approved defaults.
CREATE TABLE udp_ingress (
    instance_id TEXT NOT NULL REFERENCES app_instances(id) ON DELETE CASCADE,
    slot TEXT NOT NULL,
    port INTEGER UNIQUE CHECK (port BETWEEN 1024 AND 65535),
    automatic INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (instance_id, slot)
);
CREATE TRIGGER udp_release AFTER UPDATE OF deleted_at ON app_instances
WHEN NEW.deleted_at IS NOT NULL BEGIN
    DELETE FROM udp_ingress WHERE instance_id = NEW.id;
END;

UPDATE schema_meta SET value = '57' WHERE key = 'version';
