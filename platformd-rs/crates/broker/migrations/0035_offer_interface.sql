-- Delivery metadata: which of the source's exported interfaces this
-- grant vends into the receiver (the OpaqueCap's type). Written by
-- the powerbox offer path; read by replay-on-ready so re-delivery
-- carries WHAT WAS GRANTED instead of re-deriving a default from the
-- manifest (which silently swapped the tool for explicitly-pinned
-- offers, e.g. accept_cap chaining). Presentation state like
-- offer_label — NOT authorization: rights stay grain-level
-- (migration 0012), and the sever walk doesn't read it. NULL for
-- non-offer grants and rows minted before this migration (readers
-- fall back to the grain's declared api).
ALTER TABLE capabilities ADD COLUMN offer_interface TEXT;

UPDATE schema_meta SET value = '35' WHERE key = 'version';
