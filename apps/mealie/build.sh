#!/usr/bin/env bash
# Build the Mealie grain image and stage it to img.tar — the egress-free
# `archive:` source an Image grain prefers.
#
# Daemonless: no docker/podman needed. We pull the upstream Mealie image
# with skopeo, unpack it, drop in two static artifacts — the mealie-bridge
# binary and start.sh — and repack with umoci. The same toolchain the rest
# of the catalog uses (apps/workspace/build.sh, scripts/pack-app-image.sh).
# This is what lets the image build in a locked-down, daemonless environment.
#
# We keep the upstream rootfs intact (Mealie's own /app/run.sh, Caddy and
# gunicorn launch the app); the manifest `command` runs our /darude/start.sh,
# which sets the data dir + the bridge's account env, launches /app/run.sh,
# then launches the bridge.
#
# The bridge is built static-musl so it runs in the upstream glibc image
# without libc matching (same trick as workspace-init). It speaks only
# loopback HTTP to Mealie, so it needs no TLS backend.
#
# Needs: skopeo + umoci, musl-tools (x86_64-linux-musl-gcc) for the static
# bridge, and network reach to ghcr.io. Overridable: MEALIE_VERSION, BASE, TAG.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
T=x86_64-unknown-linux-musl
TAG="${TAG:-darude.local/mealie}"
MEALIE_VERSION="${MEALIE_VERSION:-v2.8.0}"
# The default version is pinned by digest as well (a tag can be re-pushed;
# a digest cannot). Refresh with the version:
#   skopeo inspect --format '{{.Digest}}' docker://ghcr.io/mealie-recipes/mealie:<version>
# An overridden MEALIE_VERSION pulls by tag (no digest known for it).
MEALIE_DIGEST=sha256:63aef46d90975d9cf9c0fdb9399fc2fe36acd222e1db6be99c504b9ccdbee967
if [ "$MEALIE_VERSION" = "v2.8.0" ]; then
  BASE="${BASE:-ghcr.io/mealie-recipes/mealie@${MEALIE_DIGEST}}"
else
  BASE="${BASE:-ghcr.io/mealie-recipes/mealie:${MEALIE_VERSION}}"
fi
OUT="$HERE/img.tar"

command -v skopeo >/dev/null || { echo "build: need skopeo"; exit 1; }
command -v umoci  >/dev/null || { echo "build: need umoci"; exit 1; }
command -v x86_64-linux-musl-gcc >/dev/null \
  || { echo "build: need musl-tools (x86_64-linux-musl-gcc)"; exit 1; }

echo "build: compiling mealie-bridge + mealie-sso ($T)…"
rustup target add "$T" >/dev/null 2>&1 || true
( cd "$ROOT/platformd-rs" \
    && cargo build --release --target "$T" -p darude-mealie-bridge -p darude-mealie-sso )

TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT

echo "build: pulling base $BASE (daemonless, skopeo)…"
skopeo copy --override-os linux --override-arch amd64 \
  "docker://$BASE" "oci:$TMP/oci:base"

echo "build: unpacking base rootfs…"
umoci unpack --rootless --image "$TMP/oci:base" "$TMP/bundle"
R="$TMP/bundle/rootfs"

echo "build: dropping in mealie-bridge + mealie-sso + start.sh…"
# The capnp bridge (mealie.v1), the UI SSO shim, and the in-grain launcher.
# /darude is a darude-owned path, separate from Mealie's /app, so we never
# clobber the upstream tree.
install -D -m 0755 "$ROOT/platformd-rs/target/$T/release/mealie-bridge" \
  "$R/darude/bin/mealie-bridge"
install -D -m 0755 "$ROOT/platformd-rs/target/$T/release/mealie-sso" \
  "$R/darude/bin/mealie-sso"
install -D -m 0755 "$HERE/start.sh" "$R/darude/start.sh"

echo "build: routing Mealie's safehttp fetches through the egress proxy…"
# Mealie's scraper/image fetch pass an explicit httpx transport, which
# ignores HTTPS_PROXY and resolves DNS itself; a grain has no DNS, so
# importRecipeUrl failed. See patch_safehttp.py.
python3 -I "$HERE/patch_safehttp.py" "$R"

echo "build: repacking → $OUT…"
umoci repack --image "$TMP/oci:base" "$TMP/bundle"
rm -f "$OUT"
skopeo copy "oci:$TMP/oci:base" "oci-archive:$OUT"

DIGEST="$(skopeo inspect "oci-archive:$OUT" 2>/dev/null \
  | sed -n 's#.*"Digest": *"\(sha256:[a-f0-9]*\)".*#\1#p' | head -1)"
echo "build: done ($(du -h "$OUT" | cut -f1), $DIGEST)."
# No digest to pin: darude.app.yaml uses a bare `darude.local/mealie` ref and
# the platform discovers this archive's digest at launch (a local archive's
# digest changes every build, so a checked-in pin can't match).

# Build the sealed state template at PACKAGE TIME (docs/grain-templates.md):
# boot the grain once from the just-staged img.tar, let the Alembic migration
# chain + default-admin seed run (readiness = the bridge's registerGrain call,
# made LAST), seal state/ as ./template/. Ships with the package and is cloned into
# every instance at create — the runtime never builds it. Mealie's JWT-signing
# key is never in the seal: start.sh points DATA_DIR/.secret at a run/ file,
# and run/ is never sealed. Needs the platformd binary + runsc.
PLATFORMD="$ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "build: building state template (boots the grain once under gVisor)…"
  DARUDE_WORKSPACE="$ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$HERE"
  echo "build: sealed template/ ($(du -sh "$HERE/template" 2>/dev/null | cut -f1))"
else
  echo "build: WARNING: $PLATFORMD missing — build it (cargo build --release -p darude-platformd)," >&2
  echo "build: then re-run this script to produce template/. Instances cold-boot without it." >&2
fi
