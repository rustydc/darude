#!/bin/bash
# PhotoPrism launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns.
#   2. launch photoprism on TCP 127.0.0.1:2342, all state (SQLite
#      index, sidecars, thumbnail cache, originals) under the
#      per-instance state dir.
#   3. wait for the port to accept connections.
#   4. socat-bridge UDS <-> TCP for the platform proxy (long idle
#      timeout: the UI holds websockets open, same fix as wave).
#
# Identity (Sandstorm-style "anonymous single-user grain", the
# hedgedoc model): the shell owns auth, each grain is one user's
# photo library, so photoprism runs with its own accounts disabled
# (PHOTOPRISM_AUTH_MODE=public). Isolation comes from the grain
# boundary, not photoprism logins.
#
# Authority: no secrets, no egress. Reverse geocoding (the "Places"
# feature calls places.photoprism.app) is disabled to match.

set -e

APP=/darude/workspace/apps/photoprism
DIST="$APP/dist/photoprism"
PORT=2342

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "photoprism: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$DIST/bin/photoprism" ]; then
  echo "photoprism: binary missing at $DIST/bin/photoprism. Run apps/photoprism/fetch.sh on the host." >&2
  exit 1
fi

/sbin/ip link set lo up 2>/dev/null || true

STATE="${DARUDE_STATE_DIR:-/darude/state}"
mkdir -p "$STATE/storage" "$STATE/originals" "$STATE/import" "$STATE/tmp"

# The package bundles libtensorflow under lib/; the binary links it
# dynamically. CPU-only — classification/face models are slower than
# a GPU box but fully functional.
export LD_LIBRARY_PATH="$DIST/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

export PHOTOPRISM_ASSETS_PATH="$DIST/assets"
export PHOTOPRISM_STORAGE_PATH="$STATE/storage"
export PHOTOPRISM_ORIGINALS_PATH="$STATE/originals"
export PHOTOPRISM_IMPORT_PATH="$STATE/import"
export PHOTOPRISM_TEMP_PATH="$STATE/tmp"
# Single-file DB on the state dir (index.db under storage); no
# external database service — the whole grain is one process tree.
export PHOTOPRISM_DATABASE_DRIVER=sqlite
# Shell-owned auth (see header).
export PHOTOPRISM_AUTH_MODE=public
export PHOTOPRISM_HTTP_HOST=127.0.0.1
export PHOTOPRISM_HTTP_PORT=$PORT
# No egress: reverse geocoding would dial places.photoprism.app.
export PHOTOPRISM_DISABLE_PLACES=true
# The sandbox userns maps a single uid; chown would fail noisily.
export PHOTOPRISM_DISABLE_CHOWN=true
# Self-referential URLs (share links, og tags) should match what the
# browser sees, not the internal bind.
export PHOTOPRISM_SITE_URL="${DARUDE_GRAIN_URL:-http://localhost:$PORT}/"
# Keep background indexing polite on a shared single node.
export PHOTOPRISM_WORKERS="${PHOTOPRISM_WORKERS:-2}"

"$DIST/bin/photoprism" start &
SERVER_PID=$!

# photoprism-bridge sidecar: serves session.sock for capnp
# photoprism.v1 (search/fetch/upload/albums through the broker).
# Optional, the rustpad pattern — without the binary the grain
# still serves HTTP fine, it just doesn't provide the capnp
# surface. It reads PHOTOPRISM_IMPORT_PATH (exported above) to
# drop uploads straight into the import dir.
BRIDGE=/darude/workspace/platformd-rs/target/release/photoprism-bridge
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
  BRIDGE_PID=$!
else
  echo "photoprism: photoprism-bridge missing at $BRIDGE; photoprism.v1 will not be provided." >&2
  echo "photoprism: (run 'cd platformd-rs && cargo build --release -p darude-photoprism-bridge')" >&2
  BRIDGE_PID=
fi

# First boot runs SQLite migrations and loads the TF models; allow a
# generous window before declaring the launch dead.
for _ in $(seq 1 240); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $SERVER_PID 2>/dev/null; then
    echo "photoprism: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

if [ -n "$BRIDGE_PID" ]; then
  wait -n $SERVER_PID $SOCAT_PID $BRIDGE_PID
  kill $SERVER_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
else
  wait -n $SERVER_PID $SOCAT_PID
  kill $SERVER_PID $SOCAT_PID 2>/dev/null || true
fi
exit 0
