#!/usr/bin/env bash
# Verify the darude Forgejo patch against a real Forgejo checkout.
#
# Clones Forgejo, applies apps/forgejo/patches/*.patch, and builds the
# affected packages (services/auth/method for the grain-authz patch,
# models/user for the avatar patch) plus `go vet` over them — the patches
# live entirely in those two packages, so this proves they apply and compile
# against upstream without the full make build (frontend + cgo binary).
# (Same spirit as apps/miniflux/test.sh.)
#
# Source: defaults to Forgejo's home on Codeberg. In environments that
# can't reach Codeberg, set FORGEJO_REPO to a mirror, e.g.:
#   FORGEJO_REPO=https://github.com/qundao/mirror-forgejo.git apps/forgejo/test.sh
#
# Uses a dedicated checkout at dist/forgejo-src-test, separate from the
# build checkout dist/forgejo-src, which it never touches. Set
# FORGEJO_TEST_GOMODCACHE to a shared module cache to avoid re-downloading
# Forgejo's large dependency tree on every run.
#
# Requires on PATH: git, go (>= upstream go.mod).
set -euo pipefail
cd "$(dirname "$0")"

REPO="${FORGEJO_REPO:-https://codeberg.org/forgejo/forgejo.git}"
# Same pinned tag as fetch.sh so the test proves the patch against the
# ref we actually ship.
REF="${FORGEJO_REF:-v15.0.3}"
SRC="${FORGEJO_TEST_SRC:-dist/forgejo-src-test}"

mkdir -p "$(dirname "$SRC")"

# 1. checkout (shallow). Reused across runs.
if [ ! -d "$SRC/.git" ]; then
  echo "forgejo-test: cloning $REPO @ $REF ..."
  git clone --depth 1 --branch "$REF" "$REPO" "$SRC"
fi

# 2. apply patches idempotently. `git apply --reverse --check` first so a
#    re-run over an already-patched tree is a no-op, not a hard failure.
for p in "$PWD"/patches/*.patch; do
  if git -C "$SRC" apply --reverse --check "$p" 2>/dev/null; then
    echo "forgejo-test: already applied: $(basename "$p")"
  else
    git -C "$SRC" apply "$p"
    echo "forgejo-test: applied: $(basename "$p")"
  fi
done

# 3. build + vet the patched packages. No DB, no frontend, no binary.
echo "forgejo-test: building + vetting services/auth/method + models/user ..."
mkdir -p "$SRC/.gocache"
(
  cd "$SRC"
  export GOFLAGS=-mod=mod
  export GOCACHE="$PWD/.gocache"
  export GOMODCACHE="${FORGEJO_TEST_GOMODCACHE:-$PWD/.gomodcache}"
  go build ./services/auth/method/ ./models/user/
  go vet ./services/auth/method/ ./models/user/
)

echo "forgejo-test: OK"
