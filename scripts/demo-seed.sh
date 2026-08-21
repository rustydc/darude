#!/usr/bin/env bash
# Demo seed: "The Family Agent" (docs/demo-video.md).
#
# Builds the family demo world ON TOP of a running dev-setup.sh
# platform:
#
#   1. family users: a partner + a kid (the admin from dev-setup is
#      the parent; the agent chat is already bound to @tars)
#   2. Mealie ("Family Recipes"): launched as the parent, seeded with
#      a grocery list + a small recipe box (chicken parm included)
#   3. PhotoPrism ("Family Photos"): launched as the parent, seeded
#      with a lake-weekend photo set (yours via DEMO_PHOTOS_DIR, or
#      generated placeholders), indexed
#   4. powerbox offers: mealie.v1 + photoprism.v1 into the parent's
#      agent chat — TARS gets its hands
#   5. shares: Mealie -> partner (write) + kid (READ ONLY);
#      PhotoPrism -> partner (write)
#   6. the kid's own agent cluster ("CASE"), with:
#        - a hard token budget in its own enforcer (init.dat)
#        - the kid's READ-ONLY mealie.v1 offered into it (attenuated
#          rights chained under the kid's read share)
#   7. an anonymous share LINK on Family Photos — the "send it to
#      Grandma" URL
#
# Usage:
#   scripts/dev-setup.sh -y          # first — boots platformd + TARS
#   scripts/demo-seed.sh             # then this
#
# Env (all optional):
#   PARTNER_HANDLE/PARTNER_PASSWORD/PARTNER_DISPLAY   (sam / Sam)
#   KID_HANDLE/KID_PASSWORD/KID_DISPLAY               (robin / Robin)
#   KID_BUDGET_TOKENS       hard ceiling for CASE's enforcer (25000)
#   DEMO_PHOTOS_DIR         a dir of your own .jpg/.png to seed instead
#                           of generated placeholders
#   OPENAI_API_KEY          if set (or in .env), also seeded into the
#                           kid's provider grain so CASE answers live
#   DARUDE_PORT / DARUDE_BIND_HOST / DARUDE_DATA_DIR  as in dev-setup
#
# Skips (with instructions) any app whose build artifact is missing:
# Mealie needs apps/mealie/build.sh (img.tar), PhotoPrism needs
# apps/photoprism/fetch.sh (~400 MB upstream package). Everything else
# still seeds.
#
# Designed to run ONCE on a fresh dev-setup. Re-running warns and
# skips what already exists where it can, but the clean path is:
# dev-setup.sh -y && demo-seed.sh.
#
# Rebuilt an app image (img.tar / a first-party archive)? The catalog
# pins archives at install, so a stale data dir keeps serving old
# images — re-run dev-setup.sh -y (fresh wipe) before this script.

set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd)"

if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
fi

DATA_DIR=${DARUDE_DATA_DIR:-$ROOT/data}
PORT=${DARUDE_PORT:-7777}
# The shell host, NOT the bind host: grain subdomains hand the session
# off via <slug>.localhost, and curl cookie jars are host-scoped — a
# jar minted against 127.0.0.1 never reaches the handoff. So this
# script always talks to the public shell host and mints its own
# session (dev-setup's jar is 127.0.0.1-scoped and can't be reused).
SHELL_HOST=${DARUDE_SHELL_HOST:-localhost:$PORT}
BASE="http://$SHELL_HOST"
COOKIES=$ROOT/.demo-seed.parent.cookies

ADMIN_HANDLE=${ADMIN_HANDLE:-dev}
ADMIN_PASSWORD=${ADMIN_PASSWORD:-dev-password-1234}

PARTNER_HANDLE=${PARTNER_HANDLE:-sam}
PARTNER_PASSWORD=${PARTNER_PASSWORD:-partner-password-1234}
PARTNER_DISPLAY=${PARTNER_DISPLAY:-Sam}
KID_HANDLE=${KID_HANDLE:-robin}
KID_PASSWORD=${KID_PASSWORD:-kid-password-1234}
KID_DISPLAY=${KID_DISPLAY:-Robin}
KID_BUDGET_TOKENS=${KID_BUDGET_TOKENS:-25000}
DEMO_PHOTOS_DIR=${DEMO_PHOTOS_DIR:-}

PARTNER_COOKIES=$ROOT/.demo-seed.$PARTNER_HANDLE.cookies
KID_COOKIES=$ROOT/.demo-seed.$KID_HANDLE.cookies

# --- helpers (dev-setup idioms) --------------------------------------
api()  { curl -sf -b "$COOKIES" "$@"; }              # parent (admin)
kapi() { curl -sf -b "$KID_COOKIES" "$@"; }          # kid
jq_py() { python3 -c "import sys,json;$1"; }
die() { echo "demo-seed: FAIL: $*" >&2; exit 1; }
note() { echo "demo-seed: $*"; }

pkg_for() {
  api "$BASE/api/apps" | jq_py "
a=json.load(sys.stdin)
m=[p['id'] for p in a if p.get('app_id')=='$1']
print(m[0] if m else '')"
}

inst_status() { # cookie_jar instance_id
  curl -sf -b "$1" "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['status'] for i in a if i['id']=='$2']
print(m[0] if m else 'gone')"
}

wait_ready() { # cookie_jar instance_id timeout_s label
  local jar="$1" id="$2" timeout="${3:-60}" label="$4" i st stuck=0
  for ((i=0; i<timeout; i++)); do
    st=$(inst_status "$jar" "$id")
    [ "$st" = ready ] && return 0
    # A reused instance may have been stopped/hibernated — kick it.
    if [ "$st" = stopped ] || [ "$st" = hibernated ]; then
      curl -sf -b "$jar" -X POST "$BASE/api/instances/$id/restart" >/dev/null 2>&1 || true
      stuck=0
    elif [ "$st" = starting ]; then
      # A grain that missed its supervisor readiness gate wedges at
      # `starting` even if it finishes booting later. Give it half the
      # budget, then stop+restart for a fresh gate.
      stuck=$((stuck+1))
      if [ "$stuck" -eq $((timeout/2)) ]; then
        curl -sf -b "$jar" -X POST "$BASE/api/instances/$id/stop" >/dev/null 2>&1 || true
      fi
    fi
    sleep 1
  done
  echo "demo-seed: WARN: $label ($id) not ready after ${timeout}s (status: $st)" >&2
  return 1
}

