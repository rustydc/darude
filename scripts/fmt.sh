#!/usr/bin/env bash
# rustfmt over the first-party workspace crates — and only those.
#
# The vendored forks under platformd-rs/vendor/ are path dependencies inside
# the workspace directory, which makes them implicit workspace members, so a
# bare `cargo fmt` would reformat them too. They must stay byte-comparable
# to their upstream crates (vendor/README.md), so they are skipped here;
# rustfmt's own `ignore` option is nightly-only.
#
#   scripts/fmt.sh          # format in place
#   scripts/fmt.sh --check  # exit 1 if anything would change (the CI gate)
set -euo pipefail
cd "$(dirname "$0")/../platformd-rs"

mapfile -t PKGS < <(
  cargo metadata --no-deps --format-version 1 \
    | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if "/vendor/" not in p["manifest_path"]:
        print(p["name"])'
)
ARGS=()
for p in "${PKGS[@]}"; do ARGS+=(-p "$p"); done
exec cargo fmt "${ARGS[@]}" -- "$@"
