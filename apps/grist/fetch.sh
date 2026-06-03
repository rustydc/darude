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

if [ -d "$TARGET/_build" ] && [ -z "${GRIST_CLEAN:-}" ]; then
  echo "grist: $TARGET/_build already present; skipping fetch."
  echo "grist: re-run with GRIST_CLEAN=1 to wipe the checkout and rebuild from scratch."
  exit 0
fi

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
