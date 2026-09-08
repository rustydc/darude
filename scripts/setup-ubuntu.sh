#!/usr/bin/env bash
# One-shot setup for building / running darude on a vanilla Ubuntu
# host (tested against 22.04 and 24.04). Idempotent: safe to re-run.
#
# What this installs:
#   - System packages: build toolchain, libs, sandboxing tools,
#     OpenJDK 8 JRE (wave's bundled runtime) + OpenJDK 21 JDK (the `jar`
#     tool wave's fetch.sh patches the server jar with), Node.js (grist),
#     Python 3 (grist),
#     PostgreSQL (miniflux/outline's bundled datastore), Redis
#     (outline bundles redis-server), curl / git / unzip /
#     xxd / socat / capnp / skopeo.
#   - gVisor (runsc) — the untrusted-grain isolation tier — from the
#     gVisor release bucket (sha512-verified), into /usr/local/bin.
#   - umoci — unpacks OCI images for the `runtime: image` packaging
#     (skopeo pulls, umoci unpacks) — release binary into /usr/local/bin.
#   - Rust via rustup, then `rustup show` to pin whatever the
#     workspace's rust-toolchain.toml asks for (+ the musl target
#     and clippy on that pinned toolchain).
#   - The real `yarn` (the JS package manager) via corepack —
#     NOT Ubuntu's `yarn` package, which is cmdtest's shell-test
#     tool and collides on the name. If cmdtest yarn is detected
#     we remove it first.
#   - pnpm via corepack (apps/memos builds memos from upstream source,
#     whose build uses pnpm).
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
  for c in rustc cargo go node npm corepack yarn pnpm capnp runsc crun skopeo umoci newuidmap x86_64-linux-musl-gcc socat postgres java javac jar python3 git curl; do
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
# Don't let one unreachable repo abort the whole setup — some base images
# carry extra third-party PPAs (deadsnakes, ondrej/php, …) that a restricted
# network policy blocks (403). The Ubuntu archive/security lists still update,
# so the packages below remain fetchable; the `install` step fails loudly if a
# package we actually need is truly unavailable.
need_sudo apt-get update \
  || warn "apt-get update had errors (likely an unreachable extra repo); continuing"
# `env` so the DEBIAN_FRONTEND prefix is honored whether need_sudo runs the
# command directly (root) or via sudo — a bare VAR=val prefix isn't applied
# after "$@" expansion, so as root it would try to exec a program by that name.
need_sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y \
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
  capnproto \
  shellcheck \
  skopeo \
  crun \
  uidmap \
  musl-tools \
  busybox-static \
  postgresql \
  redis-server \
  openjdk-8-jre-headless \
  openjdk-21-jdk-headless \
  libvips42 \
  python3 \
  python3-pip \
  python3-venv

# gVisor (runsc) — the untrusted-grain isolation tier (docs/isolation-
# tiers.md). Not an apt package; fetched from the gVisor release bucket
# with sha512 verification. Skipped if already present.
step "gVisor (runsc)"
if have runsc; then
  note "$(runsc --version | sed -n 1p) already installed; skipping."
else
  GVISOR_ARCH="$(uname -m)"
  GVISOR_URL="https://storage.googleapis.com/gvisor/releases/release/latest/${GVISOR_ARCH}"
  TMP_RUNSC=$(mktemp -d)
  curl -fsSL "${GVISOR_URL}/runsc" -o "$TMP_RUNSC/runsc"
  curl -fsSL "${GVISOR_URL}/runsc.sha512" -o "$TMP_RUNSC/runsc.sha512"
  ( cd "$TMP_RUNSC" && sha512sum -c runsc.sha512 )
  need_sudo install -m 0755 "$TMP_RUNSC/runsc" /usr/local/bin/runsc
  rm -rf "$TMP_RUNSC"
  note "$(runsc --version | sed -n 1p)"
fi

# umoci — unpacks an OCI image to a rootfs for the `runtime: image` packaging
# (skopeo, an apt package above, pulls the image; umoci unpacks it; see
# stage_image_rootfs). Not an apt package; a static release binary.
step "umoci (OCI image unpack)"
if have umoci; then
  note "$(umoci --version | sed -n 1p) already installed; skipping."
else
  case "$(uname -m)" in
    x86_64) UMOCI_ARCH=amd64 ;;
    aarch64) UMOCI_ARCH=arm64 ;;
    *) UMOCI_ARCH="" ;;
  esac
  if [ -n "$UMOCI_ARCH" ]; then
    TMP_UMOCI=$(mktemp -d)
    # v0.6.0 renamed the assets umoci.<arch> -> umoci.linux.<arch>.
    curl -fsSL "https://github.com/opencontainers/umoci/releases/latest/download/umoci.linux.${UMOCI_ARCH}" \
      -o "$TMP_UMOCI/umoci"
    need_sudo install -m 0755 "$TMP_UMOCI/umoci" /usr/local/bin/umoci
    rm -rf "$TMP_UMOCI"
    note "$(umoci --version | sed -n 1p)"
  else
    note "no umoci release for $(uname -m); skipping (image packaging unavailable)."
  fi
