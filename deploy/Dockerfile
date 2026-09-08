# Darude container — the Rust platformd plus the grain runtimes (runsc +
# crun) and every app's packed image. All apps live in the same container
# image so we don't need a registry.
#
# Build context: the repo root.
#   docker build -f deploy/Dockerfile -t darude .
#
# Run requires --privileged (or seccomp=unconfined + apparmor=unconfined
# + cap-add SYS_ADMIN) because runsc and crun create namespaces inside
# the container. The docker-compose.yml does this for you. Grains
# default to the gVisor tier (runsc, bundled below); set
# DARUDE_DEFAULT_ISOLATION=bwrap (the legacy spelling of host-kernel) to
# opt back into crun-for-all on hosts where runsc can't run
# (docs/isolation-tiers.md).

# ---------------------------- build stage ----------------------------
# Ubuntu, not the Debian rust image. Two package realities force this:
#   - JDK 21 (the javac/jar wave's fetch.sh patches the server jar and
#     builds its bridge with) was never in bookworm main, and the
#     bookworm-backports build was culled when trixie went stable — the
#     apt install exits 100, which broke this image on every branch.
#   - The wave grain build (apps/wave/fetch.sh) bundles the host's
#     JDK 8 JRE tree into its img.tar; openjdk-8 lives on in Ubuntu's
#     universe archive but left Debian years ago.
# Ubuntu 24.04 carries both, and matches the toolchain CI and
# scripts/setup-ubuntu.sh already use. Rust comes from rustup: the
# workspace pins its toolchain in rust-toolchain.toml, so the rustup
# shim downloads the pinned compiler on the first cargo invocation
# (the old rust:1.83 base was re-downloading it anyway).
#
# Layering, because the Rust workspace is the whole build time: the
# dependency graph is compiled ONCE into its own layer via cargo-chef
# (recipe.json changes only when a Cargo.toml/Cargo.lock does), so a
# source-only commit rebuilds just the first-party crates. Before this,
# `COPY . .` sat above `cargo build`, and any change anywhere invalidated
# the compile — a 41-minute cold build on every CI run and every deploy.
FROM ubuntu:24.04 AS base

