#!/usr/bin/env bash
# Fetch Node-RED.
#
# Unlike miniflux/forgejo there is NO source patch — the entire darude
# integration is configuration (settings.js: a header Passport strategy
# for the editor + header-token auth for the Admin API). So "fetch" is
# just an npm install of the published package; no clone, no build.
#
# Requires on the host: node + npm.
#
# Idempotent: skips if Node-RED is already installed. Re-run with
# NODERED_CLEAN=1 to wipe and reinstall (after bumping NODERED_VERSION).

set -euo pipefail
cd "$(dirname "$0")"

VERSION="${NODERED_VERSION:-4.1.11}"
DEST="dist"
RED_JS="$DEST/node_modules/node-red/red.js"

if [ -f "$RED_JS" ] && [ -z "${NODERED_CLEAN:-}" ]; then
  # Already installed — skip the npm install, but still (re)pack the image
  # below so fetch.sh always leaves a current img.tar.
  echo "nodered: already installed at $RED_JS (re-run with NODERED_CLEAN=1 to reinstall)."
else
  if [ -n "${NODERED_CLEAN:-}" ]; then
    echo "nodered: NODERED_CLEAN=1 — wiping $DEST/node_modules."
    rm -rf "$DEST/node_modules" "$DEST/package.json" "$DEST/package-lock.json"
  fi
  mkdir -p "$DEST"
  echo "nodered: installing node-red@$VERSION via npm ..."
  npm install --prefix "$DEST" --omit=dev --no-audit --no-fund "node-red@$VERSION"
  echo "nodered: installed ($(node "$RED_JS" --help >/dev/null 2>&1 && echo ok || echo 'check failed'))"
fi
echo "nodered: $RED_JS ready"

# The capnp sidecar (nodered.v1). A darude workspace crate; folding its build
# into fetch.sh (it used to be a separate `cargo build`) makes one script
# produce everything the grain needs.
REPO_ROOT="$(cd ../.. && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-nodered-bridge )

# Pack the self-contained OCI image the manifest points at (runtime: image,
# archive: img.tar). Daemonless, from host artifacts: the node binary (just the
# binary — node-red's deps are the prebuilt dist/node_modules), the bridge, the
# app files (dist, the darude flow node, the settings + cap-node generator),
# bash, busybox coreutils, and the host CA store (for node-red's outbound TLS).
# No host /usr is bound. img.tar is gitignored.
NODE_BIN="$(command -v node)"
CA_ADD=(); [ -d /etc/ssl/certs ] && CA_ADD=( --add "/etc/ssl/certs:/etc/ssl/certs" )
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "$NODE_BIN:/usr/bin/node" \
  --bin "$REPO_ROOT/platformd-rs/target/release/nodered-bridge:/app/bin/nodered-bridge" \
  --bin "$(command -v bash):/bin/bash" \
  --add "dist:/app/dist" \
  --add "darude-node:/app/darude-node" \
  --add "gen-cap-nodes.cjs:/app/gen-cap-nodes.cjs" \
  --add "settings.cjs:/app/settings.cjs" \
  --add "start.sh:/app/start.sh" \
  "${CA_ADD[@]}" \
  --busybox \
  --name "darude.local/nodered" \
  --out "img.tar" >/dev/null
echo "nodered: packed img.tar (runtime: image)"
