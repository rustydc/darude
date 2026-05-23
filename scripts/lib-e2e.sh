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

# Launch the llm-openai-provider, passing DARUDE_FAKE_OPENAI=1 as a
# secret so it doesn't try to actually call OpenAI. Caller must be
# admin (the launch endpoint gates secrets on admin). Echoes the
# new instance id.
launch_provider_fake() {
  local cookies="$1" port="$2"
  local pkg
  pkg=$(find_package "$cookies" "$port" llm-openai-provider)
  if [ -z "$pkg" ]; then
    echo "launch_provider_fake: provider package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"llm-openai-provider","secrets":{"DARUDE_FAKE_OPENAI":"1"}}' \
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

# Ensure the C++ llm-openai-provider is built. cmake is run on first
# use; subsequent calls only rebuild if sources changed. Called from
# every e2e script before starting platformd, because the LLM
# provider is C++ now (Rust capnp can't load schemas at runtime).
ensure_cpp_provider_built() {
  local dir="platformd-rs/cpp/llm-openai-provider"
  local bin="$dir/build/llm-openai-provider"
  if [ ! -x "$bin" ] || [ "$dir/src/main.cc" -nt "$bin" ] || \
     [ "$dir/src/agent.cc" -nt "$bin" ] || \
     [ "$dir/CMakeLists.txt" -nt "$bin" ]; then
    echo "rebuilding C++ llm-openai-provider..."
    mkdir -p "$dir/build"
    (cd "$dir/build" && \
      (test -f CMakeCache.txt || cmake -DFOUND_LIBATOMIC=ON ..) && \
      cmake --build . -j) || {
        echo "FAIL: C++ provider build"; exit 1; }
  fi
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
