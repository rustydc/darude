#!/usr/bin/env bash
# CapsScript e2e — the script grain end to end (docs/capscript.md).
#
# Two capscript grains: "Lib" authors and deploys functions; "App"
# consumes them. llm-fake supplies a network-free platform cap for the
# stash leg.
#
# Asserts:
#   - stash-as-namespace: a cap powerbox-offered into a script grain
#     appears in its stash with introspected methods, and a head run
#     calls it by its label (llm.chat through the membrane). The offer
#     targets the RUNTIME-DECLARED "tools" slot (ABI v2 declareSlot);
#     an undeclared slot pick errors hard
#   - deploy: head's top-level functions freeze into a version and
#     synthesize a served interface (script.<key>.v1) with docstrings
#     riding the schema
#   - offer provenance: a pin of an interface no grain registered
#     fails with the precise "has not registered" error, while the
#     freshly deployed interface pins IMMEDIATELY — deploy calls
#     Self.announce, so no wake/re-handshake dance exists
#   - cross-grain calls: the consumer's script awaits the deployed
#     functions as `lib.<fn>(...)` and gets TYPED results back
#   - the calls audit as per-ordinal rows on the synthesized interface
#   - live redeploy: a second deploy (deleting one function) takes
#     effect WITHOUT any restart or re-offer — the deleted function's
#     placeholder ordinal answers unimplemented, the surviving one
#     serves the new body — stable interface id + append-only ordinals
#     are what make that safe

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-capscript-data}
PORT=${DARUDE_PORT:-7803}
LOG=${LOG:-/tmp/darude-rs-capscript.log}
COOKIES=/tmp/darude-rs-capscript.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

for app in capscript llm-fake; do
  [ -f "platformd-rs/crates/apps/$app/img.tar" ] \
    || { echo "FAIL: missing $app/img.tar — run scripts/pack-first-party.sh"; exit 1; }
done
e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- launch: two capscript grains + the fake llm --------------------
LIB_ID=$(launch_app "$COOKIES" "$PORT" capscript "Lib") || { echo "FAIL: launch Lib"; exit 1; }
APP_ID=$(launch_app "$COOKIES" "$PORT" capscript "App") || { echo "FAIL: launch App"; exit 1; }
FAKE_ID=$(launch_app "$COOKIES" "$PORT" llm-fake "Fake") || { echo "FAIL: launch fake"; exit 1; }
e2e_wait_ready 3
echo "PASS: two capscript grains + llm-fake up under $DARUDE_DEFAULT_ISOLATION"

lib() { api "http://localhost:$PORT/app/$LIB_ID/api/$1" "${@:2}"; }
app() { api "http://localhost:$PORT/app/$APP_ID/api/$1" "${@:2}"; }

# --- stash-as-namespace: offer the fake llm into Lib, run head ------
# Target the RUNTIME-DECLARED "tools" slot (ABI v2 declareSlot: an
# untyped many: slot capscript claims at registration). The offer
# validates against the claim — a running Lib also gets the
# best-effort slotBound push — and the grant still lands in the
# stash view scripts read (logical=tools is not a manifest slot).
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$LIB_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"llm\",\"slot\":\"tools\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null || { echo "FAIL: offer llm into Lib's tools slot"; exit 1; }

# A slot nobody declared is a hard error, not a silent tool-channel
# fallback — the powerbox re-asks the user on this text.
ERR=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$LIB_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"x\",\"slot\":\"gadgets\"}" \
  "http://localhost:$PORT/api/powerbox/offer")
echo "$ERR" | grep -q "no requires slot" \
  || { echo "FAIL: undeclared slot pick should error hard: $ERR"; exit 1; }
echo "PASS: tools slot claim routes the offer; an undeclared slot errors hard"
sleep 1
STASH=$(lib stash)
echo "$STASH" | python3 -c "
import json,sys
e = json.load(sys.stdin)['entries']
assert any(x['label']=='llm' and x['interface']=='llm.chat.v1' for x in e), e
assert any(m['name']=='chat' for x in e for m in x['methods']), 'methods introspected'
" || { echo "FAIL: llm not in Lib's stash with methods"; exit 1; }

