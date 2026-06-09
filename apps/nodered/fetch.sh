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
  echo "nodered: already installed at $RED_JS; re-run with NODERED_CLEAN=1 to reinstall."
  exit 0
fi

if [ -n "${NODERED_CLEAN:-}" ]; then
  echo "nodered: NODERED_CLEAN=1 — wiping $DEST/node_modules."
  rm -rf "$DEST/node_modules" "$DEST/package.json" "$DEST/package-lock.json"
fi

mkdir -p "$DEST"
echo "nodered: installing node-red@$VERSION via npm ..."
npm install --prefix "$DEST" --omit=dev --no-audit --no-fund "node-red@$VERSION"

echo "nodered: installed ($(node "$RED_JS" --help >/dev/null 2>&1 && echo ok || echo 'check failed'))"
echo "nodered: $RED_JS ready"
