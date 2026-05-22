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
