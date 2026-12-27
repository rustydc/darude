#!/usr/bin/env bash
# Extract PhotoPrism from a pinned release of upstream's official image.
#
# Unlike memos/forgejo/miniflux we don't build from source: PhotoPrism's
# build needs libtensorflow (cgo) + a large frontend toolchain. Upstream's
# tarball (dl.photoprism.app) only exists as a rolling "latest", so it can't
# be pinned; the Docker Hub image is tagged per release and addressable by
# digest. We pull it with skopeo (daemonless, like apps/mealie/build.sh) and
# take only what the grain needs into dist/photoprism:
#
#   bin/ lib/ assets/   PhotoPrism itself, bundled ML libs, embedded assets
#   syslib/             the shared-lib closure of photoprism + ffmpeg, flat
#   ld.so               the image's ELF interpreter
#
# The closure comes from the image, not the build host: the binary is built
# against the image's glibc, which can be newer than the host's. No darude
# patches: the grain boundary is the auth model (PHOTOPRISM_AUTH_MODE=public,
# see darude.app.yaml), so nothing to teach upstream.
#
# Host requirements: skopeo, umoci, static busybox (scripts/setup-ubuntu.sh)
# and reach to Docker Hub. ~1 GB download, ~4 GB of temp space.
#
# Idempotent: skips the pull if dist/photoprism already holds the pinned
# release. Re-run with PHOTOPRISM_CLEAN=1 to wipe and re-download.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

case "$(uname -m)" in
  x86_64)  ARCH=amd64 TRIPLET=x86_64-linux-gnu  INTERP=/lib64/ld-linux-x86-64.so.2 ;;
  aarch64) ARCH=arm64 TRIPLET=aarch64-linux-gnu INTERP=/lib/ld-linux-aarch64.so.1 ;;
  *)
    echo "photoprism: unsupported arch $(uname -m) (upstream ships amd64/arm64)" >&2
    exit 1
    ;;
esac

# To upgrade: pick a release tag, then paste both it and its digest (the
# multi-arch index, so one digest covers amd64 and arm64):
#   skopeo inspect --format '{{.Digest}}' docker://docker.io/photoprism/photoprism:<tag>
# An overridden PHOTOPRISM_VERSION pulls by tag (no digest known for it).
PINNED_VERSION=261223
PINNED_DIGEST=sha256:36c7e41be3a4acb6270e69c47613520cb3a6fd3938c118291d3c3203404bfb46
VERSION="${PHOTOPRISM_VERSION:-$PINNED_VERSION}"
if [ "$VERSION" = "$PINNED_VERSION" ]; then
  IMAGE="docker.io/photoprism/photoprism@$PINNED_DIGEST"
else
  IMAGE="docker.io/photoprism/photoprism:$VERSION"
fi
DIST="dist/photoprism"

if [ "$(cat "$DIST/.image" 2>/dev/null)" = "$IMAGE" ] && [ -z "${PHOTOPRISM_CLEAN:-}" ]; then
  echo "photoprism: $DIST already holds $VERSION; re-run with PHOTOPRISM_CLEAN=1 to refresh."
else
  command -v skopeo >/dev/null || { echo "photoprism: need skopeo" >&2; exit 1; }
  command -v umoci  >/dev/null || { echo "photoprism: need umoci" >&2; exit 1; }
  TMP="$(mktemp -d)"
  trap 'rm -rf "$TMP"' EXIT

  echo "photoprism: pulling $IMAGE ($VERSION, $ARCH)..."
  skopeo copy --override-os linux --override-arch "$ARCH" \
    "docker://$IMAGE" "oci:$TMP/oci:base" >/dev/null
  umoci unpack --rootless --image "$TMP/oci:base" "$TMP/bundle" >/dev/null
  R="$TMP/bundle/rootfs"
  L="$R/usr/lib/$TRIPLET"

  rm -rf "$DIST"
  mkdir -p "$DIST/bin" "$DIST/syslib"
  cp "$R/opt/photoprism/bin/photoprism" "$R/usr/bin/ffmpeg" "$DIST/bin/"
  cp -a "$R/opt/photoprism/lib" "$R/opt/photoprism/assets" "$DIST/"
  LDSO="$L/$(basename "$INTERP")"
  cp -L "$LDSO" "$DIST/ld.so"

  # Resolve the closure with the image's own loader, looking only inside
  # the image. The subdirs hold libs the image finds through RUNPATH or
  # /etc/alternatives; an unresolved lib makes --list fail, hence the build.
  LIBS="$R/opt/photoprism/lib:$R/usr/local/lib:$L"
  for d in blas lapack pulseaudio samba; do LIBS="$LIBS:$L/$d"; done
  for b in opt/photoprism/bin/photoprism usr/bin/ffmpeg; do
    "$LDSO" --inhibit-cache --library-path "$LIBS" --list "$R/$b" > "$TMP/closure"
    while read -r soname arrow path _; do
      [ "$arrow" = "=>" ] || continue
      case "$path" in
        "$R/opt/photoprism/lib/"*) ;;   # shipped in lib/
        "$R/"*) cp -L "$path" "$DIST/syslib/$(basename "$soname")" ;;
        *) echo "photoprism: $soname resolved outside the image: $path" >&2; exit 1 ;;
      esac
    done < "$TMP/closure"
  done
  rm -rf "$TMP"
  echo "$IMAGE" > "$DIST/.image"   # last: marks the extraction complete
  echo "photoprism: $DIST ready ($VERSION)."
fi

# --- pack the grain image -------------------------------------------------
# Self-contained OCI archive (runtime: image): photoprism + ffmpeg and their
# libs, the embedded assets, the capnp bridge, and a static busybox /bin/sh.
# Nothing of the host /usr is bound at runtime, which is what lets the grain
# run under gVisor with no host coupling. Everything goes in with --add:
# --bin would pull in the build host's glibc next to the image's.
REPO="$(cd ../.. && pwd)"

BRIDGE="$REPO/platformd-rs/target/release/photoprism-bridge"
PACK_ARGS=(
  --add "$DIST/bin:/app/bin"
  --add "$DIST/lib:/app/lib"
  --add "$DIST/syslib:/app/syslib"
  --add "$DIST/assets:/app/assets"
  --add "$DIST/ld.so:$INTERP"
  --add "start.sh:/app/start.sh"
  --busybox
)

# The capnp sidecar is optional (start.sh degrades to HTTP-only without it), so
# only bundle it when the host has built it — same shape as rustpad. It needs
# only libc/libm/libgcc_s, which syslib/ has (glibc is backward compatible).
if [ -x "$BRIDGE" ]; then
  PACK_ARGS+=(--add "$BRIDGE:/app/bin/photoprism-bridge")
else
  echo "photoprism: photoprism-bridge not built; packing without photoprism.v1." >&2
  echo "photoprism: (cd platformd-rs && cargo build --release -p darude-photoprism-bridge)" >&2
fi

bash "$REPO/scripts/pack-app-image.sh" \
  "${PACK_ARGS[@]}" \
  --name "darude.local/photoprism" \
  --out "img.tar" >/dev/null
echo "photoprism: packed img.tar (runtime: image)"
