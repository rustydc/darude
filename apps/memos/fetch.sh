#!/usr/bin/env bash
# Fetch + patch + build memos from source.
#
# We build from source (not the upstream release binary) for two patches:
#   - 0001-darude-trust-header: teaches memos to trust X-Darude-Username as a
#     forward-auth header (same trick grist does natively), collapsing the
#     whole sign-in / cookie / refresh flow into "the supervisor already
#     authenticated this request, use that identity."
#   - 0002-darude-avatar-url: serves every user's avatar from the platform by
#     handle (/_darude/avatar/by-handle/<handle>.webp), so the grain never
#     handles avatar bytes — platformd intercepts that path and serves them.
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
# Serve every user's avatar from the platform (by handle); see
# patches/0002-darude-avatar-url.patch.
PATCH2="$(pwd)/patches/0002-darude-avatar-url.patch"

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

# Apply our patches (idempotent — git apply --check first, then a marker
# grep so a re-run over an already-patched tree is a no-op, not a failure).
apply_patch() { # <patch-file> <marker-grep-file> <marker-symbol>
  local patch="$1" marker_file="$2" marker="$3"
  if git apply --check "$patch" 2>/dev/null; then
    echo "memos: applying $(basename "$patch")..."
    git apply "$patch"
  elif grep -q "$marker" "$marker_file" 2>/dev/null; then
    echo "memos: $(basename "$patch") already applied; continuing."
  else
    echo "memos: $(basename "$patch") did not apply cleanly. Probably needs a" >&2
    echo "memos: re-roll against the current memos tag ($VERSION)." >&2
    exit 1
  fi
}
apply_patch "$PATCH" server/auth/authenticator.go AuthenticateByDarudeUsername
apply_patch "$PATCH2" server/router/api/v1/user_service.go _darude/avatar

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

# The capnp sidecar (memos.v1). A darude workspace crate, so it builds here too;
# folding it into fetch.sh (it used to be a separate `cargo build` the operator
# had to remember) makes one script produce everything the grain needs.
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-memos-bridge )

# Pack the self-contained OCI image the manifest points at (runtime: image,
# archive: img.tar). Daemonless, from host artifacts — the Go binary (frontend
# embedded) + the bridge + their glibc closure + a static busybox /bin/sh — so
# the grain runs under gVisor without binding the host /usr. img.tar is gitignored.
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "dist/memos:/app/bin/memos" \
  --bin "$REPO_ROOT/platformd-rs/target/release/memos-bridge:/app/bin/memos-bridge" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/memos" \
  --out "img.tar" >/dev/null
echo "memos: packed img.tar (runtime: image)"
