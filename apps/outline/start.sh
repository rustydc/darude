#!/bin/bash
# In-image launcher for the Outline grain (runtime: image; see darude.app.yaml).
#
#   1. bring up a BUNDLED PostgreSQL on a unix socket under DARUDE_STATE_DIR —
#      Outline is Postgres-only and (unlike the SQLite ports) its driver needs a
#      real, multi-connection backend. The PGlite-over-pglite-socket attempt was
#      ruled out in the spike (pglite-socket can't serve Sequelize's pooled,
#      transactional workload — see README + pglite-socket-repro.mjs), so the
#      datastore is a real Postgres, the miniflux pattern.
#   2. bring up an EPHEMERAL redis (persistence off) on a unix socket under the
#      run dir — Outline needs it for its Bull queue + websocket/collab pub-sub,
#      none of which is a source of truth, so it is never templated/persisted.
#   3. run Outline's sequelize migrations (idempotent — SequelizeMeta tracks
#      applied; a no-op after first boot).
#   4. launch Outline (single combined process: web + websocket + collaboration +
#      worker + cron) on 127.0.0.1:3000. The static ingress bridge (manifest
#      `port: 3000`) binds $DARUDE_HTTP_SOCKET and forwards to it, websocket
#      upgrades included.
#   5. launch outline-bridge LAST — it dials $DARUDE_PLATFORM_SOCKET and
#      registers the outline.v1 capnp surface, so its registerGrain call is
#      readiness (and the template seal trigger), meaning "fully
#      provisioned".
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

STATE="${DARUDE_STATE_DIR:-/darude/state}"
PGDATA="$STATE/pgdata"
PGSOCK="$STATE/pg-run"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "outline: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -d "$UPSTREAM/node_modules" ] || [ ! -d "$UPSTREAM/build" ]; then
  echo "outline: upstream not built at $UPSTREAM (rebuild the image: apps/outline/fetch.sh)." >&2
  exit 1
fi

# --- Postgres privilege drop (verbatim from the miniflux port) ----------------
# Postgres' server binaries hard-refuse euid 0; an image grain starts as uid 0,
# so we drop to a real getpwuid-able uid (999, baked into the image's
# /etc/passwd) with setpriv. Under gVisor the setuid is virtualized to the
# target uid.
PGBIN=""
for _d in /usr/lib/postgresql/*/bin; do
  [ -x "$_d/initdb" ] && PGBIN="$_d"
done
if [ -z "$PGBIN" ] || [ ! -x "$PGBIN/initdb" ]; then
  echo "outline: bundled PostgreSQL not found under /usr/lib/postgresql/*/bin (rebuild the image)." >&2
  exit 1
fi
PG_UID="${OUTLINE_PG_UID:-999}"; PG_GID="$PG_UID"
pg_spawn() {
  if [ "$PG_METHOD" = setpriv ]; then
    setpriv --reuid "$PG_UID" --regid "$PG_GID" --clear-groups "$@" &
  else
    "$@" &
  fi
  PG_LAST_PID=$!
}
pg_run() { pg_spawn "$@"; wait "$PG_LAST_PID"; }
PG_METHOD=direct
if [ "$(id -u)" = "0" ]; then
  set +e
  got="$(setpriv --reuid "$PG_UID" --regid "$PG_GID" --clear-groups id -u 2>&1)"
  set -e
  if [ "$got" = "$PG_UID" ]; then
    PG_METHOD=setpriv
  else
    echo "outline: cannot drop to uid $PG_UID for Postgres (setpriv returned '$got')." >&2
    exit 1
  fi
fi
echo "outline: Postgres privilege-drop method: $PG_METHOD (uid $PG_UID)"

# --- 1. bring up bundled Postgres --------------------------------------------
mkdir -p "$STATE" "$PGSOCK" "$PGDATA"
if [ "$PG_METHOD" = "setpriv" ]; then
  chmod 700 "$PGDATA" 2>/dev/null || true
  # PGSOCK is owned by uid 999 (Postgres) but the uid-0 Outline/migrate process
  # must traverse it to reach the 0777 socket; keep it world-traversable
  # regardless of the grain's umask.
  chmod 755 "$PGSOCK" 2>/dev/null || true
  chown -R "$PG_UID:$PG_GID" "$PGDATA" "$PGSOCK" 2>/dev/null || true
