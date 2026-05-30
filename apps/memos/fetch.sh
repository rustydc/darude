#!/usr/bin/env bash
# Downloads the memos release binary into ./dist/.
#
# Memos publishes prebuilt binaries on its GitHub releases page —
# one .tar.gz per OS/arch. We grab the linux x86_64 build, untar
# to ./dist/memos. Idempotent: skips if dist/memos exists.

set -euo pipefail
cd "$(dirname "$0")"

VERSION="${MEMOS_VERSION:-v0.29.0}"
ARCH="${MEMOS_ARCH:-linux_amd64}"
# Filename uses the version without the leading `v` (matches the
# upstream release tarball naming: memos_0.29.0_linux_amd64.tar.gz).
VERSION_PLAIN="${VERSION#v}"
URL="https://github.com/usememos/memos/releases/download/${VERSION}/memos_${VERSION_PLAIN}_${ARCH}.tar.gz"

if [ -x dist/memos ]; then
  echo "memos: dist/memos already present; skipping fetch."
  exit 0
fi

mkdir -p dist
TMP=$(mktemp -d)
trap "rm -rf $TMP" EXIT

echo "memos: downloading $URL..."
curl -sSL -o "$TMP/memos.tar.gz" "$URL"
echo "memos: extracting..."
tar -xzf "$TMP/memos.tar.gz" -C "$TMP"
# The release archive lays out a single `memos` binary at the
# tarball root, possibly under a `memos-VERSION-ARCH/` dir
# depending on the release. Find it and move into ./dist.
BIN=$(find "$TMP" -name memos -type f -perm -u+x | head -1)
if [ -z "$BIN" ]; then
  echo "memos: could not find memos binary in release archive" >&2
  exit 1
fi
mv "$BIN" dist/memos
chmod +x dist/memos
echo "memos: dist/memos ready ($(file -b dist/memos | cut -d, -f1))"
