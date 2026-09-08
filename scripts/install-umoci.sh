#!/usr/bin/env bash
# Install the pinned umoci (unpacks OCI images into grain rootfs — the
# `runtime: image` packaging; skopeo pulls, umoci unpacks). One source
# of truth for CI, the deploy image and scripts/setup-ubuntu.sh — bump
# UMOCI_VERSION and BOTH sums here.
#
# umoci releases carry a GPG signature (.asc) but no checksum file; the
# sums below were recorded out of band from the release assets, so a
# swapped binary fails verification rather than being installed.
#
# Refresh: download umoci.linux.{amd64,arm64} from
#   https://github.com/opencontainers/umoci/releases/tag/<version>
# verify the .asc against the maintainers' key, and paste `sha256sum`.
#
# Env: UMOCI_VERSION (override; then UMOCI_SHA256 is required), DEST
# (default /usr/local/bin), SUDO (default: sudo when not root).
set -euo pipefail

UMOCI_VERSION="${UMOCI_VERSION:-v0.6.0}"
case "$(uname -m)" in
  x86_64)  ARCH=amd64; DEFAULT_SHA256=b51c267ec394499e42c6fde47f240b7b7dba57ea49df0b5acd304378b82a3b71 ;;
  aarch64) ARCH=arm64; DEFAULT_SHA256=5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f ;;
  *) echo "install-umoci: no umoci release for $(uname -m)" >&2; exit 1 ;;
esac
SHA256="${UMOCI_SHA256:-$DEFAULT_SHA256}"
if [ "$UMOCI_VERSION" != "v0.6.0" ] && [ -z "${UMOCI_SHA256:-}" ]; then
  echo "install-umoci: UMOCI_VERSION overridden; set UMOCI_SHA256 for it too" >&2
  exit 1
fi
DEST="${DEST:-/usr/local/bin}"
if [ -z "${SUDO+x}" ]; then
  if [ "$(id -u)" = "0" ]; then SUDO=""; else SUDO="sudo"; fi
fi

WANT="${UMOCI_VERSION#v}"
if [ -x "$DEST/umoci" ] && "$DEST/umoci" --version 2>/dev/null | grep -q "umoci version $WANT"; then
  echo "install-umoci: $UMOCI_VERSION already installed at $DEST/umoci"
  exit 0
fi

# v0.6.0 renamed the assets umoci.<arch> -> umoci.linux.<arch>.
URL="https://github.com/opencontainers/umoci/releases/download/${UMOCI_VERSION}/umoci.linux.${ARCH}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
echo "install-umoci: fetching $URL"
curl -fsSL "$URL" -o "$TMP/umoci"
echo "$SHA256  $TMP/umoci" | sha256sum -c - >/dev/null || {
  echo "install-umoci: SHA256 MISMATCH for $URL (got $(sha256sum "$TMP/umoci" | cut -d' ' -f1))" >&2
  exit 1
}
$SUDO install -m 0755 "$TMP/umoci" "$DEST/umoci"
"$DEST/umoci" --version | sed -n 1p
