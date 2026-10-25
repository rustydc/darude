#!/bin/bash
# Mealie launcher inside the darude sandbox.
#
# Architecture:
#
#   1. Mealie (Python/FastAPI + Vue SPA behind Caddy) runs from the
#      upstream image's own entrypoint, /app/run.sh, on 127.0.0.1:9000.
#      The DB is bundled SQLite under /darude/state (Sandstorm-style: the
#      datastore is part of the grain). The image rootfs is overlay-
#      ephemeral, so we point Mealie's data dir at /darude/state, which
#      persists across hibernation.
#   2. mealie-sso binds $DARUDE_HTTP_SOCKET and reverse-proxies the human
#      web UI to Caddy. It maps each accessor's proxy-injected identity
#      (X-Darude-Username / -Display-Name / -Permissions) onto an
#      auto-provisioned Mealie user in the one household, injects that
#      user's Bearer on /api, stamps the Nuxt SPA's auth cookie, enforces
#      read-only grants, and retires the default-admin email so Mealie's
#      first-time-setup wizard never appears — the UI auto-authenticates
#      from the shell as the right person, no Mealie login page. (We don't
#      declare `port:` in the manifest precisely so we can bind http.sock
#      ourselves here.)
#   3. mealie-bridge registers the capnp mealie.v1 surface over
#      $DARUDE_PLATFORM_SOCKET, as the same ONE household account
#      (MEALIE_USERNAME / MEALIE_PASSWORD, seeded below). Launched LAST;
#      its registerGrain call IS the platform's readiness signal.
#
# Authority: no platform secrets. EGRESS is a feature — Mealie's httpx
# (with build.sh's safehttp patch) uses the HTTPS_PROXY the supervisor
# injects, so importRecipeUrl /
# recipe-image fetches ride the per-grain forward proxy (allowlist +
# SSRF block + audit). The shim + bridge talk only loopback (no_proxy).

set -e

STATE=/darude/state
DATA="$STATE/mealie"
BRIDGE=/darude/bin/mealie-bridge
SSO=/darude/bin/mealie-sso

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "mealie: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
for bin in "$BRIDGE" "$SSO"; do
  if [ ! -x "$bin" ]; then
    echo "mealie: binary missing at $bin. Run apps/mealie/build.sh." >&2
    exit 1
  fi
done
if [ ! -x /app/run.sh ]; then
  echo "mealie: upstream Mealie entrypoint missing at /app/run.sh — bad image." >&2
  exit 1
fi

# Persist Mealie's data dir across hibernation: the image's /app/data is
# overlay-ephemeral, so bind it to the durable state dir. Belt-and-
# suspenders: set DATA_DIR too (Mealie honors it where supported).
mkdir -p "$DATA"
if [ ! -L /app/data ]; then
  rm -rf /app/data
  ln -s "$DATA" /app/data
fi
# Mealie mints its JWT-signing key into DATA_DIR/.secret — which is state/,
# and state/ is what a template seals (docs/grain-templates.md). Per-instance
# secrets live in run/: pre-plant a symlink so Mealie writes and reads the
# key THROUGH it. run/ is never sealed and starts empty per clone, so every
# instance mints its own key (no shared cookie-forging key across clones);
# it persists across this instance's restarts, so sessions survive
# hibernation. The template carries only the dangling symlink.
#
# The key lands in a 911-owned SUBDIR, not run/ itself: the bridge + sso
# (uid 0) must still create their sockets in run/, and this grain's root
# has no CAP_DAC_OVERRIDE — chowning all of run/ to 911 would EPERM their
# socket binds (found live; the template build died exactly there).
RUN_DIR="${DARUDE_RUN_DIR:-/darude/run}"
mkdir -p "$RUN_DIR/mealie-priv"
chown "${PUID:-911}:${PGID:-911}" "$RUN_DIR/mealie-priv"
# Both of Mealie's generated signing keys: .secret (JWT) and
# .session_secret (session middleware) — the first seal surfaced the
# second one as a plain file in state/.
#
# Create-if-absent, never recreate: after the first boot $DATA is
# 911-owned and this root has no CAP_DAC_OVERRIDE, so an unconditional
# `ln -sfn` EACCESes on every wake (found live: hibernate → wake boot
# loop). The template already carries both links, so on any booted
# instance these are no-ops.
plant_link() { # target linkpath
  [ "$(readlink "$2" 2>/dev/null)" = "$1" ] || ln -sfn "$1" "$2"
}
plant_link "$RUN_DIR/mealie-priv/secret" "$DATA/.secret"
plant_link "$RUN_DIR/mealie-priv/session-secret" "$DATA/.session_secret"

