-- Content digest for a package: the forgery-resistant identity an admin
-- privileged-isolation grant references (see 0023). `resolved_commit` is
-- git-ref based and not every package is from git, so the digest is a
-- separate, stable hash of the resolved package. NULL until computed/
-- backfilled; a NULL digest can never match a grant (fail safe → gVisor).
ALTER TABLE app_packages ADD COLUMN content_digest TEXT;

UPDATE schema_meta SET value = '22' WHERE key = 'version';
