# Grist as a tool surface: capability-mediated formulas & automations

> Status: **Phases 1–3 implemented** — read-only cell-formula `CALL`,
> side-effecting `CALL(..., write=True)` for trigger formulas, and a
> `CapAction` ("tool") in the automations engine. This is the "modern
> Apps Script for a modern Sandstorm" sketch — letting Grist
> spreadsheets call the *same* darude cap surface that agents and
> code-exec already use, through the *same* brokered, audited, fast
> mechanism. See **§10–§12 Implementation status** for what landed and
> how it differs from the sketch below.
>
> For how the *same* cap call is written across every surface (agent,
> script, formula, automation), see `tool-calling-conventions.md`.

## 1. Goal

One tool surface, three callers:

- **Agents** call tools today via `code.exec.v1` (the model emits a
  call, code-exec dispatches it into a forwarded cap).
- **Scripts** (code-exec) call any cap in their `CapSet`
  generically via `darude_runtime::introspect`.
- **Users**, via Grist formulas, should be able to call those same
  caps: `=CALL("web.fetch.v1", "fetch", {"url": …})`, and have it
  go through the broker (sever check + audit row + principal bind)
  exactly like every other cross-grain call.

The win is *cohesion*: a spreadsheet formula, an agent tool call, and
a code-exec script all bottom out in the same caretaker membrane, the
same `introspect` dispatch, and the same powerbox-grant model. Nothing
new in the trust path; we extend reach, not authority.

This document is the counterpart to `agent-call-flow.md` — that one
traces agent→rustpad; this one traces **formula→cap**.

## 2. The key discovery: Grist already has the seam

The Grist data engine is CPython, runs **sandboxed (gvisor) with no
network and no caps by design**, and talks to the Node doc-worker over
a bidirectional pipe-RPC. That pipe already carries calls *from* the
sandbox *to* the trusted Node side:

```
sandbox.call_external(name, *args)        # sandbox/grist/sandbox.py:120,168
```

And Grist's own `REQUEST()` formula is the existence proof that this
round-trips an external side effect back into a cell — **including
under gvisor**, where the formula itself can't touch the network:

```
Formula:  =REQUEST(url)                          # formula writer's view (synchronous)
Python:   engine._requesting(key, args)          # engine.py:909 — cache-by-key or defer
          sandbox.call_external("request", …)     # only on the sync path
Node:     exports: { request: … }                # ActiveDoc.ts:3428 — trusted side, has I/O
          DocRequests.handleSingleRequestWithCache # performs fetch, caches, triggers re-eval
```

The sandbox never gets authority. It sends a message over the existing
pipe; **Node** (trusted) does the privileged work. That is exactly the
shape we need, and it means:

- **No new Python interpreter.** The data engine stays CPython in
  gvisor. We do not need "a code-exec sandbox that supports more of
  Python" for this feature.
- **Isolation is unchanged.** All egress remains a brokered cap call
  made by trusted Rust, never by the sandbox.

So the design is: **add a `CALL()` formula function that mirrors
`REQUEST()`, but targets the darude cap surface instead of raw HTTP.**

## 3. Architecture

```mermaid
sequenceDiagram
    autonumber
    participant PY as Grist data engine<br/>(CPython, gvisor)
    participant NODE as Grist doc-worker<br/>(Node, trusted)
    participant BR as grist-bridge<br/>(Rust, capnp citizen)
    participant CT as caretaker<br/>(broker membrane)
    participant TOOL as target grain<br/>(e.g. web.fetch.v1)

    Note over PY: =CALL("web.fetch.v1","fetch",{url})
    PY->>PY: _requesting(key, args)
    alt response cached for key
        PY-->>PY: return cached JSON → cell
    else not cached
        PY->>NODE: out_actions.requests[key]=args<br/>raise RequestingError (cell NOT saved)
        NODE->>BR: POST /tool {iface,method,argsJson}  (loopback)
        BR->>BR: CapSet (from ctx.requires) →<br/>introspect dispatch (args JSON → capnp)
        BR->>CT: iface.method(params)
        CT->>TOOL: (sever check + audit + bind) method(params)
        TOOL-->>CT: results
        CT-->>BR: results
        BR-->>NODE: JSON response
        NODE->>PY: RespondToRequests: _request_responses[key]=resp<br/>re-evaluate dep cells
        PY-->>PY: _requesting returns resp → cell written once
    end
```

