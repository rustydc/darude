#!/usr/bin/env bash
# Stage the ttyd image as a local OCI archive (img.tar) next to the
# manifest — the egress-free `archive:` source an Image grain prefers, so
# the control plane makes no outbound pull at launch.
#
# Daemonless: skopeo copies straight from the registry to an oci-archive,
# no Docker/containerd. After it runs, paste the printed digest into the
# `image:` field of darude.app.yaml (the platform verifies the staged
# archive against that digest, fail-closed).
#
# Override TTYD_VERSION / TTYD_IMAGE for a different tag or mirror.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TTYD_VERSION="${TTYD_VERSION:-1.7.7}"
TTYD_IMAGE="${TTYD_IMAGE:-docker.io/tsl0922/ttyd:${TTYD_VERSION}}"
OUT="$HERE/img.tar"

command -v skopeo >/dev/null \
  || { echo "fetch: need skopeo (skopeo copy docker://… oci-archive:…)"; exit 1; }

echo "fetch: copying ${TTYD_IMAGE} → ${OUT}"
skopeo copy --override-os linux --override-arch amd64 \
  "docker://${TTYD_IMAGE}" "oci-archive:${OUT}"

echo "fetch: resolving manifest digest…"
DIGEST="$(skopeo inspect --override-os linux --override-arch amd64 \
  "docker://${TTYD_IMAGE}" | sed -n 's/.*"Digest": *"\(sha256:[a-f0-9]*\)".*/\1/p' | head -1)"

echo
echo "fetch: done. Pin this in darude.app.yaml:"
echo "  image: \"docker.io/tsl0922/ttyd@${DIGEST}\""
