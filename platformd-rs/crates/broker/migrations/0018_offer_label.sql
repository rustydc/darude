-- Persist the powerbox offer label (the per-offer override, else the
-- source grain's display name) on the capability row, so the
-- replay-on-Ready path re-delivers the OpaqueCap under the SAME label as
-- the original offer. Receivers that key on the label (the grist bridge
-- maps it to a tool handle) then dedup the initial delivery and every
-- replay into one cap instead of one-per-label. NULL for grants with no
-- offer label (auto-offers, cluster wires, share links).
ALTER TABLE capabilities ADD COLUMN offer_label TEXT;

UPDATE schema_meta SET value = '18' WHERE key = 'version';