# run.sh's own `chown -R /app` does NOT traverse the /app/data symlink, and
# after the gosu drop to $PUID Mealie must own its data dir (we run as uid 0
# with CAP_CHOWN granted, the miniflux shape). Every boot: the state dir is
# reattached root-owned after hibernation.
chown -R "${PUID:-911}:${PGID:-911}" "$DATA"

# --- Mealie config (env the upstream entrypoint reads) ---
# The image tier runs the manifest `command` with the PLATFORM's env — the
# image's own Dockerfile ENV is not applied (docs/isolation-tiers.md tracks
# reading image config as a follow-up). Re-state what Mealie's settings
# require or pydantic AppSettings fails validation at import (PRODUCTION is
# a required field; PATH must reach the venv's `mealie` for run.sh's exec):
# found on the first live boot.
export PATH="/opt/mealie/bin:$PATH"
export MEALIE_HOME=/app
export PRODUCTION=true
export TESTING=false
export PYTHONUNBUFFERED=1
export APP_PORT=9000
export DATA_DIR="$DATA"
export DB_ENGINE=sqlite
export API_PORT=9000
export BASE_URL="${DARUDE_PUBLIC_URL:-http://localhost}"
# The shell owns auth; don't expose Mealie's own signup/SSO surfaces.
export ALLOW_SIGNUP=false
export OIDC_AUTH_ENABLED=false
export LDAP_AUTH_ENABLED=false
# Long login token so the bridge's cached token + UI sessions are durable
# across hibernation (hours).
export TOKEN_TIME="${TOKEN_TIME:-720}"
export PUID="${PUID:-911}"
export PGID="${PGID:-911}"

# --- Bridge + shim auth (the household admin account they log in as) ---
# Mealie creates this default admin on first boot. Change the password in
# the UI and set MEALIE_PASSWORD here to match (or wire a long-lived API
# token — see README).
export MEALIE_BASE="http://127.0.0.1:9000"
# Log in by USERNAME, not email: mealie-sso retires the default
# changeme@example.com email at boot (that sentinel is what arms Mealie's
# first-login setup wizard), so an email-keyed login would break on the
# very first boot. `admin` is stable.
export MEALIE_USERNAME="${MEALIE_USERNAME:-admin}"
export MEALIE_PASSWORD="${MEALIE_PASSWORD:-MyPassword}"
# The per-instance secret mealie-sso derives accessor-account passwords
# from. run/, not state/: never sealed into a template (no clone shares
# it), durable across this instance's restarts (accounts keep working
# after hibernation). uid-0-owned like the sockets — mealie-priv is 911's.
export MEALIE_SSO_SECRET="$RUN_DIR/sso-secret"

# --- 1. launch Mealie (its own entrypoint: Caddy + gunicorn) ---
/app/run.sh &
MEALIE_PID=$!

# Wait for Caddy to bind :9000 (first boot also runs DB migrations).
for _ in $(seq 1 240); do
  if (echo > /dev/tcp/127.0.0.1/9000) 2>/dev/null; then
    break
  fi
  if ! kill -0 $MEALIE_PID 2>/dev/null; then
    echo "mealie: process exited before binding :9000" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 2. launch mealie-sso (binds $DARUDE_HTTP_SOCKET, the human UI) ---
# It logs into Mealie at startup; Mealie is already serving (waited above),
# so the login succeeds before it begins accepting UI traffic.
export MEALIE_UPSTREAM="127.0.0.1:9000"
"$SSO" &
SSO_PID=$!

# --- 3. launch mealie-bridge (registers over $DARUDE_PLATFORM_SOCKET, the agent API) ---
"$BRIDGE" &
BRIDGE_PID=$!

echo "mealie: up and serving (mealie=$MEALIE_PID sso=$SSO_PID bridge=$BRIDGE_PID) on :9000" >&2

cleanup() {
  kill $MEALIE_PID $SSO_PID $BRIDGE_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, shutdown) must end in exit 0
# so the platform doesn't read it as an unclean stop.
on_term() {
  cleanup
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

wait -n $MEALIE_PID $SSO_PID $BRIDGE_PID
