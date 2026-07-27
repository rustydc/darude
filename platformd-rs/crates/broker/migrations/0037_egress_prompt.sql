-- Prompt-mode egress: the domain ledger grows an approval state, and
-- instances grow an egress mode.
--
-- mode 'auto' (the default, and exactly yesterday's behavior): every
-- allowed contact self-approves on first use — the ledger is the audit
-- of those auto-approvals. mode 'prompt': a host the policy would
-- otherwise allow only because the manifest says "any host" is refused
-- until the instance's OWNER approves it — the proxy parks the domain
-- as pending, the owner gets pinged, and approval adds it to the
-- grain's effective allowlist. Auto is thus literally the
-- auto-approving version of the same flow: same rows, same approval
-- stamp, just no human in the loop.
--
-- approved_at/approved_by: who let this host through. 'auto' for
-- auto-mode first contacts, 'manifest' for hosts the manifest
-- allowlist sanctions, 'admin-grant' for private-egress literals, a
-- user id for an explicit owner/admin approval.
-- pending_at: stamped when the proxy refuses a contact awaiting
-- approval — distinguishes "waiting on the owner" from hosts that were
-- denied outright (SSRF, allowlist) and should never prompt anyone.
ALTER TABLE egress_domains ADD COLUMN approved_at INTEGER;
ALTER TABLE egress_domains ADD COLUMN approved_by TEXT;
ALTER TABLE egress_domains ADD COLUMN pending_at INTEGER;

-- Existing rows with allowed contacts were auto-approved at first use;
-- stamp that so flipping an instance to prompt mode doesn't re-ask for
-- domains it already talks to.
UPDATE egress_domains
   SET approved_at = first_seen, approved_by = 'auto'
 WHERE blocked_at IS NULL AND ok_count > 0;

-- Per-instance egress mode. Absent row = 'auto'. Same no-FK shape as
-- private_egress: a dangling row after instance deletion is inert.
CREATE TABLE egress_modes (
  instance_id  TEXT PRIMARY KEY,
  mode         TEXT NOT NULL,        -- 'auto' | 'prompt'
  set_by       TEXT NOT NULL,
  set_at       INTEGER NOT NULL
);

UPDATE schema_meta SET value = '37' WHERE key = 'version';
