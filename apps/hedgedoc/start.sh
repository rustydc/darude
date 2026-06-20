#!/bin/bash
# HedgeDoc launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns (/sbin/ip via the
#      read-only /usr bind; CAP_NET_ADMIN holds in our user namespace).
#   2. root all writable state (SQLite db, uploads, tmp, session
#      secret) under DARUDE_STATE_DIR — the workspace bind is read-only.
#   3. generate a HedgeDoc config.json keyed on `production` and point
#      CMD_CONFIG_FILE at it (SQLite store + uploads dir).
#   4. launch HedgeDoc on TCP 127.0.0.1:3000 — it runs pending umzug
#      migrations against the SQLite store itself at boot.
#   5. wait for the port, then socat-bridge UDS <-> TCP for the proxy.
#
# `-T 86400` on socat: HedgeDoc's socket.io (WebSocket) connections idle
# for the duration of an editing session; the default 0.5s half-close
# timeout would kill them prematurely (same fix as rustpad/wave).

set -e

APP=/darude/workspace/apps/hedgedoc
UPSTREAM="$APP/upstream"
PORT=3000

NODE_BIN="${HEDGEDOC_NODE_BIN:-${CODIMD_NODE_BIN:-node}}"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "hedgedoc: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -d "$UPSTREAM/node_modules" ] || [ ! -d "$UPSTREAM/public/build" ]; then
  echo "hedgedoc: upstream not built at $UPSTREAM. Run apps/hedgedoc/fetch.sh on the host." >&2
  exit 1
fi

/sbin/ip link set lo up 2>/dev/null || true

# All writable state lives on the per-instance state dir, a read-write
# bind mount that only `delete` purges. The workspace itself is mounted
# read-only, so nothing here may write into $UPSTREAM.
STATE_DIR="${DARUDE_STATE_DIR:-/darude/state}"
mkdir -p "$STATE_DIR/uploads" "$STATE_DIR/tmp"
export TMPDIR="$STATE_DIR/tmp"   # HedgeDoc's tmpPath defaults to os.tmpdir()

# Session secret: generate once and persist, so cookies survive a
# restart (an unset secret defaults to a random one each boot, logging
# everyone out).
#
# Template-build mode uses a THROWAWAY secret and never persists it: a
# session-signing key baked into the state template would be shared by
# every clone — a cross-grain cookie-forging primitive. Each instance
# generates its own on first boot instead (docs/grain-templates.md).
SECRET_FILE="$STATE_DIR/session.secret"
if [ -n "${DARUDE_TEMPLATE_BUILD:-}" ]; then
  SESSION_SECRET="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
else
  if [ ! -s "$SECRET_FILE" ]; then
    head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$SECRET_FILE"
  fi
  SESSION_SECRET="$(cat "$SECRET_FILE")"
fi

# HedgeDoc config (merged after defaults, before env vars). We set the
# two knobs with no CMD_* env equivalent — the SQLite store and the
# uploads dir — here; everything else is set via CMD_* below. Storage
# paths must be absolute (cwd is $UPSTREAM at runtime).
CONFIG_FILE="$STATE_DIR/config.json"
cat > "$CONFIG_FILE" <<JSON
{
  "production": {
    "db": { "dialect": "sqlite", "storage": "$STATE_DIR/hedgedoc.sqlite" },
    "uploadsPath": "$STATE_DIR/uploads"
  }
}
JSON

cd "$UPSTREAM"

