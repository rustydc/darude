#!/usr/bin/env bash
# Daemonless OCI image packer: a binary (+ optional extra files) -> an OCI
# archive darude installs via `runtime.archive`. No Docker, no Dockerfile, no
# daemon — just umoci (build the layout) + skopeo (write the archive). For a
# *static* binary the result is effectively a `FROM scratch` image (rootfs =
# the binary), so disk + launch stay ~as cheap as a bwrap binary grain.
#
# Usage:
#   pack-oci.sh --bin <path> --out <archive.tar> [--at <in-image-path>]
#               [--name <ref>] [--add <src>:<dest>]... [--strip]
#
# Prints the image manifest digest (`sha256:…`) to stdout — pin it in the
# manifest as `image: <name>@<digest>`. Example:
#   D=$(pack-oci.sh --bin target/.../llm-fake --out app/img.tar --at /llm-fake)
#   # manifest: runtime.image "darude.local/llm-fake@$D", archive "img.tar"
set -euo pipefail

BIN="" OUT="" AT="" NAME="darude.local/app" STRIP=0
ADDS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --bin)   BIN="$2"; shift 2 ;;
    --out)   OUT="$2"; shift 2 ;;
    --at)    AT="$2"; shift 2 ;;
    --name)  NAME="$2"; shift 2 ;;
    --add)   ADDS+=("$2"); shift 2 ;;
    --strip) STRIP=1; shift ;;
    *) echo "pack-oci: unexpected arg $1" >&2; exit 2 ;;
  esac
done
[ -n "$BIN" ] && [ -n "$OUT" ] || { echo "usage: pack-oci.sh --bin <path> --out <archive> [--at PATH] [--add s:d]... [--strip]" >&2; exit 2; }
[ -f "$BIN" ] || { echo "pack-oci: --bin $BIN not found" >&2; exit 1; }
command -v umoci  >/dev/null || { echo "pack-oci: umoci not installed" >&2; exit 1; }
command -v skopeo >/dev/null || { echo "pack-oci: skopeo not installed" >&2; exit 1; }

[ -n "$AT" ] || AT="/$(basename "$BIN")"   # default: at the rootfs root

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

umoci init --layout "$TMP/L" >/dev/null
umoci new  --image  "$TMP/L:img" >/dev/null
umoci unpack --rootless --image "$TMP/L:img" "$TMP/bundle" >/dev/null
ROOT="$TMP/bundle/rootfs"

install -D -m 0755 "$BIN" "$ROOT$AT"
[ "$STRIP" = 1 ] && strip "$ROOT$AT" 2>/dev/null || true
for a in "${ADDS[@]:-}"; do
  [ -n "$a" ] || continue
  src="${a%%:*}"; dest="${a#*:}"
  mkdir -p "$ROOT$(dirname "$dest")"
  cp -a "$src" "$ROOT$dest"
done

umoci repack --image "$TMP/L:img" "$TMP/bundle" >/dev/null

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
skopeo copy "oci:$TMP/L:img" "oci-archive:$OUT" >/dev/null 2>&1

DIGEST="$(python3 -c "import json;print(json.load(open('$TMP/L/index.json'))['manifests'][0]['digest'])")"
echo "pack-oci: $BIN -> $OUT  ($NAME@$DIGEST, $(du -h "$OUT" | cut -f1))" >&2
echo "$DIGEST"
