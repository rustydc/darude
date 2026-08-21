# Blobs: binary payloads through the membrane

**Status: built and tested — the shared `Blob` type, parts-based chat messages,
blob-refs with the loop-internal
`blob_view`/`blob_create`/`blob_forget`/`expand` tools,
replay-by-reference (chat attachments and the provider loop), tool-result blob
delivery to the chat and console UIs, both provider adapters (Anthropic
Messages, OpenAI Responses) including PDF sibling rendering and vendor replay,
and the sandbox surfaces (code-exec `blobs` in/out, workspace
`readFile`/`writeFile`). Covered by unit tests in agent-core, both providers,
code-exec, and workspace-init; the gVisor e2e validates the platform around it
but does not yet drive an attachment end-to-end (see Future work).**

A platform-wide convention for moving binary data — images, PDFs, text files,
arbitrary bytes — between grains, LLM agents, sandboxes, and UIs, without ever
asking a language model to carry the bytes itself. The design rhymes
deliberately with cap-refs (docs/tool-calling-conventions.md): the model
handles small stable *ids*, and the loop that hosts it resolves ids to
payloads at the boundary.

## Why

Three pressures meet here:

- **Models can't carry bytes.** A tool result containing a 2 MB JPEG must
  reach the model as a vision block once, not be re-serialized into JSON text
  or (worse) round-tripped through the model's output when it wants to pass
  the image to another tool. The model needs a *name* for the payload.
- **The membrane must hold.** Payloads move between grains as capnp `Data`
  over caretaker-wrapped caps — audited, severable, attenuable like any other
  call. Nothing here adds a side channel; a blob is just a struct in a normal
  method result.
- **Providers differ, the platform shouldn't.** Anthropic wants base64 source
  blocks and rejects documents inside `tool_result`; OpenAI wants data-URLs
  and `input_file` items. Every vendor quirk is absorbed in the provider
  adapters behind agent-core's neutral types, so grains, schemas, and the
  agent loop are provider-blind.

## The Blob type

`schemas/blob.capnp` — three fields, no envelope:

```capnp
struct Blob {
  mimeType @0 :Text;
  fileName @1 :Text;   # advisory, may be empty
  data     @2 :Data;
}
```

Everything that moves binary through the platform speaks this one struct:
`llm.chat.v1` message parts and `SeedBlob`s, `web.fetch.v1` binary responses,
photoprism thumbnails/downloads/uploads, `code.exec.v1` blobs in and out,
`workspace.v1` readFile/writeFile. Bridge crates get it via the wire crate's
`crate_provides` mapping (crates/wire/build.rs), so the capnp type identity is
shared, not duplicated per schema.

Two recognition mechanisms hang off the type, both intentionally structural:

- **Schema-side (params):** the JSON-Schema lowering tags any struct whose id
  equals `blob_type_id()` with `x-blob: true`
  (crates/runtime/src/tool_schema.rs). Consumers then choose a rendering: the
  console keeps the object shape and shows a file picker; the agent loop's
  `blobify_schema` (agent-core) rewrites `x-blob` nodes — at any nesting depth
  — into a plain string schema documented as "a blob:// id".
- **Value-side (results):** `try_extract_blob` (agent-core) matches any result
  struct that is *exactly* `{mimeType :Text, fileName :Text, data :Data}`,
  the same trick as `is_opaque_cap`. No annotations needed at runtime; a new
  grain that returns a `Blob` in any position — top level, in a list, nested —
  gets full agent/UI treatment for free.

That "for free" property is the payoff of the whole design and worth
preserving: when workspace `readFile` was added, the agent side needed zero
changes.

## Blob-refs and the registry

Inside one agent request (`agent()` / `agentStream()`), the loop keeps a
`blob_registry: HashMap<String, Part>` in `AgentState`. Ids are minted by
`register_blob` as `blob://N` from a per-request counter; callers may also
pre-register payloads under ids of their own choosing (see Replay by
reference). The base system prompt teaches the model the contract: *pass the
id string wherever a tool parameter takes a blob — never try to reproduce the
bytes yourself.*

The lifecycle, in one place (all in crates/agent-core/src/lib.rs):

- **Mint** — every payload the loop encounters gets registered: user-turn
  attachments, tool-result blobs pulled out by `try_extract_blob`,
  caller-seeded blobs, and text the model itself wrote via `blob_create`.
  Registration is what makes an id passable; whether the *bytes* also reach
  the model is a separate, size- and type-dependent decision (see the policy
  table).
- **Resolve** — `json_to_field_value` recurses through a call's arguments
  against the method's capnp schema. A string sitting where the schema wants a
  `Blob` struct is looked up in the registry and synthesized into
  `{mimeType, fileName, data}`; a string where the schema wants a raw
  `Capability` or `OpaqueCap` resolves via the cap registry the same way.
  Because the resolution is schema-driven and recursive, `List(NamedBlob)`
  params (code-exec) and any future nesting work without special cases.