export NODE_ENV=production
export CMD_CONFIG_FILE="$CONFIG_FILE"
export CMD_HOST=127.0.0.1
export CMD_PORT="$PORT"
# Verbose logging while we debug the realtime/OFFLINE behaviour: this
# surfaces socket.io connect/disconnect/'secure' lines that never reach
# the browser. Drop back to info (the default) once the grain is stable.
export CMD_LOGLEVEL="${CMD_LOGLEVEL:-debug}"
# Sandstorm-style anonymous single-user grain: the shell owns auth, so
# HedgeDoc's own login surface stays off and anonymous editing stays on.
export CMD_ALLOW_ANONYMOUS=true
export CMD_ALLOW_ANONYMOUS_EDITS=true
export CMD_ALLOW_FREEURL=true
export CMD_DEFAULT_PERMISSION=freely
# Single-document grain: there is only ever the one fixed /note. Disable
# HedgeDoc's note-creation surface so the "+ New" button is hidden and
# the /new routes 403 (controller.createFromPOST → errorForbidden). The
# grain's own fixed note still auto-creates on first visit — that one
# carve-out lives in patches/02-darude-no-new-note.patch, since upstream
# would otherwise 404 the free-URL auto-create too.
export CMD_DISABLE_NOTE_CREATION=true
export CMD_EMAIL=false
export CMD_ALLOW_EMAIL_REGISTER=false
export CMD_ALLOW_GRAVATAR=false
# egress is false (empty netns) — don't reach a CDN for assets.
export CMD_USECDN=false
# Disable HedgeDoc's CSP. Its style-src/script-src are built as
# `config.serverURL + '/build/'`; with no CMD_DOMAIN set, serverURL is
# empty, so those become the bare path '/build/' — not a valid CSP
# source — and the browser blocks all of the grain's own CSS/JS. The
# grain host is a dynamic per-instance subdomain (and http vs https
# varies local vs deployed), so we can't pin CMD_DOMAIN to fix the CSP.
# darude already supplies the isolation boundary (sandboxed grain,
# per-grain subdomain, shell-owned auth); HedgeDoc's CSP is aimed at a
# multi-tenant public instance and adds nothing here. (If you later
# front the grain with a fixed CMD_DOMAIN, CSP can be re-enabled.)
export CMD_CSP_ENABLE=false
export CMD_IMAGE_UPLOAD_TYPE=filesystem
export CMD_SESSION_SECRET="$SESSION_SECRET"

# HedgeDoc runs pending umzug migrations against the SQLite store itself
# during boot (app.js -> models.runMigrations), so there's no separate
# migrate command.
"$NODE_BIN" app.js &
SERVER_PID=$!

for _ in $(seq 1 120); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $SERVER_PID 2>/dev/null; then
    echo "hedgedoc: server exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# Launch the hedgedoc-bridge sidecar. The port is up by now, so it can
# mint its connect.sid and open the socket.io connection. It serves the
# hedgedoc.v1 capnp surface on DARUDE_SESSION_SOCKET, translating capnp
# calls into OT ops against HedgeDoc's realtime server. Optional — if the
# binary's missing the editor grain still serves HTTP fine; we just don't
# provide the capnp surface (so agents can't attach via powerbox-offer).
BRIDGE=/darude/workspace/platformd-rs/target/release/hedgedoc-bridge
if [ -x "$BRIDGE" ]; then
  "$BRIDGE" &
  BRIDGE_PID=$!
else
  echo "hedgedoc: hedgedoc-bridge binary missing at $BRIDGE; hedgedoc.v1 will not be provided." >&2
  echo "hedgedoc: (run 'cd platformd-rs && cargo build --release -p darude-hedgedoc-bridge')" >&2
  BRIDGE_PID=
fi

rm -f "$DARUDE_HTTP_SOCKET"
/usr/bin/socat -T 86400 -d \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

cleanup() {
  kill $SERVER_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, template-build stop) must
# end in exit 0 — the platform reads a signal death as an unclean stop,
# and a state-template build refuses to seal one. Wait for the server
# so its SQLite store is flushed before we exit.
on_term() {
  cleanup
  wait $SERVER_PID 2>/dev/null || true
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

if [ -n "$BRIDGE_PID" ]; then
  wait -n $SERVER_PID $SOCAT_PID $BRIDGE_PID
  kill $SERVER_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
else
  wait -n $SERVER_PID $SOCAT_PID
  kill $SERVER_PID $SOCAT_PID 2>/dev/null || true
fi
exit 0
