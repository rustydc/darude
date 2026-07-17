-- Web Push subscriptions for the shell PWA. One row per (user, browser
-- push endpoint): the endpoint URL plus the subscription's two client
-- keys (p256dh: the browser's P-256 ECDH public key; auth: the 16-byte
-- auth secret), both base64url as the browser hands them over. The
-- endpoint is the capability here — anyone holding it can queue (opaque,
-- encrypted) messages to that browser — so rows live only in this table
-- and payloads are always encrypted to p256dh (RFC 8291). Rows are
-- pruned when the push service says the subscription is gone (404/410)
-- or the user unsubscribes.
CREATE TABLE push_subscriptions (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    endpoint   TEXT NOT NULL UNIQUE,
    p256dh     TEXT NOT NULL,
    auth       TEXT NOT NULL,
    user_agent TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX push_subscriptions_user ON push_subscriptions(user_id);

UPDATE schema_meta SET value = '34' WHERE key = 'version';
