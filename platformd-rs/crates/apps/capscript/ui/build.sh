#!/usr/bin/env bash
# Regenerate editor.bundle.js from src/editor.js + the CodeMirror 6
# packages. The bundle is COMMITTED (and include_str!'d by ui.rs) so
# the grain builds with cargo alone — run this only when editor deps
# or src/editor.js change, and commit the result.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
[ -d node_modules ] || npm install
npx esbuild src/editor.js --bundle --minify --format=iife --outfile=editor.bundle.js
echo "built editor.bundle.js ($(du -h editor.bundle.js | cut -f1))"
