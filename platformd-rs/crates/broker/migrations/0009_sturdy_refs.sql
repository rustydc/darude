-- SturdyRefs — durable record of every saveable token.
--
-- A grain that holds a cap can call `Persistent.save()` to mint a
-- token. That token is just a random opaque string; what it means is
-- recorded here. Later, restore(token) looks up the row and (after
-- ownership / sever checks) returns a fresh caretaker.
--
-- Lookup is by token (PK). Revocation is enforced by walking the
-- broker capability chain via parent_cap_id: if any ancestor is
-- severed, restore refuses. Restore does NOT delete the row — the
-- token's bytes remain valid until the underlying grant is gone.

CREATE TABLE sturdy_refs (
  token          TEXT PRIMARY KEY,        -- url-safe base64 of 32 random bytes
  provider_id    TEXT NOT NULL,           -- target grain instance
  interface      TEXT NOT NULL,           -- capnp interface name
  -- For main-cap refs this is NULL. Phase 3 will populate it with the
  -- grain-internal opaque save-data for sub-object caps.
  object_id      TEXT,
  -- The owning grain's instance id. Restore must be called by an
  -- instance whose owner matches, OR (in future) by an instance that
  -- holds a delegated cap to the token.
  owner_subject  TEXT NOT NULL,
  -- The broker capability row that authorized this save. The
  -- restore-time sever walk traverses this chain — revoking any
  -- ancestor disables the token.
  parent_cap_id  TEXT REFERENCES capabilities(id),
  created_at     INTEGER NOT NULL,
  last_used_at   INTEGER
);

CREATE INDEX sturdy_refs_provider  ON sturdy_refs(provider_id);
CREATE INDEX sturdy_refs_owner     ON sturdy_refs(owner_subject);

UPDATE schema_meta SET value = '9' WHERE key = 'version';
