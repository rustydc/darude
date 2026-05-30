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

if [ -d "$TARGET/_build" ]; then
  echo "grist: $TARGET/_build already present; skipping fetch."
  exit 0
fi

mkdir -p dist
if [ ! -d "$TARGET/.git" ]; then
  echo "grist: cloning $REPO @ $VERSION..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$TARGET"
fi

cd "$TARGET"
echo "grist: installing node deps (this is slow)..."
# Yarn Berry uses --immutable; Yarn 1 (classic) uses
# --frozen-lockfile. Try Berry first, fall back to classic, then
# fall back to a plain install for anything else (npm shim, etc).
# We don't care which one — just need a successful install.
if ! yarn install --immutable 2>/dev/null; then
  if ! yarn install --frozen-lockfile 2>/dev/null; then
    yarn install
  fi
fi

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
