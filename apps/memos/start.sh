#!/bin/bash
# Memos launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns.
#   2. ensure the seed admin + access token are stashed (first-run
#      bootstrap: register the host user via the public signup
#      endpoint, then call /api/v1/auth/sign-in to get a bearer).
#   3. launch memos pointed at /darude/state for storage.
#   4. wait for memos to bind :5230, then spawn memos-bridge so it
#      can dial outbound REST safely.
#   5. expose memos via socat UDS↔TCP on $DARUDE_HTTP_SOCKET.
#
# Authority: { secret: admin-token, egress: false }. Loopback only
# inside the grain's netns; no external network.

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
  echo "memos: binary missing at $MEMOS_BIN. Run 'pnpm --filter @darude/memos fetch'." >&2
  exit 1
fi

# --- 1. lo up ---
/sbin/ip link set lo up

# --- 2. seed admin + token ---
# Storage dir for the sqlite db + uploads. The `--data` flag below
# tells memos where to put it; we pin to /darude/state so the
# grain's data survives hibernation/restart. (Older memos used
# MEMOS_MODE + MEMOS_DATA env vars; v0.29 dropped MEMOS_MODE
# entirely — prod is the default — and the data dir is set via
# the flag, so we no longer export either.)
MEMOS_DATA=/darude/state

ADMIN_TOKEN_FILE="$MEMOS_DATA/.admin-token"
ADMIN_USER=darude-admin
# Generated once at install; persists across grain restarts. We
# trust the filesystem secrecy of /darude/state, which the sandbox
# scopes to this instance.
ADMIN_PASS_FILE="$MEMOS_DATA/.admin-pass"

mkdir -p "$MEMOS_DATA"
if [ ! -f "$ADMIN_PASS_FILE" ]; then
  # First-run: generate the admin password. Memos requires >= 3
  # chars; 32 hex chars from /dev/urandom is plenty.
  head -c 16 /dev/urandom | xxd -p > "$ADMIN_PASS_FILE"
  chmod 600 "$ADMIN_PASS_FILE"
fi
ADMIN_PASS="$(cat "$ADMIN_PASS_FILE")"

# --- 3. launch memos ---
# v0.29 flag shape: `--addr <host>` and `--port <int>` are
# separate (the help text is misleading — passing host:port to
# --addr makes memos splice --port's default 8081 onto the end
# and crash with "too many colons in address"). `--data` is the
# storage dir. No --mode anymore; prod is the default.
"$MEMOS_BIN" --addr 127.0.0.1 --port "$PORT" --data "$MEMOS_DATA" &
MEMOS_PID=$!

# Wait for memos to bind :5230.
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

# Bootstrap admin on first run. v0.29 reshuffled the auth
# surface:
#   - Sign-up:  POST /api/v1/users    (UserService.CreateUser).
#               Public while zero users exist; HOST-only after.
#   - Sign-in:  POST /api/v1/auth/sessions  (AuthService.CreateSession).
#               Returns a session cookie + the signed-in user.
#   - Mint:     POST /api/v1/{user}/accessTokens
#               (under the session).
# The old /api/v1/auth/{sign-up,sign-in} 404 now.
#
# JSON parsing via jq (installed by scripts/setup-ubuntu.sh) —
# the response shapes are nested enough that grep is fragile.
if [ ! -f "$ADMIN_TOKEN_FILE" ]; then
  # 1. Create the HOST user. Ignore errors (re-runs on a
  #    populated db hit a different code path — sign-in handles
  #    the "user already exists" case).
  curl -sS -o /dev/null -X POST "http://127.0.0.1:$PORT/api/v1/users" \
    -H "Content-Type: application/json" \
    -d "{\"user\":{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\",\"role\":\"HOST\"}}" \
    || true

  # 2. Sign in. The session cookie lives in /tmp/memos-cookies
  #    for the next call; the user resource name comes from the
  #    response body.
  SIGNIN=$(curl -sS -c /tmp/memos-cookies \
    -X POST "http://127.0.0.1:$PORT/api/v1/auth/sessions" \
    -H "Content-Type: application/json" \
    -d "{\"passwordCredentials\":{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\"}}")
  USER_RESOURCE=$(echo "$SIGNIN" | jq -r '.user.name // empty')
  if [ -z "$USER_RESOURCE" ]; then
    echo "memos: failed to extract user resource from sign-in response: $SIGNIN" >&2
    exit 1
  fi

  # 3. Mint a long-lived access token under that user.
  TOKEN_JSON=$(curl -sS -b /tmp/memos-cookies \
    -X POST "http://127.0.0.1:$PORT/api/v1/$USER_RESOURCE/accessTokens" \
    -H "Content-Type: application/json" \
    -d '{"description":"darude-bridge"}')
  ACCESS_TOKEN=$(echo "$TOKEN_JSON" | jq -r '.accessToken // empty')
  if [ -z "$ACCESS_TOKEN" ]; then
    echo "memos: failed to mint access token: $TOKEN_JSON" >&2
    exit 1
  fi
  echo -n "$ACCESS_TOKEN" > "$ADMIN_TOKEN_FILE"
  chmod 600 "$ADMIN_TOKEN_FILE"
  rm -f /tmp/memos-cookies
fi

# --- 4. launch memos-bridge ---
if [ -x "$MEMOS_BRIDGE" ]; then
  DARUDE_MEMOS_ADMIN_TOKEN="$(cat "$ADMIN_TOKEN_FILE")" \
    "$MEMOS_BRIDGE" &
  BRIDGE_PID=$!
else
  echo "memos: bridge binary missing at $MEMOS_BRIDGE; memos.v1 will not be served." >&2
  echo "memos: (run 'cd platformd-rs && cargo build --release -p darude-memos-bridge')" >&2
  BRIDGE_PID=
fi

# --- 5. socat UDS↔TCP for the HTTP UI ---
rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

# If any child dies, take the others down so the supervisor sees
# the whole grain go down (same pattern wave uses).
if [ -n "$BRIDGE_PID" ]; then
  wait -n $MEMOS_PID $SOCAT_PID $BRIDGE_PID
  kill $MEMOS_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
else
  wait -n $MEMOS_PID $SOCAT_PID
  kill $MEMOS_PID $SOCAT_PID 2>/dev/null || true
fi
