#!/usr/bin/env bash
# User-supplied LLM keys e2e — first-run config (docs/user-keys.md).
#
# The OpenAI provider is a normal installable factory whose manifest
# declares a `config:` block (an API key, a model). Launching it with
# initialConfig writes those answers to the grain's PRIVATE init.dat
# before boot; the grain promotes the key into its canonical private
# key file on first start. The key is grain-private state end to end.
#
# Asserts:
#   - /api/apps advertises the provider's config schema (key marked
#     secret), so the shell knows to render a first-run form
#   - launching with initialConfig lands the key in the grain's private
#     state dir (the same file the web UI writes)
#   - the key NEVER appears in the control plane (control.sqlite) or in
#     the audit log — it is not a platform secret
#   - init.dat is first-run only: a second launch without a key doesn't
#     clobber a configured grain (fresh instance, no key, stays keyless)

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-userkey-data}
PORT=${DARUDE_PORT:-7808}
LOG=${LOG:-/tmp/darude-rs-userkey.log}
COOKIES=/tmp/darude-rs-userkey.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}
# A recognizable sentinel so the control-plane / audit grep is unambiguous.
TESTKEY="sk-darude-e2e-SECRETKEY-do-not-leak-9f3a2b"

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true" EXIT

for i in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

api() { curl -sf -b "$COOKIES" "$@"; }

# --- 1. the provider's config schema is advertised --------------------
PKG=$(find_package "$COOKIES" "$PORT" llm-openai-provider)
[ -n "$PKG" ] || { echo "FAIL: provider package not installed"; exit 1; }
APPS=$(api "http://localhost:$PORT/api/apps")
python3 - "$APPS" "$PKG" <<'EOF'
import json, sys
apps = json.loads(sys.argv[1])
p = [a for a in apps if a["id"] == sys.argv[2]]
assert p, "provider missing from /api/apps"
cfg = {f["key"]: f for f in p[0].get("config", [])}
assert "key" in cfg, f"no key config field: {p[0].get('config')}"
assert cfg["key"]["secret"] is True, "the API key field must be marked secret"
EOF
echo "PASS: /api/apps advertises the provider's config schema (key is secret)"

# --- 2. launch with initialConfig; key lands in private state ---------
INST=$(api -X POST -H 'content-type: application/json' \
  --data "{\"name\":\"my-openai\",\"initialConfig\":{\"key\":\"$TESTKEY\",\"model\":\"gpt-e2e\"}}" \
  "http://localhost:$PORT/api/apps/$PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$INST" ] || { echo "FAIL: launch returned no instance"; tail -40 "$LOG"; exit 1; }

# The grain seeds its key from init.dat on first boot; poll the private
# key file (state dir on the host: DATA_DIR/instances/<id>/state).
KEYFILE="$DATA_DIR/instances/$INST/state/openai_key"
GOT=0
for i in $(seq 1 30); do
  sleep 1
  if [ -f "$KEYFILE" ] && grep -q "$TESTKEY" "$KEYFILE"; then GOT=1; break; fi
done
[ "$GOT" = "1" ] || { echo "FAIL: key never reached the grain's private state ($KEYFILE)"; tail -40 "$LOG"; exit 1; }
echo "PASS: launcher-supplied key landed in the grain's private key file"

# --- 3. the key is NOT in the control plane or the audit log ----------
# control.sqlite: the whole DB, dumped, must not contain the key.
if command -v sqlite3 >/dev/null 2>&1; then
  DUMP=$(sqlite3 "$DATA_DIR/control.sqlite" .dump 2>/dev/null || true)
  echo "$DUMP" | grep -q "$TESTKEY" && { echo "FAIL: key leaked into control.sqlite"; exit 1; }
else
  # No sqlite3: grep the raw DB file (the key would appear verbatim if stored).
  grep -aq "$TESTKEY" "$DATA_DIR/control.sqlite" && { echo "FAIL: key bytes present in control.sqlite"; exit 1; }
fi
# init.dat legitimately holds the key (it's private grain state) — but
# nothing under the control plane should. Audit endpoint too:
api "http://localhost:$PORT/api/audit" | grep -q "$TESTKEY" && { echo "FAIL: key leaked into audit"; exit 1; }
echo "PASS: key is absent from the control plane and the audit log"

# --- 4. init.dat is first-run only ------------------------------------
# A second launch WITHOUT a key produces a fresh, keyless instance —
# the config seed doesn't resurrect from a prior grain's state.
INST2=$(api -X POST -H 'content-type: application/json' \
  --data '{"name":"keyless-openai"}' \
  "http://localhost:$PORT/api/apps/$PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$INST2" ] || { echo "FAIL: second launch failed"; exit 1; }
sleep 5
KEYFILE2="$DATA_DIR/instances/$INST2/state/openai_key"
if [ -f "$KEYFILE2" ] && [ -s "$KEYFILE2" ]; then
  echo "FAIL: keyless launch somehow got a key ($KEYFILE2)"; exit 1
fi
echo "PASS: a keyless launch stays keyless (init.dat is first-run only, per-instance)"

echo
echo "ALL PASS: user-supplied LLM keys e2e"
