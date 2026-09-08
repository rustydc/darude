#!/usr/bin/env bash
# The vendored forks under platformd-rs/vendor/ as patches against the
# pristine crates.io release of the same version, so the local changes
# are reviewable in one place and re-applicable onto a newer upstream
# (platformd-rs/vendor/README.md has the inventory and the rebase plan).
#
#   scripts/vendor-patches.sh            # (re)generate vendor/patches/*.patch
#   scripts/vendor-patches.sh --check    # fail if the committed patches are stale
#
# Each vendored crate's version is read from its Cargo.toml; the pristine
# .crate is downloaded from static.crates.io (cached under
# $VENDOR_PATCH_CACHE, default ~/.cache/darude-vendor-crates). Cargo's
# own vendoring artefacts (.cargo-ok, .cargo-checksum.json, Cargo.lock,
# .cargo_vcs_info.json) are excluded: they are not source changes.
set -euo pipefail
cd "$(dirname "$0")/../platformd-rs"

MODE=regen
[ "${1:-}" = "--check" ] && MODE=check
CACHE="${VENDOR_PATCH_CACHE:-$HOME/.cache/darude-vendor-crates}"
mkdir -p "$CACHE"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/a" "$WORK/b" "$WORK/out"

for dir in vendor/*/; do
  name="$(basename "$dir")"
  [ -f "$dir/Cargo.toml" ] || continue
  version="$(sed -nE 's/^version = "([^"]+)"/\1/p' "$dir/Cargo.toml" | head -1)"
  [ -n "$version" ] || { echo "vendor-patches: no version in $dir/Cargo.toml" >&2; exit 1; }
  crate="$CACHE/$name-$version.crate"
  if [ ! -s "$crate" ]; then
    url="https://static.crates.io/crates/$name/$name-$version.crate"
    echo "vendor-patches: fetching $url"
    curl -fsSL "$url" -o "$crate.tmp" && mv "$crate.tmp" "$crate"
  fi
  tar -xzf "$crate" -C "$WORK/a"
  mv "$WORK/a/$name-$version" "$WORK/a/$name"
  cp -r "$dir" "$WORK/b/$name"
  ( cd "$WORK" && diff -ruN \
      -x .cargo-ok -x .cargo-checksum.json -x Cargo.lock -x .cargo_vcs_info.json -x target \
      "a/$name" "b/$name" ) > "$WORK/out/$name-$version.patch" || true
  # diff's timestamps make byte-identical trees differ between runs.
  sed -i -E 's/^(--- |\+\+\+ )(.*)\t.*$/\1\2/' "$WORK/out/$name-$version.patch"
done

if [ "$MODE" = "check" ]; then
  if diff -ruN vendor/patches "$WORK/out" >/dev/null; then
    echo "vendor-patches: vendor/patches is current."
  else
    echo "vendor-patches: vendor/patches is STALE — run scripts/vendor-patches.sh and commit:" >&2
    diff -ruN vendor/patches "$WORK/out" | head -40 >&2
    exit 1
  fi
else
  rm -rf vendor/patches
  mkdir -p vendor/patches
  cp "$WORK/out"/*.patch vendor/patches/
  for f in vendor/patches/*.patch; do
    printf '%-44s %3d hunks, %d files\n' "$(basename "$f")" "$(grep -c '^@@' "$f")" "$(grep -c '^+++ b/' "$f")"
  done
fi
