# Agent → Rustpad: end-to-end call flow

Three sequence diagrams cover the full path:

1. **Cluster launch + powerbox grant** — launching the agent cluster
   (individual single-grain packages, wired at launch + via the
   powerbox), installing rustpad, the user sharing their pad cap into
   the chat grain.
2. **Agent turn** — a user message reaches the model and the model
   asks to invoke a tool.
3. **Tool dispatch through code-exec into rustpad** — the
   forwarded-cap path that ends in a rustpad-server WebSocket edit.

Notation: solid arrows are method calls (sync or async); dashed
arrows are returns. Every cross-grain call goes through a
**caretaker** living in the platformd process (broker membrane: sever
check + audit row + lazy-resolve + session-scoped principal). The
caretaker box is collapsed into a single `CT` lane for legibility; in
reality there is one caretaker instance per cap row, and each is its
own RpcTarget. `Reg` is the in-process `ProvidersRegistry` keyed by
`(provider_id, interface)`. `Brk` is the broker (durable
`capabilities` table + in-memory sever set).

Footnoted numbers `[1]`, `[2]`, ... refer to the **Notes** section at
the bottom.

---

## 1. Launching the agent cluster, launching rustpad, sharing the pad cap

```mermaid
sequenceDiagram
    autonumber
    participant Browser
    participant HTTP as platformd HTTP
    participant Sup as Supervisor
    participant Reg as ProvidersRegistry
    participant Brk as Broker
    participant Prov as Agent (model)
    participant Enf as Agent (budget)
    participant Chat as Agent (chat)
    participant Code as Agent (code)
    participant Fetch as Agent (fetch)
    participant Search as Agent (search)
    participant RPB as rustpad-bridge
    participant RPS as rustpad-server

    Note over Browser,RPS: Phase A — launch the cluster (one package per grain)
    Browser->>HTTP: POST /api/apps/:pkg/launch × 6 (requiresBindings) [1]
    HTTP->>Brk: grant_capability rows for the launch bindings [1]
    HTTP->>Sup: StartInstance × 6 (provider, enforcer, chat, code, fetch, search)
    par each grain
        Sup->>Prov: spawn grain → llm-openai-provider [2]
        Prov->>Sup: cap.sock handshake (provides llm.chat.v1)
        Sup->>Reg: register(provider, llm.chat.v1, hook)
    and
        Sup->>Enf: spawn grain → llm-enforcer
        Enf->>Sup: cap.sock handshake (requires llm from provider; provides llm.chat.v1)
        Sup->>Reg: register(enforcer, llm.chat.v1, hook)
    and
        Sup->>Chat: spawn grain → basic-chat
        Chat->>Sup: cap.sock handshake (requires llm from enforcer; provides accept_cap.v1)
        Sup->>Reg: register(chat, accept_cap.v1, hook)
    and
        Sup->>Code: spawn grain → code-exec
        Code->>Sup: handshake (requires web from fetch; provides code.exec.v1)
        Sup->>Reg: register(code, code.exec.v1, hook)
    and
        Sup->>Fetch: spawn grain → web-fetch
        Fetch->>Sup: handshake (provides web.fetch.v1)
        Sup->>Reg: register(fetch, web.fetch.v1, hook)
    and
        Sup->>Search: spawn grain → web-search
        Search->>Sup: handshake (provides web.search.v1)
        Sup->>Reg: register(search, web.search.v1, hook)
    end

    Note over HTTP,Chat: Phase B — auto-offer the tool grains into chat [3]
    loop for grain in {search, fetch, code}
        HTTP->>Sup: OfferCap{target=chat, source=grain, offerer_username=None}
        Sup->>Reg: get(grain, <iface>) → tool hook
        Sup->>Brk: grant_capability (display_tag = "powerbox:<grain>", offerer_username=None)
        Sup->>Chat: AcceptCap.accept(OpaqueCap{cap=caretaker, iface_id, schema, label="search"|"fetch"|"code"}) [4]
        Note right of Chat: chat dedup-stashes by (label, iface_id);<br/>stash is in-memory only — replay-on-Ready re-delivers [5]
    end

    Note over Browser,RPS: Phase C — install + launch rustpad
    Browser->>HTTP: POST /api/apps/rustpad/launch
    HTTP->>Sup: StartInstance(rustpad)
    Sup->>RPS: spawn rustpad-server (TCP 127.0.0.1:3030, sqlite at /darude/state/rustpad.db)
    Sup->>RPB: spawn rustpad-bridge
    RPB->>Sup: cap.sock handshake (provides rustpad.v1)
    Sup->>Reg: register(rustpad, rustpad.v1, hook)

    Note over Browser,Chat: Phase D — user shares the rustpad cap into the chat (powerbox)
    Browser->>HTTP: POST /api/powerbox/offer {source=rustpad, target=chat}
    HTTP->>Sup: OfferCap{target=chat, source=rustpad, offerer_username="rusty"} [6]
    Sup->>Brk: grant_capability (display_tag="powerbox:rustpad", offerer_username="rusty") [7]
    Sup->>Chat: AcceptCap.accept(OpaqueCap{cap=caretaker(principal="rusty"), iface_id=rustpad.v1, schema=…, label="rustpad"})
    Note right of Chat: stash now holds: search, fetch, code, rustpad
```