fi
# Rootless runsc needs no extra packages: the supervisor runs it with
# --rootless whenever platformd is non-root, which uses a single-uid
# /proc/self/uid_map — so no /etc/subuid ranges and no uidmap/newuidmap
# setuid helpers. The one host prerequisite is unprivileged user namespaces
# (user.max_user_namespaces > 0).
note "rootless runsc: requires unprivileged userns (user.max_user_namespaces=$(cat /proc/sys/user/max_user_namespaces 2>/dev/null || echo '?')); no subuid/newuidmap needed."

# Ubuntu >= 23.10 additionally gates unprivileged userns behind AppArmor
# (kernel.apparmor_restrict_unprivileged_userns=1 by default on 24.04):
# a binary with no profile granting `userns` gets EPERM at clone time and
# a rootless grain dies instantly at launch. Ubuntu ships grants for its
# own packages; our hand-installed runsc needs one of its own. Install a minimal unconfined-with-userns profile whenever the
# restriction knob exists. (GitHub's ubuntu-24.04 runners disable the
# restriction, which is why CI never trips this.)
step "AppArmor userns grant for runsc"
if [ -f /proc/sys/kernel/apparmor_restrict_unprivileged_userns ] \
   && [ -d /etc/apparmor.d ]; then
  if [ -f /etc/apparmor.d/runsc ]; then
    note "/etc/apparmor.d/runsc already present; leaving it alone."
  else
    need_sudo tee /etc/apparmor.d/runsc >/dev/null <<'APPARMOR'
abi <abi/4.0>,
include <tunables/global>

# gVisor's runsc creates unprivileged user namespaces for its rootless
# sandboxes; Ubuntu >= 23.10 requires this explicit userns grant
# (kernel.apparmor_restrict_unprivileged_userns). Installed by
# scripts/setup-ubuntu.sh.
profile runsc /usr/local/bin/runsc flags=(unconfined) {
  userns,
  include if exists <local/runsc>
}
APPARMOR
    need_sudo apparmor_parser -r /etc/apparmor.d/runsc
    note "installed /etc/apparmor.d/runsc (userns grant; restriction=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns))"
  fi

  # The template-seal ownership flatten (state_templates.rs) re-enters a
  # userns via unshare; under the same restriction an unprofiled unshare
  # is transitioned to the `unprivileged_userns` profile, which strips
  # in-ns capabilities — the flatten's chown then can't read 0700
  # subuid-owned dirs. Profiling the system unshare would reopen
  # unprivileged userns for EVERY user, so install a copy at a granted
  # path instead, exec-restricted to the deploying user's group.
  step "AppArmor userns grant for darude-unshare (template-seal flatten)"
  need_sudo install -m 0750 -o root -g "$(id -gn)" "$(command -v unshare)" /usr/local/bin/darude-unshare
  if [ ! -f /etc/apparmor.d/darude-unshare ]; then
    need_sudo tee /etc/apparmor.d/darude-unshare >/dev/null <<'APPARMOR'
abi <abi/4.0>,
include <tunables/global>

# Copy of util-linux unshare used by `platformd build-state-template`
# to flatten sealed-template ownership (subuid-owned files) back to
# the invoking user. Its own userns grant keeps in-ns capabilities
# (Ubuntu >= 23.10 otherwise confines it to the cap-stripped
# unprivileged_userns profile). The binary is 0750 root:<deploy-group>,
# so the grant is not reachable by other local users. Installed by
# scripts/setup-ubuntu.sh.
profile darude-unshare /usr/local/bin/darude-unshare flags=(unconfined) {
  userns,
  include if exists <local/darude-unshare>
}
APPARMOR
    need_sudo apparmor_parser -r /etc/apparmor.d/darude-unshare
    note "installed /etc/apparmor.d/darude-unshare"
  else
    note "/etc/apparmor.d/darude-unshare already present; refreshed the binary copy only."
  fi
else
  note "no apparmor userns restriction on this host; nothing to do."
fi
# Enforcing the per-grain memory/pid/cpu limits needs a writable cgroup-v2
# subtree. The supervisor auto-detects one and otherwise runs --ignore-cgroups
# (limits advisory, no hard fail). To actually enforce under rootless, run
# platformd from a systemd unit with `Delegate=yes` (or `systemd-run --user
# --scope`) so its cgroup-v2 subtree is delegated and writable.
CG=$( ( [ -f /sys/fs/cgroup/cgroup.controllers ] && echo "cgroup2: $(cat /sys/fs/cgroup/cgroup.controllers)" ) || echo "legacy/hybrid v1 (limits advisory under gVisor)")
note "cgroup limits: $CG"

# Node 24.x from NodeSource (memos web build requires >= 24,
# grist works fine on 24 too). Skip if a recent enough node is
# already on PATH.
if have node && node -e 'process.exit(parseInt(process.versions.node.split(".")[0]) >= 24 ? 0 : 1)' 2>/dev/null; then
  note "node $(node --version) already installed; skipping NodeSource."
