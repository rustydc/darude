#!/usr/bin/env bash
# Host-side preflight: clone HedgeDoc at a pinned release, apply our
# patches, install deps, and build the webpack frontend bundle under
# upstream/ for start.sh. Run on the host before launching the grain
# (same shape as apps/rustpad/fetch.sh and apps/wave/fetch.sh).
# Re-running is cheap-ish — yarn's cache does most of the work, and the
# patch step is idempotent.
set -euo pipefail
cd "$(dirname "$0")"

UPSTREAM_URL="https://github.com/hedgedoc/hedgedoc.git"
UPSTREAM_REV="b09975a3ba1191cc354112097236ca57eab763c8"  # tag 1.10.8

# HedgeDoc 1.10.8 declares `engines.node >=18`. Unlike the 1.9.x line it
# ships as a Yarn 4 project (package.json `packageManager: yarn@4.x`)
# and uses `patch:`-protocol dependencies, which npm cannot install
# (`EUNSUPPORTEDPROTOCOL`) — so we must use yarn. The repo vendors its
# own yarn release under .yarn/releases, so we invoke that exact binary
# via node (no global yarn/corepack needed). `nodeLinker: node-modules`
# in .yarnrc.yml means yarn produces an ordinary node_modules tree that
# `node app.js` can require at runtime.
#
# The frontend still builds with webpack 4, which trips over OpenSSL 3
# on Node 17+, so we set --openssl-legacy-provider when the interpreter
# is new enough to need it. Override the interpreter with
# HEDGEDOC_NODE_BIN.
NODE_BIN="${HEDGEDOC_NODE_BIN:-${CODIMD_NODE_BIN:-node}}"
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
  #   - 02-darude-no-new-note: with CMD_DISABLE_NOTE_CREATION on (hides
  #     "+ New", 403s /new), still auto-create the grain's one fixed note
  #     on first visit instead of 404ing the free-URL create.
  #   - 03-darude-mathjax-webfonts: force MathJax's bundled TeX web fonts
  #     (local-font detection misfires in the framed grain, so \mathcal &
  #     friends would otherwise render as tofu boxes).
  #   - 04-darude-note-create-race: make the fixed note's first-visit
  #     auto-create idempotent. On a cold start the browser and the
  #     hedgedoc-bridge both GET /note and race to create it; the loser
  #     would otherwise see HedgeDoc's 409 "This note already exists."
  #     Reopen the existing note instead of erroring.
  #   - 05-darude-readonly-share: enforce the proxy-injected
  #     X-Darude-Permissions on the realtime path — a share whose rights
  #     carry none of write/edit/owner is read-only: its socket.io
  #     operations are dropped (like upstream's locked notes) and
  #     POST /uploadimage is refused. Absent header = full access.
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

  # Resolve the vendored yarn release the repo pins (yarnPath in
  # .yarnrc.yml). Running it through $NODE_BIN avoids needing a global
  # yarn or corepack on the host.
  YARN_RELEASE="$(ls .yarn/releases/yarn-*.cjs 2>/dev/null | head -n1)"
  if [ -z "$YARN_RELEASE" ]; then
    echo "hedgedoc: no vendored yarn under .yarn/releases — upstream layout changed." >&2
    exit 1
  fi
  YARN=("$NODE_BIN" "$YARN_RELEASE")

  # Install deps and build the production frontend bundle. HedgeDoc has
  # no separate server build step — `node app.js` runs the sources
  # directly; only the webpack client bundle (public/build) needs
  # building. The sqlite3 driver is a bundled dependency, and schema
  # migrations run automatically at boot (umzug) — so there's no extra
  # driver install or migrate step here.
  "${YARN[@]}" install --immutable
  "${YARN[@]}" build
)

echo "hedgedoc: built upstream/ (deps + webpack bundle)"

# The capnp sidecar (hedgedoc.v1). A darude workspace crate; folding its build
# into fetch.sh (it used to be a separate `cargo build`) makes one script
# produce everything the grain needs.
REPO_ROOT="$(cd ../.. && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-hedgedoc-bridge )

# Pack the self-contained OCI image the manifest points at (runtime: image,
# archive: img.tar). Daemonless, from host artifacts. We bundle only HedgeDoc's
# RUNTIME tree (app.js/app.json/package.json + lib + locales + public +
# node_modules) — the .git clone and webpack source are left out — plus the node
# binary, the bridge, bash and busybox coreutils. No host /usr is bound.
# img.tar is gitignored.
NODE_BIN="$(command -v node)"
HD_ADD=( --add "start.sh:/app/start.sh" )
for p in app.js app.json package.json lib locales public node_modules; do
  [ -e "upstream/$p" ] && HD_ADD+=( --add "upstream/$p:/app/upstream/$p" )
done
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "$NODE_BIN:/usr/bin/node" \
  --bin "$REPO_ROOT/platformd-rs/target/release/hedgedoc-bridge:/app/bin/hedgedoc-bridge" \
  --bin "$(command -v bash):/bin/bash" \
  "${HD_ADD[@]}" \
  --busybox \
  --name "darude.local/hedgedoc" \
  --out "img.tar" >/dev/null
echo "hedgedoc: packed img.tar (runtime: image)"

# Build the sealed state template at PACKAGE TIME (docs/grain-templates.md): boot
# the grain once, let its umzug migrations run, seal the home DB as ./template/.
# Ships with the package and is cloned into every instance at create — the
# runtime never builds it. Needs the platformd binary + runsc.
SCRIPT_DIR="$PWD"  # fetch.sh cd'd into its own dir at the top
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "hedgedoc: building state template (boots the grain once under gVisor)..."
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$SCRIPT_DIR"
  echo "hedgedoc: sealed template/ ($(du -sh "$SCRIPT_DIR/template" 2>/dev/null | cut -f1))"
else
  echo "hedgedoc: WARNING: $PLATFORMD missing — build it (cargo build --release -p darude-platformd)," >&2
  echo "hedgedoc: then re-run this script to produce template/. The grain won't launch without it." >&2
fi
