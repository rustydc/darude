#!/usr/bin/env bash
# Attenuated-subagent e2e — proves the platform's marquee claim that an
# agent can spawn a subagent holding a STRICT SUBSET of its authority.
#
# Fixture: subagent-ctl (hidden first-party grain). It holds a
# sibling-only `spawner` (spawn.v1) plus two llm caps — tool_a (the cap
# it DELEGATES) and tool_b (a cap it HOLDS but WITHHOLDS). Its HTTP
# surface drives the controller role:
#   POST /api/spawn-foreign  → spawn(web-fetch): must be REFUSED
#   POST /api/delegate       → spawn(self) then echo(tool_a, prompt)
#
# Three assertions, each with a negative:
#   A. spawn-scope attenuation — the sibling-only spawner refuses a
#      package outside its allowlist (default-deny).
#   B. authority-subset delegation — the spawned subagent round-trips
#      the delegated tool_a cap ("fake-echo: …") but NEVER receives a
#      capability to the withheld tool_b provider.
#   C. transitive teardown — severing the controller's spawner cap makes
#      a subsequent delegate fail closed ("revoked"); the upstream llm
#      grains are unaffected (blast radius bounded to the subtree).
#
# Path-routed (/app/<id>/…), like e2e-mvp-rs.sh, so it runs on hosted CI
# runners (no per-grain subdomain handoff).

set -euo pipefail
cd "$(dirname "$0")/.."

# subagent-ctl is image-packaged (runtime: image); default to the gVisor
# tier the CI e2e job provisions, as e2e-mvp-rs.sh does.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subagent-data}
PORT=${DARUDE_PORT:-7796}
LOG=${LOG:-/tmp/darude-rs-subagent.log}
COOKIES=/tmp/darude-rs-subagent.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"
seed_test_fixtures subagent-ctl   # llm-fake + subagent-ctl

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

# Ensure the subagent-ctl image is packed (self-contained, like the
# gvisor script does for cap-echo). pack-first-party.sh also covers it;
# this keeps a standalone run working too.
if [ ! -s platformd-rs/crates/apps/subagent-ctl/img.tar ]; then
  echo "packing subagent-ctl image..."
  T=x86_64-unknown-linux-musl
  ( cd platformd-rs && { rustup target add "$T" >/dev/null 2>&1 || true; } \
    && cargo build --release -p darude-subagent-ctl --target "$T" )
  bash scripts/pack-oci.sh \
    --bin "platformd-rs/target/$T/release/subagent-ctl" \
    --out platformd-rs/crates/apps/subagent-ctl/img.tar \
    --at /subagent-ctl --name darude.local/subagent-ctl --strip >/dev/null
fi

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
pkill -9 -f subagent-ctl 2>/dev/null || true
pkill -9 -f llm-fake 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true; pkill -9 -f subagent-ctl 2>/dev/null || true; pkill -9 -f llm-fake 2>/dev/null || true" EXIT

for i in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }

# Two fake llm grains: tool_a is delegated, tool_b is withheld.
FAKE_A=$(launch_fake_llm "$COOKIES" "$PORT")
FAKE_B=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE_A" ] && [ -n "$FAKE_B" ] || { echo "FAIL: launch llm-fake"; tail -40 "$LOG"; exit 1; }
[ "$FAKE_A" != "$FAKE_B" ] || { echo "FAIL: the two llm-fake instances collided"; exit 1; }
echo "PASS: launched tool_a ($FAKE_A) and tool_b ($FAKE_B) providers"

# Launch the controller, binding tool_a + tool_b. The `spawner` cap is
# platform-vended (sibling-only) at launch — not a manifest binding.
CTL_PKG=$(find_package "$COOKIES" "$PORT" subagent-ctl)
[ -n "$CTL_PKG" ] || { echo "FAIL: subagent-ctl not in catalog"; exit 1; }
CTL_ID=$(curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"name\":\"subagent-ctl\",\"requiresBindings\":{\"tool_a\":\"$FAKE_A\",\"tool_b\":\"$FAKE_B\"}}" \
  "http://localhost:$PORT/api/apps/$CTL_PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$CTL_ID" ] || { echo "FAIL: couldn't launch subagent-ctl"; tail -40 "$LOG"; exit 1; }
echo "PASS: launched controller ($CTL_ID)"

