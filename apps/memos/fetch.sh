#!/usr/bin/env bash
# Fetch + patch + build memos from source.
#
# We build from source (not the upstream release binary) because we
# need a tiny patch that teaches memos to trust X-Darude-Username
# as a forward-auth header — same trick grist does natively. The
# patch lets us collapse the whole sign-in / cookie / refresh
# flow into "the supervisor already authenticated this request,
# use that identity."
#
# Requires on the host: git, go (>= the version in upstream's
# go.mod), pnpm, node 24+. setup-ubuntu.sh installs all of them.
#
# Idempotent: skips if dist/memos already exists. Re-run with
# MEMOS_CLEAN=1 to wipe and rebuild from scratch (use after
# bumping MEMOS_VERSION or editing the patch).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VERSION="${MEMOS_VERSION:-v0.29.0}"
REPO="https://github.com/usememos/memos.git"
SRC="dist/memos-src"
PATCH="$(pwd)/patches/0001-darude-trust-header.patch"

if [ -x dist/memos ] && [ -z "${MEMOS_CLEAN:-}" ]; then
  echo "memos: dist/memos already built; re-run with MEMOS_CLEAN=1 to rebuild."
  exit 0
fi

if [ -n "${MEMOS_CLEAN:-}" ]; then
  echo "memos: MEMOS_CLEAN=1 — wiping $SRC + dist/memos."
  rm -rf "$SRC" dist/memos
fi

mkdir -p dist
if [ ! -d "$SRC/.git" ]; then
  echo "memos: cloning $REPO @ $VERSION..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
fi

cd "$SRC"

# Apply our patch (idempotent — git apply --check first).
if git apply --check "$PATCH" 2>/dev/null; then
  echo "memos: applying darude-trust-header patch..."
  git apply "$PATCH"
else
  # Already applied (or conflicts). Verify by checking for a
  # marker the patch introduces; if present we're done, otherwise
  # bail with a clear message.
  if grep -q 'AuthenticateByDarudeUsername' server/auth/authenticator.go 2>/dev/null; then
    echo "memos: patch already applied; continuing."
  else
    echo "memos: patch did not apply cleanly. Probably needs a re-roll" >&2
    echo "memos: against the current memos tag ($VERSION)." >&2
    exit 1
  fi
fi

# Build the frontend first — go:embed picks the dist/ output up
# when go build runs against ./cmd/memos.
echo "memos: building frontend (web/)..."
pushd web >/dev/null
pnpm install --frozen-lockfile
pnpm release
popd >/dev/null

# Now build the Go binary.
echo "memos: building Go binary..."
mkdir -p .gocache .gomodcache
GOCACHE="$(pwd)/.gocache" GOMODCACHE="$(pwd)/.gomodcache" \
  go build -o "$ROOT/dist/memos" ./cmd/memos

cd "$ROOT"
echo "memos: dist/memos ready ($(file -b dist/memos | cut -d, -f1))"
