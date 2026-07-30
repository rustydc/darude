#!/usr/bin/env bash
# Daemonless OCI image packer for a *glibc* app grain — the multi-binary,
# host-runtime counterpart to scripts/pack-oci.sh (which packs a single static
# binary `FROM scratch`). This is how a third-party app that needs a glibc
# runtime (rustpad, memos, photoprism, …) becomes a self-contained
# `runtime: image` grain that binds no host /usr.
#
# It stages a rootfs from host artifacts — no registry, no Docker, no daemon, so
# it works behind a locked-down network policy — then umoci/skopeo it into the
# `runtime.archive` tar the manifest points at.
#
#   --bin <host>:<dest>   copy an executable to <dest> AND its ldd shared-lib
#                         closure (incl. the ELF interpreter) at the libs'
#                         absolute host paths. Repeatable.
#   --add <src>:<dest>    copy a file or directory verbatim to <dest>. Repeatable.
#   --busybox             install the host's static busybox at /bin/busybox and
#                         symlink /bin/sh -> busybox (a tiny POSIX shell for the
#                         grain's start.sh; no glibc needed, it's static).
#   --out <archive.tar>   where to write the OCI archive (gitignored build art).
#   --name <ref>          image ref stamped in the layout (default darude.local/app).
#
# Prints the manifest digest (sha256:…) to stdout. Local darude.local images do
# NOT need the digest pinned in the manifest (the first-party imaged grains use a
# bare `image: darude.local/<x>` + `archive: img.tar`); it's printed for parity
# with pack-oci.sh and for anyone who wants to pin it.
set -euo pipefail

OUT="" NAME="darude.local/app" BUSYBOX=0
BINS=() ADDS=() LINKS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --bin)     BINS+=("$2"); shift 2 ;;
    --add)     ADDS+=("$2"); shift 2 ;;
    --symlink) LINKS+=("$2"); shift 2 ;;   # <target>:<linkpath>
    --busybox) BUSYBOX=1; shift ;;
    --out)     OUT="$2"; shift 2 ;;
    --name)    NAME="$2"; shift 2 ;;
    *) echo "pack-app-image: unexpected arg $1" >&2; exit 2 ;;
  esac
done

# Fail fast on a missing --bin source. Callers pass `--bin "$(command -v
# X):/dest"`; when X isn't installed that expands to ":/dest" and the
# eventual `install ''` dies with an unhelpful "cannot stat ''".
for b in "${BINS[@]:-}"; do
  [ -n "$b" ] || continue
  src="${b%%:*}"
  if [ -z "$src" ] || [ ! -x "$src" ]; then
    echo "pack-app-image: --bin source missing or not executable: '${src}' (entry '${b}') — is the tool installed on this host? (scripts/setup-ubuntu.sh)" >&2
    exit 2
  fi
