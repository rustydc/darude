#!/bin/sh
# In-image launcher for the silverbullet grain (runtime: image; see
# darude.app.yaml).
#
# The platform runs this under the static ingress bridge — the manifest
# declares `port: 3000`, so the bridge binds $DARUDE_HTTP_SOCKET and
# forwards it to 127.0.0.1:3000 (the memos/rustpad path). Under gVisor's
# --network=none netstack lo is already up.
#
# The image rootfs (built by fetch.sh via scripts/pack-app-image.sh)
# carries the upstream server binary, the capnp bridge, their glibc
# closure, and a static busybox /bin/sh — nothing is bound from the
# host but the run + state dirs.
set -e

APP=/app
SB_BIN="$APP/bin/silverbullet"
BRIDGE="$APP/bin/silverbullet-bridge"
PORT=3000

# The space — a folder of markdown files — lives in a subdir of the
# per-instance state bind, keeping it apart from state/run (watch
# rows etc.) so the space listing stays purely the user's files.
STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"
SPACE_DIR="$STATE_DIR/space"
mkdir -p "$SPACE_DIR"

# No SB_USER: auth is off, the platform proxy is the gate (a grain URL
# is unreachable without a platform session). Shell backend off: the
# sandbox would contain it, but grains don't get ambient shell at all.
export SB_SHELL_BACKEND=off

# capnp sidecar (silverbullet.v1): registers over $DARUDE_PLATFORM_SOCKET
# (registration = readiness), translating
# page/file calls to the /.fs API on 127.0.0.1:3000. Optional — the
# HTTP UI works without it; we just don't vend the capnp surface. It
# connects lazily, so order doesn't matter.
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
else
  echo "silverbullet: silverbullet-bridge missing in image; silverbullet.v1 will not be provided." >&2
fi

# SilverBullet is the grain's main process: when it exits the container
# exits. All state is the space folder — plain markdown on the
# per-instance /darude/state bind.
exec "$SB_BIN" -L 127.0.0.1 -p "$PORT" "$SPACE_DIR"
