#!/bin/sh
# In-image launcher for the vikunja grain (runtime: image; see
# darude.app.yaml).
#
# The platform runs this under the static ingress bridge — the manifest
# declares `port: 3456`, so the bridge binds $DARUDE_HTTP_SOCKET and
# forwards it to 127.0.0.1:3456. Under gVisor's --network=none netstack
# lo is already up.
#
# The image rootfs (built by fetch.sh via scripts/pack-app-image.sh)
# carries the patched static Go binary (frontend go:embed'd in), the
# capnp bridge, and a static busybox /bin/sh — nothing is bound from
# the host but the run + state dirs.
set -e

APP=/app
VIKUNJA_BIN="$APP/bin/vikunja"
BRIDGE="$APP/bin/vikunja-bridge"
PORT=3456

STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"
mkdir -p "$STATE_DIR/files"

# Identity comes only from the proxy-injected X-Darude-Username header
# (patches/0001): local login/registration is off, so the darude token
# endpoint is the single way accounts come into existence. CORS is off
# (same-origin behind the proxy), which also removes the publicurl
# requirement. The no-auth rate limit is raised because every browser
# and bridge session behind the proxy shares one client IP. Mailer
# stays disabled (default) and webhooks are off — this grain runs
# egress:false, there is nowhere to dial out to.
export VIKUNJA_SERVICE_INTERFACE="127.0.0.1:$PORT"
export VIKUNJA_AUTH_LOCAL_ENABLED=false
export VIKUNJA_CORS_ENABLE=false
export VIKUNJA_RATELIMIT_NOAUTHLIMIT=1000
export VIKUNJA_WEBHOOKS_ENABLED=false
export VIKUNJA_DATABASE_PATH="$STATE_DIR/vikunja.db"
export VIKUNJA_FILES_BASEPATH="$STATE_DIR/files"

# capnp sidecar (vikunja.v1): serves session.sock, minting a per-user
# JWT from the darude token endpoint per session principal. Optional —
# the HTTP UI works without it; we just don't vend the capnp surface.
# It connects lazily, so order doesn't matter.
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
else
  echo "vikunja: vikunja-bridge missing in image; vikunja.v1 will not be provided." >&2
fi

# Vikunja is the grain's main process: when it exits the container
# exits. State (SQLite + attachments) lives on the per-instance
# /darude/state bind.
exec "$VIKUNJA_BIN" web
