# Launch a basic-chat instance for the given cookie jar; echoes the
# new instance id. The platform seeds basic-chat as a package on
# first run; users used to auto-get one but now have to launch it.
# llm.chat.v1 auto-binds to the enforcer singleton, so no explicit
# bindings are needed.
launch_basic_chat() {
  local cookies="$1" port="$2"
  local pkg
  pkg=$(curl -sf -b "$cookies" "http://localhost:$port/api/apps" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([p['id'] for p in a if p['app_id']=='basic-chat'][0])")
  if [ -z "$pkg" ]; then
    echo "launch_basic_chat: basic-chat package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"basic-chat"}' \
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
