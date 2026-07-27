#!/usr/bin/env bash
# Fetch the upstream SilverBullet server release binary + build the
# capnp bridge + pack the grain image.
#
# No source build and no patches: SilverBullet is single-user per
# space, which is exactly the platform's per-user grain model, so the
# upstream binary runs unmodified (auth off behind the platform proxy,
# shell backend disabled in start.sh). Contrast memos/hedgedoc, which
# needed identity patches to be multi-user inside one grain.
#
# Requires on the host: curl, unzip. setup-ubuntu.sh installs them.
#
# Idempotent: skips the download if dist/silverbullet already exists.
# Re-run with SILVERBULLET_CLEAN=1 to wipe and re-download (use after
# bumping SILVERBULLET_VERSION).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VERSION="${SILVERBULLET_VERSION:-2.9.0}"
ASSET="silverbullet-server-linux-x86_64.zip"
URL="https://github.com/silverbulletmd/silverbullet/releases/download/${VERSION}/${ASSET}"

if [ -n "${SILVERBULLET_CLEAN:-}" ]; then
  echo "silverbullet: SILVERBULLET_CLEAN=1 — wiping dist/."
  rm -rf dist
fi

if [ -x dist/silverbullet ]; then
  echo "silverbullet: dist/silverbullet already fetched; re-run with SILVERBULLET_CLEAN=1 to re-download."
else
  mkdir -p dist
  echo "silverbullet: downloading $ASSET @ $VERSION..."
  curl -fsSL -o "dist/$ASSET" "$URL"
  unzip -o -d dist "dist/$ASSET" >/dev/null
  rm -f "dist/$ASSET"
  if [ ! -f dist/silverbullet ]; then
    echo "silverbullet: expected a 'silverbullet' binary in $ASSET; got:" >&2
    ls -la dist >&2
    exit 1
  fi
  chmod +x dist/silverbullet
  echo "silverbullet: dist/silverbullet ready ($(file -b dist/silverbullet | cut -d, -f1))"
fi

# The catalog icon (manifest `icon: dist/logo.png`). The release zip is
# server-binary-only, so pull the logo from the same pinned source tag.
if [ ! -f dist/logo.png ]; then
  curl -fsSL -o dist/logo.png \
    "https://raw.githubusercontent.com/silverbulletmd/silverbullet/${VERSION}/client/images/logo.png"
  echo "silverbullet: dist/logo.png (catalog icon) ready"
fi

# The capnp sidecar (silverbullet.v1). A darude workspace crate, so it
# builds here too — one script produces everything the grain needs.
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-silverbullet-bridge )

# Pack the self-contained OCI image the manifest points at (runtime:
# image, archive: img.tar). Daemonless, from host artifacts — the
# upstream binary + the bridge + their glibc closure + a static busybox
# /bin/sh — so the grain runs under gVisor without binding the host
# /usr. img.tar is gitignored.
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "dist/silverbullet:/app/bin/silverbullet" \
  --bin "$REPO_ROOT/platformd-rs/target/release/silverbullet-bridge:/app/bin/silverbullet-bridge" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/silverbullet" \
  --out "img.tar" >/dev/null
echo "silverbullet: packed img.tar (runtime: image)"