The underlay is identical to code-exec: a `CapSet` built from the
grain's caps, dispatched generically via `darude_runtime::introspect`
(args marshalled from JSON into a capnp message by walking the schema,
results walked back to JSON). Adding a callable interface is "wire its
cap in"; there is no per-method marshalling code.

### 3.1 Why the bridge, not Node, makes the cap call

The Node doc-worker is **not** a capnp citizen — it can't dial caps.
The **grist-bridge** is: it's a `serve_sessions` member
(`grist-bridge/src/main.rs:736`) that already vends `grist.v1` by
translating capnp → Grist REST. We extend it from *inbound-only* to
**also outbound**:

- **Today:** capnp(`grist.v1`) → HTTP(Grist REST @ 8484). The bridge is
  a server.
- **Added:** HTTP(Node control @ loopback) → capnp(tool cap). The
  bridge becomes a *client* of the tool caps, reusing the same
  `introspect` dispatch code-exec uses.

Node's new `callTool` export (added alongside `request` at
`ActiveDoc.ts:3428`) POSTs `{iface, method, argsJson}` to a small
loopback control endpoint on the bridge (e.g. `127.0.0.1:8485`). All
on `lo`; the grain's netns still has no egress. The bridge holds the
caps; Node merely delegates.

### 3.2 Where the caps come from (cap-set model)

Decision (made): **dynamic powerbox grants.** The grist grain holds
tool caps in its `requires` set, populated by the user powerbox-granting
caps to the grist grain at runtime (the same grant flow that shares a
rustpad cap into a chat grain in `agent-call-flow.md` §1).

- The bridge already receives these on every session as
  `SessionContext.requires` (`sessions.rs:132`), keyed by logical name,
  schema bytes riding along — exactly what `introspect` needs.
- These are **grain-scope**, not user-session-scope: a formula tool
  call is the *grain* acting on its own authority (the doc owner's
  grant), not an impersonation of whoever's currently browsing. That
  matches how the bridge already freezes a principal per session and
  how the grain's static authority works. The broker audit row attributes
  the call to the grist grain's principal.
- Practically, the bridge maintains one grain-scope `CapSet` rebuilt
  from `requires` (a base set may also be declared statically in the
  manifest; both compose, like code-exec's static-requires + per-call
  tools).

A `LISTTOOLS()` helper (enumerating the current `CapSet`'s interfaces
and methods, sourced from the introspected schemas) lets formula authors
discover what's grantable/granted — the spreadsheet equivalent of the
agent's tool list.

## 4. The deferral mechanism & fire-once semantics

This is the load-bearing detail for *writes*. The `_requesting` flow
(`engine.py:909`) behaves as follows:

1. `CALL(...)` → if the response isn't cached, the request is recorded
   in `out_actions.requests` **keyed by a deterministic `key`**, the
   requesting cell is tracked in `deps`, and `RequestingError` is
   raised → `save_value = False` (`engine.py:853`). **The cell is not
   written on this pass.**
2. The request bundle bubbles to Node (`ActiveDoc.ts:2097` →
   `handleRequestsBatchFromUserActions`). Node performs it **once**
   (deduped by `key`), then issues a `RespondToRequests` action that
   caches the result in `_request_responses[key]` and re-evaluates
   *only* the recorded dep cells.
3. On re-eval the formula re-runs from the top; `_requesting` returns
   the cached response (`engine.py:922`); the cell is written **once**.

Consequences:

- **The formula body re-evaluates multiple times, but the external
  call is deduped by `key` and executed exactly once by Node.** If the
  side effect *is* the cap call, and `key` is derived deterministically
  from `(iface, method, args)`, it fires once. This is precisely how
  `REQUEST()` stays safe.
