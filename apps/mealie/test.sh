#!/usr/bin/env bash
# Verify the mealie-bridge crate builds (the mealie.v1 capnp surface).
#
# Unlike the patched apps (miniflux/grist/hedgedoc), the Mealie port
# applies NO source patch to the upstream app — the bridge holds a Bearer
# token instead of relying on a proxy-trust hook — so there's nothing to
# validate against an upstream checkout. The meaningful CI check is that
# the bridge compiles (capnpc generates the mealie.v1 types + schema bytes
# and the Server impl typechecks).
#
#   apps/mealie/test.sh
#
# Requires: the Rust toolchain + network reach to resolve the workspace's
# crate.io + git dependencies (same as any cargo build).
set -euo pipefail
cd "$(dirname "$0")"
ROOT="$(cd ../.. && pwd)"

echo "mealie-test: building darude-mealie-bridge + darude-mealie-sso…"
( cd "$ROOT/platformd-rs" && cargo build -p darude-mealie-bridge -p darude-mealie-sso )

echo "mealie-test: OK"
