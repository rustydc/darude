#!/usr/bin/env bash
# Rust-platformd MVP e2e — counterpart to scripts/e2e-mvp.sh.
#
# Same assertions as the TS script:
#   - all three instances reach 'ready'
#   - basic-chat reverse-proxies to a working chain
#   - a chat message round-trips and returns "fake-agent: Alice: hello"
#   - >= 2 audit hops recorded (chat-caretaker + enforcer-caretaker)
#   - severing the chat's llm cap blocks subsequent chat calls
#   - enforcer + provider stay 'ready' after the sever
#
# Unlike the TS script, this one performs /setup first to mint an
# admin + session cookie — the API endpoints in the Rust port are all
# auth-gated, matching the TS server.ts policy (only /healthz is open).

set -euo pipefail
cd "$(dirname "$0")/.."


# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under runsc or crun. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-e2e-data}
PORT=${DARUDE_PORT:-7797}
LOG=${LOG:-/tmp/darude-rs-e2e.log}
COOKIES=/tmp/darude-rs-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

# Host-run grain binaries from pre-image runs also need reaping.
E2E_KILL_EXTRA="llm-openai-provider llm-enforcer basic-chat"
e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# Users land empty. Admin launches the chain explicitly:
#   llm-fake → enforcer → basic-chat. The two-hop caretaker chain
#   (chat-caretaker → enforcer-caretaker → fake) is what the audit
#   assertion below verifies. llm-fake is a tiny Rust grain that
#   advertises llm.chat.v1 and returns "fake-echo: ..." responses
#   without any network — the no-key, no-egress stand-in for the real
#   llm-openai-provider.
LLM_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
ENF_ID=$(launch_enforcer "$COOKIES" "$PORT" "$LLM_ID")
[ -n "$ENF_ID" ] || { echo "FAIL: couldn't launch enforcer"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$ENF_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched provider + enforcer + chat ($CHAT_ID)"

# Wait for all 3 instances ready.
e2e_wait_ready 3
echo "PASS: all three instances ready"

# --- the shell's principal view (docs/grain-abi-v2.md "Principal"):
# the SAME projections that answer an embodied grain's Principal serve
# the logged-in user — whoami says user, held() shows the owner caps,
# granted() shows the launch wiring chained under the user's access
# (the chat instance holds its llm binding out of alice's authority).
PRINC=$(api "http://localhost:$PORT/api/principal")
echo "$PRINC" | python3 -c "
import json,sys
p = json.load(sys.stdin)
assert p['whoami']['kind'] == 'user', p['whoami']
assert p['whoami']['name'], p['whoami']
held = p['held']
assert len(held) >= 3, f'owner caps expected in held: {held}'
granted = p['granted']
assert any(g['subject'] == '$CHAT_ID' and g['slot'] == 'llm' for g in granted), \
    f'chat llm binding should be a granted edge: {granted}'
" || { echo "FAIL: /api/principal view: $PRINC"; exit 1; }
echo "PASS: user principal view — whoami/held/granted from the shared projections"

# Send a message through the chain.
REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
# --- the minimal persona (docs/grain-abi-v2.md "Agents under v2"):
# the owner sets the persona through the shell (never the grain UI);
# the agent writes its own pinned notes THROUGH ITS TOOL — the
# tool-driven memory write landing on the principal row.
api -X PUT -H 'content-type: application/json' \
  --data '{"persona":"You are a pirate. Address the crew accordingly."}' \
  "http://localhost:$PORT/api/instances/$CHAT_ID/profile" >/dev/null \
  || { echo "FAIL: PUT persona"; exit 1; }
PROF=$(api "http://localhost:$PORT/api/instances/$CHAT_ID/profile")
echo "$PROF" | python3 -c "
import json,sys
p = json.load(sys.stdin)
assert p['persona'].startswith('You are a pirate'), p
assert p['notes'] == '', p
" || { echo "FAIL: persona round-trip: $PROF"; exit 1; }
# The directive rides on its own line: the chat prefixes the sender's
# name onto the first line ("Alice: …"), and the fake's parser wants
# a line that STARTS with !tool.
NOTES_REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"\n!tool notes_write {\"notes\":\"Humor setting: 75%\"}"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "$NOTES_REPLY" | grep -q "fake-tools" \
  || { echo "FAIL: notes tool turn: $NOTES_REPLY"; exit 1; }
PROF=$(api "http://localhost:$PORT/api/instances/$CHAT_ID/profile")
echo "$PROF" | python3 -c "
import json,sys
p = json.load(sys.stdin)
assert p['notes'] == 'Humor setting: 75%', p
assert p['persona'].startswith('You are a pirate'), p
" || { echo "FAIL: notes did not land on the principal row: $PROF"; exit 1; }
echo "PASS: persona owner-set via shell; agent wrote its notes through the tool"

# basic-chat is multi-user: each user turn is prefixed with the sender's
# display name (here "Alice") so the model — and the fake echo — see it.
echo "chat reply: $REPLY"
# The reply rides the agent() path — basic-chat always has at least
# the platform notify tool stashed — and llm-fake's no-directive agent
# turn echoes the (author-prefixed) user message.
echo "$REPLY" | grep -q 'fake-agent: Alice: hello' \
  || { echo "FAIL: chat reply unexpected"; exit 1; }
# Reply provenance: the provider-reported model rides AgentResponse
# up through the enforcer relay into the reply JSON.
echo "$REPLY" | grep -q '"model":"gpt-4o-mini-fake"' \
  || { echo "FAIL: reported model missing from reply"; exit 1; }
echo "PASS: chat → enforcer → provider chain delivered a reply"

# Audit: at least 2 ok 'chat' rows (chat-caretaker + enforcer-caretaker).
# The Rust generic caretaker records each forwarded call as
# "<interface>#<method_id>" (here llm.chat.v1#0), not the TS port's
# "complete" — count the ok chat hops in that shape.
HOPS=$(api "http://localhost:$PORT/api/audit?limit=10" \
  | python3 -c "import json,sys;a=json.load(sys.stdin);print(sum(1 for e in a if e['operation'].startswith('llm.chat.v1') and e['status']=='ok'))")
[ "$HOPS" -ge "2" ] \
  || { echo "FAIL: expected >=2 ok llm.chat.v1 audits, got $HOPS"; exit 1; }
echo "PASS: $HOPS audit rows for the two-hop chain"

# Sever chat's llm caretaker.
CHAT_CAP=$(api "http://localhost:$PORT/api/capabilities" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([c['id'] for c in a if c['subject_id']=='$CHAT_ID' and c['logical']=='llm'][0])")
api -X POST "http://localhost:$PORT/api/capabilities/$CHAT_CAP/sever" > /dev/null
echo "severed chat's llm caretaker"

# Subsequent call must fail closed. Pull-first, the sever lands as a
# clean UNBIND (the watch/re-handshake re-pull sees the slot empty and
# drops the binding — "llm not bound"); a raw revoke error is the
# stale-hook fallback if the re-pull hasn't landed yet. Either way the
# turn must not succeed.
REPLY2=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"after"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "post-sever reply: $REPLY2"
echo "$REPLY2" | grep -qiE 'revoke|not bound' \
  || { echo "FAIL: expected a revoked/unbound error in reply"; exit 1; }
echo "PASS: severed cap fails closed (unbound or revoked)"

# Enforcer + provider unaffected.
STATUS=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
echo "post-sever statuses: $STATUS"
echo "$STATUS" | grep -q 'llm-enforcer=ready' \
  || { echo "FAIL: enforcer not still ready"; exit 1; }
echo "$STATUS" | grep -q 'llm-fake=ready' \
  || { echo "FAIL: llm-fake not still ready"; exit 1; }
echo "PASS: enforcer and llm-fake unaffected by chat's sever"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — Rust platformd passes the MVP success criterion."
