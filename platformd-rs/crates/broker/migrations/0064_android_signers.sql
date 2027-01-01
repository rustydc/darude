-- Server-wide Digital Asset Links. A device login alone never vouches for
-- a build. Administrators register public signing certificate fingerprints.
CREATE TABLE android_signers (
    fingerprint TEXT PRIMARY KEY NOT NULL CHECK(length(fingerprint) = 95)
);
UPDATE schema_meta SET value = '64' WHERE key = 'version';
