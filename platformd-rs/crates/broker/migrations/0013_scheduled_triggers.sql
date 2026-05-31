-- Scheduled triggers — the clock-driven fire table. The ONLY platform-
-- held trigger state: event subscriptions live on source grains, not
-- here. Each row says "at fire_at, restore `token` to a Trigger and
-- call trigger(payload)". Repeating rows re-arm fire_at; one-shots are
-- deleted after firing.
--
-- `token` is a saved-Trigger SturdyRef (sturdy_refs.token), owned by the
-- TARGET grain. The scheduler restores it privileged at fire time, so
-- this row's `owner_subject` (the scheduling grain) differs from the
-- token's owner. Authorization to keep firing is the parent_cap_id sever
-- walk, same chain sturdy_refs and capabilities use: revoke an ancestor
-- and the scheduled fire stops (and the row is dropped).
--
-- `payload` is a serialized TriggerValue, data-only — a live cap can't be
-- durably stored, so the cap arm is rejected at schedule time.

CREATE TABLE scheduled_triggers (
  id             TEXT PRIMARY KEY,    -- random; doubles as the cancel handle
  token          TEXT NOT NULL,       -- saved Trigger to fire (sturdy_refs.token)
  payload        BLOB,                -- serialized TriggerValue, data-only
  fire_at        INTEGER NOT NULL,    -- next fire, epoch millis
  repeat_ms      INTEGER,             -- NULL = one-shot; else re-arm fire_at += repeat_ms
  owner_subject  TEXT NOT NULL,       -- scheduling instance; gates cancel()
  parent_cap_id  TEXT REFERENCES capabilities(id),  -- sever => stop firing + delete
  created_at     INTEGER NOT NULL,
  last_fired_at  INTEGER
);

CREATE INDEX scheduled_triggers_due   ON scheduled_triggers(fire_at);
CREATE INDEX scheduled_triggers_owner ON scheduled_triggers(owner_subject);

UPDATE schema_meta SET value = '13' WHERE key = 'version';
