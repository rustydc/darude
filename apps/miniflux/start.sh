#!/bin/bash
# Miniflux launcher inside the darude sandbox.
#
# Architecture (post darude-trust patch):
#
#   1. PostgreSQL runs bundled inside the grain, on a Unix socket under
#      /darude/state — Miniflux is Postgres-only, so the datastore is
#      part of the grain (Sandstorm-style). initdb on first launch; the
#      data dir persists in the grain's state across hibernation.
#   2. miniflux runs on 127.0.0.1:8080. grain-per-feed-list: the grain
#      is ONE Miniflux account — the owner's — pre-created at boot. Our
#      patched build trusts X-Darude-Username (AUTH_PROXY_HEADER) on BOTH
#      the web UI and the /v1 API, and DARUDE_PROXY_USER pins every
#      authenticated session to that one account. So any principal the
#      grain is shared with co-views + co-edits the same feed list — no
#      sign-in / token / cookie dance.
#   3. miniflux-bridge serves session.sock for capnp miniflux.v1,
#      stamping the OWNER's handle on every REST call (cap-holders
#      operate on the owner's list); read vs write comes from the
#      grant's rights, enforced in the bridge.
#   4. socat bridges http.sock <-> 127.0.0.1:8080 for the HTTP UI.
#      platformd's reverse proxy already injects X-Darude-Username on UI
#      traffic; miniflux sees it directly.
#
# Authority: no secrets. EGRESS is the point — miniflux's Go fetcher
# honors the HTTPS_PROXY the supervisor injects, so every feed poll /
# discovery / favicon fetch rides the per-grain forward proxy (allowlist
# + SSRF block + audit). Postgres and the bridge talk only loopback.

set -e

APP=/darude/workspace/apps/miniflux
MINIFLUX_BIN="$APP/dist/miniflux"
MINIFLUX_BRIDGE=/darude/workspace/platformd-rs/target/release/miniflux-bridge
PORT=8080

STATE=/darude/state
PGDATA="$STATE/pgdata"
PGSOCK="$STATE/pg-run"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "miniflux: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$MINIFLUX_BIN" ]; then
  echo "miniflux: binary missing at $MINIFLUX_BIN. Run 'apps/miniflux/fetch.sh'." >&2
  exit 1
fi
if [ ! -x "$MINIFLUX_BRIDGE" ]; then
  echo "miniflux: bridge binary missing at $MINIFLUX_BRIDGE." >&2
  echo "miniflux: (run 'cd platformd-rs && cargo build --release -p darude-miniflux-bridge')" >&2
  exit 1
fi

# Postgres server binaries live under /usr/lib/postgresql/<ver>/bin,
# reachable via the sandbox's default /usr bind. Pick the highest.
PGBIN="$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)"
if [ -z "$PGBIN" ] || [ ! -x "$PGBIN/initdb" ]; then
  echo "miniflux: PostgreSQL server binaries not found under /usr/lib/postgresql/*/bin." >&2
  echo "miniflux: install the 'postgresql' package on the host (scripts/setup-ubuntu.sh does)." >&2
  exit 1
fi

# Postgres' server binaries (initdb, postgres, pg_ctl) hard-refuse to run
# as euid 0. A process grain, though, runs AS uid 0: the sandbox maps the
# caller to 0 inside its user namespace so `ip link set lo up` below is
# permitted on kernel 6.8 (RTM_NEWLINK only works for the userns owner-
# uid 0). So the earlier assumption that "the grain runs non-root" was
# wrong — it can't, and we must drop privilege for Postgres specifically.
#
# We can't plain setuid() to a non-root uid here: bwrap's user namespace
# maps only uid 0, so every other uid is unmapped and setuid() -> EINVAL.
# Instead, enter a NESTED user namespace that maps this uid (0) -> a non-
# root uid; inside it initdb/postgres/pg_ctl see a non-root euid and run.
# The nested ns shares the grain's net/IPC/mount namespaces, so the UDS,
# shared memory, and $PGDATA are unchanged; on disk the data files stay
# owned by the grain's real uid (they're just uid PG_UID *inside* the ns),
# which is self-consistent across launches. Clients (createdb, pg_isready)
# don't refuse root, so they keep running as-is over the socket.
#
# PG_DROP is the wrapper used for the root-refusing binaries. We resolve
# it once: nested-userns for the bwrap (host-kernel) tier; a direct
# setpriv for any tier with a virtualized uid space (e.g. gVisor) where
# nesting a userns may be unavailable but setuid to PG_UID works; and an
# empty wrapper if we somehow already run non-root.
PG_UID="${MINIFLUX_PG_UID:-999}"
PG_DROP=()
if [ "$(id -u)" = "0" ]; then
  if unshare --user --map-user="$PG_UID" --map-group="$PG_UID" -- true 2>/dev/null; then
    PG_DROP=(unshare --user --map-user="$PG_UID" --map-group="$PG_UID" --)
  elif setpriv --reuid "$PG_UID" --regid "$PG_UID" --clear-groups true 2>/dev/null; then
    PG_DROP=(setpriv --reuid "$PG_UID" --regid "$PG_UID" --clear-groups)
  else
    echo "miniflux: running as uid 0 but cannot drop to a non-root uid for" >&2
    echo "miniflux: Postgres (no nested userns, no setpriv). Cannot continue." >&2
    exit 1
  fi
