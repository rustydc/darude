#!/usr/bin/env bash
# Install the pinned gVisor runsc (the default grain isolation tier,
# docs/isolation-tiers.md). One source of truth for CI, the deploy image
# and scripts/setup-ubuntu.sh — bump RUNSC_RELEASE and BOTH sums here.
#
# The release bucket publishes runsc.sha512 next to each binary, but a
# checksum fetched from the same place as the artifact only proves the
# download wasn't corrupted; these sums were recorded out of band, so a
# swapped upstream binary fails verification instead of being installed.
#
# Refresh: pick the release from https://gvisor.dev/docs/user_guide/install/
# (release-YYYYMMDD.0 -> the YYYYMMDD directory), then for each arch
#   curl -fsSL https://storage.googleapis.com/gvisor/releases/release/<D>/<arch>/runsc.sha512
# and paste the hashes after eyeballing the release notes.
#
# Env: RUNSC_RELEASE (override the pin, sums then must be given via
# RUNSC_SHA512), DEST (default /usr/local/bin), SUDO (default: sudo when
# not root).
set -euo pipefail

RUNSC_RELEASE="${RUNSC_RELEASE:-20260817}"
case "$(uname -m)" in
  x86_64)  DEFAULT_SHA512=84936438d583ec976800f464e75a83e1515f0890b451b9b4db219c4472b54ca9b106a6772ee683f1e64cce2128871d7637b14d800591f8451b8137f6c39fb2ef ;;
  aarch64) DEFAULT_SHA512=6394fd161a4af0dc9a2c29f75c3016d05275a55744f124e12023fa7666a9f161c68d6ce3803ad49205c6a7b5bee0ad2ccf48edff340db344fdafec678c788aa4 ;;
  *) echo "install-runsc: no gVisor release for $(uname -m)" >&2; exit 1 ;;
esac
SHA512="${RUNSC_SHA512:-$DEFAULT_SHA512}"
if [ "$RUNSC_RELEASE" != "20260817" ] && [ -z "${RUNSC_SHA512:-}" ]; then
  echo "install-runsc: RUNSC_RELEASE overridden; set RUNSC_SHA512 for it too" >&2
  exit 1
fi
DEST="${DEST:-/usr/local/bin}"
if [ -z "${SUDO+x}" ]; then
  if [ "$(id -u)" = "0" ]; then SUDO=""; else SUDO="sudo"; fi
fi

WANT="release-${RUNSC_RELEASE}.0"
if [ -x "$DEST/runsc" ] && "$DEST/runsc" --version 2>/dev/null | grep -q "runsc version $WANT"; then
  echo "install-runsc: $WANT already installed at $DEST/runsc"
  exit 0
fi

URL="https://storage.googleapis.com/gvisor/releases/release/${RUNSC_RELEASE}/$(uname -m)/runsc"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
echo "install-runsc: fetching $URL"
curl -fsSL "$URL" -o "$TMP/runsc"
echo "$SHA512  $TMP/runsc" | sha512sum -c - >/dev/null || {
  echo "install-runsc: SHA512 MISMATCH for $URL (got $(sha512sum "$TMP/runsc" | cut -d' ' -f1))" >&2
  exit 1
}
$SUDO install -m 0755 "$TMP/runsc" "$DEST/runsc"
"$DEST/runsc" --version | sed -n 1p
