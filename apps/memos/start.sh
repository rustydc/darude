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
  # MEMOS_NUKE=1 → wipe the memos sqlite + the prior admin
  # creds before bootstrap. Use to recover when a previous
  # bootstrap created a user but didn't finish persisting the
  # token — the sqlite then holds a user whose password we
  # have, but the password may not match (different randomness
  # on each run unless .admin-pass also persists). Safe on
  # first-run; destroys all memos data otherwise.
  if [ -n "${MEMOS_NUKE:-}" ]; then
    echo "memos: MEMOS_NUKE=1 — wiping memos state in $MEMOS_DATA"
    rm -f "$MEMOS_DATA/memos_prod.db" \
          "$MEMOS_DATA/memos_prod.db-shm" \
          "$MEMOS_DATA/memos_prod.db-wal" \
          "$ADMIN_PASS_FILE"
    # Re-seed the admin password so create + sign-in use the
    # same value against the now-empty db.
    head -c 16 /dev/urandom | xxd -p > "$ADMIN_PASS_FILE"
    chmod 600 "$ADMIN_PASS_FILE"
    ADMIN_PASS="$(cat "$ADMIN_PASS_FILE")"
    # Memos already booted against the now-deleted db; restart
    # it so it picks up the empty file.
    kill "$MEMOS_PID" 2>/dev/null || true
    wait "$MEMOS_PID" 2>/dev/null || true
    "$MEMOS_BIN" --addr 127.0.0.1 --port "$PORT" --data "$MEMOS_DATA" &
    MEMOS_PID=$!
    for i in $(seq 1 60); do
      if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then break; fi
      if ! kill -0 $MEMOS_PID 2>/dev/null; then
        echo "memos: server died after nuke before binding :$PORT" >&2
        exit 1
      fi
      sleep 0.5
    done
  fi

  # v0.29 auth surface (verified against the proto):
  #   - Sign-up:    POST /api/v1/users  body: { user: {...} }
  #   - Sign-in:    POST /api/v1/auth/signin
  #                 body: { passwordCredentials: { username, password } }
  #                 → returns { user, accessToken, accessTokenExpiresAt }
  #                   — that bearer is short-lived; we use it as auth
  #                   for the PAT mint below.
  #   - Long-lived: POST /api/v1/{user.name}/personalAccessTokens
  #                 (NOT /accessTokens — the proto renamed them)
  #                 → returns { token: "..." } — that's the durable
  #                   bearer the bridge wires onto every REST call.

  # 1. Create the admin user. Public while zero users exist;
  #    ADMIN-auth after.
  #
  # Body shape: the proto's `body: "user"` annotation means the
  # HTTP body IS the User message — NOT wrapped in
  # { "user": {...} }. The Role enum is
  # { ROLE_UNSPECIFIED, ADMIN, USER } — there is no "HOST" in
  # v0.29. The State enum is { STATE_UNSPECIFIED, NORMAL,
  # ARCHIVED } and is REQUIRED; we send NORMAL so the user is
  # active out of the gate.
  CREATE_RESP=$(curl -sS -w '\n%{http_code}' -X POST \
    "http://127.0.0.1:$PORT/api/v1/users" \
    -H "Content-Type: application/json" \
    -d "{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\",\"role\":\"ADMIN\",\"state\":\"NORMAL\"}")
  CREATE_CODE=$(echo "$CREATE_RESP" | tail -1)
  CREATE_BODY=$(echo "$CREATE_RESP" | head -n -1)
  case "$CREATE_CODE" in
    2*)
      # Fresh install — user created.
      ;;
    409|400)
      # Already exists (memos returns 409 for duplicates, some
      # builds 400 with the error text). Fine, we just sign in
      # below with the existing password from ADMIN_PASS_FILE.
      :
      ;;
    *)
      echo "memos: failed to create admin user (HTTP $CREATE_CODE): $CREATE_BODY" >&2
      echo "memos: set MEMOS_NUKE=1 in the grain env to wipe state and retry." >&2
      exit 1
      ;;
  esac

  # 2. Sign in. Response carries the user resource AND a
  #    short-lived bearer — no cookies needed.
  SIGNIN=$(curl -sS \
    -X POST "http://127.0.0.1:$PORT/api/v1/auth/signin" \
    -H "Content-Type: application/json" \
    -d "{\"passwordCredentials\":{\"username\":\"$ADMIN_USER\",\"password\":\"$ADMIN_PASS\"}}")
  USER_RESOURCE=$(echo "$SIGNIN" | jq -r '.user.name // empty')
  SHORT_BEARER=$(echo "$SIGNIN" | jq -r '.accessToken // empty')
  if [ -z "$USER_RESOURCE" ] || [ -z "$SHORT_BEARER" ]; then
    echo "memos: sign-in failed: $SIGNIN" >&2
    echo "memos: This usually means memos' sqlite has a user with a" >&2
    echo "       password that doesn't match $ADMIN_PASS_FILE." >&2
    echo "       Either delete the file and the memos db inside" >&2
    echo "       \$MEMOS_DATA and let bootstrap recreate them, or" >&2
    echo "       re-launch the grain with the MEMOS_NUKE=1 env var" >&2
    echo "       set in the manifest to do the same automatically." >&2
    exit 1
  fi

  # 3. Mint a long-lived personal access token under that user,
  #    authed with the short bearer we just got back.
  TOKEN_JSON=$(curl -sS \
    -X POST "http://127.0.0.1:$PORT/api/v1/$USER_RESOURCE/personalAccessTokens" \
    -H "Authorization: Bearer $SHORT_BEARER" \
    -H "Content-Type: application/json" \
    -d '{"description":"darude-bridge"}')
  ACCESS_TOKEN=$(echo "$TOKEN_JSON" | jq -r '.token // empty')
  if [ -z "$ACCESS_TOKEN" ]; then
    echo "memos: failed to mint personal access token: $TOKEN_JSON" >&2
    exit 1
  fi
  echo -n "$ACCESS_TOKEN" > "$ADMIN_TOKEN_FILE"
  chmod 600 "$ADMIN_TOKEN_FILE"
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
