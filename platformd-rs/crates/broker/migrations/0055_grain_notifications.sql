-- Device registration and grain consent are independent. No implicit opt-ins.
-- Bind consent to the grant so a revoked share cannot revive on a fresh invite.
CREATE TABLE grain_notifications (
    instance_id      TEXT NOT NULL REFERENCES app_instances(id) ON DELETE CASCADE,
    user_id          TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    grant_id         TEXT NOT NULL REFERENCES capabilities(id) ON DELETE CASCADE,
    guest_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    PRIMARY KEY (instance_id, user_id)
);
CREATE INDEX grain_notifications_user ON grain_notifications(user_id);
CREATE INDEX grain_notifications_session ON grain_notifications(guest_session_id)
    WHERE guest_session_id IS NOT NULL;

UPDATE schema_meta SET value = '55' WHERE key = 'version';
