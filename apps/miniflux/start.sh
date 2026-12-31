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
#      authenticated session to that one account.
#   3. miniflux-bridge registers the capnp miniflux.v1 surface over
#      $DARUDE_PLATFORM_SOCKET,
#      stamping the pinned account on every REST call (cap-holders
#      operate on the grain's one feed list); read vs write comes from
#      the grant's rights, enforced in the bridge.
#
# HTTP ingress is the platform's job: the manifest declares `port: 8080`, so
# the static ingress bridge binds $DARUDE_HTTP_SOCKET and forwards to
# 127.0.0.1:8080 — no socat, no /sbin/ip. platformd's reverse proxy injects
# X-Darude-Username on UI traffic; miniflux sees it directly.
#
# Authority: no secrets. EGRESS is the point — miniflux's Go fetcher honors
# the HTTPS_PROXY the supervisor injects, so every feed poll / discovery /
# favicon fetch rides the per-grain forward proxy (allowlist + SSRF block +
# audit). Postgres and the bridge talk only loopback.

set -e

# Runs inside a self-contained OCI image (runtime: image; see darude.app.yaml)
# that bundles PostgreSQL, the miniflux binary, the bridge, setpriv, bash and
# busybox — nothing is bound from the host but the run + state dirs (and the
# proxied-egress /etc binds for feed TLS). So /app, not /darude/workspace.
#
# In-image PATH: bundled binaries at /usr/bin, busybox coreutils at /bin.
export PATH="/usr/bin:/bin:${PATH:-}"

APP=/app
MINIFLUX_BIN="$APP/bin/miniflux"
MINIFLUX_BRIDGE="$APP/bin/miniflux-bridge"
PORT=8080

STATE=/darude/state
PGDATA="$STATE/pgdata"
PGSOCK="$STATE/pg-run"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "miniflux: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$MINIFLUX_BIN" ]; then
  echo "miniflux: binary missing at $MINIFLUX_BIN. Run apps/miniflux/fetch.sh." >&2
  exit 1
fi
if [ ! -x "$MINIFLUX_BRIDGE" ]; then
  echo "miniflux: bridge binary missing at $MINIFLUX_BRIDGE." >&2
  echo "miniflux: run apps/miniflux/fetch.sh to rebuild the image." >&2
  exit 1
fi

# Postgres server binaries are bundled into the image under
# /usr/lib/postgresql/<ver>/bin. Resolve via bash globbing (no `ls` — the
# image's busybox set is minimal); the image bundles exactly one version, and
# the last glob match wins if there were ever more.
PGBIN=""
for _d in /usr/lib/postgresql/*/bin; do
  [ -x "$_d/initdb" ] && PGBIN="$_d"
done
if [ -z "$PGBIN" ] || [ ! -x "$PGBIN/initdb" ]; then
  echo "miniflux: bundled PostgreSQL server binaries not found under /usr/lib/postgresql/*/bin." >&2
  echo "miniflux: run apps/miniflux/fetch.sh to rebuild the image." >&2
  exit 1
fi

# Postgres' server binaries (initdb, postgres, pg_ctl) hard-refuse euid 0.
# An image grain starts AS uid 0, so we drop privilege for Postgres with a
# direct setpriv --reuid: image grains run under gVisor (runsc), which
# virtualizes the setuid to the target uid (the bwrap-era nested-userns trick
# left the child on the overflow uid here, so it's gone). The drop target needs
# a real /etc/passwd entry (baked into the image) so Postgres' getpwuid()
# succeeds.
PG_UID="${MINIFLUX_PG_UID:-999}"
PG_GID="$PG_UID"

# Launch a Postgres server binary as non-root, in the background; sets
# PG_LAST_PID to the supervising process (which dies with its child).
pg_spawn() {
  if [ "$PG_METHOD" = setpriv ]; then
    setpriv --reuid "$PG_UID" --regid "$PG_GID" --clear-groups "$@" &
  else
    "$@" &
  fi
  PG_LAST_PID=$!
}
# Synchronous variant for one-shot commands (initdb, pg_ctl stop).
pg_run() { pg_spawn "$@"; wait "$PG_LAST_PID"; }

# Resolve PG_METHOD once: if we're already non-root, run Postgres directly;
# otherwise verify setpriv actually lands the child on EXACTLY PG_UID (a real
# getpwuid-able uid), failing loud if it can't.
PG_METHOD=direct
if [ "$(id -u)" = "0" ]; then
  set +e
  got="$(setpriv --reuid "$PG_UID" --regid "$PG_GID" --clear-groups id -u 2>&1)"
  set -e
  if [ "$got" = "$PG_UID" ]; then
    PG_METHOD=setpriv
  else
    echo "miniflux: cannot drop to non-root uid $PG_UID for Postgres (setpriv" >&2
    echo "miniflux: returned '$got'); Postgres refuses euid 0. kernel=$(uname -r)" >&2
    exit 1
  fi
fi
echo "miniflux: Postgres privilege-drop method: $PG_METHOD (uid $PG_UID)"

# --- 1. bring up bundled Postgres ---
mkdir -p "$STATE" "$PGSOCK" "$PGDATA"

