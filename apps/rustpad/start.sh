#!/bin/bash
# Rustpad launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns (/sbin/ip via
#      --ro-bind /usr; CAP_NET_ADMIN holds in our user namespace).
#      Tolerated failure: under gVisor the netstack already brings `lo`
#      up under --network=none and rejects the RTNETLINK call with
#      "Operation not permitted"; lo is already up, so we must not let
#      `set -e` abort the launch over it.
#   2. cd to apps/rustpad so warp::fs::dir("dist") finds the assets.
#   3. launch rustpad-server bound to TCP 127.0.0.1:3030.
#   4. wait for the port to accept connections.
#   5. socat-bridge UDS ↔ TCP for the platform proxy.
#
# `-T 86400` on socat: rustpad's WebSocket connections idle for the
# duration of a pad-editing session; the default 0.5s half-close
# timeout kills them prematurely (same fix as wave/start.sh).

set -e

APP=/darude/workspace/apps/rustpad
SERVER="$APP/bin/rustpad-server"
BRIDGE=/darude/workspace/platformd-rs/target/release/rustpad-bridge
PORT=3030

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "rustpad: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$SERVER" ]; then
  echo "rustpad: server binary missing at $SERVER. Run apps/rustpad/fetch.sh on the host." >&2
  exit 1
fi
if [ ! -d "$APP/dist" ]; then
  echo "rustpad: frontend dist missing at $APP/dist. Run apps/rustpad/fetch.sh on the host." >&2
  exit 1
fi

/sbin/ip link set lo up 2>/dev/null || true

# Server reads `dist/` relative to cwd. The sandbox bind-mounts the
# whole workspace read-only, so cd into the app dir directly.
cd "$APP"

# Persist pads to the per-instance state dir so documents survive a
# stop/restart. DARUDE_STATE_DIR (/darude/state) is a read-write bind
# mount that only `delete` purges. Upstream rustpad keys persistence
# off SQLITE_URI; unset means in-memory only (lost when the process
# exits). rustpad's Database::new sets create_if_missing, so the file
# is created on first launch.
STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"
PORT="$PORT" RUST_LOG=info SQLITE_URI="sqlite://${STATE_DIR}/rustpad.db" "$SERVER" &
SERVER_PID=$!

for _ in $(seq 1 60); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $SERVER_PID 2>/dev/null; then
    echo "rustpad: server exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# Launch the rustpad-bridge sidecar. It connects to platformd's
# cap.sock, registers rustpad.v1, and translates incoming capnp
# calls into HTTP/WS calls against rustpad-server above. Optional
# — if the binary's missing, the grain still serves HTTP fine; we
# just don't provide the capnp surface (so LLM agents won't be
# able to attach via powerbox-offer).
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
  BRIDGE_PID=$!
else
  echo "rustpad: rustpad-bridge binary missing at $BRIDGE; rustpad.v1 will not be provided." >&2
  echo "rustpad: (run 'cd platformd-rs && cargo build --release -p darude-rustpad-bridge')" >&2
  BRIDGE_PID=
fi

rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 -d \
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
