#!/usr/bin/env bash
# Exercise the URL and intent boundaries without needing an Android device.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
java=${JAVA_HOME:+$JAVA_HOME/bin/}
"${java}javac" -d "$tmp" app/src/main/java/io/darude/shelves/PairLink.java tests/PairLinkTest.java
"${java}java" -cp "$tmp" io.darude.shelves.PairLinkTest
