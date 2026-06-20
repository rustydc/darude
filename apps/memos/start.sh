#!/bin/bash
# Memos launcher inside the darude sandbox.
#
# Architecture (post darude-trust patch):
#
#   1. memos runs on 127.0.0.1:5230. Our patched build trusts
#      the X-Darude-Username header set by the supervisor and
#      auto-provisions matching memos users on first sight. No
#      sign-in / token / cookie dance.
#   2. memos-bridge serves session.sock for capnp memos.v1.
#      It just stamps X-Darude-Username on every outbound REST
#      call from the session's principal — that's it. No admin
#      token, no per-principal user creation (the patch handles
#      it), no token cache.
#   3. socat bridges http.sock <-> 127.0.0.1:5230 for the HTTP
#      UI. platformd's reverse proxy already injects
#      X-Darude-Username on UI traffic; memos sees it directly.
#
# Authority: no secrets, no egress.

set -e

APP=/darude/workspace/apps/memos
MEMOS_BIN="$APP/dist/memos"
MEMOS_BRIDGE=/darude/workspace/platformd-rs/target/release/memos-bridge
PORT=5230

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "memos: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$MEMOS_BIN" ]; then
  echo "memos: binary missing at $MEMOS_BIN. Run 'apps/memos/fetch.sh'." >&2
  exit 1
fi

# --- 1. lo up ---
/sbin/ip link set lo up 2>/dev/null || true

# --- 2. launch memos ---
mkdir -p /darude/state
"$MEMOS_BIN" --addr 127.0.0.1 --port "$PORT" --data /darude/state &
MEMOS_PID=$!
for i in $(seq 1 60); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $MEMOS_PID 2>/dev/null; then
    echo "memos: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 3. launch memos-bridge ---
if [ ! -x "$MEMOS_BRIDGE" ]; then
  echo "memos: bridge binary missing at $MEMOS_BRIDGE." >&2
  echo "memos: (run 'cd platformd-rs && cargo build --release -p darude-memos-bridge')" >&2
  exit 1
fi
"$MEMOS_BRIDGE" &
BRIDGE_PID=$!

# --- 4. socat UDS<->TCP for the HTTP UI ---
rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

# Any child death takes the rest down.
wait -n $MEMOS_PID $BRIDGE_PID $SOCAT_PID
kill $MEMOS_PID $BRIDGE_PID $SOCAT_PID 2>/dev/null || true
