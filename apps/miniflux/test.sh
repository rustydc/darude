#!/usr/bin/env bash
# Verify the darude miniflux patch against a real miniflux/v2 checkout.
#
# Clones a pinned miniflux/v2, applies apps/miniflux/patches/*.patch, and
# builds the affected packages (internal/api + internal/ui) plus `go vet`
# over them — the trust-header patch lives entirely in those two, so this
# proves it applies and compiles against upstream without a full binary
# build, database, or Node step. (Same spirit as apps/grist/test.sh.)
#
# Uses a dedicated checkout at dist/miniflux-src-test, separate from the
# build checkout dist/miniflux-src, which it never touches. CI clones
# fresh; locally the checkout persists for fast reruns.
#
#   apps/miniflux/test.sh         # apply patches + build/vet internal/api
#
# Requires on PATH: git, go (>= upstream go.mod).
set -euo pipefail
cd "$(dirname "$0")"

VERSION="${MINIFLUX_VERSION:-2.2.7}"
REPO="${MINIFLUX_REPO:-https://github.com/miniflux/v2.git}"
SRC="${MINIFLUX_TEST_SRC:-dist/miniflux-src-test}"

mkdir -p "$(dirname "$SRC")"

# 1. checkout (shallow, pinned). Reused across runs.
if [ ! -d "$SRC/.git" ]; then
  echo "miniflux-test: cloning $REPO @ $VERSION ..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
fi

# 2. apply patches idempotently. `git apply --reverse --check` first so a
#    re-run over an already-patched tree is a no-op, not a hard failure.
for p in "$PWD"/patches/*.patch; do
  if git -C "$SRC" apply --reverse --check "$p" 2>/dev/null; then
    echo "miniflux-test: already applied: $(basename "$p")"
  else
    git -C "$SRC" apply "$p"
    echo "miniflux-test: applied: $(basename "$p")"
  fi
done

# 3. build + vet the patched packages. No DB, no full binary needed.
echo "miniflux-test: building + vetting internal/api + internal/ui ..."
mkdir -p "$SRC/.gocache" "$SRC/.gomodcache"
(
  cd "$SRC"
  export GOFLAGS=-mod=mod
  export GOCACHE="$PWD/.gocache" GOMODCACHE="$PWD/.gomodcache"
  go build ./internal/api/... ./internal/ui/...
  go vet ./internal/api/... ./internal/ui/...
)

echo "miniflux-test: OK"
