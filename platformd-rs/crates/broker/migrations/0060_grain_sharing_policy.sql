-- New grains start with owner-only guest invitations and signups. Keep
-- existing collaborators' ability to issue links until the owner changes it.
ALTER TABLE app_instances ADD COLUMN guest_links TEXT NOT NULL DEFAULT 'owner'
    CHECK (guest_links IN ('disabled', 'owner', 'allowed'));
ALTER TABLE app_instances ADD COLUMN signup_links TEXT NOT NULL DEFAULT 'owner'
    CHECK (signup_links IN ('disabled', 'owner', 'allowed'));
UPDATE app_instances SET guest_links = 'allowed', signup_links = 'allowed';

-- A guest can't invite more guests or create accounts through old links.
UPDATE share_tokens SET allow_anonymous = 0, allow_signup = 0
WHERE created_by IN (SELECT id FROM users WHERE is_anonymous = 1);

UPDATE schema_meta SET value = '60' WHERE key = 'version';