ENV DEBIAN_FRONTEND=noninteractive
# socat: packed into the late-ready e2e fixture image by
# pack-first-party.sh (which hard-fails without it on the build host).
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils git python3 build-essential pkg-config \
      capnproto libcapnp-dev unzip skopeo busybox-static musl-tools socat \
      openjdk-21-jdk-headless openjdk-8-jre-headless \
    && rm -rf /var/lib/apt/lists/*

# umoci (pack-app-image.sh's OCI unpacker) isn't an apt package —
# release binary, same fetch as CI's "Install umoci" step.
RUN curl -fsSL "https://github.com/opencontainers/umoci/releases/latest/download/umoci.linux.amd64" \
      -o /usr/local/bin/umoci && chmod 0755 /usr/local/bin/umoci

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /src

# The pinned toolchain (rust-toolchain.toml drives the rustup shim), the
# musl target the grain packers add at build time, and cargo-chef. None
# of this depends on source, so it is one cached layer.
COPY platformd-rs/rust-toolchain.toml platformd-rs/
RUN cd platformd-rs \
    && rustup show active-toolchain \
    && rustup target add x86_64-unknown-linux-musl \
    && cargo install cargo-chef --locked

# ---- planner: turn the manifests into a dependency recipe ----------------
FROM base AS planner
COPY . .
RUN cd platformd-rs && cargo chef prepare --recipe-path recipe.json

# ---- wave-dl: the upstream bundle download, independent of the Rust tree --
# Apache Wave's fetch.sh downloads the ~33 MB bundle, patches the web
# client, builds the (Rust) bridge, and packs the image. Only the download
# is source-independent; run just that half here (WAVE_DOWNLOAD_ONLY=1)
# so a Rust change never re-fetches from archive.apache.org. The rest of
# fetch.sh runs in the build stage, where the download is skipped because
# dist/ + war/ are already present.
FROM base AS wave-dl
COPY apps/wave/fetch.sh apps/wave/fetch.sh
RUN cd apps/wave && WAVE_DOWNLOAD_ONLY=1 bash ./fetch.sh

# ---- build: cook the dependency layer, then compile the workspace --------
FROM base AS build
COPY --from=planner /src/platformd-rs/recipe.json platformd-rs/recipe.json
# The vendored forks are path dependencies the recipe refers to.
COPY platformd-rs/vendor platformd-rs/vendor
# 1. Every dependency, release, host target. Cached until a manifest or
#    the lockfile changes.
RUN cd platformd-rs && cargo chef cook --release --workspace --recipe-path recipe.json

COPY . .

# 2. The workspace itself (platformd + apps + supporting crates): only
#    first-party code compiles here.
RUN cd platformd-rs && cargo build --release --workspace

# 3. The static musl grain bridge — the in-sandbox entrypoint the
# supervisor mounts into every bridged grain (all tiers). The supervisor
# resolves it under the workspace target dir; without it every grain
# start fails with "grain bridge not found".
RUN bash scripts/build-egress-bridge-static.sh

# 4. First-party grain images: each first-party grain's img.tar. CI runs
# this; the image must too, or the seeded packages launch-fail at "stage
# image rootfs" (manifests shipped, no archives). Needs musl-tools
# (static-musl grain binaries; sqlite/ring C deps want musl-gcc).
RUN bash scripts/pack-first-party.sh

# 5. Apache Wave: patch the web client, build the bridge jar + the Rust
# bridge, pack the grain image (fetch.sh ends with pack-app-image.sh,
# bundling the host JDK 8 JRE tree — which is why the base stage installs
# it). The bundle itself comes from the wave-dl stage above.
COPY --from=wave-dl /src/apps/wave/dist apps/wave/dist
COPY --from=wave-dl /src/apps/wave/war apps/wave/war
RUN cd apps/wave && bash ./fetch.sh

# ---------------------------- runtime stage ----------------------------
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
# crun serves digest-granted host-kernel packages; skopeo + umoci stage
# grain images (the supervisor shells out to them at launch); curl only
# bootstraps the runsc/umoci fetches below. No JREs, no socat: every
# grain is a self-contained image (wave bundles its own JRE 8), so
# nothing on this host filesystem is reachable from a grain.
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl \
      crun skopeo \
    && rm -rf /var/lib/apt/lists/*

# gVisor (runsc) — the default isolation tier (docs/isolation-tiers.md).
# Same sha512-verified fetch as CI and scripts/setup-ubuntu.sh.
RUN set -eux; \
    ARCH="$(uname -m)"; \
    URL="https://storage.googleapis.com/gvisor/releases/release/latest/${ARCH}"; \
    curl -fsSL "${URL}/runsc" -o /tmp/runsc; \
    curl -fsSL "${URL}/runsc.sha512" -o /tmp/runsc.sha512; \
    (cd /tmp && sha512sum -c runsc.sha512); \
    install -m 0755 /tmp/runsc /usr/local/bin/runsc; \
    rm -f /tmp/runsc /tmp/runsc.sha512; \
    runsc --version

# umoci isn't an apt package — same release binary as the build stage.
RUN curl -fsSL "https://github.com/opencontainers/umoci/releases/latest/download/umoci.linux.amd64" \
      -o /usr/local/bin/umoci && chmod 0755 /usr/local/bin/umoci

WORKDIR /opt/darude
# platformd is the only host binary. Every grain rides its packed archive,
# carried by the workspace-layout COPYs below (crates/apps for the
# first-party manifests + img.tars pack-first-party.sh staged, apps/ for
# the third-party apps and wave's fetched image).
COPY --from=build /src/platformd-rs/target/release/platformd \
                  /opt/darude/platformd-rs/target/release/
COPY --from=build /src/platformd-rs/crates/apps /opt/darude/platformd-rs/crates/apps
# The static grain bridge, at the exact target-dir path the supervisor
# probes (override with DARUDE_EGRESS_BRIDGE_STATIC).
COPY --from=build /src/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge \
                  /opt/darude/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
COPY --from=build /src/apps /opt/darude/apps

# Data lives here; mount a volume in compose so it survives container
# restarts. The platform writes to /opt/darude/data (control DB +
# per-instance state) by default.
ENV DARUDE_DATA_DIR=/opt/darude/data
ENV DARUDE_WORKSPACE=/opt/darude
ENV DARUDE_PORT=7777
ENV DARUDE_BIND_HOST=0.0.0.0
# Public-facing config; override in compose / .env.
#   DARUDE_SHELL_HOST=darude.example.com
#   DARUDE_PUBLIC_SCHEME=https
#   DARUDE_PUBLIC_PORT=0       (no port in URL, behind 443)
# The front proxy must pass the browser's Host header through; Darude
# routes grains by it and reads no X-Forwarded-* headers.
EXPOSE 7777
CMD ["/opt/darude/platformd-rs/target/release/platformd"]
