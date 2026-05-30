#!/usr/bin/env bash
# One-shot setup for building / running darude on a vanilla Ubuntu
# host (tested against 22.04 and 24.04). Idempotent: safe to re-run.
#
# What this installs:
#   - System packages: build toolchain, libs, sandboxing tools,
#     OpenJDK 8 (wave), Node.js (grist), Python 3 (grist), curl /
#     git / unzip / xxd / socat / bubblewrap / capnp.
#   - Rust via rustup, then `rustup show` to pin whatever the
#     workspace's rust-toolchain.toml asks for.
#   - The real `yarn` (the JS package manager) via corepack —
#     NOT Ubuntu's `yarn` package, which is cmdtest's shell-test
#     tool and collides on the name. If cmdtest yarn is detected
#     we remove it first.
#   - pnpm via corepack (used by apps/wave and apps/collab-notes
#     for their build steps).
#
# Doesn't touch: anything user-scoped beyond ~/.cargo, ~/.rustup,
# corepack's per-user shims. No deps pulled into the project tree
# (that's what fetch.sh scripts do per-grain).
#
# Usage:
#   ./scripts/setup-ubuntu.sh           # full install
#   ./scripts/setup-ubuntu.sh --check   # just print what's there

set -euo pipefail

CHECK_ONLY=0
if [ "${1:-}" = "--check" ]; then
  CHECK_ONLY=1
fi

# --- helpers ----------------------------------------------------

need_sudo() {
  if [ "$(id -u)" = "0" ]; then
    "$@"
  else
    sudo "$@"
  fi
}

have() { command -v "$1" >/dev/null 2>&1; }

version_of() {
  if have "$1"; then "$1" --version 2>&1 | head -1; else echo "(missing)"; fi
}

step() { printf "\n\033[1;34m== %s\033[0m\n" "$*"; }
note() { printf "   %s\n" "$*"; }
warn() { printf "\033[1;33m   ! %s\033[0m\n" "$*"; }

# --- check mode -------------------------------------------------

if [ "$CHECK_ONLY" = "1" ]; then
  step "Versions"
  for c in rustc cargo node npm corepack yarn pnpm capnp bwrap socat java python3 git curl; do
    printf "  %-10s %s\n" "$c:" "$(version_of $c)"
  done
  exit 0
fi

# --- detect yarn collision --------------------------------------

step "Yarn sanity check"
if dpkg -s yarn 2>/dev/null | grep -q '^Package: yarn$'; then
  if dpkg -s yarn 2>/dev/null | grep -q 'cmdtest'; then
    warn "Ubuntu's 'yarn' package (cmdtest) is installed; removing — it collides"
    warn "with the JS yarn we actually need."
    need_sudo apt-get remove -y yarn
  fi
fi
# Sometimes the package name is `cmdtest` itself; nuke that too.
if dpkg -s cmdtest >/dev/null 2>&1; then
  warn "cmdtest installed; removing (it ships /usr/bin/yarn → unix-test tool)."
  need_sudo apt-get remove -y cmdtest
fi

# --- apt packages -----------------------------------------------

step "APT packages"
need_sudo apt-get update
need_sudo DEBIAN_FRONTEND=noninteractive apt-get install -y \
  build-essential \
  pkg-config \
  libssl-dev \
  libsqlite3-dev \
  ca-certificates \
  curl \
  git \
  tar \
  unzip \
  xxd \
  jq \
  bash \
  socat \
  bubblewrap \
  capnproto \
  openjdk-8-jre-headless \
  python3 \
  python3-pip \
  python3-venv

# Node 20.x from NodeSource (Ubuntu's default is too old for grist).
# Skip if a recent enough node is already on PATH.
if have node && node -e 'process.exit(parseInt(process.versions.node.split(".")[0]) >= 18 ? 0 : 1)' 2>/dev/null; then
  note "node $(node --version) already installed; skipping NodeSource."
else
  step "Node.js 20.x (via NodeSource)"
  curl -fsSL https://deb.nodesource.com/setup_20.x | need_sudo bash -
  need_sudo apt-get install -y nodejs
fi

# --- rustup + toolchain -----------------------------------------

step "Rust"
if ! have rustup; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain none
  # shellcheck disable=SC1090
  . "$HOME/.cargo/env"
fi
note "rustup: $(rustup --version)"

# Honor rust-toolchain.toml — `rustup show` triggers the install
# of whatever channel the workspace pins.
( cd "$(dirname "$0")/../platformd-rs" && rustup show >/dev/null )
note "rustc:  $(rustc --version)"

# --- corepack: yarn + pnpm --------------------------------------

step "Corepack (yarn + pnpm)"
need_sudo corepack enable
# Pin to current stable versions so grist's grist-core lockfile
# resolves cleanly and the wave/collab-notes pnpm packages too.
corepack prepare yarn@stable --activate
corepack prepare pnpm@latest --activate
note "yarn: $(yarn --version)"
note "pnpm: $(pnpm --version)"

# --- summary ----------------------------------------------------

step "Done"
note "All build deps installed. Useful next steps:"
note "  cd platformd-rs && cargo build --release --workspace"
note "  pnpm install                              # apps/wave + apps/collab-notes"
note "  ./apps/grist/fetch.sh                     # build grist-core (slow)"
note "  ./apps/memos/fetch.sh                     # fetch memos binary"
note "Run with --check to dump current tool versions."
