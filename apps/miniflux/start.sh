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
#      is ONE Miniflux account — a constant app-local account named
#      "miniflux" — pre-created at boot. Grains are owner-agnostic: who
#      owns/reaches the grain is entirely the darude layer's business
#      (caps + the shell), so the account name carries no identity. Our
#      patched build trusts X-Darude-Username (AUTH_PROXY_HEADER) on BOTH
#      the web UI and the /v1 API, and DARUDE_PROXY_USER pins every
#      authenticated session to that one account. So any principal the
#      grain is shared with co-views + co-edits the same feed list — no
#      sign-in / token / cookie dance.
#   3. miniflux-bridge serves session.sock for capnp miniflux.v1,
#      stamping the pinned account on every REST call (cap-holders
#      operate on the grain's one feed list); read vs write comes from
#      the grant's rights, enforced in the bridge.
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

# Postgres' server binaries (initdb, postgres, pg_ctl) hard-refuse euid 0.
# A process grain runs AS uid 0 (the sandbox maps the caller to 0 so
# `ip link set lo up` below is permitted on kernel 6.8 — RTM_NEWLINK only
# works for the userns owner-uid 0), so we must drop privilege for Postgres.
#
# bwrap's userns maps ONLY uid 0, so a plain setuid()/setpriv to a non-root
# uid is EINVAL (the target is unmapped), and `unshare --map-user` needs
# util-linux >= 2.38 — absent on e.g. Ubuntu 22.04, which is why the
# previous attempt failed with "no nested userns, no setpriv".
#
# Portable approach: enter a NESTED user namespace and write its id maps
# from the PARENT — the only side the kernel lets write a child's maps
# without CAP_SETUID in the parent userns — mapping this uid 0 -> a
# non-root PG_UID. That's exactly what `--map-user` automates, done by hand
# so it works on ANY util-linux that has userns support. Inside, initdb/
# postgres/pg_ctl see euid PG_UID and run; the nested ns shares the grain's
# net/IPC/mount namespaces so the UDS, shared memory and $PGDATA are
# unchanged, and on disk the files stay owned by the grain's real uid (just
# PG_UID *inside* the ns) — consistent across launches. Clients (createdb,
# pg_isready) don't refuse root and run as-is over the socket.
PG_UID="${MINIFLUX_PG_UID:-999}"
PG_GID="$PG_UID"

# Launch a Postgres server binary as non-root, in the background; sets
# PG_LAST_PID to the supervising process (which dies with its child).
# PG_METHOD (resolved once below) picks how we drop:
#   userns  — nested userns, parent-written maps (bwrap host-kernel tier).
#   setpriv — direct setuid (a virtualized-uid tier like gVisor, where the
#             nested userns may be unavailable but setuid to PG_UID works).
#   direct  — already non-root; just run.
pg_spawn() {
  case "${PG_METHOD:-direct}" in
    userns)
      local sync; sync="$(mktemp -u)"; mkfifo "$sync"
      unshare --user --fork --kill-child \
        bash -c 'read -r _ < "'"$sync"'"; exec "$@"' pg "$@" &
      PG_LAST_PID=$!
      # The userns process is unshare's forked child; wait for it to appear,
      # then write its maps from here (the parent). Tolerate write errors —
      # the caller validates the drop by other means (the probe checks the
      # resulting euid; a real server failure surfaces via pg_isready).
      local ns="" i=0
      while [ "$i" -lt 100 ]; do
        ns="$(pgrep -P "$PG_LAST_PID" 2>/dev/null | head -1 || true)"
        [ -n "$ns" ] && break
        i=$((i + 1)); sleep 0.02
      done
      ns="${ns:-$PG_LAST_PID}"
      printf '%s 0 1\n' "$PG_UID" > "/proc/$ns/uid_map" 2>/dev/null || true
      echo deny > "/proc/$ns/setgroups" 2>/dev/null || true
      printf '%s 0 1\n' "$PG_GID" > "/proc/$ns/gid_map" 2>/dev/null || true
      echo go > "$sync" 2>/dev/null || true
      rm -f "$sync"
      ;;
    setpriv)
      setpriv --reuid "$PG_UID" --regid "$PG_GID" --clear-groups "$@" &
      PG_LAST_PID=$!
      ;;
    *)
      "$@" &
      PG_LAST_PID=$!
      ;;
  esac
}
# Synchronous variant for one-shot commands (initdb, pg_ctl stop).
pg_run() { pg_spawn "$@"; wait "$PG_LAST_PID"; }