done
[ -n "$OUT" ] || { echo "usage: pack-app-image.sh --out <archive> [--bin h:d]... [--add s:d]... [--busybox] [--name ref]" >&2; exit 2; }
command -v umoci  >/dev/null || { echo "pack-app-image: umoci not installed" >&2; exit 1; }
command -v skopeo >/dev/null || { echo "pack-app-image: skopeo not installed" >&2; exit 1; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
umoci init --layout "$TMP/L" >/dev/null
umoci new  --image  "$TMP/L:img" >/dev/null
umoci unpack --rootless --image "$TMP/L:img" "$TMP/bundle" >/dev/null
ROOT="$TMP/bundle/rootfs"

# Stage a shared lib / ELF interpreter into the rootfs at the path ldd reported
# it under. We DEREFERENCE (cp -L): the host is merged-/usr, so these paths are
# often symlinks (e.g. /lib64/ld-linux-x86-64.so.2 -> ../lib/.../ld-linux...) that
# would dangle in a from-scratch rootfs lacking the /lib->usr/lib merge symlinks.
# Copying the real bytes to the exact reported path sidesteps that entirely: the
# kernel opens PT_INTERP directly, and ld searches the reported lib dirs.
copy_at_abs() { # <ldd-reported-path>
  local p="$1" d
  [ -e "$ROOT$p" ] && return 0
  d="$ROOT$(dirname "$p")"; mkdir -p "$d"
  cp -L "$p" "$ROOT$p" 2>/dev/null || true
}

# Stage an executable + its full ldd closure (libs at their abs paths).
stage_bin() { # <host> <dest>
  local host="$1" dest="$2"
  install -D -m 0755 "$host" "$ROOT$dest"
  # ldd lines: "libfoo.so => /abs/path (0x..)" and the bare "/lib64/ld-* (0x..)".
  # `|| true`: ldd exits 1 on a STATIC binary ("not a dynamic executable"),
  # which under pipefail killed the whole pack silently (silverbullet 2.9.0's
  # release binary is static). Static = nothing to stage = success, and the
  # non-matching message lines fall through the case arms below anyway.
  { ldd "$host" 2>/dev/null || true; } | while read -r line; do
    case "$line" in
      *"=>"*) p="${line#*=> }"; p="${p%% (*}" ;;
      /*)     p="${line%% (*}" ;;
      *) continue ;;
    esac
    p="$(echo "$p" | xargs)"   # trim
    [ -n "$p" ] && [ -e "$p" ] && copy_at_abs "$p"
  done
}

for b in "${BINS[@]:-}"; do
  [ -n "$b" ] || continue
  stage_bin "${b%%:*}" "${b#*:}"
done
for a in "${ADDS[@]:-}"; do
  [ -n "$a" ] || continue
  src="${a%%:*}"; dest="${a#*:}"
  mkdir -p "$ROOT$(dirname "$dest")"
  # reflink when the filesystem supports it (btrfs/xfs/bcachefs/zfs — NOT
  # ext4, which has no reflink in mainline, nor ext2/3): a copy-on-write clone
  # so staging a large tree (e.g. grist's ~1GB node_modules) doesn't duplicate
  # its bytes and exhaust disk during the pack. Safe — CoW means a later write
  # never touches the source — and it silently falls back to a full copy where
  # reflink is unsupported (so on ext4 this is exactly the old `cp -a`).
  cp -a --reflink=auto "$src" "$ROOT$dest"
done
# Explicit symlinks (e.g. the python interpreter path a venv hard-codes).
for l in "${LINKS[@]:-}"; do
  [ -n "$l" ] || continue
  target="${l%%:*}"; link="${l#*:}"
  mkdir -p "$ROOT$(dirname "$link")"
  ln -sf "$target" "$ROOT$link"
done
if [ "$BUSYBOX" = 1 ]; then
  bb="$(command -v busybox)"; [ -n "$bb" ] || { echo "pack-app-image: --busybox but no busybox on host" >&2; exit 1; }
  install -D -m 0755 "$bb" "$ROOT/bin/busybox"
  # Applets a grain's start.sh tends to call (busybox provides them all as one
  # static multi-call binary — no glibc). sh first so /bin/sh resolves; the rest
  # let a bash/sh script use id/head/tr/base64/mkdir/… without the host /usr.
  for ap in sh ls id head tail tr cat base64 od mkdir rmdir rm ln cp mv chmod chown \
            sleep seq env printf echo grep sed awk cut sort wc date dirname \
            basename expr test true false touch find xargs which hostname \
            mktemp readlink stat cmp uname pgrep mkfifo; do
    ln -sf busybox "$ROOT/bin/$ap"
  done
  # /usr/bin/env for `#!/usr/bin/env <prog>` shebangs (e.g. git's repo hooks),
  # plus sh, so scripts that hard-code /usr/bin paths still resolve.
  mkdir -p "$ROOT/usr/bin"
  ln -sf /bin/busybox "$ROOT/usr/bin/env"
  ln -sf /bin/busybox "$ROOT/usr/bin/sh"
fi

# Mountpoints the supervisor bind-mounts into image grains (run + state), a
# writable /etc (grains that lack a passwd entry for their uid synthesize one),
# and a sticky /tmp.
mkdir -p "$ROOT/darude/run" "$ROOT/darude/state" "$ROOT/etc" "$ROOT/tmp"
chmod 1777 "$ROOT/tmp"

umoci repack --image "$TMP/L:img" "$TMP/bundle" >/dev/null
mkdir -p "$(dirname "$OUT")"; rm -f "$OUT"
# Keep stderr: this was the one silenced failure point in the script —
# a failing skopeo (ENOSPC is the classic) died with no output at all
# under set -e.
skopeo copy "oci:$TMP/L:img" "oci-archive:$OUT" >/dev/null
DIGEST="$(python3 -c "import json;print(json.load(open('$TMP/L/index.json'))['manifests'][0]['digest'])")"
echo "pack-app-image: $OUT  ($NAME@$DIGEST, $(du -h "$OUT" | cut -f1))" >&2
echo "$DIGEST"
