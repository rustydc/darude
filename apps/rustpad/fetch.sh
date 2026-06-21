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
  # Apply our local patches:
  #   - inject `<meta name="darude-user">` into served index.html
  #     and read it in App.tsx as the default nickname.
  #   - disable wasm-opt in rustpad-wasm/Cargo.toml; wasm-pack
  #     would otherwise try to download binaryen from github's
  #     release CDN, which fails in restricted environments.
  #   - pin the pad id to a single fixed doc (App.tsx) so each per-user
  #     grain reopens the same pad. Upstream derived the id from the URL
  #     hash, minting a random one (e.g. JQcKcX) on every visit.
  # Apply each .patch file with git apply, skipping any already
  # applied (so re-running fetch.sh is idempotent).
  for p in ../patches/*.patch; do
    if git apply --reverse --check "$p" 2>/dev/null; then
      echo "patch already applied: $(basename "$p")"
    else
      git apply "$p"
      echo "applied: $(basename "$p")"
    fi
  done
)

(
  cd upstream
  # 1. Build the WASM crate that the frontend depends on.
  #    Use wasm-pack's default (bundler) target, matching upstream's
  #    Dockerfile. The frontend imports it as `import * as wasm from
  #    "rustpad-wasm"` with no explicit init() call and relies on
  #    vite-plugin-wasm + vite-plugin-top-level-await to instantiate
  #    the module. The `--target web` output instead leaves `wasm`
  #    undefined until an init() that never runs, so the app renders
  #    and cursors sync but the first edit throws "Cannot read
  #    properties of undefined (reading 'opseq_new')".
  wasm-pack build rustpad-wasm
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

# 4. The capnp sidecar (rustpad.v1). A darude workspace crate, so it builds
#    here too — glibc release (the image carries glibc, see below). This used to
#    be a separate `cargo build` the operator had to remember; folding it in
#    makes fetch.sh produce *everything* the grain needs.
ROOT="$(cd ../.. && pwd)"
( cd "$ROOT/platformd-rs" && cargo build --release -p darude-rustpad-bridge )

# 5. Pack the self-contained OCI image the manifest points at (runtime: image,
#    archive: img.tar). Daemonless, from host artifacts — server + bridge + their
#    glibc closure + the frontend dist + a static busybox /bin/sh — so the grain
#    runs under gVisor without binding the host /usr. img.tar is a gitignored
#    build artifact.
bash "$ROOT/scripts/pack-app-image.sh" \
  --bin "bin/rustpad-server:/app/bin/rustpad-server" \
  --bin "$ROOT/platformd-rs/target/release/rustpad-bridge:/app/bin/rustpad-bridge" \
  --add "dist:/app/dist" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/rustpad" \
  --out "img.tar" >/dev/null
echo "rustpad: packed img.tar (runtime: image)"
