# Node-RED grain

[Node-RED](https://nodered.org) packaged as a darude grain: Apache-2.0,
flow-based, low-code automation. This is the catalog's **no-patch** port —
the entire darude integration is configuration (`settings.cjs`), no source
fork at all — and, like miniflux, a strong **egress** demo: every HTTP
Request node a flow runs is mediated by the per-grain forward proxy.

## Architecture

```
   browser ──http──> http.sock ──socat──> nodered:1880
                                              ▲
                                              │ X-Darude-Username + X-Darude-Permissions
                                              │ (platformd's proxy injects; the editor's
                                              │  header Passport strategy reads them)
                                              │
   agent / other grain ──capnp──> platformd ──platform.sock──> nodered-bridge
                                                      │  X-Darude-Username: <principal>
                                                      └──http──> nodered:1880 (Admin API)

   Node-RED HTTP Request node ──> https_proxy=… ──> darude forward proxy ──> the open web
                                  (honors http_proxy/https_proxy)    (allowlist · SSRF block · audit)
```

* **node-red** — upstream npm package, listens on `127.0.0.1:1880`. One
  instance per grain; this grain *is* one flow workspace.
* **nodered-bridge** — capnp ↔ Admin API. Registers `nodered.v1` over the grain's
  `platform.sock` (dial-out; registration = readiness). Stamps the **calling session's**
  handle on `X-Darude-Username` for every Admin API call, enforces
  read-vs-write from the grant's rights, and runs the tool inlet (see
  below) over a local Unix socket.
* **socat** — UDS↔TCP bridge for the editor UI route. Same trick
  `miniflux`, `forgejo`, `memos`, `wave`, `rustpad`, `hedgedoc` use.

## No patch — the integration is `settings.cjs`

Node-RED's auth is pluggable enough that the whole trust model is config:

* **Editor (browser).** `adminAuth.type = "strategy"` with `autoLogin` and
  a tiny header Passport strategy (`DarudeStrategy`) that reads
  `X-Darude-Username` + `X-Darude-Permissions`, then mints a session token
  scoped to the accessor's grant. So the editor is **passwordless** and
  **per-accessor**: a `read` grant gets a read-only editor (`permissions:
  "read"`), a `write`/`owner` grant gets full edit (`"*"`).
* **Admin API (the bridge).** `adminAuth.tokens` + `tokenHeader =
  "x-darude-username"` authenticate the bridge's calls by handle, with full
  runtime permission; the **bridge** enforces read-vs-write from the grant
  (`NoderedBridge.can_write`), exactly like the miniflux and forgejo
  bridges.

The platformd proxy scrubs any client-supplied `X-Darude-*` before
injecting the real values, so the headers are authoritative. The file is
`.cjs` (not `.js`) on purpose: the repo root declares `"type":"module"`,
and Node-RED's settings file is CommonJS.

`apps/nodered/test.sh` loads `settings.cjs` and exercises `DarudeStrategy`
directly — asserting that `read` → read-only, `read,write`/`owner` →
full, a missing handle → rejected, and the bridge's `tokens()` → full
perms. That's the core integration, tested without launching Node-RED.

## The `nodered.v1` cap

Scoped to the one instance, read vs write from the grant:

| method | right | |
|--------|-------|--|
| `getFlows` / `getFlow` / `listNodes` / `getSettings` / `getContext` | read | inspect the workspace + runtime |
| `deployFlows` / `createFlow` / `updateFlow` / `deleteFlow` | write | manage flows |
| `deleteContext` | write | clear a runtime variable |
| `callEndpoint` | write | invoke a flow's own HTTP-In route (how you "trigger" a flow — Node-RED core has no generic run-flow API) |
| `watch` | read | durable on-deploy notification (`docs/durable-held-caps.md`): the bridge `save()`s your persistable Trigger and fires it with the new flows `rev` on each (re)deploy, waking a hibernated Sink per its wakeup policy; drain by re-reading `getFlows` |

Flow data is Node-RED's own JSON, passed through verbatim as `Text` (the
same pragmatic choice grist makes for JSON columns) — callers parse/build
it. Sever the cap from the shell's capabilities tab and the next call
fails.

## Tool inlet — calling a darude cap *from* a flow

The reverse direction, and the most darude-native piece: the grain also
`provides: accept_cap.v1` (the grist `accept_cap` analog). The owner
powerbox-offers a cap — say `web.fetch.v1` — into this grain; it arrives at
the bridge as an `OpaqueCap` (interface id + serialized schema), and a flow
can then invoke it through a **`darude call`** node — no API key, no URL,
no stored secret.

```
   flow ──"darude call"──> DARUDE_NODERED_TOOL_SOCK (UnixSocket, newline-JSON)
                                   │  {"handle","method","args"}
                                   ▼
                            nodered-bridge ──introspect::dynamic_call──> offered cap
                                   │                                     (broker membrane:
                                   ▼                                      audited, revocable)
                            {"result": …}  ──> msg.payload
```

* Nothing tool-specific is named at compile or manifest time — the bridge
  introspects whatever schema the `OpaqueCap` carries and dispatches
  generically (`darude_runtime::introspect` + `tool_names` + `json_value`,
  the same machinery grist's `=CALL(...)` formulas and the agent's LLM
  tools use). Every call still flows through the broker membrane, so it's
  attributed and revocable like any other cap call.
* The `darude call` node (`darude-node/`, linked into the grain's
  `userDir/node_modules` by `start.sh`) speaks the bridge's tool socket:
  `{"op":"describe"}` populates its cap/method dropdowns (via an editor
  admin route `GET /darude/caps`), `{"handle","method","args"}` runs a
  call. Cap/method can be fixed in the node or driven per-message
  (`msg.cap` / `msg.method` / `msg.args`).
* The node package carries `"type":"commonjs"` so it's shielded from the
  repo root's `"type":"module"`, same reason `settings.cjs` is `.cjs`.

## Egress as a held capability

Node-RED exists to talk to other systems. Its **HTTP Request** node honors
`http_proxy`/`https_proxy`, so the `HTTPS_PROXY` the supervisor injects
routes those calls through the darude per-grain forward proxy — host
allowlist, SSRF/metadata-target block, and a `net.egress` audit row per
connection. `requires.net.egress: true` is the entire wiring (same story
as miniflux). Non-HTTP egress (raw TCP / MQTT nodes) doesn't speak to an
HTTP proxy and is simply blocked by the grain's empty netns — honest, if
blunt.

## Build & run

```sh
# 1. install Node-RED (npm — no patch, no source build).
apps/nodered/fetch.sh

# 2. build the bridge.
cd platformd-rs && cargo build --release -p darude-nodered-bridge

# 3. install the app.
darude install ./apps/nodered
```

`fetch.sh` needs `node` + `npm`.

## Tests

`apps/nodered/test.sh` — syntax-checks `settings.cjs` and unit-tests the
`DarudeStrategy` read/write mapping (no Node-RED launch needed). The bridge
is built/checked via `cargo build -p darude-nodered-bridge`.

## Caveats

* **Live editor comms.** The editor's websocket (`/comms`, live deploy
  status) authenticates with the session token minted by the strategy
  redirect; verify it against your Node-RED build if you depend on live
  runtime updates. Flow GET/deploy over the Admin API are unaffected.
* **callEndpoint** invokes whatever the flow's HTTP-In node does — it's
  gated behind the `write` right since triggering a flow can have side
  effects.
* The cap is scoped to the one grain instance; there's one workspace per
  grain by design.