lib "file?name=main.py" -X PUT --data-binary 'r = await llm.chat(messages=[{"role": "user", "parts": [{"text": "ping"}]}])
r["text"]
' >/dev/null
RUN=$(lib run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert 'fake-echo: ping' in d['result'], d['result']
assert d['globals'] == ['llm'], d['globals']
" || { echo "FAIL: head run against the stash: $RUN"; exit 1; }
echo "PASS: stash-as-namespace — head run calls the offered cap by label"

# --- deploy two functions -------------------------------------------
lib "file?name=main.py" -X PUT --data-binary 'def double(n: int) -> int:
    """Twice the input."""
    return n * 2

def shout(text: str) -> str:
    """Uppercase with enthusiasm."""
    return text.upper() + "!!!"

def make_echo(prefix: str) -> callable:
    llm2 = llm
    async def echo(text: str) -> str:
        """Echo through the captured llm with a frozen prefix."""
        r = await llm2.chat(messages=[{"role": "user", "parts": [{"text": prefix + text}]}])
        return r["text"]
    return capability(echo)
' >/dev/null
DEPLOY=$(lib deploy -X POST)
IFACE=$(echo "$DEPLOY" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['version'] == 1 and d['firstDeploy'], d
assert d['functions'] == ['double', 'shout', 'make_echo'], d
assert d['ifaceName'].startswith('script.') and d['ifaceName'].endswith('.v1'), d
print(d['ifaceName'])
") || { echo "FAIL: deploy: $DEPLOY"; exit 1; }
echo "PASS: deployed v1 as $IFACE"

# --- provenance: an UNREGISTERED pin fails precisely ----------------
# (plain curl, not api(): -f would eat the error body we assert on)
ERR=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$APP_ID\",\"source\":\"$LIB_ID\",\"label\":\"bogus\",\"interface\":\"script.zzzzzzzz.v1\"}" \
  "http://localhost:$PORT/api/powerbox/offer")
echo "$ERR" | grep -q "has not announced serving it" \
  || { echo "FAIL: unclaimed pin should fail with the provenance error: $ERR"; exit 1; }
echo "PASS: an unclaimed pin fails with the provenance error"

# --- the DEPLOYED interface pins immediately (Self.announce) --------
echo "$DEPLOY" | python3 -c "
import json,sys
assert json.load(sys.stdin)['announced'], 'deploy should announce'
" || { echo "FAIL: deploy did not announce"; exit 1; }
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$APP_ID\",\"source\":\"$LIB_ID\",\"label\":\"lib\",\"interface\":\"$IFACE\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: pin right after deploy (announce path)"; exit 1; }
sleep 1
app stash | python3 -c "
import json,sys
e = json.load(sys.stdin)['entries']
lib = next(x for x in e if x['label']=='lib')
assert lib['interface'] == '$IFACE', lib['interface']
d = next(m for m in lib['methods'] if m['name']=='double')
assert d['doc'] == 'Twice the input.', d
assert [(p['name'], p['ty']) for p in d['params']] == [('n', 'int')], d['params']
" || { echo "FAIL: consumer stash missing lib methods/docstrings"; exit 1; }
echo "PASS: pin landed immediately after deploy; docstrings ride the synthesized schema"

# --- cross-grain calls with typed results ---------------------------
app "file?name=main.py" -X PUT --data-binary 'd = await lib.double(n=21)
s = await lib.shout(text="ok")
str(d["result"]) + "/" + s["result"]
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert d['result'] == '42/OK!!!', d['result']
" || { echo "FAIL: cross-grain call: $RUN"; exit 1; }
echo "PASS: cross-grain calls return typed results (42/OK!!!)"

# --- the calls audit on the synthesized interface -------------------
# (double/shout sit at ordinals 1/2: the reserved getFunction vend
# holds ordinal 0 on every synthesized interface.)
AUDIT=$(api "http://localhost:$PORT/api/audit")
echo "$AUDIT" | python3 -c "
import json,sys
rows = [e for e in json.load(sys.stdin) if e.get('interface') == '$IFACE']
ops = {e.get('operation') for e in rows}
assert any('#1' in o for o in ops) and any('#2' in o for o in ops), ops
" || { echo "FAIL: no per-ordinal audit rows on $IFACE"; exit 1; }
echo "PASS: per-ordinal audit rows on the synthesized interface"

# --- scripted delegation bite one: getFunction sub-caps -------------
# The vend crosses the membrane as a result cap (child caretaker), the
# driver reifies the OpaqueCap triple into a callable, and an unknown
# name answers found=false → None.
app "file?name=main.py" -X PUT --data-binary 'f = await lib.getFunction(name="double")
missing = await lib.getFunction(name="nope")
d = await f.double(n=8)
str(d["result"]) + "/" + str(missing is None)
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert d['result'] == '16/True', d['result']
" || { echo "FAIL: getFunction sub-cap leg: $RUN"; exit 1; }
echo "PASS: getFunction vends a live single-function cap across grains (16/True)"

# --- bite two: a factory vends a CLOSURE across the membrane --------
# make_echo captures a data value (prefix) and a REBOUND CAP
# (llm2 = llm — a frame-tier capture, frozen at mint) and returns the
# closure bare via capability(). The consumer awaits the factory, gets
# a callable lens, and drives it: the closure body runs in Lib against
# the captured cap, proving env materialization + cap re-injection.
app "file?name=main.py" -X PUT --data-binary 'lens = await lib.make_echo(prefix="yo ")
e = await lens.echo(text="ping")
e["result"]
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert d['result'] == 'fake-echo: yo ping', d['result']
" || { echo "FAIL: closure factory leg: $RUN"; exit 1; }
echo "PASS: factory-vended closure serves across grains (fake-echo: yo ping)"