- **The `use_current_time()` knob.** `_requesting` calls
  `self.use_current_time()` (`engine.py:921`) so that `REQUEST()`
  formulas **auto-refresh on a timer** ("assumes the response changes
  with time"). That is correct for a *read* but wrong for a *write* —
  it would re-fire the effect periodically. `CALL` therefore needs two
  modes:
  - **read mode** (default for cell formulas): may call
    `use_current_time()`; result cached by key; refreshes are fine.
  - **write mode** (for trigger formulas / explicit opt-in): **does
    not** call `use_current_time()`; the response is cached for the
    cell's lifetime (until `recalcDeps` change), so the effect fires
    once per data event and never re-polls.

## 5. The three surfaces (same `CALL`, different safety semantics)

`CALL()` itself doesn't distinguish read from write; the **surface you
put it in** gives the semantics, reusing Grist's own recalc model rather
than inventing one.

| Surface | Fires when | Best for | Fire-once mechanism |
|---|---|---|---|
| **Cell formula** | any dependency recompute (often, unpredictable) | reads / lookups (idempotent) | key-cache; auto-refresh OK |
| **Trigger formula** (`recalcWhen=DEFAULT`, `gristTypes.ts:234`) | on record add + when `recalcDeps` change | writes tied to row events | key-dedup + **suppress** `use_current_time` |
| **Automation `CapAction`** (`_grist_Triggers`, `schema.ts:166`) | on row add/update, server-side, queued | writes / notifications, with UI | trigger queue (native, clean) |

### 5.1 Phase 2 — trigger formulas as the write path

A trigger formula is a *data* column (`isFormula=false`) carrying a
formula that runs on record-add or watched-field change, writing its
(editable) cell. That is Grist's own `onChange`: event-scoped, once per
event, purpose-built to compute-and-write. A `CALL` in write mode here
gives **one data event → one keyed cap call → one cell write**, with no
auto-refresh re-firing. This is the natural home for side-effecting
tools (e.g. `=CALL("grist-other.v1","append_row",{…})`) and avoids the
"writes in cell formulas are awkward" problem entirely (cell formulas
recompute unpredictably; trigger formulas don't).

### 5.2 Phase 3 — a `CapAction` in the automations engine

Grist has a real server-side event→action engine — `_grist_Triggers`
(`schema.ts:166`: `eventTypes`, `watchedColRefList`, `isReadyColRef`,
`condition`, `actions`) plus `Triggers.ts` / `DocApiTriggers.ts` /
`WebhookQueue.ts` (detect row changes from the action bundle, ready-gate,
enqueue, deliver with retries), and a client UI gated behind
`Features.automations` (`AutomationsPageEntry.ts`, `AutomationStatus.ts`).

But its action types are limited:

```ts
// app/common/Triggers.ts:138
export type TriggerAction = WebhookAction | EmailAction;
```

The cleanest long-term home for side-effecting cap calls is a **new
`TriggerAction` variant** — `type: "tool"` (a `CapAction`) — that dials
a brokered cap when a trigger fires. It reuses the entire trigger
machinery (detection, ready-gating, queue, retries, UI) and gets
fire-once **for free** from the queue (one event per row change), with
**no `use_current_time` gotcha** because it never enters the formula
recompute path. Cost: it touches more surface (the action union +
`Triggers`/`WebhookQueue` + UI + the `automations` feature flag), and
the automations UI is nascent in this Grist version.

## 6. Security analysis

- **Sandbox isolation unchanged.** The CPython data engine keeps zero
  network and zero caps; gvisor stays as-is. Every privileged action is
  a brokered cap call made by trusted Rust (the bridge), never by the
  sandbox.
- **No new egress.** The grain's netns still has only `lo` up
  (`start.sh`). Node↔bridge is loopback; bridge→tool is the existing
  session socket to platformd. Outbound reach is exactly the set of
  powerbox-granted caps — nothing more.
- **Audit & attribution.** Every `CALL` traverses the caretaker
  membrane (sever check + audit row + lazy-resolve + session-scoped
  principal), so formula-initiated tool use shows up in the same audit log as
  agent and script tool use, attributed to the grist grain's principal.
- **Least authority.** A doc can only call caps explicitly granted to
  *its* grist grain. Revoking the grant (sever) instantly kills the
  formula's reach, mid-recompute.
- **Side-effect containment.** Reads in cell formulas are idempotent and
  key-cached. Writes are confined to surfaces with event semantics
  (trigger formulas / automations) and deduped by key, so recompute
  storms cannot multiply effects.

## 7. Concrete patch points

| Layer | File | Change |
|---|---|---|
| Formula fn | `sandbox/grist/functions/info.py` (next to `REQUEST`, :706) | add `CALL(iface, method, args, *, write=False)`; build deterministic `key`; route through `engine._requesting`; in write mode skip the time-refresh path |
| Engine | `sandbox/grist/engine.py` (:909 `_requesting`) | parameterize the `use_current_time()` call so write-mode `CALL` opts out; thread a "kind" tag so Node can distinguish `request` vs `tool` |
| Node export | `app/server/lib/ActiveDoc.ts` (:3428 `exports`) | add `callTool: (key, {iface,method,args}) => this._toolCalls.handle(...)`; cache like `DocRequests` |
| Node client | new `app/server/lib/ToolCalls.ts` (mirror `Requests.ts`) | dedupe/cache by key; POST to the bridge's loopback control endpoint; feed result back via `RespondToRequests` |
| Bridge | `platformd-rs/crates/apps/grist-bridge/src/main.rs` | add a loopback HTTP control server; build a grain-scope `CapSet` from `ctx.requires`; dispatch via `darude_runtime::introspect` (reuse code-exec's pattern, `code-exec/src/main.rs:82` `CapSet`) |
| Manifest | `apps/grist/*` (manifest + `start.sh`) | declare any static `requires`; document the powerbox-grant flow; pass the control-port env |
| Phase 3 | `app/common/Triggers.ts:138`, `Triggers.ts`/`WebhookQueue.ts`, automations UI | add `CapAction` to the `TriggerAction` union and wire it through the queue |

## 8. Open questions

1. **Control channel shape.** Loopback HTTP (symmetric with the bridge's
   existing reqwest usage) vs. a dedicated UDS. HTTP is simplest and
   matches the current trust model; revisit if framing/streaming needs
   grow.
2. **Cache lifetime & busting.** Cell-formula reads want a refresh story
   (REQUEST uses the time-tick); we likely want an explicit
   `CALL(..., nocache=True)` or a key that incorporates a user-bumped
   token, instead of unconditional time-based polling.
3. **Schema discovery on the bridge.** `requires` carries schema bytes;
   confirm they're always populated for powerbox-granted caps (vs. only
   the static-requires path), since `introspect` needs them.
4. **Streaming / large results.** Cells hold bounded values; large tool
   outputs (e.g. a fetched document body) may need attachment storage or
   truncation, as `REQUEST().content` already implies.
5. **Concurrency & ordering.** Multiple deferred `CALL`s in one bundle
   are fine (batched), but write-mode ordering guarantees across columns
   need a spec.
6. **`automations` maturity.** Assess whether the Phase-3 UI is
   complete enough this Grist version to host `CapAction`, or whether
   Phase 2 (trigger formulas) is the practical write surface for now.

## 9. Phasing

- **Phase 1 — read-only cell-formula `CALL`.** Proves the whole
  vertical: Python builtin → `call_external`/`_requesting` → `callTool`
  export → bridge `CapSet`/`introspect` → brokered cap → response into a
  cell. Lowest risk; immediately useful (`=CALL("web.fetch.v1","fetch",{…})`).
- **Phase 2 — trigger-formula writes.** Add write mode (the
  `use_current_time` opt-out) and document trigger formulas as the write
  surface. Fire-once per data event.
- **Phase 3 — `CapAction` automations.** Extend the `TriggerAction`
  union and the trigger/queue/UI for the full "Apps Script automations"
  experience.

Phase 1 validates the cap-bridging seam cheaply before touching the
heavier trigger/automation machinery.

## 10. Implementation status (Phase 1)

Phase 1 — read-only cell-formula tool calls — is implemented end to end.
The formula surface is the **`TOOLS` namespace**, with `CALL` as the
underlying primitive:

```
=TOOLS.web.fetch(url="https://example.com")          # preferred
=CALL("web", "fetch", {"url": "https://example.com"}) # primitive
```

`web` here is the cap's **handle** — the offer label (per-offer override,
else the source grain name), *not* the interface name. Addressing by
handle is what lets two caps of the same interface coexist.

**What landed**

- **`TOOLS` namespace + `CALL` + `LISTTOOLS`** in
  `sandbox/grist/functions/info.py` (uppercase, so they auto-export as
  builtins). `TOOLS.<handle>.<method>(**kwargs)` is a live, schema-aware
  proxy: `__getattr__`/`__dir__` resolve names from a catalog the host
  introspects from the *currently* offered caps (so a cap shared
  mid-session is usable at once, no usercode rebuild), and each method
  proxy carries a real `inspect.signature` built from the cap's schema —
  which Grist's rlcompleter-based autocomplete surfaces (handles,
  methods, kwarg names). Calling a method lowers to `CALL(handle, method,
  kwargs)`, which builds a deterministic `key`, tags the request
  `{"_grist_tool": {handle, method, args}}`, and routes through the
  engine's existing `_requesting` defer/reevaluate machinery (the same
  path `REQUEST()` uses). `LISTTOOLS()` returns the catalog as data.
  Shipped as `apps/grist/patches/02-darude-tool-calls.patch`.
