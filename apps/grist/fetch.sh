#!/usr/bin/env bash
# Fetch + build grist-core into ./dist/grist-core.
#
# We pin to a tagged release; grist-core's main branch moves
# fast. Idempotent: skips clone/build if dist/grist-core/_build
# already exists.
#
# Requires on the host: git, yarn (or npm + corepack), node 18+
# and Python 3.11+ (Grist needs python for the formula engine
# even in unsandboxed mode). The grain itself reuses the host's
# /usr/bin/node and /usr/bin/python3 at runtime via the default
# /usr bind in the sandbox spec.

set -euo pipefail
cd "$(dirname "$0")"

VERSION="${GRIST_VERSION:-v1.7.14}"
REPO="https://github.com/gristlabs/grist-core.git"
TARGET="dist/grist-core"
# Absolute path to the patch dir, resolved BEFORE we cd into the checkout.
# `cd "$TARGET"` below moves us two levels down (apps/grist -> dist/grist-core),
# so a "../patches" relative glob there resolves to the nonexistent
# apps/grist/dist/patches and silently matches nothing -- building grist with
# none of our patches applied. Pin it absolutely so the location can't drift.
PATCHES_DIR="$PWD/patches"

# Build the checkout only if it's missing (or GRIST_CLEAN); the image pack at
# the end always runs, so fetch.sh leaves a current img.tar either way.
SCRIPT_DIR="$PWD"
if [ -d "$TARGET/_build" ] && [ -z "${GRIST_CLEAN:-}" ]; then
  echo "grist: $TARGET/_build already present; skipping build (re-run with GRIST_CLEAN=1 to rebuild)."
else

mkdir -p dist

# Clean-rebuild path: blow the whole checkout away (including
# yarn.lock + .yarn) so a re-clone restores it to the exact
# state of the git tag. Half-measures don't work here — an
# earlier fetch.sh fell through silently to a lockfile-
# ignoring `yarn install`, which can persistently corrupt
# yarn.lock so even later --immutable installs resolve the
# wrong versions. The only safe recovery is re-clone.
if [ -n "${GRIST_CLEAN:-}" ] && [ -d "$TARGET" ]; then
  echo "grist: GRIST_CLEAN=1 — removing $TARGET to re-fetch from scratch."
  rm -rf "$TARGET"
fi

if [ ! -d "$TARGET/.git" ]; then
  echo "grist: cloning $REPO @ $VERSION..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$TARGET"
fi

cd "$TARGET"

