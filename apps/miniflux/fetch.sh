#!/usr/bin/env bash
# Fetch + patch + build Miniflux from source.
#
# We build from source (not the upstream release binary) because we
# need a tiny patch that teaches Miniflux to trust X-Darude-Username as
# a forward-auth header on the /v1 API too — Miniflux already honors it
# on the web UI (AUTH_PROXY_HEADER), the patch just extends the same
# trust to the API the bridge calls. That collapses the whole sign-in /
# token / cookie flow into "the supervisor already authenticated this
# request, use that identity." (Same trick apps/memos does.)
#
# Miniflux's web assets are committed + go:embed'd, so there's NO Node
# build step — unlike memos, this is a single `go build`.
#
# Requires on the host: git, go (>= the version in upstream's go.mod).
# setup-ubuntu.sh installs them.
#
# Idempotent: skips if dist/miniflux already exists. Re-run with
# MINIFLUX_CLEAN=1 to wipe and rebuild from scratch (use after bumping
# MINIFLUX_VERSION or editing the patch).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VERSION="${MINIFLUX_VERSION:-2.2.7}"
REPO="https://github.com/miniflux/v2.git"
SRC="dist/miniflux-src"
PATCH="$(pwd)/patches/0001-darude-trust-header.patch"

if [ -x dist/miniflux ] && [ -z "${MINIFLUX_CLEAN:-}" ]; then
  echo "miniflux: dist/miniflux already built; re-run with MINIFLUX_CLEAN=1 to rebuild."
  exit 0
fi

if [ -n "${MINIFLUX_CLEAN:-}" ]; then
  echo "miniflux: MINIFLUX_CLEAN=1 — wiping $SRC + dist/miniflux."
  rm -rf "$SRC" dist/miniflux
fi

mkdir -p dist
if [ ! -d "$SRC/.git" ]; then
  echo "miniflux: cloning $REPO @ $VERSION..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
fi

cd "$SRC"

# Apply our patch (idempotent — git apply --check first).
if git apply --check "$PATCH" 2>/dev/null; then
  echo "miniflux: applying darude-trust-header patch..."
  git apply "$PATCH"
else
  # Already applied (or conflicts). Verify by checking for a marker the
  # patch introduces; if present we're done, otherwise bail clearly.
  if grep -q 'darudeProxyAuth' internal/api/middleware.go 2>/dev/null; then
    echo "miniflux: patch already applied; continuing."
  else
    echo "miniflux: patch did not apply cleanly. Probably needs a re-roll" >&2
    echo "miniflux: against the current Miniflux tag ($VERSION)." >&2
    exit 1
  fi
fi

# Build the Go binary. Web assets are embedded via go:embed (already in
# the tree), so no frontend build is needed.
echo "miniflux: building Go binary..."
mkdir -p .gocache .gomodcache
GOFLAGS=-mod=mod GOCACHE="$(pwd)/.gocache" GOMODCACHE="$(pwd)/.gomodcache" \
  go build -o "$ROOT/dist/miniflux" .

cd "$ROOT"
echo "miniflux: dist/miniflux ready ($(file -b dist/miniflux | cut -d, -f1))"
