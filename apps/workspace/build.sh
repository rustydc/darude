#!/usr/bin/env bash
# Build the workspace devcontainer image (devcontainer base + ttyd +
# the workspace-init git sidecar) and stage it to img.tar — the
# egress-free `archive:` source an Image grain prefers.
#
# Needs: a container builder (docker, or override BUILDER), skopeo, and
# musl-tools (x86_64-linux-musl-gcc) for the static sidecar. Prints the
# digest to pin into darude.app.yaml.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
T=x86_64-unknown-linux-musl
TAG="${TAG:-darude.local/workspace}"
BUILDER="${BUILDER:-docker}"
OUT="$HERE/img.tar"

echo "build: compiling workspace-init ($T)…"
command -v x86_64-linux-musl-gcc >/dev/null \
  || { echo "build: need musl-tools (x86_64-linux-musl-gcc)"; exit 1; }
rustup target add "$T" >/dev/null 2>&1 || true
( cd "$ROOT/platformd-rs" && cargo build --release --target "$T" -p darude-workspace-init )
cp "$ROOT/platformd-rs/target/$T/release/workspace-init" "$HERE/workspace-init"

echo "build: building image ${TAG} with ${BUILDER}…"
"$BUILDER" build -t "$TAG" "$HERE"
rm -f "$HERE/workspace-init"

echo "build: exporting → ${OUT}…"
rm -f "$OUT"
# docker-daemon transport for docker; for podman use containers-storage:
#   skopeo copy containers-storage:"$TAG" oci-archive:"$OUT"
skopeo copy "docker-daemon:${TAG}" "oci-archive:${OUT}"

echo
echo "build: done. Pin this in darude.app.yaml:"
skopeo inspect "oci-archive:${OUT}" \
  | sed -n 's#.*"Digest": *"\(sha256:[a-f0-9]*\)".*#  image: "darude.local/workspace@\1"#p' | head -1
