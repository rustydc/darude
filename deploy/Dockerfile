# Darude container — runs the Rust platformd + bwrap + JDK 21 (for
# collab-notes) + JDK 8 + socat (for Apache Wave). All apps live in
# the same image so we don't need a registry.
#
# Build context: the repo root.
#   docker build -f deploy/Dockerfile -t darude .
#
# Run requires --privileged (or seccomp=unconfined + apparmor=unconfined
# + cap-add SYS_ADMIN) because bwrap and runsc create user namespaces
# inside the container. The docker-compose.yml does this for you. Grains
# default to the gVisor tier (runsc, bundled below); set
# DARUDE_DEFAULT_ISOLATION=bwrap to opt back into host-kernel-for-all on
# hosts where runsc can't run (docs/isolation-tiers.md).

# ---------------------------- build stage ----------------------------
# Ubuntu, not the Debian rust image. Two package realities force this:
#   - JDK 21 (collab-notes javac) was never in bookworm main, and the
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
FROM ubuntu:24.04 AS build

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils git python3 build-essential pkg-config \
      capnproto libcapnp-dev unzip skopeo busybox-static musl-tools \
      openjdk-21-jdk-headless openjdk-8-jre-headless \
    && rm -rf /var/lib/apt/lists/*

# umoci (pack-app-image.sh's OCI unpacker) isn't an apt package —
# release binary, same fetch as CI's "Install umoci" step.
RUN curl -fsSL "https://github.com/opencontainers/umoci/releases/latest/download/umoci.linux.amd64" \
      -o /usr/local/bin/umoci && chmod 0755 /usr/local/bin/umoci

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
ENV PATH=/root/.cargo/bin:$PATH

WORKDIR /src
COPY . .

# 1. Compile the Rust workspace (platformd + apps + supporting crates).
RUN cd platformd-rs && cargo build --release --workspace

# 2. The static musl grain bridge — the in-sandbox entrypoint the
# supervisor mounts into every bridged grain (all tiers). The supervisor
# resolves it under the workspace target dir; without it every grain
# start fails with "grain bridge not found".
RUN bash scripts/build-egress-bridge-static.sh

# 3. First-party grain images: the agent package's per-grain archives
# (openai.tar/chat.tar/...) and the standalone building blocks' img.tars.
# CI runs this; the image must too, or the seeded agent/basic-chat
# packages launch-fail at "stage image rootfs" (manifests shipped, no
# archives). Needs musl-tools (static-musl grain binaries; sqlite/ring
# C deps want musl-gcc).
RUN bash scripts/pack-first-party.sh

# 4. Build the Java apps (collab-notes + Apache Wave fetch).
RUN cd apps/collab-notes && mkdir -p dist && javac -d dist src/Main.java
RUN cd apps/wave && bash ./fetch.sh

# ---------------------------- runtime stage ----------------------------
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
# bubblewrap + crun serve digest-granted host-kernel packages; skopeo +
# umoci stage `runtime: image` grains (the supervisor shells out to them
# at launch); curl only bootstraps the runsc/umoci fetches below.
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl \
      bubblewrap crun skopeo socat iproute2 \
      openjdk-21-jre-headless openjdk-8-jre-headless \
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
# Bring the release binary + the workspace layout (apps/* and the
# Rust app crates' manifests, both of which the supervisor reads at
# install time).
# platformd + every binary a `runtime: command` grain resolves from the
# workspace target dir (agent's code grain, llm-fake, the standalone
# web-fetch, workspace-monitor) — image-runtime grains ride their packed
# archives instead and don't need host binaries.
COPY --from=build /src/platformd-rs/target/release/platformd \
                  /src/platformd-rs/target/release/llm-openai-provider \
                  /src/platformd-rs/target/release/llm-enforcer \
                  /src/platformd-rs/target/release/basic-chat \
                  /src/platformd-rs/target/release/code-exec \
                  /src/platformd-rs/target/release/llm-fake \
                  /src/platformd-rs/target/release/web-fetch \
                  /src/platformd-rs/target/release/workspace-monitor \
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
#   DARUDE_TRUST_PROXY=1       (honor X-Forwarded-Host/Proto from Caddy)
EXPOSE 7777
CMD ["/opt/darude/platformd-rs/target/release/platformd"]