fi

# --- 1. lo up ---
/sbin/ip link set lo up

# --- 2. bring up bundled Postgres ---
mkdir -p "$STATE" "$PGSOCK"
if [ ! -s "$PGDATA/PG_VERSION" ]; then
  echo "miniflux: initializing Postgres data dir at $PGDATA ..."
  "${PG_DROP[@]}" "$PGBIN/initdb" -D "$PGDATA" -U postgres --auth=trust -E UTF8 >/dev/null
fi

# Listen on the Unix socket only — no TCP, the grain is in an empty
# netns anyway.
"${PG_DROP[@]}" "$PGBIN/postgres" -D "$PGDATA" -k "$PGSOCK" -c listen_addresses='' &
PG_PID=$!

for i in $(seq 1 60); do
  if "$PGBIN/pg_isready" -h "$PGSOCK" -U postgres >/dev/null 2>&1; then
    break
  fi
  if ! kill -0 $PG_PID 2>/dev/null; then
    echo "miniflux: Postgres exited before becoming ready" >&2
    exit 1
  fi
  sleep 0.5
done

# Create the miniflux database once (idempotent). We connect Miniflux as
# the postgres superuser so its migrations can CREATE EXTENSION hstore.
"$PGBIN/createdb" -h "$PGSOCK" -U postgres miniflux 2>/dev/null || true

export DATABASE_URL="user=postgres host=$PGSOCK dbname=miniflux sslmode=disable"

# --- 3. launch miniflux (migrations + owner account, both on start) ---
# Miniflux's boot path runs migrations, then creates the env-defined
# admin (idempotent — skips if it exists), then serves. So one launch
# bootstraps everything:
#  - RUN_MIGRATIONS: apply schema migrations idempotently.
#  - CREATE_ADMIN + ADMIN_USERNAME=<owner>: pre-create the single account
#    this grain is, under the owner's handle, so the bridge can act as it
#    from its first call. ADMIN_PASSWORD is required by CREATE_ADMIN but
#    never used (proxy-only auth); a throwaway random value satisfies the
#    length check.
#  - AUTH_PROXY_HEADER: trust X-Darude-Username (UI + patched /v1 API).
#  - DARUDE_PROXY_USER: pin every darude-authenticated session (UI *and*
#    the bridge's /v1 calls) to the single owner account, regardless of
#    which principal it is. That's what makes co-viewing + co-editing
#    real: Alice and Bob both open the UI and land on the same feed list.
#    The platformd proxy still gates WHO may reach the grain; this only
#    fixes the identity inside it.
#  - AUTH_PROXY_USER_CREATION=0: with the pin there's never a second
#    account to create — only the pre-created owner is ever resolved.
#  - DISABLE_LOCAL_AUTH: no password login — the shell owns auth.
OWNER="${DARUDE_GRAIN_OWNER:-owner}"
ADMIN_PW="$(head -c 18 /dev/urandom | base64 | tr -d '/+=')xQ9"
RUN_MIGRATIONS=1 \
CREATE_ADMIN=1 \
ADMIN_USERNAME="$OWNER" \
ADMIN_PASSWORD="$ADMIN_PW" \
LISTEN_ADDR="127.0.0.1:$PORT" \
AUTH_PROXY_HEADER="X-Darude-Username" \
AUTH_PROXY_USER_CREATION=0 \
DARUDE_PROXY_USER="$OWNER" \
DISABLE_LOCAL_AUTH=1 \
LOG_LEVEL="${MINIFLUX_LOG_LEVEL:-info}" \
  "$MINIFLUX_BIN" &
MINIFLUX_PID=$!

for i in $(seq 1 120); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $MINIFLUX_PID 2>/dev/null; then
    echo "miniflux: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 4. launch miniflux-bridge ---
"$MINIFLUX_BRIDGE" &
BRIDGE_PID=$!

# --- 5. socat UDS<->TCP for the HTTP UI ---
rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

# On any child death, stop Postgres cleanly (fast mode flushes + a clean
# shutdown record) so the next launch skips WAL recovery, then take the
# rest down.
cleanup() {
  "${PG_DROP[@]}" "$PGBIN/pg_ctl" -D "$PGDATA" -m fast stop >/dev/null 2>&1 || true
  kill $MINIFLUX_PID $BRIDGE_PID $SOCAT_PID $PG_PID 2>/dev/null || true
}
trap cleanup EXIT

wait -n $MINIFLUX_PID $BRIDGE_PID $SOCAT_PID $PG_PID
