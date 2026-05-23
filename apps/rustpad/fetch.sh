#!/usr/bin/env bash
# Host-side preflight: clone rustpad at a pinned commit, build the
# three artifacts (wasm package, React dist, server binary), and
# stage them under dist/ + bin/ for start.sh.
#
# Run on the host before launching the grain (same shape as
# apps/wave/fetch.sh). Re-running is cheap-ish — cargo + npm caches
# do most of the work.
set -euo pipefail
cd "$(dirname "$0")"

UPSTREAM_URL="https://github.com/ekzhang/rustpad.git"
UPSTREAM_REV="54e4a9383c84d7317af42a7ddb177ce8bcba058d"  # pinned

if [ ! -d upstream/.git ]; then
  rm -rf upstream
  git clone "$UPSTREAM_URL" upstream
fi
(
  cd upstream
  git fetch --depth 100 origin "$UPSTREAM_REV" 2>/dev/null || git fetch origin
  git checkout --quiet "$UPSTREAM_REV"
)

# wasm-pack is the only out-of-band dep; install on demand. The
# precompiled-binary path (default for recent versions) is fast.
if ! command -v wasm-pack > /dev/null; then
  cargo install wasm-pack --locked
fi

(
  cd upstream
  # Disable wasm-opt — wasm-pack would otherwise try to download
  # binaryen from github's release CDN, which fails in restricted
  # build environments. The unoptimised wasm is bigger but works.
  if ! grep -q "^\[package.metadata.wasm-pack.profile.release\]" rustpad-wasm/Cargo.toml; then
    cat >> rustpad-wasm/Cargo.toml <<'EOF'

[package.metadata.wasm-pack.profile.release]
wasm-opt = false
EOF
  fi
  # 1. Build the WASM crate that the frontend depends on.
  wasm-pack build --target web rustpad-wasm
  # 2. Frontend (Vite + React).
  npm ci
  npm run build
  # 3. Server binary.
  cargo build --release -p rustpad-server
)

mkdir -p bin
cp upstream/target/release/rustpad-server bin/
rm -rf dist
cp -r upstream/dist .
echo "rustpad: built dist/ + bin/rustpad-server"
