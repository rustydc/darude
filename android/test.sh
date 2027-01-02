#!/usr/bin/env bash
# Exercise shelf layouts and the URL and intent boundaries without needing an Android device.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
java=${JAVA_HOME:+$JAVA_HOME/bin/}
"${java}javac" -d "$tmp" app/src/main/java/io/darude/shelves/{SignIn,ShelfLayout}.java tests/{SignIn,ShelfLayout}Test.java
"${java}java" -cp "$tmp" io.darude.shelves.SignInTest
"${java}java" -cp "$tmp" io.darude.shelves.ShelfLayoutTest
