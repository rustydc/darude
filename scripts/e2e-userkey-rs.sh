#!/usr/bin/env bash
# User-supplied LLM keys e2e (docs/user-keys.md).
#
# The OpenAI provider is a normal installable app. It launches KEYLESS;
# the key is entered afterwards through the grain's OWN web UI (its
# key-entry page, proxied like any grain route) and stored as private
# grain state. There is no platform config form anymore — the retired
# `config:` manifest schema is rejected at parse, and /api/apps
# advertises no config fields.
#
# Asserts:
#   - /api/apps does NOT advertise a config schema (the form is gone)
#   - the provider launches keyless
#   - POSTing the key to the grain's own /api/key lands it in the
#     grain's private state file (the canonical key file)
#   - the key NEVER appears in the control plane (control.sqlite) or in
#     the audit log — it is not a platform secret
#   - a second launch is an independent, keyless instance (no key
#     bleed between grains)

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

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- 1. no config schema is advertised (the form is gone) -------------
PKG=$(find_package "$COOKIES" "$PORT" llm-openai-provider)
[ -n "$PKG" ] || { echo "FAIL: provider package not installed"; exit 1; }
APPS=$(api "http://localhost:$PORT/api/apps")
python3 - "$APPS" "$PKG" <<'EOF'
import json, sys
apps = json.loads(sys.argv[1])
p = [a for a in apps if a["id"] == sys.argv[2]]
assert p, "provider missing from /api/apps"
assert not p[0].get("config"), f"config schema should be gone: {p[0].get('config')}"
EOF
echo "PASS: /api/apps advertises no first-run config schema"

# --- 2. launch keyless; configure through the grain's own key UI ------
INST=$(api -X POST -H 'content-type: application/json' \
  --data '{"name":"my-openai"}' \
  "http://localhost:$PORT/api/apps/$PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$INST" ] || { echo "FAIL: launch returned no instance"; tail -40 "$LOG"; exit 1; }

KEYFILE="$DATA_DIR/instances/$INST/state/openai_key"
# Freshly launched: keyless.
sleep 2
if [ -f "$KEYFILE" ] && [ -s "$KEYFILE" ]; then
  echo "FAIL: fresh launch already has a key ($KEYFILE)"; exit 1
fi
echo "PASS: provider launches keyless"

# The key goes in through the grain's OWN HTTP face (proxied app
# route), exactly what the key-entry page does. Owner session carries
# edit permission. Retry while the grain's HTTP surface comes up.
OK=0
for _ in $(seq 1 30); do
  CODE=$(curl -s -o /dev/null -w '%{http_code}' -b "$COOKIES" \
    -X POST -H 'content-type: application/json' \
    --data "{\"key\":\"$TESTKEY\"}" \
    "http://localhost:$PORT/app/$INST/api/key" || true)
  if [ "$CODE" = "200" ]; then OK=1; break; fi
  sleep 1
done
[ "$OK" = "1" ] || { echo "FAIL: POST /api/key never succeeded (last=$CODE)"; tail -40 "$LOG"; exit 1; }
curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"model":"gpt-e2e"}' \
  "http://localhost:$PORT/app/$INST/api/model" > /dev/null

GOT=0
for _ in $(seq 1 15); do
  if [ -f "$KEYFILE" ] && grep -q "$TESTKEY" "$KEYFILE"; then GOT=1; break; fi
  sleep 1
done
[ "$GOT" = "1" ] || { echo "FAIL: key never reached the grain's private state ($KEYFILE)"; tail -40 "$LOG"; exit 1; }
echo "PASS: key entered via the grain's own UI landed in its private key file"

# --- 3. the key is NOT in the control plane or the audit log ----------
# control.sqlite: the whole DB, dumped, must not contain the key.
if command -v sqlite3 >/dev/null 2>&1; then
  DUMP=$(sqlite3 "$DATA_DIR/control.sqlite" .dump 2>/dev/null || true)
  echo "$DUMP" | grep -q "$TESTKEY" && { echo "FAIL: key leaked into control.sqlite"; exit 1; }
else
  # No sqlite3: grep the raw DB file (the key would appear verbatim if stored).
  grep -aq "$TESTKEY" "$DATA_DIR/control.sqlite" && { echo "FAIL: key bytes present in control.sqlite"; exit 1; }
fi
api "http://localhost:$PORT/api/audit" | grep -q "$TESTKEY" && { echo "FAIL: key leaked into audit"; exit 1; }
echo "PASS: key is absent from the control plane and the audit log"

# --- 4. instances are independent -------------------------------------
# A second launch is a fresh, keyless grain — no key bleed.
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
echo "PASS: a second launch is an independent, keyless instance"

echo
echo "ALL PASS: user-supplied LLM keys e2e"
