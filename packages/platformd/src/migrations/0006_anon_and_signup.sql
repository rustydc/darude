-- Anonymous redemption + signup-via-share-link.
--
-- A share link can be marked allow_anonymous and/or allow_signup. The
-- /shared/<token> handler branches on these:
--
--   allow_anonymous: logged-out visitor gets an ephemeral anonymous user
--     row (is_anonymous=1, no creds) plus a session bound to that grain.
--     The opaque X-Aistorm-User-Id is still derived per-instance so
--     unlinkability is preserved across grains.
--
--   allow_signup: logged-out visitor is offered a signup form. On submit
--     we create a real user (is_anonymous=0), log them in, and redeem.
--
-- Anonymous users grow unbounded in this schema; cleanup is deferred (see
-- README open items). Anonymous rows have NO user_credentials entries.

ALTER TABLE users ADD COLUMN is_anonymous INTEGER NOT NULL DEFAULT 0;
ALTER TABLE share_tokens ADD COLUMN allow_anonymous INTEGER NOT NULL DEFAULT 0;
ALTER TABLE share_tokens ADD COLUMN allow_signup INTEGER NOT NULL DEFAULT 0;

UPDATE schema_meta SET value = '6' WHERE key = 'version';