fi
# Decide whether to initdb AS the Postgres uid (miniflux's fix): after the
# first boot pgdata is 0700 / uid-999, and the grain's uid-0 shell has no
# CAP_DAC_OVERRIDE — a root-side `[ -s PG_VERSION ]` can't stat the file,
# misreads a healthy cluster as absent, and initdb then refuses the non-empty
# dir on every wake. Run after the chown above so the probe uid can read it.
NEED_INITDB=0
pg_run test -s "$PGDATA/PG_VERSION" >/dev/null 2>&1 || NEED_INITDB=1
if [ "$NEED_INITDB" = 1 ]; then
  echo "outline: initializing Postgres data dir at $PGDATA ..."
  pg_run "$PGBIN/initdb" -D "$PGDATA" -U postgres --auth=trust -E UTF8 >/dev/null
fi
# Unix socket only; the grain is in an empty netns. jit=off (no LLVM runtime
# bundled).
pg_spawn "$PGBIN/postgres" -D "$PGDATA" -k "$PGSOCK" -c listen_addresses='' -c jit=off
PG_PID=$PG_LAST_PID
# Is Postgres still running? Look in /proc instead of using `kill -0`: it runs as
# another uid and the grain has no CAP_KILL, so `kill -0` always fails and made
# a slow start look like a crash. bash reaps its children, so a dead one is gone.
pg_alive() { [ -d "/proc/$PG_PID" ]; }
sleep 2
for _ in $(seq 1 120); do
  "$PGBIN/pg_isready" -h "$PGSOCK" -U postgres >/dev/null 2>&1 && break
  pg_alive || { echo "outline: Postgres exited before ready" >&2; exit 1; }
  sleep 0.5
done
# Create the outline database once (idempotent). Connect as the postgres
# superuser so migrations can CREATE EXTENSION (uuid-ossp, pg_trgm, unaccent).
"$PGBIN/createdb" -h "$PGSOCK" -U postgres outline 2>/dev/null || true

# --- 2. ephemeral redis (no persistence) -------------------------------------
# Unix socket under run/ (faster than loopback TCP, and TCP-disabled with
# --port 0). Outline passes REDIS_URL straight to `new Redis(url)`; ioredis 5
# treats a bare socket PATH as a unix socket (sets options.path) — verified incl.
# pub/sub. Nothing in Outline does new URL(REDIS_URL), so a bare path is safe.
# Redis runs as the grain's uid 0, so the socket it owns is reachable by Outline
# (uid 0) with no perm dance. --save '' / --appendonly no => nothing on disk.
RUN_DIR="${DARUDE_RUN_DIR:-/darude/run}"
mkdir -p "$RUN_DIR"
REDIS_SOCK="$RUN_DIR/redis.sock"
redis-server --unixsocket "$REDIS_SOCK" --port 0 \
  --save '' --appendonly no --maxmemory-policy noeviction --daemonize no >/dev/null 2>&1 &
REDIS_PID=$!
for _ in $(seq 1 60); do
  [ -S "$REDIS_SOCK" ] && break
  kill -0 $REDIS_PID 2>/dev/null || { echo "outline: redis exited before binding socket" >&2; exit 1; }
  sleep 0.25
done

