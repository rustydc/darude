#!/bin/sh
# In-image launcher for the memos grain (runtime: image; see darude.app.yaml).
#
# The platform runs this under the static ingress bridge — the manifest declares
# `port: 5230`, so the bridge binds $DARUDE_HTTP_SOCKET and forwards it to
# 127.0.0.1:5230. That replaces the socat UDS↔TCP shim and the `/sbin/ip link set
# lo up` dance the old host /usr command-runtime start.sh needed: there's no host
# /usr here, and under gVisor's --network=none netstack lo is already up.
#
# The image rootfs (built by fetch.sh via scripts/pack-app-image.sh) carries the
# Go binary (frontend go:embed'd in), the capnp bridge, their glibc closure, and
# a static busybox /bin/sh — nothing is bound from the host but run + state.
#
# Trust model is unchanged: the patched memos trusts X-Darude-Username (injected
# by the reverse proxy on UI traffic, stamped by memos-bridge on capnp REST
# calls) and auto-provisions matching users — no sign-in / token / cookie dance.
set -e

APP=/app
MEMOS_BIN="$APP/bin/memos"
MEMOS_BRIDGE="$APP/bin/memos-bridge"
PORT=5230

mkdir -p /darude/state

# capnp sidecar (memos.v1): registers over $DARUDE_PLATFORM_SOCKET
# (registration = readiness), stamps X-Darude-Username on
# each REST call to 127.0.0.1:5230. Optional — the HTTP UI works without it; we
# just don't vend the capnp surface. It connects lazily, so order doesn't matter.
if [ -x "$MEMOS_BRIDGE" ]; then
  "$MEMOS_BRIDGE" &
else
  echo "memos: memos-bridge missing in image; memos.v1 will not be provided." >&2
fi

# memos is the grain's main process: when it exits the container exits. State
# (SQLite + uploads) lives on the per-instance /darude/state bind.
exec "$MEMOS_BIN" --addr 127.0.0.1 --port "$PORT" --data /darude/state
