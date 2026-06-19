#!/usr/bin/env bash
# Build the statically linked grain bridge (`darude-egress-bridge`).
#
# This single binary is the in-sandbox entrypoint for every grain that needs
# proxied egress and/or platform HTTP ingress — across all tiers. A static
# (musl) link is required because an `runtime: image` grain runs with the
# image as its rootfs (its own libc, no bound host /usr), so a glibc binary
# can't be assumed to run inside it; a static binary runs in any rootfs *and*
# over host /usr, so binary/bwrap grains use the same artifact.
#
# Output: platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
# The supervisor looks there for every bridged grain (override with
# DARUDE_EGRESS_BRIDGE_STATIC).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET=x86_64-unknown-linux-musl

# The musl std component (rustup adds it; idempotent). Run from inside
# platformd-rs so the workspace's rust-toolchain.toml override is active —
# otherwise the target lands on the default toolchain, not the pinned one
# cargo actually builds with, and the build fails with "can't find crate
# for `core`".
( cd "$ROOT/platformd-rs" \
  && { rustup target add "$TARGET" >/dev/null 2>&1 || true; } \
  && cargo build --release -p darude-egress-bridge --target "$TARGET" )

BIN="$ROOT/platformd-rs/target/$TARGET/release/darude-egress-bridge"
echo "built static egress bridge: $BIN"
file "$BIN" 2>/dev/null || true
