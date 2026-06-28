# Build the seeded catalog for a test boot: the production catalog
# (scripts/seed-catalog.sh, the single source of truth) plus the hidden
# TEST fixtures, which platformd never seeds on its own — they exist only
# for the e2e/console tests. llm-fake is always included (nearly every
# scenario uses it); pass any extra fixture names as args. Exports
# DARUDE_SEED_APPS; call BEFORE booting platformd.
#   seed_test_fixtures                 # prod catalog + llm-fake
#   seed_test_fixtures cap-echo        # ... + cap-echo
#   seed_test_fixtures subagent-ctl    # ... + subagent-ctl
seed_test_fixtures() {
  # shellcheck source=seed-catalog.sh
  source "$(dirname "${BASH_SOURCE[0]}")/seed-catalog.sh"
  local A=platformd-rs/crates/apps
  local list="$(darude_prod_catalog):$A/llm-fake"
  local x
  for x in "$@"; do list="$list:$A/$x"; done
  export DARUDE_SEED_APPS="$list"
}

# Find an installed package by its manifest app_id; echoes the
# package id.
find_package() {
  local cookies="$1" port="$2" app_id="$3"
  curl -sf -b "$cookies" "http://localhost:$port/api/apps" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([p['id'] for p in a if p['app_id']=='$app_id'][0])"
}

# Find a running instance by app_id (matches manifest id). Echoes
# the instance id.
find_instance_by_app() {
  local cookies="$1" port="$2" app_id="$3"
  curl -sf -b "$cookies" "http://localhost:$port/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i.get('app_id')=='$app_id'][0])"
}

# Launch an installed package by its manifest app_id, with no requires
# bindings (for self-contained grains like web-fetch). Echoes the new
# instance id.
launch_app() {
  local cookies="$1" port="$2" app_id="$3" name="${4:-$3}"
  local pkg
  pkg=$(find_package "$cookies" "$port" "$app_id")
  if [ -z "$pkg" ]; then
    echo "launch_app: $app_id package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"$name\"}" \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Launch the fake LLM grain. Wire-compatible with the real provider
# (provides llm.chat.v1) but hardcoded fake-echo responses. No
# secrets, no admin gate, no network — pure stand-in for tests.
# Echoes the new instance id.
launch_fake_llm() {
  local cookies="$1" port="$2"
  local pkg
  pkg=$(find_package "$cookies" "$port" llm-fake)
  if [ -z "$pkg" ]; then
    echo "launch_fake_llm: llm-fake package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"llm-fake"}' \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Launch a basic-chat instance bound to the given llm grain. Echoes
# the new instance id. There's no auto-binding for llm anymore —
# callers pass an explicit instance id (the provider singleton, or
# their own enforcer instance, etc.).
launch_basic_chat() {
  local cookies="$1" port="$2" llm_instance_id="$3"
  local pkg
  pkg=$(find_package "$cookies" "$port" basic-chat)
  if [ -z "$pkg" ]; then
    echo "launch_basic_chat: basic-chat package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"basic-chat\",\"requiresBindings\":{\"llm\":\"$llm_instance_id\"}}" \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Launch an enforcer instance bound to the given upstream llm grain
# (typically the provider singleton). Echoes the new instance id.
launch_enforcer() {
  local cookies="$1" port="$2" upstream_llm_id="$3"
  local pkg
  pkg=$(find_package "$cookies" "$port" llm-enforcer)
  if [ -z "$pkg" ]; then
    echo "launch_enforcer: llm-enforcer package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"llm-enforcer\",\"requiresBindings\":{\"llm\":\"$upstream_llm_id\"}}" \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Shared helpers for e2e scripts that exercise the subdomain routing.
#
# Subdomain story: each grain with HTTP routes has a route_url like
# http://wave-c1eb8f9a.localhost:7787/. Reaching it requires the shell
# to mint a one-time handoff token, which the grain redeems to set a
# subdomain-scoped cookie. curl + libcurl's cookie engine handles all of
# that as long as we follow redirects with the cookie jar — but POST
# requests are downgraded to GETs across 302s, so the first interaction
# with a grain must be a GET ("warm up").

# Returns the route_url for an instance id (admin/owner POV).
# Usage: route_url=$(api_route_url $cookie $port $instance_id)
api_route_url() {
  local cookie="$1" port="$2" iid="$3"
  curl -s -b "$cookie" "http://localhost:$port/api/instances" | \
    python3 -c "
import sys, json
arr = json.load(sys.stdin)
m = [i for i in arr if i['id'] == '$iid']
print(m[0]['route_url'] if m and m[0].get('route_url') else '')
"
}

# GET the grain root with cookies, following redirects, so the cookie jar
# acquires the subdomain-scoped darude_grain cookie. After this, POSTs
# to the same grain go through directly.
warm_grain() {
  local cookie="$1" url="$2"
  curl -sL -b "$cookie" -c "$cookie" -o /dev/null "$url"
}