- **Track** — `blob_locations` records where a payload's bytes physically sit
  in the conversation (`UserPart{turn, part}` or `ToolBlob{turn, blob}`), so
  they can be surgically removed later. Ref-only payloads (large text,
  seeds) have no location — there are no inlined bytes to remove.
- **Forget** — `blob_forget` removes the registry entry, records the id in
  `forgotten_blobs` (so a later use errors with "you forgot this" instead of a
  confusing unknown-ref), and blanks the bytes in place: user parts become a
  `[attachment … removed from view]` text note, tool blobs get `data.clear()`.
  Blanking in place keeps indices valid; the provider adapters skip
  empty-data blobs at render time (`blob_is_blank`), so from the next model
  step on the payload costs nothing.

The registry is strictly per-request. Durability across turns is the caller's
job, by re-seeding (next section) — the loop stays stateless between calls,
same as it is for caps.

## Loop-internal tools

Four tools are handled by the loop itself rather than dispatched through a
cap (`Builtin` in agent-core). They share the tool list with lowered cap
methods but never produce audit rows — they touch nothing outside the
request's own state. Turns that only call builtins don't consume `max_steps`
(they're introspection, not work); a separate iteration cap
(`max_steps * 2 + 8`) still bounds the loop.

- **`blob_view(ref, offset?, limit?)`** — one namespace, mime-dispatched.
  Text (`Part::is_texty`: `text/*` plus JSON/XML/YAML/TOML/JS/CSV) returns a
  UTF-8 byte window in the result JSON (`offset`/`limit`, default 32 KiB,
  char-boundary-safe) with `totalBytes`/`truncated` so the model can page.
  Images and PDFs are *attached* to the tool result so the model actually
  sees them (≤ 4 MiB, else an error advising a smaller fetch). Other types
  error but remind the model the ref is still forwardable.
- **`blob_create(text, mimeType?, fileName?)`** — the inbound half of the
  contract, and the *only* way the model authors a payload. `text` is stored
  verbatim as UTF-8 under a fresh id (mime defaults to `text/plain`), so a
  model can compose a config file and `writeFile` it, hand a brief to a
  subagent, or feed a script into code-exec — none of which was expressible
  when every blob param could only name a payload that already existed.
  Registered ref-only, like a caller seed: the content is already in context
  as the model's own tool call, so there is nothing to inline and no location
  to track.

  The one refusal is **non-text mime**, which points at code-exec instead:
  the design's whole premise is that models don't carry bytes, and a
  base64/hex `encoding` param would be a standing invitation to transcribe
  them — a hallucinated character mid-string corrupts silently, with no error
  anywhere. Binary authorship stays with the sandboxes, which return real
  bytes through `returnBlobs`.

  Empty `text` is *not* refused: it is a real payload, and `writeFile` of it
  is how a `.gitkeep` gets made or a file gets truncated. It survives as one,
  too — the blank-payload rules elsewhere don't reach it. `blob_is_blank`
  (provider-side) filters forgotten blobs out of *conversation replay*, and a
  `blob_create`d blob is ref-only, so it is never in the conversation to be
  filtered; param resolution reads the registry straight into the capnp
  struct, with no emptiness test on the way. What is genuinely asymmetric is
  the *return* leg: `try_extract_blob` reads empty `data` as an unset field,
  so an empty file read back arrives as `null` rather than as an empty blob.
  That predates this tool and applies to any empty file however it was made.
- **`blob_forget(ref)`** — the context-budget release valve, semantics above.
- **`expand(handle)`** — lazy tool loading. When the granted caps lower to
  more than `DEFAULT_LAZY_TOOL_THRESHOLD` (24) tools, methods are parked in
  `pending_tools` per cap handle; the model sees the handle list in its
  preamble plus `expand`, and pulls in a grain's methods only when it needs
  them. At or under the threshold everything inlines up front — an expand
  round trip costs more than small schemas save. Not blob-specific, but it
  shipped with this work because attachments motivated it: every pasted image
  adds registry pressure, and big grant sets flood every model call.

`blob_view`, `blob_create` and `blob_forget` are added whenever the request
involves any blobs or tools; `expand` only in lazy mode.

## What the model sees, when

The policy question — inline the bytes eagerly, or hand the model a ref and
let it pull? — is decided per payload:

| Payload | Policy |
| --- | --- |
| User attachment, image/PDF | Inline eagerly on the attaching turn (vision/document block) + registered, location-tracked; a note states its id |
| User attachment, text ≤ 32 KiB | Inline (decoded, filename-headed) + registered |
| User attachment, text > 32 KiB | Ref-only: replaced by a note naming the id; model reads slices via `blob_view` (the user usually wants big files worked *on*, not read whole into context) |
| Tool-result blob, text ≤ 32 KiB | Decoded straight into the result JSON (`{blobRef, fileName, mimeType, text}`) |
| Tool-result blob, text > 32 KiB | Ref-only note in the JSON |
| Tool-result blob, image/PDF ≤ 4 MiB | Attached to the tool result + placeholder in the JSON naming the id |
| Tool-result blob, image/PDF > 4 MiB | Ref-only: "too large to show; request a smaller size, or forward the id" |
| Tool-result blob, other mime | Ref-only: "not viewable here; forwardable" |
| Empty-data Blob field (e.g. text web-fetch response) | `null` — an unset optional, not a payload |
| Caller seed (`AgentRequest.blobs`) | Registered only; the caller states the id in message text |
| Model-authored (`blob_create`) | Registered only; the text is already in context as the call's own arguments |

Constants (agent-core): `TEXT_INLINE_BYTES` = `TEXT_VIEW_DEFAULT_LIMIT` =
32 KiB, `MAX_TOOL_BLOB_BYTES` = 4 MiB, `DEFAULT_LAZY_TOOL_THRESHOLD` = 24.
Elsewhere: basic-chat caps uploads at 8 MiB × 8 attachments; workspace
`readFile` caps at 16 MiB; web-fetch caps a binary response at
`MAX_TOOL_BLOB_BYTES` exactly, so it declines only what the loop would
refuse to show anyway (its separate 1 MiB `maxBytes` ceiling bounds *text*
bodies, which compete for context in a way a ref does not); mime is
normalized (`split(';')`, lowercased) before any dispatch.

## Provider rendering

agent-core hands each provider a neutral conversation (`Turn`s whose user
parts and tool results carry `Part`s); the adapter owns the vendor shape.
The rules are mirrored across both adapters so tool behavior is
provider-independent:

|  | Anthropic (Messages) | OpenAI (Responses) |
| --- | --- | --- |
| Image part | base64 `image` source block | `input_image` data-URL |
| PDF part (user msg) | `document` block (+`title`) | `input_file` (+`filename`) |
| Text-file part | text block headed `--- name (mime) ---` | `input_text`, same header |
| Tool-result text/image | nested in `tool_result` content | nested in `function_call_output` parts |
| Tool-result PDF | **sibling** `document` block in the same user message, after the `tool_result` | **sibling** `user` message with `input_file`, right after the `function_call_output` |
| Blanked (forgotten) blob | skipped (`blob_is_blank`) | skipped |
| Assistant replay | verbatim `vendor` content blocks (thinking/signature preserved) | verbatim `vendor` output items (encrypted `reasoning` preserved) |

The sibling rule exists because neither vendor accepts documents nested in a
tool result; the result's JSON text carries the `blob://` id, which is what
ties the sibling block back to the call for the model. The `vendor` payload on
assistant turns is the same opacity trick applied to reasoning state: each
provider stashes its own verbatim response fragment on the neutral turn and
replays it untouched on the next step.

Anything a provider can't render degrades to an in-band text note — never a
dropped part, never an error.

## Replay by reference

Bytes should cross the wire once per conversation, not once per turn.

- **basic-chat → provider** (crates/apps/basic-chat/src/main.rs,
  `seed_prior_attachments`): on the agent send paths, attachments on every
  message *except the newest* are stripped from the message parts and shipped
  as `AgentRequest.blobs` (`SeedBlob{id, blob}`), with a note in the message
  text naming the id where the attachment sat. Ids are content-addressed —
  `blob://f<fnv1a64(base64)>` — so the same file keeps the same id across
  turns (the model's earlier replies stay coherent) and identical attachments
  dedupe into one seed. The newest message's attachments stay inline:
  agent-core registers and eagerly shows those itself. Plain `chat()` has no
  registry, so there attachments always inline.
- **inside one request** (provider loop): an attachment is inlined on its
  turn; on later steps of the same request the conversation replay carries it
  until/unless the model `blob_forget`s it.

The two layers compose: a photo pasted three turns ago costs one `SeedBlob`
per request until the model views it, and nothing at all once forgotten.

## Delivery to humans

The model isn't the only consumer — the user should see what the agent saw.

- `llm.chat.v1 Step.blobs` and `ToolEvent.blobs` carry each tool result's
  payloads (named by the `blob://N` placeholders in the result text), so both
  the final step trace and the live event stream deliver them.
- basic-chat persists them (`blobs` column on steps, `attachments` on
  messages, base64 in SQLite) and renders images inline / other types as
  download chips, both in messages and in the live tool badges.
- The console (crates/platformd/src/rpc/console.rs + shell console.js) wraps
  Blob results as `{"$blob": …}` for preview/download, and renders `x-blob`
  params as file pickers — the console keeps the object form that the agent
  path rewrites to refs.

## Sandbox surfaces

- **code-exec (Monty)** — `run(script, tools, blobs :List(NamedBlob))`. Each
  named payload appears in the script's always-present `blobs` global as
  `blobs[name] = {"mimeType", "fileName", "data"}` with `data` as Python
  bytes — deliberately the same dict shape a cap method returning a Blob
  produces, so payloads pipe attachment → script → cap param unchanged
  (Monty dicts marshal to capnp structs by field name). On the way out,
  `RunResponse.returnBlobs` mirrors `returnCaps`: bytes values in the final
  value return as untyped octet-stream blobs, blob-shaped dicts as typed
  ones, each a `<blob:N>` placeholder in the result repr — raw bytes never
  land in the text the model reads.
- **workspace** — `readFile(path) -> Blob` / `writeFile(path, blob)`,
  control-gated like `launch` (file access ≈ command execution; observe-only
  holders keep their process-watching scope). Relative paths resolve against
  the repos dir, absolute and `~/` paths pass through — the grain is the
  boundary, not the API. Mime on read is extension-guessed with a UTF-8
  sniff → `text/plain` fallback.

  Process output follows the same gather-everything-then-interrogate
  philosophy: each process's full stdout+stderr is spooled to disk
  (byte-exact, 64 MiB ceiling, head-retained on overflow; the 256 KiB
  in-memory ring still serves live `attach` replay). `exec(req,
  timeoutMs)` runs a command to completion and returns the exit status
  plus the COMPLETE output as a `text/plain` Blob (lossy-UTF-8; last
  16 MiB) — deliberately never a truncated tail summary, so "the tests
  failed" can be interrogated via `blob_view` slices instead of re-run.
  On timeout nothing is lost: output-so-far plus the still-running
  Process cap come back. `Process.output(offset, limit)` pages the
  byte-exact spool at any time, including mid-run — pull-style progress
  without a sink cap.

  The input side is symmetric: `launch` + `Process.write` +
  `Process.closeStdin` is a real pipe into a command (`sort`, `cat >
  file`) — the close delivers the EOF a read-to-EOF consumer needs
  before it can finish. exec() closes its child's stdin at spawn
  (`< /dev/null` semantics): its Process cap only comes back at
  completion or timeout, so nothing could ever have fed it, and an
  open stdin only made stdin-readers hang the full timeout.

Both are pure schema+grain work; the agent plumbing (param lowering, result
extraction, UI delivery) engaged automatically.

## Invariants to preserve

For anyone touching a provider adapter or adding a Blob surface:

1. **Structural matching is the contract.** A Blob is exactly
   `{mimeType, fileName, data}`. Don't add fields to blob.capnp without
   updating `try_extract_blob`, `blob_shaped` (code-exec), and this doc — a
   field addition silently turns every Blob back into a plain struct.
2. **Bytes never enter model-visible text.** Every path that renders a result
   must route `Data` through the blob machinery or the `<N bytes of binary
   data>` fallback.
3. **Blanked ≠ absent.** Forgotten blobs are empty-`data` parts left in place;
   adapters must skip them, not render empty payloads (vendors reject
   zero-byte sources).
4. **Documents don't nest in tool results** on either vendor; new adapters
   need the sibling rule.
5. **Ids are request-scoped names, not tokens.** Nothing authenticates a
   `blob://` string; the registry is private loop state. Durable identity is
   the caller's concern (content-addressing in basic-chat).
6. **Degrade in-band.** Unknown mime, oversized, unparseable: the model gets
   a JSON note it can act on, never a capnp error that kills the loop.
7. **Models author text; sandboxes author bytes.** No surface should ever
   accept an encoded byte string (base64, hex) *from the model* — that is
   what `blob_create`'s text-only contract and code-exec's `returnBlobs`
   divide between them. The inverse of invariant 2: bytes don't enter
   model-visible text, and model-written text doesn't pretend to be bytes.

## Future work

- An e2e leg driving an attachment through the real stack (chat HTTP API →
  agent → llm-fake echoing part shapes → store/UI assertions).
- An image-generation grain returning a Blob (designed: egress-mediated,
  provider-symmetric; deliberately *not* the vendors' built-in image tools,
  which would bypass audit/sever/attenuation).
- ~~`blobs` param on the subagent spawn tool, mirroring code-exec's, so a
  subagent can be handed an attachment.~~ Done — `subagent_mgr.spawn` and
  `subagent.v1.run` both take `List(Blob)`; the payloads land as
  attachments on the child's task turn (docs/subagents.md, the keep e2e).
- Downscaling for over-4 MiB images (today the model is told to fetch a
  smaller version; a resize step would let it view anything it holds).
