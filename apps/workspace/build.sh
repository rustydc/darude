#!/usr/bin/env bash
# Build the workspace devcontainer image and stage it to img.tar — the
# egress-free `archive:` source an Image grain prefers.
#
# Daemonless: no docker/podman needed. We pull the devcontainer base with
# skopeo, unpack it, drop in ttyd + the workspace-init sidecar (the only things
# the old Dockerfile's RUN/COPY added), and repack with umoci — the same
# toolchain the rest of the catalog uses (scripts/pack-app-image.sh). This is
# what lets the image build in a locked-down, daemonless environment.
#
# Needs: skopeo + umoci, musl-tools (x86_64-linux-musl-gcc) for the static
# sidecar, and network reach to the base registry + the ttyd release.
# Overridable: BASE, TTYD_VERSION, TAG.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
T=x86_64-unknown-linux-musl
TAG="${TAG:-darude.local/workspace}"
# Pinned by digest (the `:ubuntu` tag is a moving target that rebuilds
# weekly). Refresh: `skopeo inspect --format '{{.Digest}}' docker://mcr.microsoft.com/devcontainers/base:ubuntu`
# and bump the comment's date with it. Recorded 2026-09-08.
BASE="${BASE:-mcr.microsoft.com/devcontainers/base@sha256:00e84e24112159d45c0262f07cb013cb58cb6a415f3e1c743d4a3115ac5d76c6}"
TTYD_VERSION="${TTYD_VERSION:-1.7.7}"
OUT="$HERE/img.tar"

command -v skopeo >/dev/null || { echo "build: need skopeo"; exit 1; }
command -v umoci  >/dev/null || { echo "build: need umoci"; exit 1; }
command -v x86_64-linux-musl-gcc >/dev/null \
  || { echo "build: need musl-tools (x86_64-linux-musl-gcc)"; exit 1; }

echo "build: compiling workspace-init ($T)…"
rustup target add "$T" >/dev/null 2>&1 || true
( cd "$ROOT/platformd-rs" && cargo build --release --target "$T" -p darude-workspace-init )

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT

echo "build: pulling base $BASE (daemonless, skopeo)…"
skopeo copy --override-os linux --override-arch amd64 \
  "docker://$BASE" "oci:$TMP/oci:base"

echo "build: unpacking base rootfs…"
umoci unpack --rootless --image "$TMP/oci:base" "$TMP/bundle"
R="$TMP/bundle/rootfs"

echo "build: dropping in ttyd $TTYD_VERSION + workspace-init…"
# ttyd: the browser terminal served as the grain UI (upstream static binary;
# not reliably in apt). Same artifact the old Dockerfile's RUN fetched.
# Hosts that can't reach github.com (proxied CI/sandboxes) fall back to the
# distro debs: Ubuntu's ttyd links libwebsockets statically, so only ttyd +
# its two non-base runtime libs need to land in the (Ubuntu-based) rootfs.
if curl -fsSL -o "$R/usr/local/bin/ttyd" \
  "https://github.com/tsl0922/ttyd/releases/download/${TTYD_VERSION}/ttyd.x86_64"; then
  chmod +x "$R/usr/local/bin/ttyd"
else
  echo "build: ttyd release fetch failed; falling back to apt debs…"
  command -v apt-get >/dev/null \
    || { echo "build: no apt-get for the ttyd fallback either"; exit 1; }
  # libwebsockets-evlib-uv: Ubuntu's ttyd statically links libwebsockets
  # but dlopens the event backend (libwebsockets-evlib_uv.so) at runtime —
  # and the PLUGIN links the shared libwebsockets.so.19 (+ libev), so
  # those ride along too.
  D="$TMP/ttyd-debs"; mkdir -p "$D"
  (cd "$D" && apt-get download ttyd libjson-c5 libuv1t64 \
    libwebsockets-evlib-uv libwebsockets19t64 libev4t64 >/dev/null)
  for deb in "$D"/*.deb; do dpkg-deb -x "$deb" "$R"; done
  [ -x "$R/usr/bin/ttyd" ] || { echo "build: deb fallback left no ttyd"; exit 1; }
fi
# workspace-init: the static-musl sidecar that receives the forgejo.v1 cap,
# serves localhost git, and launches ttyd (the manifest `command`).
install -D -m 0755 "$ROOT/platformd-rs/target/$T/release/workspace-init" \
  "$R/usr/local/bin/workspace-init"
ln -sf workspace-init "$R/usr/local/bin/darude-publish"

echo "build: repacking → $OUT…"
umoci repack --image "$TMP/oci:base" "$TMP/bundle"
rm -f "$OUT"
skopeo copy "oci:$TMP/oci:base" "oci-archive:$OUT"

DIGEST="$(skopeo inspect "oci-archive:$OUT" 2>/dev/null \
  | sed -n 's#.*"Digest": *"\(sha256:[a-f0-9]*\)".*#\1#p' | head -1)"
echo "build: done ($(du -h "$OUT" | cut -f1), $DIGEST)."
# No digest to pin: darude.app.yaml uses a bare `darude.local/workspace` ref and
# the platform discovers this archive's digest at launch (a local archive's
# digest changes every build, so a checked-in pin can't match).
