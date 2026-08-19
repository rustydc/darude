#!/bin/bash
# In-image launcher for the nodered grain (runtime: image; see darude.app.yaml).
#
# Architecture:
#
#   1. Node-RED runs on 127.0.0.1:1880 — one instance per grain, one flow
#      workspace (grain-per-flow-workspace, the grist-per-doc analog). Its
#      userDir (flows.json, credentials, node modules) lives in the
#      grain's persistent state.
#   2. Auth is pure config (settings.cjs) — NO source patch. The web editor
#      authenticates via a header Passport strategy reading
#      X-Darude-Username + X-Darude-Permissions (passwordless, per-accessor
#      read/write); the bridge's Admin API calls authenticate via the same
#      handle header (full perms, bridge enforces read/write).
#   3. nodered-bridge registers the capnp nodered.v1 surface over
#      $DARUDE_PLATFORM_SOCKET (registration = readiness), stamping
#      the calling session's handle on every Admin API call.
#   4. The editor UI is exposed via the static ingress bridge: the manifest
#      declares `port: 1880`, so the platform binds $DARUDE_HTTP_SOCKET and
#      forwards it to 127.0.0.1:1880 — no socat, no /sbin/ip. platformd's
#      reverse proxy injects the identity + permission headers.
#
# Egress IS in play: Node-RED's HTTP Request nodes honor http_proxy/
# https_proxy, so the HTTPS_PROXY the supervisor injects routes those
# calls through the per-grain forward proxy (allowlist + SSRF block +
# audit). Non-HTTP egress (raw TCP/MQTT nodes) is blocked outright by the
# grain's empty netns.
#
# Packaging: runs inside a self-contained OCI image (fetch.sh ->
# scripts/pack-app-image.sh) that bundles the node binary, node-red's prebuilt
# dist, the bridge, bash and busybox coreutils — nothing is bound from the host
# but the run + state dirs. So /app, not /darude/workspace, and node is on PATH.

set -e

# In-image PATH: the bundled node binary at /usr/bin, busybox coreutils at /bin.
export PATH="/usr/bin:/bin:${PATH:-}"

APP=/app
RED_JS="$APP/dist/node_modules/node-red/red.js"
NODERED_BRIDGE="$APP/bin/nodered-bridge"
PORT=1880

STATE=/darude/state
export NODERED_USER_DIR="$STATE/nodered"
SECRET_FILE="$NODERED_USER_DIR/.darude-credential-secret"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "nodered: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -f "$RED_JS" ]; then
  echo "nodered: Node-RED not installed at $RED_JS (rebuild the image: apps/nodered/fetch.sh)." >&2
  exit 1
fi
if [ ! -x "$NODERED_BRIDGE" ]; then
  echo "nodered: bridge binary missing at $NODERED_BRIDGE (rebuild the image)." >&2
  exit 1
fi

# --- 2. state + a stable credential secret (persisted) ---
mkdir -p "$NODERED_USER_DIR"
if [ ! -s "$SECRET_FILE" ]; then
  head -c 32 /dev/urandom | base64 | tr -d '/+=\n' > "$SECRET_FILE"
fi
NODERED_CREDENTIAL_SECRET="$(cat "$SECRET_FILE")"
export NODERED_CREDENTIAL_SECRET
export NODERED_LOG_LEVEL="${NODERED_LOG_LEVEL:-info}"

# --- 2b. tool inlet: socket + custom node ---
# The bridge binds this socket; the "darude call" flow node connects to it
# to invoke powerboxed caps. Both read the same env var.
export DARUDE_NODERED_TOOL_SOCK="$NODERED_USER_DIR/darude-tool.sock"
# Make the "darude call" node discoverable as an installed module (the
# standard userDir/node_modules mechanism).
mkdir -p "$NODERED_USER_DIR/node_modules"
ln -sfn "$APP/darude-node" "$NODERED_USER_DIR/node_modules/node-red-contrib-darude"

# Per-cap palette nodes. The bridge persists the offered-cap catalog to this
# file when caps arrive (accept_cap); we regenerate one Node-RED node per cap
# from the LAST-known catalog before Node-RED loads. Node-RED registers
# palette types at load, so this refreshes on grain restart: powerbox a cap,
# restart the grain, and its node appears (on restart the bridge re-persists
# the catalog, and platformd replays the offers, before this runs next time).
# The generic "darude call" node above stays as a catch-all. Non-fatal: a
# generation hiccup just means no per-cap nodes this launch.
export DARUDE_NODERED_CAPS_FILE="$NODERED_USER_DIR/.darude-caps.json"
node "$APP/gen-cap-nodes.cjs" "$DARUDE_NODERED_CAPS_FILE" \
  "$NODERED_USER_DIR/node_modules/node-red-contrib-darude-caps" \
  || echo "nodered: per-cap node generation failed; continuing" >&2

# --- 3. launch Node-RED ---
# --settings points at the darude integration; --userDir keeps all state
# in the grain. node-red reads HTTPS_PROXY from the environment for its
# HTTP Request nodes.
node "$RED_JS" --settings "$APP/settings.cjs" --userDir "$NODERED_USER_DIR" &
NODERED_PID=$!

for _ in $(seq 1 120); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $NODERED_PID 2>/dev/null; then
    echo "nodered: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 4. launch nodered-bridge ---
"$NODERED_BRIDGE" &
BRIDGE_PID=$!

cleanup() {
  kill $NODERED_PID $BRIDGE_PID 2>/dev/null || true
}
trap cleanup EXIT

wait -n $NODERED_PID $BRIDGE_PID