# Resolve PG_METHOD once by actually dropping and checking the euid. The
# probe runs `id -u` through each candidate; the method counts only if the
# child lands on EXACTLY PG_UID. Checking for "non-root" isn't enough: under
# gVisor the nested userns is created (so `unshare` succeeds) but the
# parent-written uid_map doesn't take, leaving the child on the kernel
# overflow uid (65534 / nobody) — non-root, yet with no /etc/passwd entry, so
# initdb/postgres die with "could not look up effective user ID 65534". By
# requiring euid == PG_UID, that bogus userns "success" is rejected and the
# probe falls through to setpriv, which gVisor virtualizes correctly to 999.
PG_METHOD=direct
if [ "$(id -u)" = "0" ]; then
  PG_METHOD=""
  for m in userns setpriv; do
    PG_METHOD="$m"
    if [ "$(pg_run sh -c 'id -u' 2>/dev/null)" = "$PG_UID" ]; then
      break
    fi
    PG_METHOD=""
  done
  if [ -z "$PG_METHOD" ]; then
    echo "miniflux: running as uid 0 and cannot drop to a non-root uid for" >&2
    echo "miniflux: Postgres. Tried a nested user namespace and setpriv;" >&2
    echo "miniflux: neither lands the child on euid $PG_UID in this sandbox." >&2
    echo "miniflux:   kernel=$(uname -r)  $(unshare --version 2>/dev/null || echo 'unshare: ?')" >&2
    echo "miniflux: (the grain likely lacks unprivileged userns nesting)." >&2
    exit 1
  fi
fi
echo "miniflux: Postgres privilege-drop method: $PG_METHOD (uid $PG_UID)"

# --- 1. lo up ---
/sbin/ip link set lo up 2>/dev/null || true

# --- 2. bring up bundled Postgres ---
mkdir -p "$STATE" "$PGSOCK"
if [ ! -s "$PGDATA/PG_VERSION" ]; then
  echo "miniflux: initializing Postgres data dir at $PGDATA ..."
  pg_run "$PGBIN/initdb" -D "$PGDATA" -U postgres --auth=trust -E UTF8 >/dev/null
fi

# Listen on the Unix socket only — no TCP, the grain is in an empty
# netns anyway.
pg_spawn "$PGBIN/postgres" -D "$PGDATA" -k "$PGSOCK" -c listen_addresses=''
PG_PID=$PG_LAST_PID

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

# --- 3. launch miniflux (migrations + the pinned account, both on start) ---
# Miniflux's boot path runs migrations, then creates the env-defined
# admin (idempotent — skips if it exists), then serves. So one launch
# bootstraps everything:
#  - RUN_MIGRATIONS: apply schema migrations idempotently.
#  - CREATE_ADMIN + ADMIN_USERNAME=miniflux: pre-create the single
#    account this grain is, under a constant app-local name (no platform
#    identity reaches the grain), so the bridge can act as it from its
#    first call. ADMIN_PASSWORD is required by CREATE_ADMIN but never
#    used (proxy-only auth); a throwaway random value satisfies the
#    length check.
#  - AUTH_PROXY_HEADER: trust X-Darude-Username (UI + patched /v1 API).
#  - DARUDE_PROXY_USER: pin every darude-authenticated session (UI *and*
#    the bridge's /v1 calls) to the single "miniflux" account, regardless
#    of which principal it is. That's what makes co-viewing + co-editing
#    real: Alice and Bob both open the UI and land on the same feed list.
#    The platformd proxy still gates WHO may reach the grain; this only
#    fixes the identity inside it. (The pin also makes a platform user
#    who happens to be named "miniflux" a non-event: every session lands
#    on the one account no matter what the header says.)
#  - AUTH_PROXY_USER_CREATION=1: required by Miniflux's own config check —
#    it refuses to boot with DISABLE_LOCAL_AUTH + AUTH_PROXY_HEADER unless
#    proxy user-creation is on (otherwise nobody could ever sign in: local
#    auth off, proxy auth unable to mint the account). The DARUDE_PROXY_USER
#    pin still collapses every session onto the one pre-created account, so
#    in practice no *second* account is ever created — but the flag must be
#    1 for Miniflux to start at all.
#  - DISABLE_LOCAL_AUTH: no password login — the shell owns auth.
MINIFLUX_USER="miniflux"
ADMIN_PW="$(head -c 18 /dev/urandom | base64 | tr -d '/+=')xQ9"
RUN_MIGRATIONS=1 \
CREATE_ADMIN=1 \
ADMIN_USERNAME="$MINIFLUX_USER" \
ADMIN_PASSWORD="$ADMIN_PW" \
LISTEN_ADDR="127.0.0.1:$PORT" \
AUTH_PROXY_HEADER="X-Darude-Username" \
AUTH_PROXY_USER_CREATION=1 \
DARUDE_PROXY_USER="$MINIFLUX_USER" \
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
  pg_run "$PGBIN/pg_ctl" -D "$PGDATA" -m fast stop >/dev/null 2>&1 || true
  kill $MINIFLUX_PID $BRIDGE_PID $SOCAT_PID $PG_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, template-build stop) must
# end in exit 0: bash exits 143 on an untrapped TERM even though the
# EXIT trap ran, and the platform reads a signal death as an unclean
# stop — a state-template build refuses to seal one.
on_term() {
  cleanup
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

wait -n $MINIFLUX_PID $BRIDGE_PID $SOCAT_PID $PG_PID