# Grain HTTP rides the /app/<id>/ path proxy: it authenticates with
# the shell session cookie alone. (The subdomain route needs the
# /_handoff cookie dance, and curl drops the handoff's `Secure` cookie
# on http://*.localhost — browsers accept it, scripts shouldn't try.)
grain_base() { echo "$BASE/app/$1/"; }

# Instance id by display name, as seen by the given user (re-run
# reuse: the seed names every instance it launches, so a rerun finds
# them by the same names).
instance_named() { # cookie_jar name
  curl -sf -b "$1" "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('name')=='$2']
print(m[0] if m else '')"
}

# First instance of an app the user can see (re-run reuse).
instance_of_app() { # cookie_jar app_id
  curl -sf -b "$1" "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('app_id')=='$2']
print(m[0] if m else '')"
}

write_state_file() { # instance_id filename value
  local dir="$DATA_DIR/instances/$1/state"
  mkdir -p "$dir"
  printf '%s' "$3" > "$dir/$2"
}

reload_grain() { # cookie_jar instance_id label
  local jar="$1" id="$2" label="$3"
  curl -sf -b "$jar" -X POST "$BASE/api/instances/$id/stop" >/dev/null || true
  local i
  for ((i=0; i<15; i++)); do
    [ "$(inst_status "$jar" "$id")" = stopped ] && break
    sleep 1
  done
  curl -sf -b "$jar" -X POST "$BASE/api/instances/$id/restart" >/dev/null || true
  if wait_ready "$jar" "$id" 60 "$label"; then
    note "  reloaded $label"
  fi
}

# POST JSON through a grain route (mealie-sso / photoprism public mode
# authenticate server-side; the shell cookie is the only client auth).
grain_json() { # cookie_jar method url json_body
  curl -sf -b "$1" -X "$2" -H 'content-type: application/json' \
    --data "$4" "$3"
}

share() { # instance_id handle perms_json label
  api -X POST -H 'content-type: application/json' \
    --data "{\"handle\":\"$2\",\"permissions\":$3}" \
    "$BASE/api/instances/$1/share" >/dev/null \
    && note "shared $4 -> @$2 ($3)" \
    || note "WARN: share $4 -> @$2 failed"
}

# --- preflight --------------------------------------------------------
curl -sf "$BASE/healthz" >/dev/null 2>&1 \
  || die "platformd is not up at $BASE — run scripts/dev-setup.sh -y first"
rm -f "$COOKIES"
curl -sf -c "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "$(jq_py "print(json.dumps({'handle':'$ADMIN_HANDLE','password':'$ADMIN_PASSWORD'}))" </dev/null)" \
  "$BASE/login" >/dev/null \
  || die "parent login as @$ADMIN_HANDLE failed — pass ADMIN_HANDLE/ADMIN_PASSWORD matching dev-setup"
api "$BASE/api/instances" >/dev/null 2>&1 \
  || die "admin session invalid after login"

