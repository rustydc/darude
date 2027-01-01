# Tool-calling conventions: one cap, lowered to every surface

A darude capability is a single capnp interface. The *same* call —
`web.fetch.v1`'s `fetch` — is expressed differently depending on **where**
it's invoked: an LLM emits a JSON tool call, a script calls a method, a
spreadsheet writes a formula, an automation stores a JSON record. Each of
these is a **lowering** of the same underlying capnp method dispatch, and
they all bottom out in one place: `darude_runtime::introspect::dynamic_call`,
behind the broker membrane (sever check + audit + bind).

This doc is the cross-surface reference. For the Grist-specific design and
status, see `grist-tool-surface.md`; for the agent→cap path, see
`agent-call-flow.md`.

The [grain API review](grain-api-audit.md) lists the available providers
and shows how to delegate individual objects from Relay, Projects,
Calendar and Jot in CapsScript.

## The canonical cap

Every example below calls this one interface (`schemas/web-fetch-v1.capnp`):

```capnp
interface WebFetchV1 {
  fetch @0 (req :FetchRequest) -> (resp :FetchResponse);

  struct FetchRequest {
    url      @0 :Text;
    maxBytes @1 :UInt32;   # 0 = provider default (64 KiB)
  }
  struct FetchResponse {
    status      @0 :UInt32;  # HTTP status; 0 if the request failed
    contentType @1 :Text;
    body        @2 :Text;
    error       @3 :Text;    # non-empty on transport/decode failure
    truncated   @4 :Bool;
  }
}
```

## Three conventions shared by *all* surfaces

0. **The first doc paragraph is the description.** Schema doc comments
   travel in the schema bytes themselves (the build injects the
   source-extracted comments into each CGR's `sourceInfo` —
   `crates/schema-docs`), and every lowering reads them: the **first
   paragraph** of a method's comment block becomes the LLM tool
   description and the editor-completion detail; the first paragraph of
   a field's block becomes the param's JSON-Schema `description`. So
   write it as a 1–2 sentence **caller-facing summary** — what the
   method does and when to reach for it, ≤250 chars reflowed (the build
   warns above that) — and demote design rationale, wire mechanics, and
   edge-case discussion to paragraph two onward, where hover and the
   source reader still get them but prompts don't pay for them.
   Paragraph breaks inside a block are a `#`-only line; an *empty
   source line* detaches the whole block from its declaration, so keep
   blocks contiguous.

1. **Single-struct unwrap.** A method shaped `m (req :T) -> (resp :U)` is
   addressed by `T`'s **inner fields** directly, and the result reads back
   as `U`'s inner fields — the ubiquitous `(req :…)/(resp :…)` wrapper is
   peeled off so callers stay idiomatic. So `fetch` takes `url` / `maxBytes`
   (not a nested `req`), and returns `status` / `body` / …. Multi-field
   params/results map field-for-field. One implementation,
   `darude_runtime::call_shape`, used by every surface — agent tools, the
   shell console, code-exec's Monty, Node-RED and Grist — so they can't
   drift. Tool descriptions and the console show the resulting signature
   (`call_shape::signature`), e.g. `fetch(url: str, maxBytes: int) -> …`.
2. **Schema-directed JSON.** Where args arrive as JSON (every surface except
   the typed capnp call itself), they're coerced against the method's param
   schema — int vs uint vs float, nested structs, enums by name or ordinal —
   by `json_to_value`. Caps inside params/results lower to **cap-ref
   strings** (e.g. `cap://rustpad` — handle-named, stable across turns;
   see docs/agent-tool-stability.md), never inline objects.
