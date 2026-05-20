#!/usr/bin/env bash
# Downloads the Apache Wave 0.4.0-incubating binary distribution from
# the Apache archive into this app dir. Idempotent: skips if dist/ and
# war/ are already populated.

set -euo pipefail
cd "$(dirname "$0")"

if [ -f dist/wave-in-a-box-server-0.4.0-incubating.jar ] && [ -d war/webclient ]; then
  echo "wave: bundle already present, skipping fetch"
  exit 0
fi

URL="https://archive.apache.org/dist/incubator/wave/0.4.0-incubating/apache-wave-bin-0.4.0-incubating.tar.bz2"
TMP=$(mktemp -d)
trap "rm -rf $TMP" EXIT

echo "wave: downloading bundle (~33MB) from archive.apache.org..."
curl -sL -o "$TMP/wave.tar.bz2" "$URL"
echo "wave: extracting..."
tar -xjf "$TMP/wave.tar.bz2" -C "$TMP"
SRC="$TMP/apache-wave-bin-0.4.0-incubating"

# Vendor only what we need to run the server. Skip Windows scripts,
# import/export tools, etc.
mkdir -p dist war
cp "$SRC/dist/wave-in-a-box-server-0.4.0-incubating.jar" dist/
cp -r "$SRC/war/." war/

echo "wave: bundle installed (server jar + web client assets)"
