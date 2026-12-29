-- A forwarded Trigger can be revoked through either its original grant
-- or the grant used to register it. Only parent_id conveys authority.
ALTER TABLE capabilities ADD COLUMN callback_via TEXT;

UPDATE schema_meta SET value = '56' WHERE key = 'version';
