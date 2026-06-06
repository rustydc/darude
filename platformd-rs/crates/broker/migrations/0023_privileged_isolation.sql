-- Admin-granted privileged (host-kernel) isolation. Default for every
-- package is gVisor; a row here opts a specific package CONTENT DIGEST into
-- a host-kernel tier ('bwrap' for process grains, 'compose' for podman
-- multi-container). Keyed on content_digest (never name/manifest — those
-- an untrusted author controls). Mirrors the capabilities-grant shape:
-- grant rows with a soft-revoke `revoked_at`; revoking falls the package
-- back to gVisor on its next launch. See docs/isolation-tiers.md.
CREATE TABLE privileged_isolation (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- the package this grant authorizes
  tier            TEXT NOT NULL,        -- 'bwrap' | 'compose'
  reason          TEXT NOT NULL,        -- admin's justification (UI + audit)
  granted_by      TEXT NOT NULL,        -- admin user id
  created_at      INTEGER NOT NULL,
  revoked_at      INTEGER               -- set on revoke
);

-- Fast "is this digest currently granted?" lookup at spawn time.
CREATE INDEX idx_privesc_digest_live
  ON privileged_isolation(content_digest)
  WHERE revoked_at IS NULL;

UPDATE schema_meta SET value = '23' WHERE key = 'version';