else
  step "Node.js 24.x (via NodeSource)"
  # Non-fatal: a restricted network policy may block deb.nodesource.com, and
  # only the JS apps (grist, memos web build) need node — the core
  # platformd-rs workspace and dev-setup don't.
  if curl -fsSL https://deb.nodesource.com/setup_24.x | need_sudo bash - \
     && need_sudo apt-get install -y nodejs; then
    note "node $(node --version)"
  else
    warn "Node install failed (NodeSource unreachable?); skipping — only the JS apps need it."
  fi
fi

# Go (for the memos darude-trust-header patch build). The Go
# version comes from the running memos tag's go.mod; current
# pin in apps/memos/fetch.sh is v0.29.0 which wants go 1.26.
# We install via go.dev's official archive — Ubuntu's apt
# packages lag too far for this.
GO_NEEDED_MAJOR=1.26
if have go && go version 2>&1 | awk '{print $3}' | grep -qE '^go1\.(2[6-9]|3[0-9])'; then
  note "$(go version) already installed; skipping Go."
else
  step "Go ${GO_NEEDED_MAJOR}.x (via go.dev archive)"
  ARCH="$(uname -m)"
  case "$ARCH" in
    x86_64) GO_ARCH=amd64 ;;
    aarch64) GO_ARCH=arm64 ;;
    *) warn "unknown arch $ARCH; falling back to amd64"; GO_ARCH=amd64 ;;
  esac
  # Pin a known-good 1.26.x. Bump as upstream releases.
  GO_VERSION="${GO_VERSION:-1.26.0}"
  GO_TARBALL="go${GO_VERSION}.linux-${GO_ARCH}.tar.gz"
  TMP_GO=$(mktemp -d)
  trap "rm -rf $TMP_GO" EXIT
  # Non-fatal: a restricted network policy may block go.dev, and only the
  # memos darude-trust-header patch build needs go — skip rather than abort.
  if curl -fsSL -o "$TMP_GO/$GO_TARBALL" "https://go.dev/dl/$GO_TARBALL" \
     && need_sudo rm -rf /usr/local/go \
     && need_sudo tar -C /usr/local -xzf "$TMP_GO/$GO_TARBALL"; then
    # Add /usr/local/go/bin to system PATH so future shells find it.
    echo 'export PATH=$PATH:/usr/local/go/bin' | need_sudo tee /etc/profile.d/go.sh >/dev/null
    export PATH=$PATH:/usr/local/go/bin
    note "$(go version)"
  else
    warn "Go install failed (go.dev unreachable?); skipping — only the memos patch build needs it."
  fi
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

# The musl target builds the statically linked egress bridge for the gVisor
# image tier (a `runtime: image` grain carries its own libc, so it can't run
# the glibc bridge; see scripts/build-egress-bridge-static.sh). musl-tools
# (above) covers the C deps (sqlite, ring) of the imaged grains. Add the
# target from inside platformd-rs so it lands on the workspace's pinned
# toolchain (rust-toolchain.toml override), not the default — cargo builds
# with the pinned one, and a target on the wrong toolchain fails the musl
# build with "can't find crate for `core`".
( cd "$(dirname "$0")/../platformd-rs" \
  && rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true )
note "rust target: x86_64-unknown-linux-musl (static egress bridge)"

# clippy rides the same pinned toolchain (`cargo clippy` from anywhere
# in the workspace resolves through rust-toolchain.toml, so the
# component has to live there, not on the default toolchain).
( cd "$(dirname "$0")/../platformd-rs" \
  && rustup component add clippy rustfmt >/dev/null 2>&1 || true )
note "rust components: clippy, rustfmt (scripts/fmt.sh --check is the CI gate)"

# --- corepack: yarn + pnpm --------------------------------------

step "Corepack (yarn + pnpm)"
# Non-fatal: needs node (skipped above if NodeSource was blocked) and reaches
# repo.yarnpkg.com / the npm registry, which a restricted network policy may
# block. yarn/pnpm are only for the JS apps (grist, memos).
if have node \
   && need_sudo corepack enable \
   && corepack prepare yarn@stable --activate \
   && corepack prepare pnpm@latest --activate; then
  # Pin to current stable versions so grist's grist-core lockfile resolves
  # cleanly, and memos' upstream pnpm lockfile too.
  note "yarn: $(yarn --version)"
  note "pnpm: $(pnpm --version)"
else
  warn "corepack/yarn/pnpm setup skipped (node missing or registry unreachable) — only the JS apps need them."
fi

# --- summary ----------------------------------------------------

step "Done"
note "All build deps installed. Useful next steps:"
note "  cd platformd-rs && cargo build --release --workspace"
note "  bash apps/wave/fetch.sh                   # build the wave grain image"
note "  ./apps/grist/fetch.sh                     # build grist-core (slow)"
note "  ./apps/memos/fetch.sh                     # fetch memos binary"
note "  ./apps/photoprism/fetch.sh                # fetch photoprism package (~400 MB)"
note "Run with --check to dump current tool versions."