# --- 3. per-instance secrets in run/ (never sealed) --------------------------
secret() { local f="$RUN_DIR/$1"; [ -s "$f" ] || head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$f"; cat "$f"; }
SECRET_KEY="$(secret outline-secret-key)"
UTILS_SECRET="$(secret outline-utils-secret)"

# --- 4. Outline env ----------------------------------------------------------
cd "$UPSTREAM"
# libpq/pg connection string over the unix socket (host= as a query param).
#
# The `localhost` authority is a PLACEHOLDER and is never dialed — Sequelize v6
# overrides it with the `?host=` query param specifically so domain sockets are
# expressible (lib/sequelize.js: "Allow host query argument to override the url
# host"), which is what points pg at $PGSOCK/.s.PGSQL.5432.
#
# It cannot be omitted, though the socket-only form `postgres://postgres@/outline`
# parses fine: Outline validates DATABASE_URL through its own IsDatabaseUrl
# (server/utils/validators.ts), which slices the authority out by hand and
# rejects an empty one — an authority-less URL dies at boot with
# "DATABASE_URL must be a URL address" before the server ever binds :3000.
PG_URL="postgres://postgres@localhost/outline?host=$PGSOCK"
export URL="${DARUDE_GRAIN_URL:-http://localhost:$PORT}"
export PORT NODE_ENV=production
export SECRET_KEY UTILS_SECRET
export DATABASE_URL="$PG_URL"
export PGSSLMODE=disable
export REDIS_URL="$REDIS_SOCK"
export FILE_STORAGE=local
export FILE_STORAGE_LOCAL_ROOT_DIR="$STATE/uploads"
export FILE_STORAGE_UPLOAD_MAX_SIZE="${FILE_STORAGE_UPLOAD_MAX_SIZE:-262144000}"
export SERVICES="collaboration,websockets,worker,web,cron"
export PROXY_AUTH_ENABLED=true
export FORCE_HTTPS=false ENABLE_UPDATES=false TELEMETRY=false
mkdir -p "$STATE/uploads"

# --- 5. migrate (full chain on first boot; no-op after) ----------------------
# Real Postgres, so Sequelize's pooled/transactional migrate works (the
# pglite-socket blocker is gone). sequelize-cli picks the no-SSL config block.
#
# DATABASE_URL is stripped for THIS invocation only: sequelize-cli has its
# own URL parser (unlike the Sequelize constructor the server uses) that
# drops the `?host=<socket dir>` query param and falls back to TCP
# localhost:5432 — which is EAI_AGAIN in this rootfs (no /etc/hosts) and
# ECONNREFUSED anywhere else (listen_addresses=''). Without the URL,
# server/config/database.js takes the discrete DATABASE_* vars, and a
# leading-slash DATABASE_HOST is a libpq socket DIRECTORY — verified: the
# CLI then dials $PGSOCK/.s.PGSQL.5432 directly, no name resolution.
# NODE_ENV stays `production` (some migrations shell out to scripts that
# boot Outline's env validator, which allows only the four standard
# values); the no-SSL config block is selected with sequelize-cli's
# --env flag instead — upstream's own pattern for exactly this.
echo "outline: running migrations..." >&2
NODE_ENV=production \
  env -u DATABASE_URL \
  DATABASE_HOST="$PGSOCK" DATABASE_NAME=outline DATABASE_USER=postgres \
  "$UPSTREAM/node_modules/.bin/sequelize" db:migrate --env production-ssl-disabled

# --- 6. launch Outline -------------------------------------------------------
"$NODE_BIN" "$UPSTREAM/build/server/index.js" &
SERVER_PID=$!
for _ in $(seq 1 240); do
  (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null && break
  kill -0 $SERVER_PID 2>/dev/null || { echo "outline: server exited before binding :$PORT" >&2; exit 1; }
  sleep 0.5
done
echo "outline: up (pg=$PG_PID redis=$REDIS_PID server=$SERVER_PID) on :$PORT" >&2

# --- 7. launch outline-bridge LAST -------------------------------------------
# It dials $DARUDE_PLATFORM_SOCKET and registers the outline.v1 capnp surface.
# Because it's launched after migrations + Outline is up, its registerGrain
# call is the platform's readiness signal AND the template-build seal trigger
# ("ready" = fully provisioned). Per session it mints an Outline token via /auth/proxy on
# loopback (Outline is up by now). Optional: if the binary is missing the HTTP UI
# still works; we just don't provide outline.v1.
BRIDGE="$APP/bin/outline-bridge"
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
  BRIDGE_PID=$!
else
  echo "outline: outline-bridge missing at $BRIDGE; outline.v1 will not be provided." >&2
  BRIDGE_PID=
fi

# Clean shutdown: stop Postgres in fast mode (clean shutdown record → next boot
# skips WAL recovery), then the rest. A platform SIGTERM (hibernation) must end
# in exit 0.
cleanup() {
  pg_run "$PGBIN/pg_ctl" -D "$PGDATA" -m fast stop >/dev/null 2>&1 || true
  # Normalize ownership back to the grain's root uid (uid 0) on clean shutdown.
  # When we dropped Postgres to uid 999, its data dir is owned by 999 — under a
  # rootless range-mapped userns that's a host SUB-uid the platform's own uid
  # can't read, which would break the state-template seal/export and per-instance
  # clone (both run as platformd, outside the userns). Resetting to uid 0 (= the
  # platform uid on the host) keeps the at-rest state readable/cloneable; the
  # next boot re-applies the uid-999 chown. Idempotent; no-op when not dropping.
  [ "$PG_METHOD" = setpriv ] && chown -R 0:0 "$PGDATA" "$PGSOCK" 2>/dev/null || true
  kill $SERVER_PID $REDIS_PID $PG_PID $BRIDGE_PID 2>/dev/null || true
}
on_term() { cleanup; trap - EXIT; exit 0; }
trap on_term TERM INT
trap cleanup EXIT
wait -n $SERVER_PID $REDIS_PID $PG_PID ${BRIDGE_PID:-}
cleanup
exit 0
