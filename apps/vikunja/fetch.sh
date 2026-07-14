#!/usr/bin/env bash
# Fetch + patch + build Vikunja from source.
#
# We build from source (not the upstream release binary) for two patches:
#   - 0001-darude-trust-header: adds POST /api/v1/darude/token, which
#     trusts the proxy-injected X-Darude-Username header and returns a
#     real per-user JWT, auto-provisioning the user (+ their Inbox
#     project) on first sight. This is the ONLY way accounts come into
#     existence — local auth is disabled at runtime (start.sh).
#   - 0002-darude-frontend-autologin: teaches the web frontend's
#     checkAuth to mint its JWT from that endpoint when none is stored,
#     so users never see a login screen.
#
# Requires on the host: git, go (>= the version in upstream's go.mod),
# pnpm, node 20+. setup-ubuntu.sh installs all of them.
#
# Idempotent: skips if dist/vikunja already exists. Re-run with
# VIKUNJA_CLEAN=1 to wipe and rebuild from scratch (use after bumping
# VIKUNJA_VERSION or editing the patches).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VERSION="${VIKUNJA_VERSION:-v2.3.0}"
# github mirror of code.vikunja.io/vikunja (kolaente.dev requires auth
# for anonymous clones).
REPO="https://github.com/go-vikunja/vikunja.git"
SRC="dist/vikunja-src"
PATCH1="$(pwd)/patches/0001-darude-trust-header.patch"
PATCH2="$(pwd)/patches/0002-darude-frontend-autologin.patch"

if [ -x dist/vikunja ] && [ -z "${VIKUNJA_CLEAN:-}" ]; then
  echo "vikunja: dist/vikunja already built; re-run with VIKUNJA_CLEAN=1 to rebuild."
else

if [ -n "${VIKUNJA_CLEAN:-}" ]; then
  echo "vikunja: VIKUNJA_CLEAN=1 — wiping $SRC + dist/vikunja."
  rm -rf "$SRC" dist/vikunja
fi

mkdir -p dist
if [ ! -d "$SRC/.git" ]; then
  echo "vikunja: cloning $REPO @ $VERSION..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
fi

cd "$SRC"

# Apply our patches (idempotent — git apply --check first, then a marker
# grep so a re-run over an already-patched tree is a no-op, not a failure).
apply_patch() { # <patch-file> <marker-grep-file> <marker-symbol>
  local patch="$1" marker_file="$2" marker="$3"
  if git apply --check "$patch" 2>/dev/null; then
    echo "vikunja: applying $(basename "$patch")..."
    git apply "$patch"
  elif grep -q "$marker" "$marker_file" 2>/dev/null; then
    echo "vikunja: $(basename "$patch") already applied; continuing."
  else
    echo "vikunja: $(basename "$patch") did not apply cleanly. Probably needs a" >&2
    echo "vikunja: re-roll against the current vikunja tag ($VERSION)." >&2
    exit 1
  fi
}
apply_patch "$PATCH1" pkg/routes/api/v1/darude.go DarudeToken
apply_patch "$PATCH2" frontend/src/stores/auth.ts darudeAutoLogin

# Build the frontend first — frontend/embed.go picks dist/ up when the
# Go build runs (go:embed).
echo "vikunja: building frontend (frontend/)..."
pushd frontend >/dev/null
pnpm install --frozen-lockfile
pnpm run build
popd >/dev/null

# Now the Go binary (static; SQLite is pure-Go, no CGO needed).
echo "vikunja: building Go binary..."
mkdir -p .gocache .gomodcache
GOCACHE="$(pwd)/.gocache" GOMODCACHE="$(pwd)/.gomodcache" \
  go build -o "$ROOT/dist/vikunja" .

cd "$ROOT"
echo "vikunja: dist/vikunja ready ($(file -b dist/vikunja | cut -d, -f1))"

fi # dist/vikunja cache

# The capnp sidecar (vikunja.v1). A darude workspace crate, so it builds
# here too — one script produces everything the grain needs.
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-vikunja-bridge )

# Pack the self-contained OCI image the manifest points at (runtime:
# image, archive: img.tar). Daemonless, from host artifacts — the static
# Go binary (frontend embedded) + the bridge + its glibc closure + a
# static busybox /bin/sh — so the grain runs under gVisor without
# binding the host /usr. img.tar is gitignored.
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "dist/vikunja:/app/bin/vikunja" \
  --bin "$REPO_ROOT/platformd-rs/target/release/vikunja-bridge:/app/bin/vikunja-bridge" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/vikunja" \
  --out "img.tar" >/dev/null
echo "vikunja: packed img.tar (runtime: image)"