3. **The universal cap surface.** Every membraned cap answers cap.v1
   (`describe` / `attenuate` / `save` / `forget` / `drop`) without any
   schema declaring it — the caretaker implements it, so synthesized
   interfaces get it for free (docs/grain-abi-v2.md). Script-side, the
   driver puts these on every cap dataclass with schema-first
   precedence (a cap's own method of the same name wins):
   `await lens.save()`, `narrowed = await sheet.attenuate(rights=[...],
   tag="alice")`. `attenuate`'s child serves the parent's interface —
   the driver re-brands the returned cap accordingly.
4. **The OpaqueCap result shape.** A result struct of exactly one
   capability field plus `interfaceId :UInt64` and `schema :Data`
   (optionally `found :Bool`) is a cap traveling *with its schema* —
   `Self.get` and capscript's `getFunction` both answer it. Surfaces
   that can hold live caps reify it: the Monty driver loads the inline
   schema, registers the cap, and hands the script **the callable
   object itself** (`None` when `found` is false) instead of a dict
   (`opaque_triple_to_monty`, crates/monty-driver). Note the wire drops
   null pointer fields, so a not-found answer reads back as just
   `interfaceId`/`found` — `interfaceId` is the marker field.

## At a glance

| Surface | How you write the call | Args | Result | Timing | Side effects | Who holds the cap |
|---|---|---|---|---|---|---|
| **capnp** (root) | `client.fetch_request().get().init_req()…` | typed struct | typed struct | async | n/a | the holder |
| **LLM agent** | tool `web_fetch` (handle `web`) | JSON-schema object | JSON text | per model turn | model decides | agent grain (requires + forwarded) |
| **code-exec script** | `web.fetch(url=…)` | Python kwargs | object/dict | sync-feeling | script decides | session requires + per-call tools |
| **Grist cell formula** | `=TOOLS.web.fetch(…)` / `=CALL("web",…)` | JSON dict | value (dict) | defer→resolve, re-polls | read-oriented | grain (powerbox grant) |
| **Grist trigger formula** | `=TOOLS.web.fetch(…, write=True)` | JSON dict | value, fire-once | defer→resolve, no re-poll | **writes**, per data event | grain (powerbox grant) |
| **Grist automation** | `{"type":"tool",…}` record | JSON dict (`$Col`) | logged (fire-and-forget) | on row add/update | **writes**, queued | grain (powerbox grant) |
| **bridge tool socket** | `{"handle","method","args"}\n` | JSON object | `{"result"\|"error"}` | request/reply | n/a (transport) | grist-bridge |

## Per-surface

### 1. capnp — the interface (what everything lowers to)

The source of truth. Every surface below ultimately becomes:

```rust
introspect::dynamic_call(&*hook, interface_id, &method, param_schema, result_schema, &args)
```

dispatched through a broker-minted caretaker. You rarely write this by hand;
it's the common bottom of the funnel.

### 2. LLM agent — a JSON tool call

When a cap is offered to an agent (statically or by sharing it into the
chat), it's lowered to one tool **per method**, named `<handle>_<method>`
(`agent-core`: `format!("{prefix}_{}", m.name)`). The `<handle>` is minted
by the shared `darude_runtime::tool_names` helper (see the note below), so
it matches what the same cap is called in a Monty script or a Grist
formula. The params become a JSON Schema object of the unwrapped param
struct (`tool_schema::lower_method`).

```jsonc
// tool the model sees (cap with handle "web"):
{ "name": "web_fetch",
  "parameters": { "type": "object",
    "properties": { "url": {"type":"string"}, "maxBytes": {"type":"integer"} } } }

// the model emits:
{ "name": "web_fetch", "arguments": { "url": "https://example.com" } }
```

> **Note — one naming rule, every surface.** A cap's handle comes from
> `darude_runtime::tool_names`: the offer label (your per-offer override,
> else the source grain's name), sanitized to a lowercase identifier
> (`My Notes` → `my_notes`), falling back to the interface name
> (`web.fetch.v1` → `web_fetch_v1`). Collisions — one grain offering
> several interfaces — are qualified by interface (`docs_web_fetch_v1`),
> not numbered. The same handle is used as the LLM tool prefix, the Monty
> global, and the Grist `TOOLS.<handle>` / `CALL("<handle>", …)` key. The
> separator is always `_`: dots are invalid in OpenAI/Anthropic function
> names (`^[A-Za-z0-9_-]{1,64}$`) and aren't single identifiers in
> Python/Monty either, so `web.fetch` can't be one flat name — it's
> `web_fetch`.

The result is handed back to the model as JSON text. A cap *returned* by a
method shows up as a cap-ref string the model can pass into a later tool
(e.g. forwarding it into code-exec). Async: one tool call per agent step.

### 3. code-exec script — a Python method call

The cap is injected into the Monty sandbox under a bound name — the same
shared handle (e.g. `web`); the script calls the method with kwargs and
reads the result struct's fields:

```python
resp = web.fetch(url="https://example.com", maxBytes=4096)
if resp.status == 200:
    print(resp.body)
```

Feels synchronous (Monty pauses/resumes around the async cap call). The cap
set is the grain's `requires` plus any caps forwarded on the `run()` call.
Failures raise. This is the most direct surface — arbitrary control flow
around tool calls.

### 4. Grist cell formula — `CALL(...)` (read)

A formula reaches the same cap without the sandbox holding any authority;
the request is delegated to the host (grist-bridge) and the cell resolves
when the result returns.

```python
# in a cell formula (address the cap by its handle):
TOOLS.web.fetch(url="https://example.com", maxBytes=4096)
# equivalently: CALL("web", "fetch", {"url": "https://example.com", "maxBytes": 4096})
# -> {"status": 200, "contentType": "text/html", "body": "...", "error": "", "truncated": false}
```

Returns the result as a cell value (a dict you can index). Read-oriented:
like `REQUEST()`, it caches by argument key and re-polls over time, so use
it for idempotent reads. Errors raise `CallError` → the cell shows an error.

### 5. Grist trigger formula — `CALL(..., write=True)`

Identical syntax with `write=True`, meant for a **trigger formula** (a data
column that recalculates on record-add or watched-field change). The write
flag suppresses time-based re-polling and keys the call per cell, so the
side effect fires **once per data event**, not on every recompute:

```python
# in a trigger formula on a column that recalcs on new records:
TOOLS.mailer.send(to=$Email, subject="Welcome", write=True)  # or CALL("mailer", "send", {...}, write=True)
```

The returned value is written into the trigger column. See
`grist-tool-surface.md` §4–§5 for the fire-once argument.

### 6. Grist automation — a `CapAction` record

A declarative, formula-free side effect: a `tool` action stored in a
trigger's `actions` JSON, fired by the automations queue on row add/update.

```jsonc
{ "type": "tool",
  "handle": "web",
  "method": "fetch",
  "args": { "url": "$Url" } }   // "$Col" values are filled per row from the record
```

String args of the form `"$ColId"` are substituted from the triggering row
(like Grist's `$col` convention). Fire-and-forget: the result is logged, a
failure doesn't block the batch. Fire-once-per-event is native to the queue.

### 7. bridge tool socket — the Grist wire format

All three Grist surfaces (4–6) converge on one line protocol between the
Grist Node process and grist-bridge (`DARUDE_GRIST_TOOL_SOCK`), which the
bridge then lowers to the capnp `dynamic_call`:

```jsonc
// request (one JSON line):
{ "iface": "web.fetch.v1", "method": "fetch", "args": { "url": "https://example.com" } }
// reply (one JSON line):
{ "result": { "status": 200, "body": "...", "...": "..." } }   // or { "error": "..." }
```

This is the lowest darude-specific lowering — below it is only capnp.

## Invariants across every surface

- **Same authority model.** Every call crosses the broker membrane: access
  is checked, an audit row is written, the cap is principal-bound. Revoking
  the grant (sever) kills the call from *all* surfaces at once.
- **Same dispatch.** No per-method marshalling anywhere — args in, results
  out, by walking the capnp schema (`introspect`). Adding a method to a cap
  makes it callable from every surface with no extra code.
- **Same arg/result shape.** The single-struct unwrap and schema-directed
  JSON coercion mean a given method looks "the same" everywhere: `fetch`
  always takes `url`/`maxBytes` and returns `status`/`body`/…, whether typed
  by a script, JSON-schema'd for a model, or dict-passed from a formula.
- **Caps are references, never values.** A cap in params or results is a
  cap-ref string on JSON surfaces and a live capability on typed ones; it is
  never serialized inline.

## Detachable operations

**The wire stays synchronous; long-runningness is a property of the work,
declared by the callee.** Within a turn everything is already concurrent
(the agent loop dispatches a turn's tool calls in parallel), so "async"
only means the interesting thing: *a call that outlives the turn*. Parking
a capnp promise across turns is the wrong mechanism here — promises are
session-scoped, keeping one alive pins both processes awake (defeating
hibernation), and the completion is invisible to the membrane. Instead, an
operation that can genuinely outlive a turn exposes the **detachable
shape** alongside the blocking one, and the model chooses per call:

```capnp
doThing      @N (args…) -> (result…);                      # blocking
startDoThing @M (args…, done :Trigger) -> (runId :Text, …); # detached
```

The contract, modeled by `subagent.v1.start()` (docs/subagents.md):

- `start` returns identifiers immediately (a `runId`, plus whatever names
  the work's home — a conversation id, a job row). Any state those ids
  point at is committed *before* the return.
- The callee `save()`s `done` before accepting — a callback that can't
  survive hibernation fails the call loudly. On completion it fires
  `done` once with `{runId, …, ok, result|error}`; payloads are bounded
  metadata (the callee's own state is the full record), because durable
  delivery persists them and caps can't ride a deferred fire.
- The caller needs no new machinery: an agent mints `done` with its
  `self_notify` tool and re-enters on the fire like any other watch.
- Don't make fast calls detachable. Every detached result costs the model
  an id now plus a full re-entry turn later; sync-in-turn plus the loop's
  existing concurrency is the better contract for anything sub-turn.
