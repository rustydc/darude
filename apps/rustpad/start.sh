#!/bin/sh
# In-image launcher for the rustpad grain (runtime: image; see darude.app.yaml).
#
# The platform runs this under the static ingress bridge — the manifest declares
# `port: 3030`, so the bridge binds $DARUDE_HTTP_SOCKET and forwards it to
# 127.0.0.1:3030. That replaces the socat UDS↔TCP shim and the `/sbin/ip link set
# lo up` dance the old host /usr command-runtime start.sh needed: there's no host
# /usr here, and under gVisor's --network=none netstack lo is already up.
#
# The image rootfs (built by fetch.sh via scripts/pack-app-image.sh) carries the
# server, the capnp bridge, the frontend dist, their glibc closure, and a static
# busybox /bin/sh — nothing is bound from the host but the run + state dirs.
set -e

APP=/app
SERVER="$APP/bin/rustpad-server"
BRIDGE="$APP/bin/rustpad-bridge"
PORT=3030

# rustpad-server reads dist/ relative to cwd (warp::fs::dir("dist")).
cd "$APP"

# Persist pads to the per-instance state dir so documents survive stop/restart;
# unset SQLITE_URI would be in-memory only. DARUDE_STATE_DIR (/darude/state) is
# the read-write bind; rustpad's Database::new create_if_missing makes the file.
STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"

# capnp sidecar (rustpad.v1): connects to 127.0.0.1:3030 on demand and lets
# other grains (LLM agents) read/append pad text via the broker. Optional — the
# grain still serves HTTP without it; we just don't vend the capnp surface.
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
else
  echo "rustpad: rustpad-bridge missing in image; rustpad.v1 will not be provided." >&2
fi

# Server is the grain's main process: when it exits the container exits.
exec env PORT="$PORT" RUST_LOG=info \
  SQLITE_URI="sqlite://${STATE_DIR}/rustpad.db" \
  "$SERVER"
