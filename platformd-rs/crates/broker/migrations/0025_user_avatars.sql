-- User avatar images, stored in the control plane (not as an external URL).
--
-- An external avatar URL would defeat the platform's privacy posture: a
-- grain — or the shell — rendering <img src="https://third-party/..."> would
-- leak the viewer's IP and the grain's existence to that third party. So we
-- keep the bytes here and serve them ourselves.
--
-- Two read paths:
--   * shell: GET /api/me/avatar and /api/users/{id}/avatar (session-authed,
--     real user id).
--   * grains: <img src="/_darude/avatar/{opaque-id}.webp"> where {opaque-id}
--     is the per-instance X-Darude-User-Id the grain already holds. The proxy
--     intercepts that path and serves the bytes itself, so the grain process
--     never receives the request and cannot hash the pixels to re-link a user
--     across grains. The per-instance id also means two grains embed
--     different URLs for the same user, so the URLs don't correlate either.
CREATE TABLE user_avatars (
  user_id      TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  content_type TEXT NOT NULL,
  bytes        BLOB NOT NULL,
  updated_at   INTEGER NOT NULL
);

UPDATE schema_meta SET value = '25' WHERE key = 'version';
