#!/bin/bash
# In-image launcher for the Outline grain (runtime: image; see darude.app.yaml).
#
#   1. bring up an embedded PGlite Postgres on loopback 127.0.0.1:5432 via
#      pglite-server.mjs (data dir under DARUDE_STATE_DIR/pgdata, sealed into the
#      template). No bundled PostgreSQL server.
#   2. bring up an EPHEMERAL redis (persistence off) on a unix socket under the
#      run dir — Outline needs it for its Bull queue + websocket/collab pub-sub,
#      but none of it is a source of truth, so it is never templated and is wiped
#      on every wake.
#   3. run Outline's sequelize migrations (no-op on a cloned template, the full
#      chain on a fresh/template build).
#   4. launch Outline (single combined process: web + websocket + collaboration +
#      worker) on 127.0.0.1:3000. The static ingress bridge (manifest `port:
#      3000`) binds $DARUDE_HTTP_SOCKET and forwards to it, websocket upgrades
#      included.
#
# Auth: SSO is off (no provider env set); the bundled `proxy` plugin trusts the
# X-Darude-* identity headers and find-or-creates the matching Outline user in
# the single team (PROXY_AUTH_ENABLED=true below).

set -e

# In-image PATH: bundled node + redis-server at /usr/bin, busybox coreutils at /bin.
export PATH="/usr/bin:/bin:${PATH:-}"

APP=/app
UPSTREAM="$APP/upstream"
PORT=3000
NODE_BIN="${OUTLINE_NODE_BIN:-node}"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "outline: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -d "$UPSTREAM/node_modules" ] || [ ! -d "$UPSTREAM/build" ]; then
  echo "outline: upstream not built at $UPSTREAM (rebuild the image: apps/outline/fetch.sh)." >&2
  exit 1
fi

# --- state / run split -------------------------------------------------------
# state/ is sealed into the template: the PGlite data dir (schema + migrations)
# and uploaded files. run/ is never sealed: per-instance secrets and the redis
# socket. See docs/grain-templates.md.
STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"
RUN_DIR="$(dirname "${DARUDE_SESSION_SOCKET:-/darude/run/session.sock}")"
mkdir -p "$STATE_DIR/pgdata" "$STATE_DIR/uploads" "$RUN_DIR"

# Per-instance secrets live in run/ so clones never share a cookie/encryption
# key (generate-if-absent → survives restart, fresh per clone). SECRET_KEY and
# UTILS_SECRET are required for Outline to boot; the session cookie itself is
# signed per-user (User.jwtSecret), so these are not template-sensitive beyond
# "must not be shared across instances".
secret() { # <name> -> echoes a stable per-instance 64-hex secret
  local f="$RUN_DIR/$1"
  [ -s "$f" ] || head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$f"
  cat "$f"
}
SECRET_KEY="$(secret outline-secret-key)"
UTILS_SECRET="$(secret outline-utils-secret)"

# --- 1. PGlite Postgres on loopback 5432 ------------------------------------
PGLITE_DATA_DIR="$STATE_DIR/pgdata" PGLITE_HOST=127.0.0.1 PGLITE_PORT=5432 \
  "$NODE_BIN" "$APP/pglite-server.mjs" &
PG_PID=$!
for _ in $(seq 1 120); do
  (echo > /dev/tcp/127.0.0.1/5432) 2>/dev/null && break
  kill -0 $PG_PID 2>/dev/null || { echo "outline: pglite exited before binding :5432" >&2; exit 1; }
  sleep 0.5
done

# --- 2. ephemeral redis (no persistence) ------------------------------------
REDIS_SOCK="$RUN_DIR/redis.sock"
redis-server --unixsocket "$REDIS_SOCK" --port 0 \
  --save '' --appendonly no --maxmemory-policy noeviction \
  --daemonize no >/dev/null 2>&1 &
REDIS_PID=$!
for _ in $(seq 1 60); do
  [ -S "$REDIS_SOCK" ] && break
  kill -0 $REDIS_PID 2>/dev/null || { echo "outline: redis exited before binding socket" >&2; exit 1; }
  sleep 0.25
done

# --- 3. Outline env ----------------------------------------------------------
cd "$UPSTREAM"
# Public URL: the grain is served at a dynamic per-instance host. DARUDE_GRAIN_URL
# is the platform-provided absolute URL when known; fall back to localhost.
export URL="${DARUDE_GRAIN_URL:-http://localhost:$PORT}"
export PORT="$PORT"
export NODE_ENV=production
export SECRET_KEY UTILS_SECRET
export DATABASE_URL="postgres://outline@127.0.0.1:5432/postgres"
export PGSSLMODE=disable
export REDIS_URL="redis+unix://$REDIS_SOCK"
# Local filesystem attachments rooted in state/ — no S3/MinIO (FILE_STORAGE=local).
export FILE_STORAGE=local
export FILE_STORAGE_LOCAL_ROOT_DIR="$STATE_DIR/uploads"
export FILE_STORAGE_UPLOAD_MAX_SIZE=${FILE_STORAGE_UPLOAD_MAX_SIZE:-262144000}
# Single combined process (the Outline default), plus cron for scheduled jobs.
export SERVICES="collaboration,websockets,worker,web,cron"
# Trusted-header auth (the proxy plugin); no SSO providers configured.
export PROXY_AUTH_ENABLED=true
export FORCE_HTTPS=false
export ENABLE_UPDATES=false
export TELEMETRY=false

# --- 4. migrate (full chain on template build; no-op on a cloned instance) ---
# sequelize-cli picks the no-SSL config block via NODE_ENV; PGlite has no TLS.
echo "outline: running migrations..." >&2
NODE_ENV=production-ssl-disabled "$UPSTREAM/node_modules/.bin/sequelize" db:migrate

# --- 5. launch Outline -------------------------------------------------------
"$NODE_BIN" "$UPSTREAM/build/server/index.js" &
SERVER_PID=$!
for _ in $(seq 1 240); do
  (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null && break
  kill -0 $SERVER_PID 2>/dev/null || { echo "outline: server exited before binding :$PORT" >&2; exit 1; }
  sleep 0.5
done

echo "outline: up (pglite=$PG_PID redis=$REDIS_PID server=$SERVER_PID) on :$PORT" >&2

# Clean shutdown: a platform SIGTERM (hibernation, template-build stop) must end
# in exit 0. Stopping PGlite/redis cleanly lets clones boot without recovery; the
# pglite-server traps SIGTERM itself to flush its data dir.
cleanup() {
  kill $SERVER_PID $REDIS_PID $PG_PID 2>/dev/null || true
}
on_term() {
  cleanup
  wait $PG_PID 2>/dev/null || true
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

wait -n $SERVER_PID $REDIS_PID $PG_PID
cleanup
exit 0