# Postgres requires PGDATA mode 0700/0750 and ownership == the running uid (the
# setpriv drop is a real setuid — no userns id-mapping — so on-disk files must
# be owned by PG_UID). Both a fresh mkdir and a template clone can land it with
# a looser mode / root ownership, so normalize: chmod first (while we still own
# it as uid 0 — CAP_CHOWN doesn't grant chmod), then chown the tree to PG_UID.
# The userns tier maps PG_UID back to the grain's real uid on disk, so it must
# NOT be chowned — skip it there.
if [ "$PG_METHOD" = "setpriv" ]; then
  chmod 700 "$PGDATA" 2>/dev/null || true
  chown -R "$PG_UID:$PG_GID" "$PGDATA" "$PGSOCK" 2>/dev/null || true
fi

# Decide whether to initdb. The probe must run AS the Postgres uid: after
# hibernation the persisted pgdata is 0700 / uid-999, and the grain's uid-0
# shell has no CAP_DAC_OVERRIDE — a root-side `[ -s PG_VERSION ]` can't even
# stat the file, misreads a healthy cluster as absent, and the resulting
# initdb refuses on the non-empty dir (found live: hibernate → wake boot
# loop). On the direct/userns paths the shell IS the Postgres uid, so the
# same probe works everywhere — run it after the normalization above so the
# setpriv uid can actually read the tree.
NEED_INITDB=0
pg_run test -s "$PGDATA/PG_VERSION" >/dev/null 2>&1 || NEED_INITDB=1

if [ "$NEED_INITDB" = 1 ]; then
  echo "miniflux: initializing Postgres data dir at $PGDATA ..."
  pg_run "$PGBIN/initdb" -D "$PGDATA" -U postgres --auth=trust -E UTF8 >/dev/null
fi

# Listen on the Unix socket only — no TCP, the grain is in an empty netns
# anyway. jit=off: the bundled pkglibdir ships llvmjit.so but not the LLVM
# runtime, and miniflux's queries never cross the JIT cost threshold, so just
# disable it rather than risk a load error.
pg_spawn "$PGBIN/postgres" -D "$PGDATA" -k "$PGSOCK" -c listen_addresses='' -c jit=off
PG_PID=$PG_LAST_PID
# Is Postgres still running? Look in /proc instead of using `kill -0`: it runs as
# another uid and the grain has no CAP_KILL, so `kill -0` always fails and made
# a slow start look like a crash. bash reaps its children, so a dead one is gone.
pg_alive() { [ -d "/proc/$PG_PID" ]; }

# Let the postmaster finish its earliest startup before we start polling. A
# pg_isready/connect storm racing the postmaster's first moments wedges it under
# gVisor (it dies before even opening its log); a short settle makes the cold
# start reliable. The readiness loop below still does the real wait.
sleep 2

for _ in $(seq 1 120); do
  if "$PGBIN/pg_isready" -h "$PGSOCK" -U postgres >/dev/null 2>&1; then
    break
  fi
  if ! pg_alive; then
    echo "miniflux: Postgres exited before becoming ready" >&2
    exit 1
  fi
  sleep 0.5
done

# Create the miniflux database once (idempotent). We connect Miniflux as the
# postgres superuser so its migrations can CREATE EXTENSION hstore.
"$PGBIN/createdb" -h "$PGSOCK" -U postgres miniflux 2>/dev/null || true

export DATABASE_URL="user=postgres host=$PGSOCK dbname=miniflux sslmode=disable"

# --- 2. launch miniflux (migrations + the pinned account, both on start) ---
# See the long-form rationale in git history; in brief:
#  - RUN_MIGRATIONS: apply schema migrations idempotently.
#  - CREATE_ADMIN + ADMIN_USERNAME=miniflux: pre-create the single account this
#    grain is, under a constant app-local name. ADMIN_PASSWORD is required but
#    never used (proxy-only auth); a throwaway random value satisfies the check.
#  - AUTH_PROXY_HEADER: trust X-Darude-Username (UI + patched /v1 API).
#  - DARUDE_PROXY_USER: pin every darude-authenticated session to the single
#    "miniflux" account, so all collaborators co-view + co-edit one feed list.
#  - AUTH_PROXY_USER_CREATION=1: required by Miniflux's config check to boot
#    with DISABLE_LOCAL_AUTH + AUTH_PROXY_HEADER.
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

for _ in $(seq 1 120); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $MINIFLUX_PID 2>/dev/null; then
    echo "miniflux: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 3. launch miniflux-bridge ---
# Launched LAST, after Postgres init + migrations + the constant account —
# it dials $DARUDE_PLATFORM_SOCKET and registers (the miniflux.v1 capnp
# surface), so its registerGrain call is the platform's readiness signal AND
# the template build's seal trigger: "ready" means the DB is fully migrated and
# the cluster is up. No separate marker file.
"$MINIFLUX_BRIDGE" &
BRIDGE_PID=$!

echo "miniflux: up and serving (pg=$PG_PID miniflux=$MINIFLUX_PID bridge=$BRIDGE_PID) on :$PORT" >&2

# On any child death, stop Postgres cleanly (fast mode flushes + a clean
# shutdown record) so the next launch skips WAL recovery, then take the rest
# down.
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
  kill $MINIFLUX_PID $BRIDGE_PID $PG_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, template-build stop) must end in
# exit 0: bash exits 143 on an untrapped TERM even though the EXIT trap ran, and
# the platform reads a signal death as an unclean stop — a state-template build
# refuses to seal one.
on_term() {
  cleanup
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

wait -n $MINIFLUX_PID $BRIDGE_PID $PG_PID
