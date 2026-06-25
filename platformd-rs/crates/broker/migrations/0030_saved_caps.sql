-- Saved caps — the holder<->token registry for durable held caps
-- (docs/durable-held-caps.md).
--
-- When a grain saves a cap it RECEIVED, Persistent.save() forwards to
-- the provider, so the sturdy_refs row's owner_subject is the PROVIDER,
-- not the holder. This table records that the HOLDER holds that token,
-- so the platform can re-vend a durable wrapper for it at the holder's
-- next handshake, and so a delivery can find the holder.
--
-- Each row also carries the SINK's WAKEUP POLICY — the notify target's
-- tolerance for being woken (it bears the cold-boot cost, so it sets the
-- policy and the platform enforces it):
--   immediate  — wake + deliver on every fire (coalesced batch)
--   debounce   — wake at most once per policy_interval_ms
--   digest     — wake once per policy_interval_ms if anything is pending
--   piggyback  — never wake; deliver pending on the holder's next handshake
-- On a fire the platform overwrites pending_payload (latest cursor wins —
-- coalescing falls out) and routes delivery per policy.
--
-- Lifecycle: a row is created when save() returns a token THROUGH a
-- caretaker, and deleted on forget() (or when the underlying sturdy_ref
-- is severed/gone). No FK cascade — the code deletes both sides.

CREATE TABLE saved_caps (
  holder_id          TEXT NOT NULL,                     -- grain that saved + holds the token
  token              TEXT NOT NULL,                     -- sturdy_refs.token it holds
  policy_kind        TEXT NOT NULL DEFAULT 'immediate', -- immediate|debounce|digest|piggyback
  policy_interval_ms INTEGER,                           -- debounce/digest period; else NULL
  pending_payload    BLOB,                              -- latest coalesced fire payload; NULL = nothing pending
  last_delivered_at  INTEGER,                           -- epoch millis of last delivery
  created_at         INTEGER NOT NULL,
  PRIMARY KEY (holder_id, token)
);

CREATE INDEX saved_caps_holder ON saved_caps(holder_id);

UPDATE schema_meta SET value = '30' WHERE key = 'version';
