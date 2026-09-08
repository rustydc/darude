#!/usr/bin/env bash
# Fetch PhotoPrism's official prebuilt Linux package.
#
# Unlike memos/forgejo/miniflux we don't build from source: PhotoPrism's
# build needs libtensorflow (cgo) + a large frontend toolchain, and
# upstream publishes self-contained installation packages precisely for
# bare-metal setups (https://www.photoprism.app/kb/installation-packages).
# The tarball carries bin/photoprism, the bundled libtensorflow under
# lib/, and the embedded-asset directory assets/ — everything start.sh
# needs. No darude patches: the grain boundary is the auth model
# (PHOTOPRISM_AUTH_MODE=public, see darude.app.yaml), so nothing to
# teach upstream.
#
# Host requirements: curl (or wget), tar; glibc >= 2.35 at runtime
# (Ubuntu 22.04+ / Debian bookworm+ — same floor as the platform).
# Optional feature deps photoprism probes at runtime (ffmpeg, exiftool,
# darktable, rawtherapee) come from the host's /usr via the sandbox's
# ro-bind; missing ones just disable the matching feature.
#
# Idempotent: skips if dist/photoprism/bin/photoprism exists. Re-run
# with PHOTOPRISM_CLEAN=1 to wipe and re-download.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

case "$(uname -m)" in
  x86_64) ARCH=amd64 ;;
  aarch64) ARCH=arm64 ;;
  *)
    echo "photoprism: unsupported arch $(uname -m) (upstream ships amd64/arm64)" >&2
    exit 1
    ;;
esac
URL="${PHOTOPRISM_PKG_URL:-https://dl.photoprism.app/pkg/linux/${ARCH}.tar.gz}"
# dl.photoprism.app only serves a rolling "latest" tarball (no versioned
# path, no checksum sidecar), so the build pins the bytes instead: the
# sha256 of the tarball as recorded when the pin was last refreshed.
# Refresh: download the tarball, run `sha256sum`, paste; note the
# server's ETag/Last-Modified alongside so the bump is traceable.
#   amd64: ETag "dka30qzuq0iw6ullfb", Last-Modified 2026-07-28 (414 MB)
# A custom PHOTOPRISM_PKG_URL (or PHOTOPRISM_SHA256="") skips the check.
case "$ARCH" in
  amd64) DEFAULT_SHA256=914c51098d67a631785f4cb1b589b19fad7381ad559d34923ec231eb776de998 ;;
  *)     DEFAULT_SHA256="" ;;   # arm64: not recorded yet; unverified
esac
if [ -n "${PHOTOPRISM_PKG_URL:-}" ]; then DEFAULT_SHA256=""; fi
PHOTOPRISM_SHA256="${PHOTOPRISM_SHA256-$DEFAULT_SHA256}"
DIST="dist/photoprism"

if [ -x "$DIST/bin/photoprism" ] && [ -z "${PHOTOPRISM_CLEAN:-}" ]; then
  echo "photoprism: $DIST already fetched; re-run with PHOTOPRISM_CLEAN=1 to refresh."
else
  if [ -n "${PHOTOPRISM_CLEAN:-}" ]; then
    echo "photoprism: PHOTOPRISM_CLEAN=1 — wiping $DIST."
    rm -rf "$DIST"
  fi

  echo "photoprism: downloading $URL..."
  mkdir -p "$DIST"
  PKG="$(mktemp -t photoprism-pkg.XXXXXX)"
  trap 'rm -f "$PKG"' EXIT
  if command -v curl >/dev/null; then
    curl -fL "$URL" -o "$PKG"
  else
    wget -qO "$PKG" "$URL"
  fi
  if [ -n "$PHOTOPRISM_SHA256" ]; then
    echo "$PHOTOPRISM_SHA256  $PKG" | sha256sum -c - >/dev/null || {
      echo "photoprism: SHA256 MISMATCH for $URL (got $(sha256sum "$PKG" | cut -d' ' -f1));" \
           "upstream published a new build — verify it and refresh the pin in fetch.sh" >&2
      exit 1
    }
    echo "photoprism: tarball sha256 verified."
  else
    echo "photoprism: WARNING: no sha256 pin for this URL/arch; installing unverified." >&2
  fi
  tar -xz -C "$DIST" -f "$PKG"
  rm -f "$PKG"

  if [ ! -x "$DIST/bin/photoprism" ]; then
    echo "photoprism: extraction finished but $DIST/bin/photoprism is missing" >&2
    exit 1
  fi
  "$DIST/bin/photoprism" --version || true
  echo "photoprism: $DIST ready."
fi

# --- pack the grain image -------------------------------------------------
# Self-contained OCI archive (runtime: image): the photoprism binary + its glibc
# closure, the bundled libtensorflow, the embedded assets, the capnp bridge, and
# a static busybox /bin/sh. Nothing of the host /usr is bound at runtime, which
# is what lets the grain run under gVisor with no host coupling.
REPO="$(cd ../.. && pwd)"

BRIDGE="$REPO/platformd-rs/target/release/photoprism-bridge"
PACK_ARGS=(
  --bin "$DIST/bin/photoprism:/app/bin/photoprism"
  --add "$DIST/lib:/app/lib"
  --add "$DIST/assets:/app/assets"
  --add "start.sh:/app/start.sh"
  --busybox
)

# The capnp sidecar is optional (start.sh degrades to HTTP-only without it), so
# only bundle it when the host has built it — same shape as rustpad.
if [ -x "$BRIDGE" ]; then
  PACK_ARGS+=(--bin "$BRIDGE:/app/bin/photoprism-bridge")
else
  echo "photoprism: photoprism-bridge not built; packing without photoprism.v1." >&2
  echo "photoprism: (cd platformd-rs && cargo build --release -p darude-photoprism-bridge)" >&2
fi

# ffmpeg is the one optional feature dep worth bundling: without it photoprism
# can't transcode video. The old command-runtime grain picked it up from the
# host's /usr ro-bind; an image has to carry it. exiftool/darktable/rawtherapee
# are NOT bundled (exiftool is a perl script needing a whole interpreter tree),
# so extended metadata and RAW conversion fall back to photoprism's internal
# decoders. See README.
if command -v ffmpeg >/dev/null; then
  PACK_ARGS+=(--bin "$(command -v ffmpeg):/usr/bin/ffmpeg")
else
  echo "photoprism: ffmpeg not on this host; packing without video transcoding." >&2
fi

bash "$REPO/scripts/pack-app-image.sh" \
  "${PACK_ARGS[@]}" \
  --name "darude.local/photoprism" \
  --out "img.tar" >/dev/null
echo "photoprism: packed img.tar (runtime: image)"
