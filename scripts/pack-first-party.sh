#!/usr/bin/env bash
# Pack the first-party grains into the OCI archives their manifests reference
# (runtime: image, archive: …). Builds each grain static-musl and packs it into
# a `FROM scratch` image with scripts/pack-oci.sh — daemonless, no Docker. The
# archives are build artifacts (gitignored), produced next to each manifest.
#
# Every first-party grain is imaged: `runtime: image` is the only packaging the
# platform has (docs/isolation-tiers.md), so there is no host-binary tier left to
# fall back to. The two shell-based e2e fixtures get busybox images at the bottom.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T=x86_64-unknown-linux-musl
APPS="$ROOT/platformd-rs/crates/apps"
FIXTURES="$ROOT/scripts/fixtures"
PACK="$ROOT/scripts/pack-oci.sh"
PACK_APP="$ROOT/scripts/pack-app-image.sh"

# Standalone single-grain apps (binary name == app dir).
STANDALONE=(basic-chat web-search llm-enforcer llm-router
            llm-openai-provider llm-anthropic-provider cap-echo
            code-exec github-bridge ha-bridge workspace-monitor
            llm-fake web-fetch observer-probe)
BUILD=("${STANDALONE[@]}")

command -v x86_64-linux-musl-gcc >/dev/null \
  || { echo "pack-first-party: need musl-tools (x86_64-linux-musl-gcc) for C deps (sqlite, ring)"; exit 1; }
echo "pack-first-party: building static-musl binaries ($T)..."
PKGS=(); for b in "${BUILD[@]}"; do PKGS+=(-p "darude-$b"); done
# Add the musl target and build from inside platformd-rs so the workspace's
# rust-toolchain.toml override is active — `rustup target add` from elsewhere
# lands on the default toolchain, not the pinned one cargo builds with, which
# fails with "can't find crate for `core`".
( cd "$ROOT/platformd-rs" \
  && { rustup target add "$T" >/dev/null 2>&1 || true; } \
  && cargo build --release --target "$T" "${PKGS[@]}" )

pack() { # <binary> <out-archive>
  bash "$PACK" --bin "$ROOT/platformd-rs/target/$T/release/$1" \
    --out "$2" --at "/$1" --name "darude.local/$1" --strip >/dev/null
}

for b in "${STANDALONE[@]}"; do pack "$b" "$APPS/$b/img.tar"; done

# The agent multi-grain package: one archive per grain.
pack llm-openai-provider    "$APPS/agent/openai.tar"
pack llm-anthropic-provider "$APPS/agent/anthropic.tar"
pack llm-router             "$APPS/agent/router.tar"
pack basic-chat             "$APPS/agent/chat.tar"
pack web-search             "$APPS/agent/search.tar"
pack web-fetch              "$APPS/agent/fetch.tar"
pack code-exec              "$APPS/agent/code.tar"

# apps/workspace bundles the monitor as a sibling grain (its own archive next to
# the workspace image built by apps/workspace/build.sh).
pack workspace-monitor      "$ROOT/apps/workspace/monitor.tar"

# --- e2e fixtures ---------------------------------------------------------
# Two fixtures are shell scripts rather than Rust binaries. They used to run
# /bin/sh out of the host /usr bind; with the binary tier gone they carry a
# static busybox (and, for late-ready, socat + its glibc closure) in their own
# images.
echo "pack-first-party: packing shell fixtures (busybox)..."
bash "$PACK_APP" --busybox \
  --name "darude.local/shelf-spawn-target" \
  --out "$FIXTURES/shelf-spawn-target/img.tar" >/dev/null

SOCAT="$(command -v socat || true)"
[ -n "$SOCAT" ] || { echo "pack-first-party: late-ready fixture needs socat on the host (scripts/setup-ubuntu.sh)"; exit 1; }
bash "$PACK_APP" --busybox \
  --bin "$SOCAT:/usr/bin/socat" \
  --add "$FIXTURES/late-ready/serve.sh:/app/serve.sh" \
  --add "$FIXTURES/late-ready/respond.sh:/app/respond.sh" \
  --name "darude.local/late-ready" \
  --out "$FIXTURES/late-ready/img.tar" >/dev/null

echo "pack-first-party: packed ${#STANDALONE[@]} standalone + 7 agent + monitor + 2 fixture archives"
