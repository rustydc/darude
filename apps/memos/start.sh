#!/bin/bash
# Memos launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns.
#   2. launch memos pointed at /darude/state.
#   3. wait for memos to bind :5230; bootstrap the admin user on
#      first launch (idempotent via the create call's 409 path).
#   4. launch memos-bridge with the admin creds in env. The bridge
#      serves BOTH session.sock (capnp memos.v1) AND http.sock
#      (HTTP reverse-proxy to memos:5230 with the admin cookie
#      injected so the browser never sees a login page).
#
# Authority: no secrets needed up front, no egress. The grain's
# netns has only `lo`; memos + bridge live on 127.0.0.1.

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
/sbin/ip link set lo up

# --- 2. data dir + admin password ---
MEMOS_DATA=/darude/state
mkdir -p "$MEMOS_DATA"

ADMIN_USER=darude-admin
ADMIN_PASS_FILE="$MEMOS_DATA/.admin-pass"
if [ ! -f "$ADMIN_PASS_FILE" ]; then
  head -c 16 /dev/urandom | xxd -p > "$ADMIN_PASS_FILE"
  chmod 600 "$ADMIN_PASS_FILE"
fi
ADMIN_PASS="$(cat "$ADMIN_PASS_FILE")"

# --- 3. launch memos ---
"$MEMOS_BIN" --addr 127.0.0.1 --port "$PORT" --data "$MEMOS_DATA" &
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

# --- 4. ensure the admin exists ---
#
# v0.29 CreateUser: the proto's `body: "user"` annotation maps the
# HTTP body to the User message itself — NO wrapper object. Role
# enum is { ROLE_UNSPECIFIED, ADMIN, USER }; State is REQUIRED and
# enum is { STATE_UNSPECIFIED, NORMAL, ARCHIVED }. Send NORMAL.
#
# Idempotent: 2xx on the fresh case, 409/400 on the "already
# exists" case (both let the bridge sign in with the same
# password from $ADMIN_PASS_FILE on subsequent launches).
CREATE_RESP=$(curl -sS -w '\n%{http_code}' -X POST \
  "http://127.0.0.1:$PORT/api/v1/users" \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\",\"role\":\"ADMIN\",\"state\":\"NORMAL\"}")
CREATE_CODE=$(echo "$CREATE_RESP" | tail -1)
CREATE_BODY=$(echo "$CREATE_RESP" | head -n -1)
case "$CREATE_CODE" in
  2*|409|400)
    : # fine
    ;;
  *)
    echo "memos: create admin failed (HTTP $CREATE_CODE): $CREATE_BODY" >&2
    exit 1
    ;;
esac

# --- 5. launch memos-bridge ---
if [ ! -x "$MEMOS_BRIDGE" ]; then
  echo "memos: bridge binary missing at $MEMOS_BRIDGE." >&2
  echo "memos: (run 'cd platformd-rs && cargo build --release -p darude-memos-bridge')" >&2
  exit 1
fi
# Bridge serves both session.sock (capnp) and http.sock (UI proxy);
# socat is no longer needed.
DARUDE_MEMOS_ADMIN_USER="$ADMIN_USER" \
DARUDE_MEMOS_ADMIN_PASS="$ADMIN_PASS" \
  "$MEMOS_BRIDGE" &
BRIDGE_PID=$!

# Take memos down with the bridge so the supervisor sees the whole
# grain go down on any child failure.
wait -n $MEMOS_PID $BRIDGE_PID
kill $MEMOS_PID $BRIDGE_PID 2>/dev/null || true
