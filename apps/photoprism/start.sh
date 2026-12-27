#!/bin/sh
# In-image launcher for the photoprism grain (runtime: image; see darude.app.yaml).
#
# The platform runs this under the static ingress bridge — the manifest declares
# `port: 2342`, so the bridge binds $DARUDE_HTTP_SOCKET and forwards it to
# 127.0.0.1:2342. That replaces the socat UDS<->TCP shim and the `/sbin/ip link
# set lo up` dance the old host-/usr command-runtime start.sh needed: there's no
# host /usr here, and under gVisor's --network=none netstack lo is already up.
#
# The image rootfs (built by fetch.sh via scripts/pack-app-image.sh) carries the
# photoprism binary, its bundled libtensorflow, the embedded assets, the capnp
# bridge, their glibc closure, and a static busybox /bin/sh — nothing is bound
# from the host but the run + state dirs.
#
# Identity (Sandstorm-style "anonymous single-user grain", the hedgedoc model):
# the shell owns auth, each grain is one user's photo library, so photoprism
# runs with its own accounts disabled (PHOTOPRISM_AUTH_MODE=public). Isolation
# comes from the grain boundary, not photoprism logins.
#
# Authority: no secrets, no egress. Reverse geocoding (the "Places" feature
# calls places.photoprism.app) is disabled to match.

set -e

APP=/app
SERVER="$APP/bin/photoprism"
BRIDGE="$APP/bin/photoprism-bridge"
PORT=2342

STATE="${DARUDE_STATE_DIR:-/darude/state}"
mkdir -p "$STATE/storage" "$STATE/originals" "$STATE/import" "$STATE/tmp"

# lib/ is upstream's bundled ML libs (CPU-only libtensorflow etc.); syslib/ is
# the glibc/libvips/ffmpeg closure taken from the same upstream image. ffmpeg
# sits next to the server, so put that dir on PATH.
export LD_LIBRARY_PATH="$APP/lib:$APP/syslib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PATH="$APP/bin:${PATH:-/usr/bin:/bin}"

export PHOTOPRISM_ASSETS_PATH="$APP/assets"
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

# photoprism-bridge sidecar: registers the capnp photoprism.v1 surface
# over $DARUDE_PLATFORM_SOCKET (registration = readiness)
# (search/fetch/upload/albums through the broker). Optional, the rustpad
# pattern — without the binary the grain still serves HTTP fine, it just
# doesn't provide the capnp surface. It reads PHOTOPRISM_IMPORT_PATH
# (exported above) to drop uploads straight into the import dir.
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
else
  echo "photoprism: photoprism-bridge missing in image; photoprism.v1 will not be provided." >&2
fi

# The server is the grain's main process: when it exits the container exits.
# First boot runs SQLite migrations and loads the TF models, which is why the
# manifest pins a generous ready_secs.
exec "$SERVER" start
