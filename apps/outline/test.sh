#!/usr/bin/env bash
# Verify the Outline grain's darude-side pieces against the pinned upstream —
# WITHOUT the full yarn build that fetch.sh runs (that is CI's grain-images
# leg; the end-to-end story is scripts/e2e-outline-rs.sh in e2e-apps).
#
# What this proves, cheaply:
#   1. the auto-login injector (patches/0001-proxy-autologin.mjs) still finds
#      its anchor in upstream's server/routes/index.ts at the pinned version,
#      inserts the redirect exactly once, is idempotent on a re-run, and fails
#      loudly on a file without the anchor (an upstream bump that moved the
#      catch-all would otherwise ship an image with no auto-login);
#   2. the proxy auth plugin parses as TypeScript (node's type stripping; a
#      full typecheck needs Outline's node_modules, which is the image build);
#   3. the outline-bridge crate builds and its unit tests pass (the mealie
#      pattern) — the outline.v1 surface, the auth path against a scripted
#      loopback Outline, the paging/rights helpers.
#
#   apps/outline/test.sh
#
# Requires on PATH: curl, node (>= 22.6 for --experimental-strip-types), the
# Rust toolchain. Uses dist/outline-test, separate from fetch.sh's
# dist/outline-src, which it never touches.
set -euo pipefail
cd "$(dirname "$0")"
ROOT="$(cd ../.. && pwd)"

VERSION="${OUTLINE_VERSION:-v1.8.1}"
WORK="${OUTLINE_TEST_DIR:-dist/outline-test}"
mkdir -p "$WORK"

# --- 1. the auto-login injector against upstream's real routes file --------
ROUTES="$WORK/routes-index-$VERSION.ts"
if [ ! -s "$ROUTES" ]; then
  echo "outline-test: fetching server/routes/index.ts @ $VERSION ..."
  curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors \
    "https://raw.githubusercontent.com/outline/outline/$VERSION/server/routes/index.ts" \
    -o "$ROUTES.tmp"
  mv "$ROUTES.tmp" "$ROUTES"
fi
MARKER=darude-proxy-autologin
TARGET="$WORK/routes-index.ts"
cp "$ROUTES" "$TARGET"
grep -q "$MARKER" "$TARGET" && { echo "outline-test: pristine upstream already carries the marker?!"; exit 1; }
node patches/0001-proxy-autologin.mjs "$TARGET"
n=$(grep -c "$MARKER" "$TARGET" || true)
[ "$n" = "1" ] || { echo "outline-test: expected the marker once after injection, found $n"; exit 1; }
# The redirect must sit inside the catch-all, right after its anchor line.
grep -A6 'router.get("\*", async (ctx, next) => {' "$TARGET" | grep -q "$MARKER" \
  || { echo "outline-test: marker not directly under the catch-all anchor"; exit 1; }
grep -q 'ctx.redirect("/auth/proxy")' "$TARGET" \
  || { echo "outline-test: injected block lacks the /auth/proxy redirect"; exit 1; }
echo "outline-test: injector applied once at the catch-all anchor"

# Idempotent: a second run is a no-op, not a second copy.
node patches/0001-proxy-autologin.mjs "$TARGET" | grep -q "already injected" \
  || { echo "outline-test: re-run did not report 'already injected'"; exit 1; }
n=$(grep -c "$MARKER" "$TARGET" || true)
[ "$n" = "1" ] || { echo "outline-test: re-run duplicated the marker ($n copies)"; exit 1; }
echo "outline-test: injector is idempotent"

# Fail-closed: no anchor -> non-zero exit, file untouched.
printf 'export default {};\n' > "$WORK/no-anchor.ts"
if node patches/0001-proxy-autologin.mjs "$WORK/no-anchor.ts" >/dev/null 2>&1; then
  echo "outline-test: injector must fail on a file without the anchor"; exit 1
fi
grep -q "$MARKER" "$WORK/no-anchor.ts" && { echo "outline-test: injector wrote into an anchor-less file"; exit 1; }
echo "outline-test: injector fails loudly without its anchor"

# --- 2. the proxy auth plugin parses as TypeScript ---------------------------
for f in plugin/proxy/server/index.ts plugin/proxy/server/auth/proxy.ts; do
  node --experimental-strip-types --check "$f" \
    || { echo "outline-test: $f does not parse"; exit 1; }
done
node -e 'JSON.parse(require("fs").readFileSync("plugin/proxy/plugin.json","utf8"))' \
  || { echo "outline-test: plugin.json is not valid JSON"; exit 1; }
echo "outline-test: proxy plugin parses"

# --- 3. the bridge: build + unit tests --------------------------------------
echo "outline-test: building + testing darude-outline-bridge ..."
( cd "$ROOT/platformd-rs" && cargo test -p darude-outline-bridge )

echo "outline-test: OK"