# dev-setup renames the parent's agent chat to TARS; prefer it by name
# (an admin's instance list can include other users' chats too).
CHAT_ID=$(api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
tars=[i['id'] for i in a if i.get('name')=='TARS']
any_chat=[i['id'] for i in a if i.get('app_id')=='basic-chat']
print(tars[0] if tars else (any_chat[0] if any_chat else ''))")
[ -n "$CHAT_ID" ] || die "no agent chat instance — dev-setup.sh should have launched the agent cluster"
note "parent's agent chat (TARS): $CHAT_ID"

# --- 0. host-kernel tier for the demo packages ------------------------
# The demo grains are first-party / upstream-trusted, and the
# host-kernel tier (crun)
# is noticeably snappier on camera than gVisor — PhotoPrism's ML
# indexing especially. This is the platform's own admin flow: opt each
# package's CONTENT DIGEST into the privileged tier
# (docs/isolation-tiers.md); everything not named here stays on the
# gVisor fail-safe default, and a rebuilt package falls off the grant
# until re-approved. Set DEMO_HOST_TIER=0 to keep it all on gVisor.
#
# The tier resolves at launch, so this runs before anything else
# launches, then PROVES the tier by bouncing the (already-running)
# agent cluster. Some hosts can't run crun at all — hybrid-cgroup
# machines, the reason dev-setup defaults to gVisor — and there the
# restarted grains crash-loop; if the chat doesn't come back, every
# grant is revoked and the cluster is bounced back onto gVisor, so a
# failed opt-in degrades to the safe default instead of a dead demo.
restart_parent_agent_cluster() {
  local owner ids id i
  owner=$(api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
print([i['owner_id'] for i in a if i['id']=='$CHAT_ID'][0])")
  # The cluster is individually launched single-grain packages
  # (dev-setup's recipe): everything agent-shaped the owner runs.
  ids=$(api "$BASE/api/instances" | jq_py "
CLUSTER={'llm-openai-provider','llm-anthropic-provider','llm-openrouter-provider',
         'llm-router','basic-chat','web-search','web-fetch','code-exec'}
a=json.load(sys.stdin)
print(' '.join(i['id'] for i in a if i.get('app_id') in CLUSTER and i.get('owner_id')=='$owner'))")
  for id in $ids; do
    api -X POST "$BASE/api/instances/$id/stop" >/dev/null 2>&1 || true
  done
  # Stops are async — a wait_ready that polls too early sees the OLD
  # instance's stale 'ready' and "verifies" a tier that never booted.
  # Hold until the chat is actually down before relaunching.
  for ((i=0; i<20; i++)); do
    [ "$(inst_status "$COOKIES" "$CHAT_ID")" != ready ] && break
    sleep 1
  done
  for id in $ids; do
    api -X POST "$BASE/api/instances/$id/restart" >/dev/null 2>&1 || true
  done
}

GRANTED_DIGESTS=""
if [ "${DEMO_HOST_TIER:-1}" = 1 ]; then
  ISOLATION=$(api "$BASE/api/admin/isolation")
  for app_id in llm-openai-provider llm-anthropic-provider llm-openrouter-provider llm-router \
                web-search web-fetch code-exec \
                mealie photoprism basic-chat memos grist miniflux; do
    PKG=$(pkg_for "$app_id")
    [ -n "$PKG" ] || continue
    read -r DIGEST TIER <<EOF
$(echo "$ISOLATION" | jq_py "
d=json.load(sys.stdin)
m=[p for p in d['packages'] if p['packageId']=='$PKG']
print((m[0].get('contentDigest') or '')+' '+(m[0].get('grantedTier') or '-') if m else ' -')")
EOF
    if [ -z "$DIGEST" ]; then
      note "host tier: $app_id has no content digest — skipped"
    elif [ "$TIER" != "-" ]; then
      note "host tier: $app_id already granted ($TIER)"
      GRANTED_DIGESTS="$GRANTED_DIGESTS $DIGEST"
    elif api -X POST -H 'content-type: application/json' \
        --data "{\"contentDigest\":\"$DIGEST\",\"tier\":\"host-kernel\",\"reason\":\"demo-seed: first-party demo grain\"}" \
        "$BASE/api/admin/isolation/grant" >/dev/null; then
      note "host tier: granted to $app_id (${DIGEST:0:16}…)"
      GRANTED_DIGESTS="$GRANTED_DIGESTS $DIGEST"
    else
      note "WARN: host-tier grant for $app_id failed"
    fi
  done

  # A status flap is not proof: a flaky crun can reach 'ready' once and
  # die on the next relaunch. Proof = ready AND answering HTTP AND still
  # ready a beat later.
  chat_proven() {
    wait_ready "$COOKIES" "$CHAT_ID" 60 "agent chat (tier proof)" || return 1
    api "$BASE/app/$CHAT_ID/api/tools" >/dev/null 2>&1 || return 1
    sleep 5
    [ "$(inst_status "$COOKIES" "$CHAT_ID")" = ready ]
  }

  if [ -n "$GRANTED_DIGESTS" ]; then
    note "host tier: bouncing the agent cluster to prove the tier…"
    restart_parent_agent_cluster
    if chat_proven; then
      note "host tier: verified — demo grains run under crun"
    else
      note "host tier: crun can't run on this host (hybrid cgroups?) — reverting to gVisor"
      for d in $GRANTED_DIGESTS; do
        api -X POST -H 'content-type: application/json' \
          --data "{\"contentDigest\":\"$d\"}" \
          "$BASE/api/admin/isolation/revoke" >/dev/null || true
      done
      GRANTED_DIGESTS=""
      restart_parent_agent_cluster
      wait_ready "$COOKIES" "$CHAT_ID" 120 "agent chat (gVisor fallback)" \
        || die "agent cluster did not recover on gVisor"
      note "host tier: reverted — everything stays on the gVisor default"
    fi
  fi
elif [ "${DEMO_HOST_TIER:-1}" = 0 ]; then
  # Explicit opt-out: also clear any grants a previous run left behind,
  # so DEMO_HOST_TIER=0 reliably means "everything on gVisor".
  for d in $(api "$BASE/api/admin/isolation" | jq_py "
d=json.load(sys.stdin)
print(' '.join(p['contentDigest'] for p in d['packages'] if p.get('grantedTier') and p.get('contentDigest')))"); do
    api -X POST -H 'content-type: application/json' \
      --data "{\"contentDigest\":\"$d\"}" \
      "$BASE/api/admin/isolation/revoke" >/dev/null \
      && note "host tier: revoked stale grant ${d:0:16}…" || true
  done
fi

# --- 1. family users --------------------------------------------------
make_user() { # handle display password
  if api -X POST -H 'content-type: application/json' \
      --data "$(jq_py "print(json.dumps({'handle':'$1','displayName':'$2','password':'$3'}))" </dev/null)" \
      "$BASE/api/users" >/dev/null 2>&1; then
    note "created user @$1 ($2)"
  else
    note "user @$1 exists (or creation failed) — continuing"
  fi
}
login_user() { # handle password cookie_jar
  rm -f "$3"
  curl -sf -c "$3" -X POST -H 'content-type: application/json' \
    --data "$(jq_py "print(json.dumps({'handle':'$1','password':'$2'}))" </dev/null)" \
    "$BASE/login" >/dev/null || die "login @$1"
}

make_user "$PARTNER_HANDLE" "$PARTNER_DISPLAY" "$PARTNER_PASSWORD"
make_user "$KID_HANDLE" "$KID_DISPLAY" "$KID_PASSWORD"
login_user "$PARTNER_HANDLE" "$PARTNER_PASSWORD" "$PARTNER_COOKIES"
login_user "$KID_HANDLE" "$KID_PASSWORD" "$KID_COOKIES"
note "family logged in: @$PARTNER_HANDLE, @$KID_HANDLE"

# --- 2. Mealie: Family Recipes ---------------------------------------
MEALIE_ID=""
MEALIE_PKG=$(pkg_for mealie)
if [ -z "$MEALIE_PKG" ]; then
  note "SKIP Mealie: not in the catalog"
elif [ ! -f "$ROOT/apps/mealie/img.tar" ] && [ ! -f "$DATA_DIR/packages/$MEALIE_PKG/img.tar" ] \
     && ! find "$ROOT/apps/mealie" "$DATA_DIR" -maxdepth 3 -name 'img.tar' -path '*mealie*' 2>/dev/null | grep -q .; then
  note "SKIP Mealie: image not staged — run apps/mealie/build.sh first"
else
  MEALIE_ID=$(instance_of_app "$COOKIES" mealie)
  if [ -n "$MEALIE_ID" ]; then
    note "reusing existing Mealie instance ($MEALIE_ID)"
  else
    MEALIE_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Family Recipes"}' "$BASE/api/apps/$MEALIE_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch mealie"
    note "launched Family Recipes ($MEALIE_ID) — first boot can take ~2 min"
  fi
  wait_ready "$COOKIES" "$MEALIE_ID" 180 "Family Recipes" || die "mealie not ready"

  MEALIE_URL=$(grain_base "$MEALIE_ID")
  note "seeding Mealie (grocery list + recipe box)…"
  python3 - "$COOKIES" "$MEALIE_URL" <<'PYEOF'
import json, subprocess, sys

jar, base = sys.argv[1], sys.argv[2].rstrip("/")

def req(method, path, body=None):
    cmd = ["curl", "-s", "-b", jar, "-c", jar, "-X", method,
           "-H", "content-type: application/json",
           "-w", "\n%{http_code}", f"{base}{path}"]
    if body is not None:
        cmd[-1:-1] = ["--data", json.dumps(body)]
    out = subprocess.run(cmd, capture_output=True, text=True)
    payload, _, status = out.stdout.rpartition("\n")
    if out.returncode != 0 or not status.startswith("2"):
        raise SystemExit(f"mealie {method} {path} -> {status}: {payload[:300]}")
    return json.loads(payload) if payload.strip() else None

# Grocery list + a believable half-done week. Idempotent: skip what
# a previous run already seeded.
lists = req("GET", "/api/households/shopping/lists")
existing = [l for l in lists.get("items", []) if l.get("name") == "Groceries"]
if existing:
    print("  grocery list already seeded — skipping")
else:
    groceries = req("POST", "/api/households/shopping/lists", {"name": "Groceries"})
    list_id = groceries["id"]
    for note_text, checked in [
        ("milk", False), ("bananas", False), ("coffee beans", True),
        ("paper towels", False), ("greek yogurt", True), ("olive oil", False),
    ]:
        item = req("POST", "/api/households/shopping/items",
                   {"shoppingListId": list_id, "note": note_text,
                    "isFood": False, "quantity": 1})
        if checked:
            entry = item["createdItems"][0] if isinstance(item, dict) and "createdItems" in item else item
            req("PUT", f"/api/households/shopping/items/{entry['id']}",
                {**entry, "checked": True})
    print("  grocery list: Groceries (6 items, 2 checked)")

# The recipe box. Chicken parm is the demo's load-bearing recipe.
page = req("GET", "/api/recipes?perPage=1")
if page.get("total", 0) > 0:
    print("  recipe box already seeded — skipping")
    raise SystemExit(0)
RECIPES = [
    ("Chicken Parmesan", "The Thursday classic — crispy, saucy, extremely requested.",
     ["2 lbs chicken breast", "1 cup flour", "3 eggs", "2 cups breadcrumbs",
      "1 cup grated parmesan", "16 oz mozzarella", "1 jar marinara sauce",
      "1 lb spaghetti", "fresh basil"],
     ["Pound chicken thin; season.", "Dredge in flour, egg, then breadcrumb-parmesan mix.",
      "Pan-fry until golden.", "Top with marinara + mozzarella; bake at 425°F for 15 min.",
      "Serve over spaghetti with basil."]),
    ("Weeknight Chicken Tacos", "20 minutes, zero complaints.",
     ["1.5 lbs chicken thighs", "taco seasoning", "12 corn tortillas",
      "1 lime", "cilantro", "white onion", "salsa verde"],
     ["Sear seasoned chicken; rest and chop.", "Warm tortillas.",
      "Assemble with onion, cilantro, lime, salsa."]),
    ("Sunday Bolognese", "The long-simmer one. Freeze half.",
     ["1 lb ground beef", "1 lb ground pork", "1 onion", "2 carrots",
      "2 celery stalks", "28 oz crushed tomatoes", "1 cup milk",
      "1 cup white wine", "1 lb tagliatelle"],
     ["Soffritto low and slow.", "Brown the meats.",
      "Add wine, then milk, then tomatoes.", "Simmer 3 hours; salt to taste."]),
    ("Sheet-Pan Salmon & Broccoli", "The healthy fallback.",
     ["4 salmon fillets", "2 heads broccoli", "1 lemon", "olive oil",
      "garlic powder", "rice"],
     ["Roast broccoli at 425°F for 10 min.", "Add salmon; roast 12 more.",
      "Serve over rice with lemon."]),
    ("Lazy Fried Rice", "For the night nobody wants to decide.",
     ["4 cups day-old rice", "3 eggs", "1 cup frozen peas and carrots",
      "4 scallions", "soy sauce", "sesame oil"],
     ["Scramble eggs; set aside.", "Fry rice hot with vegetables.",
      "Add soy, sesame, scallions, eggs."]),
    ("Saturday Pancakes", "Weekend protocol. Double it.",
     ["2 cups flour", "2 eggs", "2 cups buttermilk", "butter",
      "baking powder", "maple syrup", "blueberries"],
     ["Whisk dry, whisk wet, barely combine.", "Griddle until bubbles pop.",
      "Butter, syrup, no phone at the table."]),
]

# Create by name, then GET-modify-PUT the full document — Mealie's
# PATCH rejects partial ingredient/instruction rows (the bridge's
# update_item_rmw does the same dance for shopping items).
import uuid
for name, desc, ingredients, steps in RECIPES:
    slug = req("POST", "/api/recipes", {"name": name})
    doc = req("GET", f"/api/recipes/{slug}")
    doc["description"] = desc
    doc["recipeIngredient"] = [
        {"quantity": 1.0, "unit": None, "food": None, "note": i,
         "isFood": False, "disableAmount": True, "display": i,
         "title": None, "originalText": None,
         "referenceId": str(uuid.uuid4())} for i in ingredients]
    doc["recipeInstructions"] = [
        {"id": str(uuid.uuid4()), "title": "", "summary": "",
         "text": s, "ingredientReferences": []} for s in steps]
    req("PUT", f"/api/recipes/{slug}", doc)
print(f"  recipe box: {len(RECIPES)} recipes (Chicken Parmesan included)")
PYEOF
fi

# --- 3. PhotoPrism: Family Photos -------------------------------------
PP_ID=""
PP_PKG=$(pkg_for photoprism)
if [ -z "$PP_PKG" ]; then
  note "SKIP PhotoPrism: not in the catalog"
elif [ ! -f "$ROOT/apps/photoprism/img.tar" ]; then
  # The grain launches from the packed archive; fetch.sh downloads upstream
  # (~400 MB) and packs it. Build photoprism-bridge first so the pack bundles
  # the photoprism.v1 surface the seed drives.
  note "SKIP PhotoPrism: image not packed — run apps/photoprism/fetch.sh first (~400 MB)"
else
  PP_ID=$(instance_of_app "$COOKIES" photoprism)
  if [ -n "$PP_ID" ]; then
    note "reusing existing PhotoPrism instance ($PP_ID)"
  else
    PP_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Family Photos"}' "$BASE/api/apps/$PP_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch photoprism"
    note "launched Family Photos ($PP_ID)"
  fi
  wait_ready "$COOKIES" "$PP_ID" 120 "Family Photos" || die "photoprism not ready"

  ORIGINALS="$DATA_DIR/instances/$PP_ID/state/originals/lake-weekend"
  mkdir -p "$ORIGINALS"
  if [ -n "$DEMO_PHOTOS_DIR" ] && [ -d "$DEMO_PHOTOS_DIR" ]; then
    cp "$DEMO_PHOTOS_DIR"/*.jpg "$DEMO_PHOTOS_DIR"/*.jpeg "$DEMO_PHOTOS_DIR"/*.png \
      "$ORIGINALS/" 2>/dev/null || true
    note "copied your photos from $DEMO_PHOTOS_DIR"
  else
    note "generating placeholder lake-weekend photos (set DEMO_PHOTOS_DIR for real ones)…"
    python3 - "$ORIGINALS" <<'PYEOF'
# Placeholder "lake weekend" scenes — pure-stdlib PNG writer (no PIL).
# Gradient sky, sun disc, water with ripple highlights; palette and
# composition vary per shot so thumbnails read as a real set.
import struct, sys, zlib, os

def png(path, w, h, pixel):  # pixel(x, y) -> (r, g, b)
    raw = b""
    for y in range(h):
        raw += b"\x00" + bytes(v for x in range(w) for v in pixel(x, y))
    def chunk(tag, data):
        c = tag + data
        return struct.pack(">I", len(data)) + c + struct.pack(">I", zlib.crc32(c))
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)))
        f.write(chunk(b"IDAT", zlib.compress(raw, 6)))
        f.write(chunk(b"IEND", b""))

def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))

SCENES = [  # (sky_top, sky_horizon, water, sun_x_frac, sun_r_frac)
    ((30, 60, 120), (250, 180, 120), (20, 60, 90), 0.70, 0.10),   # sunset
    ((90, 150, 220), (220, 235, 245), (40, 110, 140), 0.30, 0.07),# midday
    ((150, 110, 160), (255, 150, 100), (60, 40, 80), 0.55, 0.12), # dusk
    ((60, 100, 170), (200, 220, 235), (30, 90, 120), 0.82, 0.06), # afternoon
    ((25, 40, 80), (240, 120, 90), (15, 30, 60), 0.45, 0.14),     # late sunset
    ((110, 170, 230), (235, 240, 250), (50, 130, 160), 0.15, 0.08),# morning
    ((70, 90, 140), (255, 200, 140), (35, 70, 100), 0.62, 0.09),  # golden hour
    ((45, 80, 150), (210, 225, 240), (25, 80, 110), 0.90, 0.05),  # breezy
]

out = sys.argv[1]
W, H = 960, 640
for i, (top, horizon, water, sxf, srf) in enumerate(SCENES, 1):
    hz = int(H * 0.55)
    sx, sy, sr = int(W * sxf), int(hz * 0.75), int(W * srf)
    def pixel(x, y, top=top, horizon=horizon, water=water,
              hz=hz, sx=sx, sy=sy, sr=sr, i=i):
        if y < hz:
            c = lerp(top, horizon, y / hz)
            d2 = (x - sx) ** 2 + (y - sy) ** 2
            if d2 < sr * sr:
                c = lerp((255, 245, 220), c, (d2 / (sr * sr)) ** 0.5 * 0.4)
            return c
        t = (y - hz) / (H - hz)
        c = lerp(horizon, water, min(1.0, t * 1.6))
        ripple = ((x * 7 + y * 13 + i * 31) % 97) < 3 and t < 0.6
        if ripple and abs(x - sx) < W // 4:
            c = lerp(c, (255, 240, 210), 0.5)
        return c
    png(os.path.join(out, f"lake-weekend-{i:02d}.png"), W, H, pixel)
print(f"  wrote {len(SCENES)} placeholder photos")
PYEOF
  fi

  PP_URL=$(grain_base "$PP_ID")
  grain_json "$COOKIES" POST "${PP_URL}api/v1/index" \
    '{"path":"/","rescan":true,"cleanup":false}' >/dev/null \
    && note "indexing kicked off (thumbnails appear over the next minute)" \
    || note "WARN: index kick failed — open Family Photos > Library > Index once"
fi

# --- 3b. Memos: the Family Board ---------------------------------------
# The patched memos trusts X-Darude-Username (forward-auth), so notes
# seeded through each family member's own session carry REAL per-user
# attribution — the board reads like a family actually uses it.
MEMOS_ID=""
MEMOS_PKG=$(pkg_for memos)
if [ -z "$MEMOS_PKG" ]; then
  note "SKIP Memos: not in the catalog"
elif [ ! -f "$ROOT/apps/memos/img.tar" ]; then
  note "SKIP Memos: image not staged — run apps/memos/fetch.sh first"
else
  MEMOS_ID=$(instance_of_app "$COOKIES" memos)
  if [ -n "$MEMOS_ID" ]; then
    note "reusing existing Memos instance ($MEMOS_ID)"
  else
    MEMOS_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Family Board"}' "$BASE/api/apps/$MEMOS_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch memos"
    note "launched Family Board ($MEMOS_ID)"
  fi
  wait_ready "$COOKIES" "$MEMOS_ID" 90 "Family Board" || die "memos not ready"

  # Everyone can post — share before seeding so the notes attribute.
  share "$MEMOS_ID" "$PARTNER_HANDLE" '["read","write"]' "Family Board"
  share "$MEMOS_ID" "$KID_HANDLE" '["read","write"]' "Family Board"

  MEMOS_URL=$(grain_base "$MEMOS_ID")
  EXISTING=$(curl -s -b "$COOKIES" "${MEMOS_URL}api/v1/memos?pageSize=1" \
    | jq_py "print(len(json.load(sys.stdin).get('memos',[])))" 2>/dev/null || echo 0)
  if [ "${EXISTING:-0}" != "0" ]; then
    note "Family Board already seeded — skipping"
  else
    post_memo() { # cookie_jar content
      curl -sf -b "$1" -X POST -H 'content-type: application/json' \
        --data "$(python3 -c 'import json,sys;print(json.dumps({"content":sys.argv[1],"visibility":"PROTECTED"}))' "$2")" \
        "${MEMOS_URL}api/v1/memos" >/dev/null
    }
    post_memo "$COOKIES" "Dishwasher repair is Tuesday 9–11. Someone needs to be home. #house" || note "WARN: memo 1"
    post_memo "$COOKIES" "Guest wifi is on the fridge. Stop asking. #house" || note "WARN: memo 2"
    post_memo "$PARTNER_COOKIES" "Soccer practice moved to 5pm Thursdays starting next week #kids" || note "WARN: memo 3"
    post_memo "$KID_COOKIES" "pancakes saturday?? 🥞" || note "WARN: memo 4"
    note "seeded the Family Board (4 notes, per-user attribution)"
  fi
fi

# --- 3c. Grist: the Family Budget ---------------------------------------
# Grain-per-doc; Grist natively trusts the proxy's forward-auth header.
# Seed a Budget table the agent can query (grist.v1 has sql) and append
# to ("add the Costco run").
GRIST_ID=""
GRIST_PKG=$(pkg_for grist)
if [ -z "$GRIST_PKG" ]; then
  note "SKIP Grist: not in the catalog"
elif [ ! -f "$ROOT/apps/grist/img.tar" ]; then
  note "SKIP Grist: image not staged — run apps/grist/fetch.sh first"
else
  GRIST_ID=$(instance_of_app "$COOKIES" grist)
  if [ -n "$GRIST_ID" ]; then
    note "reusing existing Grist instance ($GRIST_ID)"
  else
    GRIST_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Family Budget"}' "$BASE/api/apps/$GRIST_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch grist"
    note "launched Family Budget ($GRIST_ID)"
  fi
  wait_ready "$COOKIES" "$GRIST_ID" 120 "Family Budget" || die "grist not ready"

  share "$GRIST_ID" "$PARTNER_HANDLE" '["read","write"]' "Family Budget"

  # Grain-per-doc: the doc id is minted at template-build time and
  # stashed in the grain's state (start.sh's DARUDE_GRIST_DOC_ID_FILE).
  # The org walk is useless here — each proxied user sees their own
  # empty personal org, while doc access itself is grain-wide.
  GRIST_DOC=$(cat "$DATA_DIR/instances/$GRIST_ID/state/.doc-id" 2>/dev/null || true)
  [ -n "$GRIST_DOC" ] || die "grist: no .doc-id in the grain state"
  note "seeding the Family Budget…"
  python3 - "$COOKIES" "$(grain_base "$GRIST_ID")" "$GRIST_DOC" <<'PYEOF'
import json, subprocess, sys

jar, base, doc = sys.argv[1], sys.argv[2].rstrip("/"), sys.argv[3]

def req(method, path, body=None):
    cmd = ["curl", "-s", "-b", jar, "-X", method,
           "-H", "content-type: application/json",
           "-w", "\n%{http_code}", f"{base}{path}"]
    if body is not None:
        cmd[-1:-1] = ["--data", json.dumps(body)]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    payload, _, status = out.rpartition("\n")
    if not status.startswith("2"):
        raise SystemExit(f"grist {method} {path} -> {status}: {payload[:300]}")
    return json.loads(payload) if payload.strip() else None

tables = req("GET", f"/api/docs/{doc}/tables")
if any(t["id"] == "Budget" for t in tables.get("tables", [])):
    print("  Budget table already seeded — skipping")
    raise SystemExit(0)

req("POST", f"/api/docs/{doc}/tables", {"tables": [{
    "id": "Budget",
    "columns": [
        {"id": "When",     "fields": {"label": "When",     "type": "Text"}},
        {"id": "Category", "fields": {"label": "Category", "type": "Text"}},
        {"id": "Item",     "fields": {"label": "Item",     "type": "Text"}},
        {"id": "Amount",   "fields": {"label": "Amount",   "type": "Numeric"}},
    ]}]})

ROWS = [
    ("2026-07-01", "Groceries",  "weekly shop",            142.55),
    ("2026-07-02", "Utilities",  "electric bill",           98.40),
    ("2026-07-03", "Eating out", "pizza friday",            41.00),
    ("2026-07-05", "Kids",       "robin allowance",         15.00),
    ("2026-07-06", "Groceries",  "farmers market",          36.20),
    ("2026-07-08", "Eating out", "taco night out",          52.75),
    ("2026-07-08", "House",      "furnace filters",         27.99),
    ("2026-07-10", "Groceries",  "weekly shop",            131.08),
    ("2026-07-11", "Kids",       "soccer cleats",           49.95),
    ("2026-07-12", "Eating out", "breakfast diner",         33.50),
]
req("POST", f"/api/docs/{doc}/tables/Budget/records", {
    "records": [{"fields": {"When": w, "Category": c, "Item": i, "Amount": a}}
                for w, c, i, a in ROWS]})
print(f"  Budget table: {len(ROWS)} entries across 5 categories")
PYEOF
fi

# --- 3d. Miniflux: the Family Feeds (the egress beat) -------------------
# The catalog's egress demo: every feed poll rides the per-grain
# forward proxy (host allowlist, SSRF block, a net.egress audit row per
# connection). Adding a feed fetches it synchronously, so on a host
# with no outbound reach each subscription degrades to a WARN — the
# grain and the miniflux.v1 offer still land.
MF_ID=""
MF_PKG=$(pkg_for miniflux)
if [ -z "$MF_PKG" ]; then
  note "SKIP Miniflux: not in the catalog"
elif [ ! -f "$ROOT/apps/miniflux/img.tar" ]; then
  note "SKIP Miniflux: image not staged — run apps/miniflux/fetch.sh first"
else
  MF_ID=$(instance_of_app "$COOKIES" miniflux)
  if [ -n "$MF_ID" ]; then
    note "reusing existing Miniflux instance ($MF_ID)"
  else
    MF_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Family Feeds"}' "$BASE/api/apps/$MF_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch miniflux"
    note "launched Family Feeds ($MF_ID)"
  fi
  wait_ready "$COOKIES" "$MF_ID" 120 "Family Feeds" || die "miniflux not ready"

  share "$MF_ID" "$PARTNER_HANDLE" '["read","write"]' "Family Feeds"

  MF_URL=$(grain_base "$MF_ID")
  NFEEDS=$(curl -s -b "$COOKIES" "${MF_URL}v1/feeds" \
    | jq_py "print(len(json.load(sys.stdin)))" 2>/dev/null || echo 0)
  if [ "${NFEEDS:-0}" != "0" ]; then
    note "Family Feeds already seeded ($NFEEDS feeds) — skipping"
  else
    CAT_ID=$(curl -s -b "$COOKIES" "${MF_URL}v1/categories" \
      | jq_py "print(json.load(sys.stdin)[0]['id'])" 2>/dev/null || echo 1)
    add_feed() { # feed_url
      if curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
          --data "{\"feed_url\":\"$1\",\"category_id\":$CAT_ID}" \
          "${MF_URL}v1/feeds" >/dev/null; then
        note "  subscribed: $1"
      # Dev-env fallback: behind a TLS-intercepting egress proxy (e.g. a
      # sandboxed CI box) the fetch reaches the host but fails cert
      # verification. Per-feed opt-out, strict-first — real deployments
      # never hit this branch.
      elif curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
          --data "{\"feed_url\":\"$1\",\"category_id\":$CAT_ID,\"allow_self_signed_certificates\":true}" \
          "${MF_URL}v1/feeds" >/dev/null; then
        note "  subscribed (lax TLS — intercepting proxy?): $1"
      else
        note "  WARN: could not subscribe $1 (no outbound reach?)"
      fi
    }
    add_feed "https://xkcd.com/atom.xml"
    add_feed "https://smittenkitchen.com/feed/"
    add_feed "https://www.nasa.gov/feed/"
  fi
fi

# --- 3e. HedgeDoc: the Reunion Trip Plan (the friends beat) -------------
# Grain-per-doc live markdown. Seeded EMPTY on purpose: Vignette III
# has TARS draft the packing list on camera through hedgedoc.v1's
# realtime writer while a friend co-edits via the share link below.
HD_ID=""
HD_LINK=""
HD_PKG=$(pkg_for hedgedoc)
if [ -z "$HD_PKG" ]; then
  note "SKIP HedgeDoc: not in the catalog"
elif [ ! -f "$ROOT/apps/hedgedoc/img.tar" ] && [ ! -d "$ROOT/apps/hedgedoc/dist" ]; then
  note "SKIP HedgeDoc: not built — run apps/hedgedoc/fetch.sh first"
else
  HD_ID=$(instance_of_app "$COOKIES" hedgedoc)
  if [ -n "$HD_ID" ]; then
    note "reusing existing HedgeDoc instance ($HD_ID)"
  else
    HD_ID=$(api -X POST -H 'content-type: application/json' \
      --data '{"name":"Reunion Trip Plan"}' "$BASE/api/apps/$HD_PKG/launch" \
      | jq_py "print(json.load(sys.stdin)['instanceId'])") \
      || die "launch hedgedoc"
    note "launched Reunion Trip Plan ($HD_ID)"
  fi
  wait_ready "$COOKIES" "$HD_ID" 120 "Reunion Trip Plan" || die "hedgedoc not ready"

  # The friend's way in: an anonymous-redemption share link (write —
  # co-editing is the point). Sever the link and every redemption dies.
  HD_LINK=$(api -X POST -H 'content-type: application/json' \
    --data '{"permissions":["read","write"],"allowAnonymous":true,"tag":"friend","maxUses":10}' \
    "$BASE/api/instances/$HD_ID/share-link" | jq_py "
print(json.load(sys.stdin).get('url',''))" || true)
  [ -n "$HD_LINK" ] && note "minted the friend's trip-doc link" \
    || note "WARN: trip-doc share link failed"
fi

# --- 4. offers: give TARS its hands -----------------------------------
offer() { # jar target source label rights_json_or_empty
  local jar="$1" target="$2" source="$3" label="$4" rights="$5" body
  if [ -n "$rights" ]; then
    body="{\"target\":\"$target\",\"source\":\"$source\",\"label\":\"$label\",\"rights\":$rights}"
  else
    body="{\"target\":\"$target\",\"source\":\"$source\",\"label\":\"$label\"}"
  fi
  curl -sf -b "$jar" -X POST -H 'content-type: application/json' \
    --data "$body" "$BASE/api/powerbox/offer" >/dev/null
}

if [ -n "$MEALIE_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$MEALIE_ID" groceries "" \
    && note "offered mealie.v1 -> TARS (label: groceries)" \
    || note "WARN: mealie offer into TARS failed"
fi
if [ -n "$PP_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$PP_ID" photos "" \
    && note "offered photoprism.v1 -> TARS (label: photos)" \
    || note "WARN: photoprism offer into TARS failed"
fi
if [ -n "$MEMOS_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$MEMOS_ID" board "" \
    && note "offered memos.v1 -> TARS (label: board)" \
    || note "WARN: memos offer into TARS failed"
fi
if [ -n "$GRIST_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$GRIST_ID" budget "" \
    && note "offered grist.v1 -> TARS (label: budget)" \
    || note "WARN: grist offer into TARS failed"
fi
if [ -n "$MF_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$MF_ID" feeds "" \
    && note "offered miniflux.v1 -> TARS (label: feeds)" \
    || note "WARN: miniflux offer into TARS failed"
fi
if [ -n "$HD_ID" ]; then
  offer "$COOKIES" "$CHAT_ID" "$HD_ID" trip "" \
    && note "offered hedgedoc.v1 -> TARS (label: trip)" \
    || note "WARN: hedgedoc offer into TARS failed"
fi

# --- 5. shares: the family lattice ------------------------------------
if [ -n "$MEALIE_ID" ]; then
  share "$MEALIE_ID" "$PARTNER_HANDLE" '["read","write"]' "Family Recipes"
  share "$MEALIE_ID" "$KID_HANDLE" '["read"]' "Family Recipes"
fi
if [ -n "$PP_ID" ]; then
  share "$PP_ID" "$PARTNER_HANDLE" '["read","write"]' "Family Photos"
fi

# --- 6. the kid's agent: CASE ------------------------------------------
# A deliberately MINIMAL cluster, launched as individual single-grain
# packages and wired explicitly (the recipe pattern): OpenAI provider →
# enforcer (the hard budget ceiling) → chat. No router, no tool grains
# — CASE's story is the budget and the read-only Mealie share.
KID_CHAT=""
if [ -n "$(pkg_for basic-chat)" ] && [ -n "$(pkg_for llm-enforcer)" ] \
    && [ -n "$(pkg_for llm-openai-provider)" ]; then
  KID_CHAT=$(instance_named "$KID_COOKIES" CASE)
  KID_ENFORCER=$(instance_named "$KID_COOKIES" "CASE (enforcer)")
  KID_PROVIDER=$(instance_named "$KID_COOKIES" "CASE (OpenAI)")
  if [ -n "$KID_CHAT" ]; then
    note "reusing @$KID_HANDLE's existing CASE cluster"
    # A reused cluster may be partly stopped (hibernation, a prior
    # tier bounce) — kick everything before proceeding.
    for id in $KID_CHAT $KID_ENFORCER $KID_PROVIDER; do
      kapi -X POST "$BASE/api/instances/$id/restart" >/dev/null 2>&1 || true
    done
  else
    klaunch() { # app_id name
      local pkg
      pkg=$(pkg_for "$1")
      kapi -X POST -H 'content-type: application/json' \
        --data "{\"name\":\"$2\"}" \
        "$BASE/api/apps/$pkg/launch" | jq_py "print(json.load(sys.stdin)['instanceId'])"
    }
    kwire() { # target source slot — post-launch powerbox wiring
      kapi -X POST -H 'content-type: application/json' \
        --data "{\"target\":\"$1\",\"source\":\"$2\",\"slot\":\"$3\"}" \
        "$BASE/api/powerbox/offer" >/dev/null
    }
    KID_PROVIDER=$(klaunch llm-openai-provider "CASE (OpenAI)") \
      || die "kid provider launch"
    KID_ENFORCER=$(klaunch llm-enforcer "CASE (enforcer)") \
      || die "kid enforcer launch"
    kwire "$KID_ENFORCER" "$KID_PROVIDER" llm || die "kid enforcer wiring"
    KID_CHAT=$(klaunch basic-chat "CASE") \
      || die "kid chat launch"
    kwire "$KID_CHAT" "$KID_ENFORCER" llm || die "kid chat wiring"
    note "launched @$KID_HANDLE's CASE cluster (provider → enforcer → chat)…"
  fi

  if [ -n "$KID_CHAT" ]; then
    CASE_ID=$(kapi -X POST -H 'content-type: application/json' \
      --data '{"handle":"case","displayName":"CASE"}' \
      "$BASE/api/service-accounts" 2>/dev/null | jq_py "
try: print(json.load(sys.stdin)['serviceAccount']['id'])
except Exception: print('')" || true)
    if [ -n "$CASE_ID" ]; then
      kapi -X POST -H 'content-type: application/json' \
        --data "{\"instanceId\":\"$KID_CHAT\"}" \
        "$BASE/api/service-accounts/$CASE_ID/bind" >/dev/null \
        && note "created @case; the kid's chat acts as it" || true
    fi
  fi

  # The hard ceiling: CASE's own enforcer, CASE's own allowance.
  if [ -n "$KID_ENFORCER" ]; then
    write_state_file "$KID_ENFORCER" init.dat "{\"budgetTokens\": $KID_BUDGET_TOKENS}"
    reload_grain "$KID_COOKIES" "$KID_ENFORCER" "CASE's enforcer (budget: $KID_BUDGET_TOKENS tokens)"
  fi

  # Key the kid's provider (optional — without it CASE stays key-less).
  if [ -n "${OPENAI_API_KEY:-}" ] && [ -n "$KID_PROVIDER" ]; then
    write_state_file "$KID_PROVIDER" openai_key "$OPENAI_API_KEY"
    [ -n "${OPENAI_MODEL:-}" ] && write_state_file "$KID_PROVIDER" openai_model "$OPENAI_MODEL"
    reload_grain "$KID_COOKIES" "$KID_PROVIDER" "CASE's OpenAI provider"
  else
    note "CASE's provider left key-less (set OPENAI_API_KEY to enable)"
  fi

  # The attenuation beat: the kid offers their READ share of the family
  # Mealie into their own agent — rights:["read"], chained under the
  # kid's share. CASE can find recipes; CASE cannot touch the list.
  if [ -n "$MEALIE_ID" ] && [ -n "$KID_CHAT" ]; then
    offer "$KID_COOKIES" "$KID_CHAT" "$MEALIE_ID" groceries '["read"]' \
      && note "offered READ-ONLY mealie.v1 -> CASE (chained under @$KID_HANDLE's share)" \
      || note "WARN: read-only mealie offer into CASE failed"
  fi
else
  note "SKIP kid agent: basic-chat/llm-enforcer/llm-openai-provider not all in catalog"
fi

# --- 7. Grandma's link --------------------------------------------------
GRANDMA_URL=""
if [ -n "$PP_ID" ]; then
  # PhotoPrism's HTTP route requires `write` (unpatched upstream can't
  # be held to read-only over HTTP — see apps/photoprism/darude.app.yaml);
  # the leash is the link itself: one sever kills every redemption.
  GRANDMA_URL=$(api -X POST -H 'content-type: application/json' \
    --data '{"permissions":["read","write"],"allowAnonymous":true,"tag":"grandma","maxUses":20}' \
    "$BASE/api/instances/$PP_ID/share-link" | jq_py "
print(json.load(sys.stdin).get('url',''))" || true)
  [ -n "$GRANDMA_URL" ] && note "minted Grandma's share link" \
    || note "WARN: share link creation failed"
fi

# --- summary ------------------------------------------------------------
cat <<EOF

────────────────────────────────────────────────────────────────────
  "Mine, Ours, Everyone's" — demo world is seeded.

  Tier: $([ -n "$GRANTED_DIGESTS" ] && echo "host-kernel (crun) — granted per digest, revocable in the shell" || echo "gVisor (the fail-safe default)")

  People
    parent   (admin from dev-setup)          $BASE/shell/
    partner  @$PARTNER_HANDLE / $PARTNER_PASSWORD
    kid      @$KID_HANDLE / $KID_PASSWORD
    agents   @tars (parent's, full family caps)
             @case (kid's, read-only recipes, ${KID_BUDGET_TOKENS}-token ceiling)

  Grains
EOF
[ -n "$MEALIE_ID" ] && echo "    Family Recipes    $BASE/app/$MEALIE_ID/   (mealie.v1 -> TARS)"
[ -n "$PP_ID" ]     && echo "    Family Photos     $BASE/app/$PP_ID/   (photoprism.v1 -> TARS)"
[ -n "$MEMOS_ID" ]  && echo "    Family Board      $BASE/app/$MEMOS_ID/   (memos.v1 -> TARS)"
[ -n "$GRIST_ID" ]  && echo "    Family Budget     $BASE/app/$GRIST_ID/   (grist.v1 -> TARS)"
[ -n "$MF_ID" ]     && echo "    Family Feeds      $BASE/app/$MF_ID/   (miniflux.v1 -> TARS, egress via proxy)"
[ -n "$HD_ID" ]     && echo "    Reunion Trip Plan $BASE/app/$HD_ID/   (hedgedoc.v1 -> TARS, starts empty)"
echo "    TARS              $BASE/app/$CHAT_ID/"
[ -n "$KID_CHAT" ]  && echo "    CASE (kid)        $BASE/app/$KID_CHAT/"
[ -n "$GRANDMA_URL" ] && cat <<EOF

  Grandma's link (anonymous, severable):
    $BASE$GRANDMA_URL
EOF
[ -n "$HD_LINK" ] && cat <<EOF
  The friend's trip-doc link (anonymous, co-edit, severable):
    $BASE$HD_LINK
EOF
cat <<EOF

  Vignettes (docs/demo-video.md):
    I   MINE — TARS: "Anything good in the feeds?" / "What's on the
        board today?" / "How much have we spent eating out?" /
        "Remind me Wednesday to defrost the chicken" — then the
        audit tab: every answer is a row
    II  OURS — "Pick a recipe for Thursday and put what we're missing
        on the grocery list" (watch Groceries update as
        @$PARTNER_HANDLE); then CASE: "add candy to the list" is
        refused read-only, and the ${KID_BUDGET_TOKENS}-token ceiling
        is CASE's own enforcer
    III EVERYONE'S — "Make an album of the lake weekend" + Grandma's
        link; open the trip doc with the friend's link in a second
        browser, then TARS: "Start a packing list in the trip doc" —
        live co-editing; sever the link when the trip's done
    ⛓   THE LEASH — audit log (incl. net.egress feed polls), then
        sever TARS's photos grant and ask again
────────────────────────────────────────────────────────────────────
EOF