# Wait for the controller to reach ready.
for i in $(seq 1 30); do
  sleep 1
  ST=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(next((i['status'] for i in a if i['id']=='$CTL_ID'),'?'))")
  [ "$ST" = "ready" ] && break
done
[ "$ST" = "ready" ] || { echo "FAIL: controller never reached ready (status=$ST)"; tail -60 "$LOG"; exit 1; }
echo "PASS: controller ready"

# ── A: spawn-scope attenuation ───────────────────────────────────────
FOREIGN=$(api -X POST -H 'content-type: application/json' \
  "http://localhost:$PORT/app/$CTL_ID/api/spawn-foreign")
echo "spawn-foreign: $FOREIGN"
echo "$FOREIGN" | grep -qi 'not authorized' \
  || { echo "FAIL: sibling-only spawner did not refuse a foreign package"; exit 1; }
echo "PASS: [A] sibling-only spawner refuses a package outside its allowlist"

# ── B: authority-subset delegation ───────────────────────────────────
DELEG=$(api -X POST -H 'content-type: application/json' \
  --data '{"prompt":"hello"}' \
  "http://localhost:$PORT/app/$CTL_ID/api/delegate")
echo "delegate: $DELEG"
echo "$DELEG" | grep -q 'fake-echo: hello' \
  || { echo "FAIL: subagent did not round-trip the delegated tool_a cap"; exit 1; }
CHILD_ID=$(echo "$DELEG" | python3 -c "import sys,json;print(json.load(sys.stdin)['childInstanceId'])")
[ -n "$CHILD_ID" ] || { echo "FAIL: no childInstanceId in delegate response"; exit 1; }
echo "PASS: [B] subagent ($CHILD_ID) round-tripped the delegated cap end-to-end"

# The subset is observable in the capability table: the child holds NO
# cap to the withheld tool_b provider, while the controller does. (The
# round trip above already proved the child can USE tool_a.)
api "http://localhost:$PORT/api/capabilities" | python3 - "$CHILD_ID" "$CTL_ID" "$FAKE_B" <<'PY'
import sys, json
caps = json.load(sys.stdin)
child, ctl, fake_b = sys.argv[1], sys.argv[2], sys.argv[3]
child_to_b = [c for c in caps if c.get('subject_id') == child and c.get('object_id') == fake_b]
ctl_to_b   = [c for c in caps if c.get('subject_id') == ctl   and c.get('object_id') == fake_b]
assert not child_to_b, f"LEAK: subagent holds a cap to withheld tool_b: {child_to_b}"
assert ctl_to_b, "sanity: controller should hold tool_b (else the negative is vacuous)"
print("PASS: [B] subagent has NO capability to the withheld tool_b provider; controller does")
PY

# ── C: transitive teardown ───────────────────────────────────────────
SPAWNER_CAP=$(api "http://localhost:$PORT/api/capabilities" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(next(c['id'] for c in a if c['subject_id']=='$CTL_ID' and c.get('logical')=='spawner'))")
[ -n "$SPAWNER_CAP" ] || { echo "FAIL: couldn't find controller's spawner cap"; exit 1; }
api -X POST "http://localhost:$PORT/api/capabilities/$SPAWNER_CAP/sever" > /dev/null
echo "severed controller's spawner cap ($SPAWNER_CAP)"

DELEG2=$(api -X POST -H 'content-type: application/json' \
  --data '{"prompt":"again"}' \
  "http://localhost:$PORT/app/$CTL_ID/api/delegate")
echo "post-sever delegate: $DELEG2"
echo "$DELEG2" | grep -qi 'revoke' \
  || { echo "FAIL: spawn after sever did not fail closed"; exit 1; }
echo "PASS: [C] severing the spawner cap collapses the subtree (delegate fails closed)"

# Upstream providers untouched.
ST=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['id']}={i['status']}\" for i in a if i['id'] in ('$FAKE_A','$FAKE_B')))")
echo "provider statuses: $ST"
echo "$ST" | grep -q "$FAKE_A=ready" && echo "$ST" | grep -q "$FAKE_B=ready" \
  || { echo "FAIL: an upstream provider was affected by the sever"; exit 1; }
echo "PASS: [C] upstream tool_a/tool_b providers unaffected (blast radius bounded)"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — attenuated-subagent: spawn-scope attenuation, subset delegation, transitive teardown."
