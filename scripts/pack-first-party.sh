#!/usr/bin/env bash
# Pack the first-party grains into the OCI archives their manifests reference
# (runtime: image, archive: …). Builds each grain static-musl and packs it into
# a `FROM scratch` image with scripts/pack-oci.sh — daemonless, no Docker. The
# archives are build artifacts (gitignored), produced next to each manifest.
#
# Not imaged (left as `runtime: command`):
#   - code-exec: its Monty/Python sandbox doesn't build static-musl.
#   - llm-fake, web-fetch: hidden e2e fixtures that probe the binary (/usr
#     bind) and binary-egress (/etc/ssl bind) gVisor paths; kept as binaries so
#     those paths stay covered. (web-fetch is still imaged *inside* the agent
#     package, which is a separate copy.)
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T=x86_64-unknown-linux-musl
APPS="$ROOT/platformd-rs/crates/apps"
PACK="$ROOT/scripts/pack-oci.sh"

# Standalone single-grain apps converted to images (binary name == app dir).
STANDALONE=(basic-chat web-search llm-enforcer llm-router
            llm-openai-provider llm-anthropic-provider cap-echo subagent-ctl)
# web-fetch is built too — the agent package's `fetch` grain is imaged even
# though the standalone web-fetch stays a command fixture.
BUILD=("${STANDALONE[@]}" web-fetch)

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

# The agent multi-grain package: one archive per imaged grain (code stays command).
pack llm-openai-provider    "$APPS/agent/openai.tar"
pack llm-anthropic-provider "$APPS/agent/anthropic.tar"
pack llm-router             "$APPS/agent/router.tar"
pack llm-enforcer           "$APPS/agent/enforcer.tar"
pack basic-chat             "$APPS/agent/chat.tar"
pack web-search             "$APPS/agent/search.tar"
pack web-fetch             "$APPS/agent/fetch.tar"

echo "pack-first-party: packed ${#STANDALONE[@]} standalone + 7 agent grain archives"