- **Catalog delivery**: the proxy fetches the catalog synchronously via
  `sandbox.call_external("getDarudeToolCatalog")` (the same module-level
  seam `_requesting` uses for `request`). Node registers that export
  (`ActiveDoc.ts` sandbox `exports`) → `DocRequests.getToolCatalog()`,
  which asks the bridge to `describe` its live registry over the tool
  socket. Tests override the catalog source via
  `info.set_tool_catalog_for_test`.
- **Node routing** in `app/server/lib/Requests.ts`: `DocRequests`
  detects `_grist_tool` and forwards `{handle, method, args}` over the
  bridge tool socket instead of doing an HTTP fetch, caching the JSON
  reply as-is (no base64 `content` juggling). Same patch.
- **Bridge outbound** in `platformd-rs/crates/apps/grist-bridge/src/main.rs`:
  a Unix-socket server on the LocalSet dispatches each call generically
  via `darude_runtime::introspect::dynamic_call` (+ `json_to_value` /
  `value_to_json`) — reusing exactly the code-exec mechanism, no
  per-method marshalling. The `ToolRegistry` is built from caps **offered
  into the grain** over `accept_cap.v1` (see Wiring), not from the session
  `requires` set.
- **Wiring**: the grist manifest (`apps/grist/darude.app.yaml`) opts into
  `hooks: { accept_caps: true }` — the tool inlet — alongside `api: grist.v1`, and
  `start.sh` exports `DARUDE_GRIST_TOOL_SOCK` for both the Node worker and
  the bridge. The owner powerbox-offers a cap (e.g. web.fetch) into the
  grain; it arrives at the bridge's `accept_cap` as an `OpaqueCap` and
  becomes callable from formulas. No tool interface is named at compile or
  manifest time — the **same** channel the agent's chat grain uses.