# Apply our local patches (idempotent). These touch TypeScript under
# app/, so they must land before the build below recompiles to _build.
# git apply --reverse --check first, so a re-run over an already-patched
# checkout (without GRIST_CLEAN) is a no-op instead of a hard failure.
if compgen -G "$PATCHES_DIR/*.patch" >/dev/null; then
  for p in "$PATCHES_DIR"/*.patch; do
    if git apply --reverse --check "$p" 2>/dev/null; then
      echo "grist: patch already applied: $(basename "$p")"
    else
      echo "grist: applying patch: $(basename "$p")"
      git apply "$p"
    fi
  done
fi

echo "grist: installing node deps (this is slow)..."
# Bypass corepack's project-pin search. corepack walks up from
# cwd looking for the nearest package.json with a
# `packageManager` field; if the outer darude/package.json
# pins pnpm (which it does after `corepack use pnpm` at the
# repo root), corepack refuses to run yarn here. Tell corepack
# to use whatever's globally activated for this invocation.
export COREPACK_ENABLE_PROJECT_SPEC=0
# grist-core v1.7.x has NO packageManager field of its own and
# ships a Yarn 1 (classic) format yarn.lock. Without an
# explicit pin corepack falls back to the globally-activated
# `yarn@stable` from setup-ubuntu.sh, which is Yarn 4, and
# Yarn 4 tries to migrate the lockfile to the new format —
# --immutable then correctly refuses ("lockfile would have
# been modified"). Pin yarn 1.22.22 here so the install
# honors the checked-in lockfile cleanly.
echo "grist: pinning yarn 1.22.22 (matches the lockfile format)..."
corepack prepare yarn@1.22.22 --activate >/dev/null
# Pick the right lockfile-honoring install flag by yarn major.
# Yarn 1 (classic): --frozen-lockfile. Yarn 2+ (Berry):
# --immutable.
#
# No silent fall-through: if the install fails, surface the
# error and stop. Falling through to a plain `yarn install`
# would let yarn resolve new versions per the package.json
# semver ranges, drift the lockfile, and bring in
# incompatible newer majors (e.g. file-type@17+ which is
# ESM-only and breaks grist's CJS requires).
YARN_VER=$(yarn --version)
case "$YARN_VER" in
  1.*)
    yarn install --frozen-lockfile
    ;;
  *)
    yarn install --immutable
    ;;
esac

echo "grist: building..."
yarn run build:prod

# Grist's python formula engine deps. Modern Debian/Ubuntu
# block system-wide pip installs (PEP 668 / externally-managed
# environment), so we drop a venv inside the grist checkout and
# install there. start.sh PATH-prepends this venv's bin dir so
# Grist's formula sandbox picks up the right interpreter +
# deps without us having to know its internal env-var name.
if [ -f sandbox/requirements.txt ]; then
  echo "grist: installing python sandbox deps into local venv..."
  if [ ! -d .venv ]; then
    python3 -m venv .venv
  fi
  ./.venv/bin/pip install --quiet --upgrade pip
  ./.venv/bin/pip install --quiet -r sandbox/requirements.txt
fi

echo "grist: ready at $(pwd)"
fi  # end build guard — the image pack below always runs

# --- pack the self-contained OCI image (runtime: image, archive: img.tar) ---
# The heaviest grain: bundles node AND python3 (+ its stdlib at
# /usr/lib/python<ver> and Grist's formula-sandbox .venv), socat (grist binds
# http.sock itself — no ingress `port`, so its template-build readiness deferral
# holds), the built grist-core runtime tree (_build + node_modules + static +
# sandbox + .venv; the .git clone is excluded), the bridge, bash and busybox.
# The python minor version is derived from the venv (see below), not hardcoded.
# The venv's bin/python3 -> /usr/local/bin/python3 -> /usr/bin/python<ver>,
# recreated via --symlink. No host /usr is bound. img.tar is gitignored.
cd "$SCRIPT_DIR"
REPO_ROOT="$(cd ../.. && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-grist-bridge )

# Grist discovers its built-in file parsers through this manifest at runtime.
# The sandbox contains the Python implementations, but without the manifest
# "Import from file" rejects even CSV and XLSX. Require it on every repack.
GA=( --add "start.sh:/app/start.sh"
     --add "$TARGET/plugins/core/manifest.yml:/app/dist/grist-core/plugins/core/manifest.yml" )
# bower_components: grist's jquery-era vendor assets (jquery, jqueryui,
# bootstrap-datepicker), checked into grist-core and served by FlexServer
# as its own static root — omitting it 404s those assets (visible as a
# broken datepicker and jquery-dependent UI).
for d in _build node_modules static bower_components sandbox package.json .venv; do
  [ -e "$TARGET/$d" ] && GA+=( --add "$TARGET/$d:/app/dist/grist-core/$d" )
done

# Bundle the SAME python minor version the formula-sandbox venv was built
# against — its packages (compiled C extensions) are ABI-locked to that minor
# (a 3.11 venv won't import under a 3.12 interpreter, and vice versa). Derive it
# from the venv's interpreter (falling back to the host python3 if there's no
# venv) instead of hardcoding 3.11, so this builds on any python3 host.
PYBIN="$TARGET/.venv/bin/python3"; [ -x "$PYBIN" ] || PYBIN="$(command -v python3)"
PYVER="$("$PYBIN" -c 'import sys; print(f"{sys.version_info.major}.{sys.version_info.minor}")')"
PYBINPATH="/usr/bin/python$PYVER"
PYLIBPATH="/usr/lib/python$PYVER"
[ -x "$PYBINPATH" ] && [ -d "$PYLIBPATH" ] || {
  echo "grist: need the system python $PYVER ($PYBINPATH + $PYLIBPATH) — the version the" >&2
  echo "grist: venv was built with — but it's missing. Install python$PYVER." >&2
  exit 1
}
echo "grist: bundling python $PYVER ($PYBINPATH)"

bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "$(command -v node):/usr/bin/node" \
  --bin "$PYBINPATH:$PYBINPATH" \
  --bin "$(command -v curl):/usr/bin/curl" \
  --bin "$(command -v bash):/bin/bash" \
  --bin "$REPO_ROOT/platformd-rs/target/release/grist-bridge:/app/bin/grist-bridge" \
  --add "$PYLIBPATH:$PYLIBPATH" \
  "${GA[@]}" \
  --symlink "$PYBINPATH:/usr/local/bin/python3" \
  --symlink "$PYBINPATH:/usr/bin/python3" \
  --busybox \
  --name "darude.local/grist" \
  --out "img.tar" >/dev/null
echo "grist: packed img.tar (runtime: image)"

# Build the sealed state template at PACKAGE TIME (docs/grain-templates.md):
# boot the grain once, run its first-boot provisioning (migrations + the single
# org/doc), seal the state, and export it as ./template/. Ships with the package
# and is cloned into every instance at create — the runtime never builds it.
# Needs the platformd binary + runsc (the build boots the grain under gVisor).
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "grist: building state template (boots the grain once under gVisor)..."
  # Build under the same isolation tier the grain runs under at deployment
  # (gVisor), so the sealed state matches. DARUDE_DEFAULT_ISOLATION can override.
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$SCRIPT_DIR"
  echo "grist: sealed template/ ($(du -sh template 2>/dev/null | cut -f1))"
else
  echo "grist: WARNING: $PLATFORMD missing — build it (cargo build --release -p darude-platformd)," >&2
  echo "grist: then re-run this script to produce template/. The grain won't launch without it." >&2
fi
