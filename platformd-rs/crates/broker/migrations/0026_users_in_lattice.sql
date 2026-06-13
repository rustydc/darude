-- Users join the capability lattice.
--
-- Until now a human's authority lived partly outside the membrane:
-- ownership was a bare row in instance_owners, and only *shares* were
-- capability rows. That split is why the share access check could rot
-- independently of the membrane (the 0012 interface regression), and
-- it left every user an un-severable root of authority.
--
-- Now every user has a root capability (logical = 'user-root',
-- subject = object = the user, no parent), minted at signup, and
-- ownership is an ordinary capability row (logical = 'owner',
-- rights '["owner"]') parented to that root. Severing a user's root
-- transitively cuts everything they own — and since shares and
-- powerbox introductions chain under the granter's own cap on the
-- grain, everything they delegated dies with it.
--
-- instance_owners survives as a read-only VIEW over the owner caps so
-- existing display joins keep working; writes go through
-- owners::set_owner, which severs/mints caps. The view reflects only
-- direct revocation (revoked_at) — transitive severs are caught, as
-- everywhere else, by Broker::is_severed at access-check time.

-- 1. A root cap for every existing user.
INSERT INTO capabilities (id, subject_id, object_id, rights_json, parent_id, logical, created_at)
SELECT lower(hex(randomblob(16))), u.id, u.id, '["root"]', NULL, 'user-root', u.created_at
FROM users u;

-- 2. Ownership rows become owner caps parented to the owner's root.
INSERT INTO capabilities (id, subject_id, object_id, rights_json, parent_id, logical, created_at)
SELECT lower(hex(randomblob(16))), io.user_id, io.instance_id, '["owner"]',
       (SELECT c.id FROM capabilities c
         WHERE c.subject_id = io.user_id AND c.logical = 'user-root'),
       'owner', io.created_at
FROM instance_owners io;

-- 3. Replace the table with a compatibility view.
DROP TABLE instance_owners;
CREATE VIEW instance_owners (instance_id, user_id, created_at) AS
SELECT object_id, subject_id, created_at FROM capabilities
WHERE logical = 'owner' AND revoked_at IS NULL;

UPDATE schema_meta SET value = '26' WHERE key = 'version';
