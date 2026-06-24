#!/usr/bin/env bash
# Build the Outline grain image: fetch upstream, graft in the proxy-auth plugin
# + the PGlite Postgres shim, build, and pack a self-contained OCI image.
#
# SPIKE NOTE: Outline is a large yarn/TypeScript app. This script is the
# productionization path; the empirically-validated core of the spike is the
# PGlite migration run (see README "Spike results"). Steps marked [unvalidated]
# below are written by analogy to the other Node ports (hedgedoc) and have not
# been run end-to-end in the spike environment.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
cd "$ROOT"

VERSION="${OUTLINE_VERSION:-v1.8.1}"
SRC="dist/outline-src"
UPSTREAM_REPO="outline/outline"

# --- 1. fetch upstream -------------------------------------------------------
# NB: in the locked-down build/egress environment the git smart-protocol is
# policy-denied (403), but the codeload release tarball is allowed. So we fetch
# a pinned release tarball rather than `git clone`.
if [ -d "$SRC" ] && [ -z "${OUTLINE_CLEAN:-}" ]; then
  echo "outline: $SRC present (re-run with OUTLINE_CLEAN=1 to refetch)."
else
  rm -rf "$SRC"; mkdir -p "$SRC"
  echo "outline: fetching $UPSTREAM_REPO $VERSION tarball..."
  curl -fsSL "https://codeload.github.com/$UPSTREAM_REPO/tar.gz/refs/tags/$VERSION" \
    | tar xz -C "$SRC" --strip-components=1
fi

# --- 2. graft the proxy-auth plugin -----------------------------------------
# A first-class Outline plugin (Hook.AuthProvider); see plugin/proxy. Copied in,
# not patched, so it survives upstream bumps cleanly.
echo "outline: installing proxy-auth plugin..."
rm -rf "$SRC/plugins/proxy"
cp -r plugin/proxy "$SRC/plugins/proxy"

# --- 2b. inject the auto-login redirect -------------------------------------
# Outline has no middleware Hook, so the provider alone leaves the user on the
# login page. This marker-guarded injector adds a redirect to /auth/proxy for
# header-authenticated requests with no session cookie. Idempotent.
echo "outline: injecting auto-login redirect..."
node patches/0001-proxy-autologin.mjs "$SRC/server/routes/index.ts"

# --- 3. graft the PGlite Postgres shim + deps -------------------------------
cp pglite-server.mjs "$SRC/pglite-server.mjs"

# --- 4. build [unvalidated] --------------------------------------------------
# Outline pins Yarn 4 via corepack; node-modules linker.
export COREPACK_NPM_REGISTRY="${COREPACK_NPM_REGISTRY:-https://registry.npmjs.org}"
# Throttle network concurrency — the default storm gets connections reset behind
# the egress proxy.
export YARN_NETWORK_CONCURRENCY="${YARN_NETWORK_CONCURRENCY:-2}"
export YARN_HTTP_RETRY="${YARN_HTTP_RETRY:-8}"
export YARN_HTTP_TIMEOUT="${YARN_HTTP_TIMEOUT:-600000}"
( cd "$SRC"
  corepack enable 2>/dev/null || true
  corepack prepare yarn@4.11.0 --activate
  yarn install
  # PGlite + the wire-protocol socket server, used by pglite-server.mjs.
  yarn add @electric-sql/pglite@^0.5 @electric-sql/pglite-socket@^0.2
  yarn build
)

# --- 5. pack the OCI image [unvalidated] ------------------------------------
# Bundle: node, a static redis-server, Outline's built tree + node_modules +
# server sources needed by the sequelize migrate (server/migrations,
# server/config, .sequelizerc), pglite-server.mjs, start.sh, busybox.
echo "outline: packing image..."
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "$(command -v node):/usr/bin/node" \
  --bin "$(command -v redis-server):/usr/bin/redis-server" \
  --bin "$(command -v bash):/bin/bash" \
  --add "$SRC:/app/upstream" \
  --add "pglite-server.mjs:/app/pglite-server.mjs" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/outline" \
  --out "img.tar" >/dev/null
echo "outline: packed img.tar"

# --- 6. build the state template (schema + migrations) ----------------------
# Boots the grain capless+egressless, runs the full migration chain into the
# PGlite data dir under state/, seals it. Deployment instances clone it and the
# migrate step becomes a no-op. Per-instance secrets are minted into run/ at
# boot, never sealed.
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "outline: building state template..."
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$ROOT"
else
  echo "outline: platformd not built; skipping state template (cold boot will migrate)." >&2
fi
