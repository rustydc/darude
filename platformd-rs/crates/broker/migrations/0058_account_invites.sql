-- One outstanding link per username. Only the creator's response contains
-- the bearer secret. Revocation and redemption both delete the reservation.
CREATE TABLE account_invites (
    id TEXT PRIMARY KEY,
    handle TEXT NOT NULL UNIQUE,
    token_hash BLOB NOT NULL UNIQUE,
    created_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

-- Protect every way to make an account, including service accounts and
-- grain signups already hashing a password when the invite was issued.
-- Redemption deletes its own reservation in the same transaction.
CREATE TRIGGER reserve_invited_handle BEFORE INSERT ON users
WHEN EXISTS (SELECT 1 FROM account_invites
             WHERE handle = NEW.handle AND expires_at > unixepoch('subsec') * 1000)
BEGIN
    SELECT RAISE(ABORT, 'This username is reserved by a pending invitation.');
END;

UPDATE schema_meta SET value = '58' WHERE key = 'version';