# --- bite three: the closure SURVIVES its grain dying ---------------
# The membrane eagerly probed the closure with Persistent.save at the
# crossing: Lib persisted the description (state/closures/<id>.json,
# captured llm2 saved as a durable token) and the caretaker armed the
# recreate key. Now: the consumer mints a lens, parks on a delayed
# fake call while we STOP Lib outright, then calls the lens again —
# the dead forward triggers restore-retry: wake Lib, restorable.v1
# rebuilds the closure (env from disk, llm2 via Self.restore), and
# the SAME cap answers. Zero consumer-side ceremony.
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$APP_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"llm\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null || { echo "FAIL: offer llm into App"; exit 1; }
sleep 1
app "file?name=main.py" -X PUT --data-binary 'lens = await lib.make_echo(prefix="yo ")
r1 = await lens.echo(text="ping")
_ = await llm.chat(messages=[{"role": "user", "parts": [{"text": "delay:6000 hold"}]}])
r2 = await lens.echo(text="back")
r1["result"] + "|" + r2["result"]
' >/dev/null
RUN_OUT=/tmp/darude-rs-capscript-hib-run.json
(curl -s -b "$COOKIES" -X POST "http://localhost:$PORT/app/$APP_ID/api/run" > "$RUN_OUT") &
RUN_PID=$!
sleep 3   # run is parked on the delayed fake call; lens already minted + eagerly saved
api -X POST "http://localhost:$PORT/api/instances/$LIB_ID/stop" >/dev/null \
  || { echo "FAIL: stop Lib"; exit 1; }
wait "$RUN_PID"
python3 -c "
import json,sys
d = json.load(open('$RUN_OUT'))
assert d['ok'], d
assert d['result'] == 'fake-echo: yo ping|fake-echo: yo back', d['result']
" || { echo "FAIL: closure should survive Lib's death: $(cat "$RUN_OUT")"; exit 1; }
echo "PASS: closure survived its grain dying — restore-retry rebuilt it on a fresh wake"

# --- the membrane Cap surface, from a script (ABI v2 bite two) ------
# Every membraned cap answers cap.v1 without any schema declaring it:
# describe() self-describes from the grant row + claims registry, and
# attenuate() mints a tagged child that still forwards. The driver's
# universal methods make both one-liners in a script.
app "file?name=main.py" -X PUT --data-binary 'd = await llm.describe()
llm2 = await llm.attenuate(tag="scripted")
r = await llm2.chat(messages=[{"role": "user", "parts": [{"text": "attn"}]}])
d["desc"]["interface"] + "|" + d["desc"]["label"] + "|" + r["text"]
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert d['result'] == 'llm.chat.v1|llm|fake-echo: attn', d['result']
" || { echo "FAIL: cap.v1 from a script: $RUN"; exit 1; }
echo "PASS: cap.v1 from a script — describe + attenuate(tag) through the membrane"

# --- live redeploy: delete double, keep shout — no restart ----------
lib "file?name=main.py" -X PUT --data-binary 'def shout(text: str) -> str:
    """Louder now."""
    return text.upper() + "?!"
' >/dev/null
DEPLOY2=$(lib deploy -X POST)
echo "$DEPLOY2" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['version'] == 2 and not d['firstDeploy'], d
assert any('\`double\`' in w for w in d['warnings']), d['warnings']
" || { echo "FAIL: v2 deploy: $DEPLOY2"; exit 1; }
# The consumer keeps its existing grant: double now errors — either
# client-side ("field not found": announce re-registered the evolved
# schema, whose placeholder has empty params) or server-side (the
# placeholder message, when the marshal happens to succeed). shout
# serves the NEW body — no re-offer, no restart.
app "file?name=main.py" -X PUT --data-binary 'd = await lib.double(n=21)
s = await lib.shout(text="ok")
str(d["result"]) + "/" + s["result"]
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert not d['ok'], d
msg = d['error'] + d['result']
assert 'placeholder' in msg or 'field not found' in msg, d
assert 'double' in msg, d
" || { echo "FAIL: deleted function should error: $RUN"; exit 1; }
app "file?name=main.py" -X PUT --data-binary 's = await lib.shout(text="still here")
s["result"]
' >/dev/null
RUN=$(app run -X POST)
echo "$RUN" | python3 -c "
import json,sys
d = json.load(sys.stdin)
assert d['ok'], d
assert d['result'] == 'STILL HERE?!', d['result']
" || { echo "FAIL: surviving function should serve the v2 body: $RUN"; exit 1; }
echo "PASS: live redeploy — placeholder errors, surviving function serves v2, zero rewires"

echo "OK: e2e-capscript-rs complete"