---

## 2. The user types a message; the model decides to call a tool

```mermaid
sequenceDiagram
    autonumber
    participant Browser
    participant ChatHTTP as Chat HTTP (basic-chat)
    participant Chat as basic-chat (capnp client)
    participant CT as caretakers (platformd) [8]
    participant Enf as enforcer
    participant Prov as provider
    participant OAI as OpenAI

    Browser->>ChatHTTP: POST /api/conversations/<id>/send {content:"append 'hello' to my pad"}
    Note right of ChatHTTP: writes user msg to conversation,<br/>opens SSE response
    ChatHTTP->>Chat: build agent_stream request<br/>tools = stash (search, fetch, code, rustpad as OpaqueCaps)
    Chat->>CT: llm.agent_stream(req, sink) via tagged-llm caretaker [9]
    CT->>Enf: forward agent_stream(req, sink)
    Enf->>CT: llm.agent_stream(req, sink) on its own upstream caretaker
    CT->>Prov: forward agent_stream(req, sink)

    Note over Prov,OAI: provider runs run_agent
    Prov->>Prov: register each OpaqueCap as cap-ref [10]<br/>cap://llm=enforcer-llm (taggable), cap://search=search,<br/>cap://code=code, cap://rustpad=rustpad
    Prov->>Prov: lower each cap's methods to OpenAI tool defs [11]<br/>+ announce the grant block (inventory + tool defs)<br/>at its position in the input
    Prov->>OAI: POST /v1/chat/completions {messages, tools, stream:true}
    OAI-->>Prov: SSE chunks (none — model goes straight to tool_call)
    OAI-->>Prov: tool_call: code_run({script:"main_appendText('hello')", tools:["cap://rustpad"]}) [12]

    Note over Prov,Chat: provider now needs to dispatch code_run<br/>(continues in diagram 3)
```

---

## 3. Tool dispatch: provider → code-exec → rustpad-bridge → rustpad-server

```mermaid
sequenceDiagram
    autonumber
    participant Prov as provider
    participant CTcode as caretaker for code [8]
    participant Code as code-exec
    participant Monty as Monty (in code-exec)
    participant CTrp as caretaker for rustpad [8]
    participant RPB as rustpad-bridge
    participant RPS as rustpad-server (local)

    Prov->>Prov: dispatch_one(code_run, args)
    Prov->>Prov: json_to_struct_value: resolve "cap://rustpad" → rustpad CapEntry<br/>build OpaqueCap{cap=hook, iface_id, label="rustpad", schema} [13]
    Prov->>CTcode: code.exec.v1.run(script, tools=[OpaqueCap(rustpad)])
    CTcode->>CTcode: sever check; ensure_running(code); audit row [14]
    CTcode->>Code: forward run(...)

    Note over Code,Monty: code-exec builds per-call CapSet
    Code->>Code: read params: script + tools<br/>add static cap (web)<br/>add per-call OpaqueCap → rustpad cap, label="rustpad" [15]
    Code->>Monty: drive(script, capset)
    Monty->>Monty: compile + start: globals = ["web", "rustpad"]
    Monty-->>Code: pause: FunctionCall("main_appendText", args=[…]) [16]
    Note right of Code: Monty exposes caps as the labels they were<br/>offered under — chat stashed it as "rustpad",<br/>so the script sees `rustpad.appendText(text=...)`
    Code->>Code: dispatch: resolve "rustpad.appendText" method<br/>schema-driven introspect: build params

    Code->>CTrp: rustpad.v1.appendText(text="hello")
    CTrp->>CTrp: sever check; ensure_running(rustpad);<br/>LazyProvider.resolve → session scoped to principal "rusty" [17]
    CTrp->>RPB: forward appendText(text="hello") with X-Darude-Username = rusty
    RPB->>RPS: WS connect ws://127.0.0.1:3030/api/socket/default
    RPS-->>RPB: Identity{id=0}
    RPS-->>RPB: History{start=0, operations=[ops]} (within ~ms) [18]
    RPB->>RPB: compose ops → current_len, revision
    RPB->>RPS: ClientMsg::Edit{revision, op=retain(len)+insert("hello")}
    RPS-->>RPB: History{start, operations=[…ours…]} (echo)
    RPB-->>CTrp: ok
    CTrp->>CTrp: audit row (status=ok)
    CTrp-->>Code: ok

    Code->>Monty: resume(None)
    Monty-->>Code: complete(None)
    Code-->>CTcode: RunResponse{ok=true, result="None", stdout="", error=""}
    CTcode->>CTcode: audit row (status=ok)
    CTcode-->>Prov: RunResponse{...}

    Prov->>Prov: append "tool" message to conversation
    Prov->>OAI: POST /v1/chat/completions (step 2, with tool result)
    OAI-->>Prov: SSE chunks "Done." → sink.append(...) → chat HTTP body
    OAI-->>Prov: stop
    Prov-->>Enf: agent_stream returns AgentResponse{text="Done.", steps:[…]}
    Enf-->>Chat: agent_stream returns
    Chat-->>Browser: SSE done {reply:"Done."}, conversation persisted
```

