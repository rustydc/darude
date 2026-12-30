-- Outstanding invitations reserve the handle until acceptance or explicit
-- revocation. Never bring an already expired bearer secret back to life.
DELETE FROM account_invites WHERE expires_at <= unixepoch('subsec') * 1000;
DROP TRIGGER reserve_invited_handle;
ALTER TABLE account_invites DROP COLUMN expires_at;
CREATE TRIGGER reserve_invited_handle BEFORE INSERT ON users
WHEN EXISTS (SELECT 1 FROM account_invites WHERE handle = NEW.handle)
BEGIN
    SELECT RAISE(ABORT, 'This username is reserved by a pending invitation.');
END;

-- No capability exists until redemption. A new invitation for the same
-- handle cannot inherit shares from a revoked one.
CREATE TABLE pending_grain_shares (
    id TEXT PRIMARY KEY,
    invite_id TEXT NOT NULL REFERENCES account_invites(id) ON DELETE CASCADE,
    instance_id TEXT NOT NULL REFERENCES app_instances(id) ON DELETE CASCADE,
    shared_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    parent_id TEXT REFERENCES capabilities(id) ON DELETE CASCADE,
    offerer_username TEXT NOT NULL,
    rights_json TEXT NOT NULL,
    display_tag TEXT,
    UNIQUE (invite_id, instance_id, shared_by, offerer_username)
);
CREATE INDEX pending_grain_shares_instance ON pending_grain_shares(instance_id);

UPDATE schema_meta SET value = '59' WHERE key = 'version';
