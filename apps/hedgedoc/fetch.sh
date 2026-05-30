#!/usr/bin/env bash
# Host-side preflight: clone HedgeDoc at a pinned release, apply our
# patches, install deps, and build the webpack frontend bundle under
# upstream/ for start.sh. Run on the host before launching the grain
# (same shape as apps/rustpad/fetch.sh and apps/wave/fetch.sh).
# Re-running is cheap-ish — npm's cache does most of the work, and the
# patch step is idempotent.
set -euo pipefail
cd "$(dirname "$0")"

UPSTREAM_URL="https://github.com/hedgedoc/hedgedoc.git"
UPSTREAM_REV="8f3ac40dee0fab1fad9a09a89db2bcf75b8f7e08"  # tag 1.10.8

# HedgeDoc 1.10.8 declares `engines.node >=18`. Its only stack change
# from the 1.9.x line is socket.io (v2 -> v4); it still builds with
# webpack 4 (trips over OpenSSL 3 on Node 17+) and still pins
# sequelize 5 against connect-session-sequelize 8 (npm 7+ ERESOLVE), so
# the --openssl-legacy-provider and --legacy-peer-deps workarounds below
# are still needed. Override the interpreter with HEDGEDOC_NODE_BIN.
NODE_BIN="${HEDGEDOC_NODE_BIN:-${CODIMD_NODE_BIN:-node}}"
NPM_BIN="${HEDGEDOC_NPM_BIN:-${CODIMD_NPM_BIN:-npm}}"
node_major="$("$NODE_BIN" -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)"
if [ "$node_major" -ge 17 ] 2>/dev/null; then
  echo "hedgedoc: $NODE_BIN is Node $node_major; webpack 4 needs OpenSSL legacy mode." >&2
  echo "hedgedoc: building with NODE_OPTIONS=--openssl-legacy-provider." >&2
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
  #     instead of HedgeDoc's random "Guest <name>".
  #   - 01-darude-single-document: redirect the grain root to one fixed
  #     note (no welcome/landing page), the rustpad single-document model.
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

  # Install deps and build the production frontend bundle. HedgeDoc has
  # no separate server build step — `node app.js` runs the sources
  # directly; only the webpack client bundle (public/build) needs
  # building. The sqlite3 driver is already a bundled dependency, and
  # schema migrations run automatically at boot (umzug) — so there's no
  # extra driver install or migrate step here (cf. the codimd port).
  #
  # --legacy-peer-deps: HedgeDoc 1.9.9 pins sequelize@5, but its
  # connect-session-sequelize@7 declares a peer of sequelize@>=6.1.0.
  # Upstream builds with yarn (which doesn't enforce peer ranges); npm 7+
  # aborts with ERESOLVE. The peer mismatch is benign here —
  # connect-session-sequelize 7 works against sequelize 5 in HedgeDoc's
  # tested tree — so we tell npm to install anyway.
  "$NPM_BIN" install --legacy-peer-deps
  "$NPM_BIN" run build
)

echo "hedgedoc: built upstream/ (deps + webpack bundle)"