---

## Notes

**[1] Cluster wiring at launch.** The cluster is individual
single-grain packages — there is no multi-grain package or
install-time `from:` wiring. Each launch's `requiresBindings` names
the instance that fills a require slot (`chat→enforcer` for `llm`,
`enforcer→provider` for `llm`, `code→fetch` for `web`), and the
launch handler mints one broker grant per binding. These are the same
rows that show up in the capabilities UI, e.g.
`Agent (chat) → Agent (budget) llm.chat.v1`.

**[2] sandbox.** Every grain runs under **gVisor/runsc** by default (the
host-kernel tier, via `crun`, is an admin-granted opt-in for trusted
first-party packages — see [`isolation-tiers.md`](isolation-tiers.md)),
with an empty network namespace by default (`egress:false`) or full
network for grains marked `egress:true` (provider, fetch, search). The grain
sees `/darude/run/cap.sock` (bound to platformd) and
`/darude/state/` (its private RW dir). No platform identity is in the
env — grains are owner-agnostic; the platform sets identity by scoping
each grain session to a `Principal` at handshake, and per-request
identity arrives as proxy headers.

**[3] Tool offers via the powerbox.** The search/fetch/code grains'
caps reach the chat as ordinary powerbox offers
(`POST /api/powerbox/offer`), fired by whoever assembles the cluster
(dev-setup's recipe, or the user by hand) — there is no manifest
`offer_to:` auto-offer. The broker rows are durable
(`display_tag="powerbox:<source>"`).

**[4] OpaqueCap on the wire.** Every offered cap is wrapped in an
`OpaqueCap` struct: `cap :Capability` (the actual hook), `interfaceId
:UInt64` (capnp type id), `label :Text` (display name + script-side
identifier when forwarded into code-exec), `schema :Data` (the
serialized `CodeGeneratorRequest` so a receiver can introspect
methods without compile-time knowledge of the interface).

**[5] Replay on Ready.** The chat's stash is in-memory only. When the
chat grain hibernates and wakes, the supervisor's `mark_ready` walks
broker rows where `subject_id=chat` and `display_tag LIKE
'powerbox:%'`, mints a fresh caretaker per row, and replays
`AcceptCap.accept`. Restart-resilient — `offerer_username` from the
row carries the principal binding through the rebuild.

**[6] Powerbox offer with offerer.** The user-driven powerbox
endpoint reads the session user's `handle` and threads it into
`SupervisorCmd::OfferCap.offerer_username`. The auto-offer path
passes `None`.

**[7] Why offerer_username on the broker row.** So the
replay-on-Ready path knows which principal to scope the rebuilt
session to after a restart; the in-memory `SessionBinding` (its
`PrincipalKey`) is gone after a grain process dies.

**[8] Caretakers.** A caretaker is a `GenericCaretakerHook` living in
platformd. Each holds: `broker`, `capability_id` (its broker row),
`subject_id`, `session_id` (for audit attribution), `interface`,
`LazyProvider` (the lazy upstream-resolver). Every forwarded call
runs `is_severed` first, then `LazyProvider.resolve()` (which opens
or reuses a session to the source grain via the `SessionPool`, keyed
by `(grain, principal, rights)` and running `ensure_running` on a
cache miss, then pulls the interface out of that session's provides),
then forwards the call, then writes an audit row. Identity is carried
by the session's `Principal` — set once at handshake, not re-asserted
per call.

**[9] Per-user tag on the llm cap.** basic-chat calls
`Taggable.withTag(<username>)` on its llm cap before the first
request from each user, getting back a child caretaker that the
platform records under `display_tag = "<username>"`. Calls through
the child are attributed in the audit log as "rusty". This is purely
audit; it doesn't change what the LLM provider sees.

**[10] Cap-ref ids.** The provider's agent loop mints `cap://<handle>`
ids for every OpaqueCap it receives (the same label-derived handle its
tools are prefixed with), storing
`(hook, interface_id, label, schema_bytes)` per id. Handle-based
naming makes the ids stable across the turns of a conversation — the
same grant set produces the same ids every time, so refs quoted in
earlier turns stay meaningful and the rendered context stays
byte-identical for prompt caching. New caps that surface as method
returns also get cap-ref ids, named from their label or interface
(e.g. a returned `trigger.v1` cap is `cap://trigger_v1`). The grant
block — inventory text plus the active tool defs — is announced at
its position in the conversation (just before the newest user
message), not rewritten at the head, so history before it never
re-renders (see docs/agent-tool-stability.md).

**[11] Tool name shape.** `<sanitized_label>_<methodName>`, joined
with underscore (OpenAI rejects dots). For our cap labels the tools
the model sees are e.g. `web_fetch`, `code_run`, `rustpad_appendText`,
`rustpad_getText`. A `List(OpaqueCap)` field on a tool's params
lowers to a JSON array of cap-ref strings — the model decides which
caps to forward into a code-exec script.

**[12] What the model just decided.** It picked `code_run` (instead
of calling `rustpad_appendText` directly), wrote a Python script
calling `main_appendText('hello')`, and forwarded the rustpad cap-ref
(`cap://rustpad`) as a `tools` entry so the script gets it injected. The
`main_*` naming is a quirk of how the script-side label was chosen
— here the rustpad cap arrived with `label="main"`, so Monty's
global for it is named `main` and the model called `main.appendText`
which Monty surfaces as the function-style `main_appendText`.

**[13] OpaqueCap construction.** For each entry in the `tools` JSON,
the agent looks the cap-ref up in its `cap_registry`, then builds an
`IValue::Struct` with the cap's hook (via `IValue::Cap`), interface
id, label, and schema bytes. The downstream marshalling writes the
hook into the wire message's cap table; capnp-rpc-rust handles the
cross-RpcSystem re-export transparently.

**[14] `ensure_running` + `note_call_start`.** The first wakes a
hibernated grain (no-op if Ready); the second increments
`active_calls` and returns a `CallGuard` whose `Drop` decrements it.
The hibernation sweep skips any grain with `active_calls > 0`, so a
long-running call (agent_stream, here) keeps the entire upstream
chain alive — provider, enforcer, chat, code, rustpad — until the
call returns.

**[15] code-exec per-call CapSet.** The grain doesn't keep a stash.
On each `run()` it builds a fresh `CapSet`: the static `requires`
caps (just `web` for code-exec), plus the per-call `OpaqueCap` tools
the agent forwarded. Each gets registered with its label as the
script-side global name. The script sees `web` (always) and whatever
the agent passed in `tools` (here: `rustpad`).

**[16] Monty pause/resume.** Monty is a Python interpreter that runs
the script as a coroutine: when the script invokes a method on a cap
(`rustpad.appendText(text=...)`), the interpreter pauses and yields a
`FunctionCall` event to the host (code-exec). The host dispatches the
call to the cap, awaits the result, and resumes the interpreter with
that value. Memory + time limits are enforced by a `ResourceTracker`.

**[17] Session-scoped principal (no per-call rebind).** Because the
offer recorded `offerer_username="rusty"`, the rustpad caretaker's
`LazyProvider` carries a `SessionBinding` whose `PrincipalKey` is
"rusty". `resolve()` opens (or reuses) a session to the grain keyed
by `(grain, principal, rights)`, and the grain reads the `Principal`
from the session handshake — constructing a per-session `Server` impl
parameterized by it. The bridge maps that principal to its
`X-Darude-Username` header (wave); rustpad currently ignores it. This
replaces the old per-cap `Personable.withIdentity` rebind: identity is
set once at session setup, not re-asserted on every call — no marker
interface, no extra round-trip, no returned-cap fragility — and it's
restart-safe because the principal is rebuilt from `offerer_username`
on replay. Tagged, attenuated and forwarded grants carry that same
offerer. The platform looks up the account ID and service account flag
for the handshake. Relay uses this ID to match browser membership.

**[18] Empty pad failure mode.** rustpad-server only sends `History`
for documents whose `document` table row exists. For a brand-new pad
the row is missing — `History` never arrives. We bounded both phases
of `append_text_via_ws` with a 10s timeout; the error surface tells
you "no ops for that pad id — wrong pad id?" rather than hanging. In
the single-pad-per-grain world `PAD_ID` is hardcoded to `"default"`
to match the patched rustpad frontend.

## Open follow-ups visible in this flow

- **Wave's single-pad-per-grain enforcement is at the frontend, not
  the bridge.** A browser visiting `/foo` instead of `/default`
  would silently edit a separate pad nobody reads.
