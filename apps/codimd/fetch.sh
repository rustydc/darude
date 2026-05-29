#!/usr/bin/env bash
# Host-side preflight: clone CodiMD at a pinned release, apply our
# identity patch, install deps, and build the webpack frontend bundle
# under upstream/ for start.sh. Run on the host before launching the
# grain (same shape as apps/rustpad/fetch.sh and apps/wave/fetch.sh).
# Re-running is cheap-ish — npm's cache does most of the work, and the
# patch step is idempotent.
set -euo pipefail
cd "$(dirname "$0")"

UPSTREAM_URL="https://github.com/hackmdio/codimd.git"
UPSTREAM_REV="3f5bd4228a1351a8fe1b5a82e3a0ade09424c570"  # tag 2.6.1

# CodiMD 2.6.1 pins `engines.node >=14 <17` and builds with webpack 4,
# which trips over OpenSSL 3 on Node 17+. The rest of darude runs on a
# modern Node; CodiMD is the wave-style exception (cf. wave pinning
# JDK 8). Prefer a Node 16 binary: set CODIMD_NODE_BIN=/path/to/node16
# (e.g. an nvm install) if your default `node` is newer. We still set
# --openssl-legacy-provider as a best-effort fallback so a too-new Node
# at least attempts the build.
NODE_BIN="${CODIMD_NODE_BIN:-node}"
NPM_BIN="${CODIMD_NPM_BIN:-npm}"
node_major="$("$NODE_BIN" -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)"
if [ "$node_major" -ge 17 ] 2>/dev/null; then
  echo "codimd: warning — $NODE_BIN is Node $node_major; CodiMD 2.6.1 wants 14-16." >&2
  echo "codimd: building with NODE_OPTIONS=--openssl-legacy-provider; set CODIMD_NODE_BIN to a Node 16 for a clean build." >&2
  export NODE_OPTIONS="${NODE_OPTIONS:-} --openssl-legacy-provider"
fi

if [ ! -d upstream/.git ]; then
  rm -rf upstream
  git clone "$UPSTREAM_URL" upstream
fi
(
  cd upstream
  git fetch --depth 1 origin "$UPSTREAM_REV" 2>/dev/null || git fetch origin
  git checkout --quiet "$UPSTREAM_REV"
)

(
  cd upstream
  # Apply our local patches:
  #   - 00-darude-display-name: use the proxy-injected
  #     X-Darude-Display-Name header as the anonymous editor's name
  #     instead of CodiMD's random "Guest <animal>".
  # git apply each .patch, skipping any already applied (so re-running
  # fetch.sh is idempotent), exactly like apps/rustpad/fetch.sh.
  for p in ../patches/*.patch; do
    if git apply --reverse --check "$p" 2>/dev/null; then
      echo "patch already applied: $(basename "$p")"
    else
      git apply "$p"
      echo "applied: $(basename "$p")"
    fi
  done

  # The migration tooling (`sequelize db:migrate`, run from start.sh)
  # reads .sequelizerc to find lib/migrations + the db config. Upstream
  # ships it as an example; activate it. It resolves the db config from
  # config.js -> lib/config, which honours CMD_CONFIG_FILE / NODE_ENV
  # at runtime — so the same SQLite settings reach both the CLI and the
  # app. We do NOT copy config.json.example: start.sh points
  # CMD_CONFIG_FILE at a generated, state-dir-rooted config instead.
  cp -f .sequelizerc.example .sequelizerc

  # Install deps and build the production frontend bundle. CodiMD has
  # no separate server build step — `node app.js` runs the sources
  # directly; only the webpack client bundle needs building.
  "$NPM_BIN" install

  # The SQLite driver is not in CodiMD's dependencies (upstream ships
  # pg/mysql/mariadb; sqlite3 is an opt-in extra — Sequelize errors
  # with "Please install sqlite3 package manually" without it). Our
  # grain stores notes in SQLite (see start.sh), so add the driver.
  # sqlite3 5.1.x ships prebuilt binaries for current Node and works
  # with CodiMD's Sequelize 5.21.
  "$NPM_BIN" install sqlite3@^5.1.6

  "$NPM_BIN" run build
)

echo "codimd: built upstream/ (deps + webpack bundle + .sequelizerc)"