**Deviations from the sketch above**

- **Transport is a Unix socket, not loopback HTTP.** The bridge's capnp
  caps are `!Send`; an axum/hyper server would force `Send` handlers and
  a channel hop. A newline-delimited-JSON UDS server on the same
  LocalSet keeps cap dispatch on the thread that owns the caps — simpler
  and dependency-free. (§3.1's "loopback HTTP" → UDS.)
- **This grain runs `GRIST_SANDBOX_FLAVOR=unsandboxed` (bwrap), not
  gvisor.** The `call_external` seam and the "sandbox has no caps; the
  host makes the call" property hold identically regardless of flavor —
  the isolation argument in §2/§6 is unchanged.
- **Cap set is fully dynamic** (was statically mapped via a
  `TOOL_REQUIRES` table + typed `requires.get` + manifest `requires:`
  slot). Tool caps now arrive over `accept_cap.v1` as `OpaqueCap`s
  carrying their interface id + CGR schema bytes on the wire, exactly like
  the agent's tool caps. The bridge keys its registry by **handle** —
  minted by the shared `darude_runtime::tool_names` helper (the same one
  the agent's LLM tools and Monty scripts use, so a cap is named
  identically across surfaces): the offer label, falling back to the
  interface name. So a
  formula addresses a cap as `TOOLS.<handle>` / `CALL("<handle>", …)` and
  two caps of the same interface offered under different labels don't
  collide. When several caps share a base handle — typically one grain
  offering several interfaces, all labelled with that grain's name — each
  is qualified by interface (`docs_web_fetch_v1` / `docs_grist_v1`) rather
  than numbered, so handles stay stable and self-describing; a per-offer
  override label is the clean way to pick your own. Dispatch is generic
  via introspection. Adding a tool =
  **nothing** in the bridge or manifest; the owner just offers the cap in.
  The bridge also answers a `{"op":"describe"}` line on the tool socket
  with the handle/method/param catalog that drives the `TOOLS` namespace
  and its autocomplete. (This is the "next increment toward fully-dynamic
  grants" the earlier draft anticipated — realized via the offer/accept
  channel rather than by widening `SessionRequires`.)

**Known limitations** (by design, addressed later)

- Tool caps are captured from the most recent session (last-write-wins);
  robust cap-lifetime handling across session churn is future work.
- Errors are cached alongside results for the calculation's lifetime,
  matching `REQUEST()`'s behavior.

## 11. Implementation status (Phase 2 — writes)

Phase 2 — side-effecting `CALL(..., write=True)` for trigger formulas —
is implemented (same `02-darude-tool-calls.patch`):

```
# in a trigger formula on a column that recalcs on record-add:
TOOLS.mailer.send(to=$Email, write=True)        # or CALL("mailer", "send", {"to": $Email}, write=True)
```

**What landed**

- **The auto-refresh opt-out** (`sandbox/grist/engine.py`):
  `_requesting` gained a `poll=True` parameter and only registers the
  current-time dependency (`use_current_time()`) when `poll` is set.
  `REQUEST()` and read-mode `CALL` are unchanged; write-mode passes
  `poll=False`, so a write never re-fires on the clock. The deferred
  re-evaluation that delivers the response is driven by the recorded
  request `deps`, not by the time node, so the response still arrives
  exactly once regardless of `poll`.
- **`write=True`** (`sandbox/grist/functions/info.py`): selects
  `poll=False` and folds the current cell identity
  (`engine._current_node` + `_current_row_id`) into the request key.
  That stops the within-batch dedup from collapsing identical-argument
  writes on *different rows* into one call (each row must fire its own
  side effect) while keeping the key stable across a single cell's
  defer→re-evaluate cycle (so that cell still fires exactly once).

**Why trigger formulas, and the fire-once argument**

A plain cell formula recomputes on every dependency change, so a side
effect in one is unpredictable. A **trigger formula** is a data column
that recalculates only on record-add or when watched fields change
(`RecalcWhen.DEFAULT`, `gristTypes.ts:234`) and writes its own cell —
Grist's native `onChange`. With `write=True`:

1. on the data event the trigger fires, `CALL` defers (cell unsaved),
   the host makes the cap call exactly once (keyed per cell), responds;
2. the trigger re-evaluates, gets the cached response, writes the cell;
3. with no time dependency registered, nothing re-fires it until the
   next data event.

`_request_responses` and the file cache are both cleared once the batch
settles, so a *later* event on the same row re-fires correctly (same key,
but the cache is gone) — fire-once *per event*, not fire-once-ever.

**Not yet done / caveats**

- `write=True` is not *enforced* to be inside a trigger formula — the
  engine doesn't expose column kind to a formula function cleanly, so
  the guidance is documentation, not a guard. Using it in a plain cell
  formula will fire once per recompute event (no clock re-polling, but
  still more often than a trigger formula). A later guard could reject
  writes from non-trigger columns.
- No live end-to-end run (same constraint as Phase 1): the engine change
  and `write` path are verified by syntax check + clean patch apply;
  exercising an actual trigger-formula write needs a built grist-core.

**Verification**: the bridge builds (`cargo build -p darude-grist-bridge`,
debug + release); the patch applies cleanly after `01` on a clean
v1.7.14 tree; `info.py` parses. A live end-to-end run needs a built
grist-core + a running platformd with a web.fetch grant, which isn't
exercisable from the patch tree alone.

## 12. Implementation status (Phase 3 — automation `CapAction`)

Phase 3 — fire a cap call server-side when a trigger fires, no formula
needed — is implemented (same `02-darude-tool-calls.patch`). It plugs
into Grist's existing trigger/automation engine rather than the formula
path, so it gets the queue's native fire-once-per-event semantics for
free (no `use_current_time` knob).

**What landed**

- **A third `TriggerAction` variant** (`app/common/Triggers.ts`):
  ```ts
  interface CapAction extends ActionBase {
    type: "tool"; handle: string; method: string; args?: Record<string, any>;
  }
  type TriggerAction = WebhookAction | EmailAction | CapAction;
  ```
  Unlike `WebhookAction`, it carries **no secret** (the cap is held by
  the grain, not a stored URL/token), so it skips the home-DB secret
  machinery entirely.
- **The generated checker** (`app/common/Triggers-ti.ts`): added
  `CapAction` to the runtime `TriggerAction` union and the type suite, so
  `DocTriggers`' `TriggerActionTI.check(action)` accepts tool actions and
  emits one event per triggered row (the event loop is type-agnostic).
- **A `"tool"` executor** (`app/server/lib/ActiveDoc.ts`): registered on
  the existing `ComposedActionQueue` next to `webhook`/`email` —
  `actionRoute.use("tool", events => this._requests.handleToolActions(events))`.
- **Dispatch** (`app/server/lib/Requests.ts`): `handleToolActions`
  resolves per-row args (addressing the cap by `handle`) and calls each through the **same**
  `callToolSocket` → bridge → `dispatch_tool` path that `=CALL()` uses.
  `ActionPayloadMap` gained `tool: CapActionPayload` so the registry is
  type-checked.
- **Per-row args**: `resolveToolArgs` substitutes string values of the
  form `"$ColId"` from the triggering record (mirroring `EmailAction`'s
  `dynamicTo` and Grist's `$col` convention), recursing through nested
  objects/arrays.

**Why this path (vs. trigger-formula writes)**

The automations queue already detects row add/update, ready-gates,
batches, and produces exactly one event per row per change — so
fire-once is structural, with none of Phase 2's recompute subtleties.
Tool actions are fire-and-forget side effects (no cell to write back to):
results are logged, and a failed call is logged without blocking the rest
of the batch.

**Not yet done / caveats**

- **No retries / status UI for tool actions.** Webhooks get retry+usage
  tracking via `WebhookQueue`; the `tool` executor is a simpler direct
  dispatch. Routing tool actions through a retrying queue is future work.
- **No automations editor UI** for authoring a `CapAction` — it's
  created via the trigger API (`_grist_Triggers.actions` JSON). The
  `Features.automations` UI would need a tool-action form.
- Same live-run caveat: verified by clean patch apply + the bridge
  harness covering the shared `dispatch_tool` path; an actual
  trigger→cap fire needs a built grist-core.

## 13. Testing

Two automated layers, wired into CI as `.github/workflows/grist-tool-surface.yml`:

- **Bridge tool-dispatch (Rust)** — `cargo test -p darude-grist-bridge`
  (`crates/apps/grist-bridge/src/main.rs` test module). Covers generic
  `dispatch_tool` marshalling through a real `web.fetch.v1` stub,
  unknown-tool/method errors, a full `serve_tool_socket` UDS round-trip,
  handle-keyed registry building from an `accept_cap` offer (including the
  same-grain-multiple-interfaces case), and the `describe`
  op's handle/method/param catalog — the exact wire protocol the Node
  side speaks. The shared handle helper itself is unit-tested in
  `darude-runtime` (`tool_names`), and is what the agent and code-exec
  surfaces use too.
- **`CALL()` / `TOOLS` data engine (Python)** — `apps/grist/test.sh`
  applies the patches to a pinned grist-core and runs
  `sandbox/grist/test_tool_calls.py` against the **real** formula engine
  (no Node build needed). It drives the genuine
  defer → `RespondToRequests` → resolve cycle and asserts:
  - read-mode tool calls dedupe identical calls to one request that both
    rows depend on, then resolve to `response["result"]`;
  - `write=True` keys per cell, so identical-argument calls on
    different rows produce *distinct* requests (one side effect per row);
  - an `{error}` response surfaces as a cell error;
  - `TOOLS.<handle>.<method>(**kwargs)` lowers to a handle-addressed
    deferred call, with `dir(TOOLS)` / `inspect.signature` reflecting an
    injected catalog, and `LISTTOOLS()` returning it;
  - **end-to-end autocomplete**: `engine.autocomplete("TOOLS.web.", …)`
    surfaces the live handle's methods through Grist's own rlcompleter.

  Run locally with `apps/grist/test.sh` (clones grist-core + builds a
  venv on first run; both persist under `dist/grist-core-test`).

**What these cover vs. don't.** Together they exercise both ends of the
formula path — the Python that emits the tagged request, and the Rust
that dispatches it — meeting in the middle at the JSON line protocol that
both sides are tested against. Still unexercised end-to-end: the Node
glue in `Requests.ts` (the socket client + `DocRequests` routing) and the
Phase-3 TypeScript (`WebhookQueue`/`ActiveDoc`/`Triggers`), which need a
full grist-core build to run; their correctness currently rests on review
plus the contract being pinned from both sides.
