#!/usr/bin/env bash
# Build a statically linked `darude-egress-bridge` for the gVisor image tier.
#
# An `runtime: image` grain runs under gVisor with the image as its rootfs:
# it carries its own libc and does NOT bind the host /usr, so the ordinary
# (glibc) release bridge — which the binary-grain egress path uses — can't be
# assumed to run inside it. This builds the bridge for the musl target, which
# links statically (no loader, no libc dependency), so it runs in any rootfs.
#
# Output: platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
# The supervisor looks there for image-grain egress (override with
# DARUDE_EGRESS_BRIDGE_STATIC).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET=x86_64-unknown-linux-musl

# The musl std component (rustup adds it; idempotent).
rustup target add "$TARGET" >/dev/null 2>&1 || true

( cd "$ROOT/platformd-rs" \
  && cargo build --release -p darude-egress-bridge --target "$TARGET" )

BIN="$ROOT/platformd-rs/target/$TARGET/release/darude-egress-bridge"
echo "built static egress bridge: $BIN"
file "$BIN" 2>/dev/null || true
