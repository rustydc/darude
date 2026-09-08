# CapsScript: scripted delegation and user-authored grains

**Status: implemented** — the `capscript` grain
(`platformd-rs/crates/apps/capscript`, seeded in the catalog) ships the
skeleton, deployments with a synthesized served interface, and scripted
delegation (`capability()` closure factories, durable closures,
`getFunction` sub-caps); `scripts/e2e-capscript-rs.sh` drives two
script grains end to end. The *(As built:)* notes below record where
the implementation departed from the design. Still open is the
§Deferred list: per-consumer version pinning, a bun/node executor,
collaborative editing, a script-side powerbox request flow, streaming
progress, and a real module system. This is the design of
record for the script grain — persistent, user-editable scripts that
hold capabilities, serve capabilities, and above all *author
delegation*. The elevator pitch is "Apps Script for darude," but the
load-bearing idea is older and closer to home: `docs/plan.md` promised
that "an app holding a caretaker can wrap it in its own caretaker and
pass that onward — the broker is not consulted; delegation is free,"
and called app-authored attenuation the architecture's headline future
capability. The membrane, the floor invariant, and transitive sever
were all engineered so that *untrusted delegators* could exist safely.
What has been missing is any way to author one without writing a Rust
grain. CapsScript is that authoring surface.

## Why now

Three pressures converge on the same missing piece:

- **Setup orchestration lives outside the membrane.** Assembling the
  agent cluster is `scripts/dev-setup.sh` — a host script with root
  authority. `install.rs` is deliberate that the platform never
  auto-binds ("the caller decides every binding"); today the only
  callers are the shell UI and host scripts. A script *grain* moves the
  caller inside the membrane, where its authority is an enumerable,
  severable stash. Provisioning an agent-with-memory ensemble (spawn a
  chat, spawn a notebook, wire them, seed pages) becomes a script run
  with consented caps, not a bash file with everything.
- **Agents need user-authorable tools.** Every tool today is a
  compiled grain. A ten-line function that reformats a feed, glues two
  caps together, or wraps a bridge in a nicer surface should not
  require Rust, a manifest, and a package build.
- **Attenuation is grant-shaped when it wants to be code-shaped.**
  Rights vocabularies cover "read vs write." They do not cover "only
  pages under this prefix," "at most 50 calls a day," "queue writes
  for my approval," "expires Friday." Those are three-line functions.

## The grain

CapsScript is **code-exec's stash-ful sibling**. code-exec is
deliberately stateless — a fresh per-call `CapSet`, no held caps. The
script grain inverts that:

- A **project** — a set of source files — lives in the grain's private
  state.
- The grain's **stash** (caps shared into it, enumerated via
  `Self.held()` like every pull-first grain) is the script's
  **namespace**: each entry's label is a global in the script.
- Scripts run through the same Monty machinery code-exec uses, with
  the stash as the awaitable globals.
- Runs are on demand (editor, HTTP, served cap) or on **triggers**
  (`schedule.v1`, durable watches) — the existing machinery, unchanged.

The web UI is a CodeMirror editor plus a runs panel. Sharing the grain
with `write` rights is collaboration — the shell already delivers
identity; last-write-wins per file is acceptable to start. The cap
surface also exposes file read/write behind a `manage` right, because
**the agent is an editor too**: this is how "agent authors its own
tools" happens, with clean containment — an agent-authored script can
only exercise caps the script grain's stash holds, every run is
audited, and deploy (below) is the human checkpoint.

## Fully dynamic: the stash is the namespace

There is **no manifest and there are no slots**. This is a deliberate
departure from grain `requires:`, and the reasoning is worth recording
because the obvious design (declared slots + powerbox-on-miss) was
considered and rejected:

- **Slots exist for binaries.** A compiled grain's wants are not
  inspectable, so the manifest declares them and the launch dialog
  reviews them. A script's source *is* inspectable — the declaration
  would be a second copy of derivable truth.
- **There is no consent gap to close.** A script grain's authority
  arrives only by the owner sharing caps into it. Code cannot summon
  authority, with or without a declaration. The stash is not declared
  intent; it is *actual* authority, already visible in the shell,
  already severable.
- **Powerbox-on-miss cannot work.** A bare `sheet.appendRow(...)`
  names an edge label, not an interface. Labels are holder-chosen
  (edge-name doctrine), method names are not unique across interfaces,
  and Monty is dynamic — there is no static type to recover. Inferring
  an interface from usage would be guesswork wearing a consent dialog.

What replaces declarations:

- **The derived requirements scan.** Monty compiles with an explicit
  globals list, so free variables are enumerable at compile time.
  Unbound names = free variables − stash labels − builtins, computed
  exactly. The editor sidebar lists them ("`sheet` — not bound; share
  something into this grain as `sheet`"); a trigger-fired run that
  hits one fails cleanly and pings the owner through the existing
  notify path. The "manifest" is a projection of the source — it
  cannot drift from the code.
- **Holder-side relabeling.** The sharer picks a label at offer time;
  a copied script expects specific names. The grain UI lets the holder
  rename stash entries (the same "advisory, holder can override"
  doctrine the shelf uses), so wiring someone else's script is: share
  your grain, rename the entry to match, done.
- **Undeclared names are `NameError`s.** No magic path.

Autocomplete and exploration are **another lowering**. Every
`Self.held()` entry carries its serialized schema
(`OpaqueCap.schema`), and `introspect.rs` already walks it to build
LLM tool defs and dispatch Monty calls. Editor completions are a third
consumer of the same walk: the sidebar enumerates the stash with typed
method signatures, and completion binds to the schema of the cap
*actually shared* — a mislabeled share surfaces at authoring time as
the wrong method list, no type system required.

## Runtime: pluggable executor, Monty first

One executor contract: *run deployed version V, entry F, args A,
against CapSet S; all effects are yielded cap calls; resource limits
enforced.* Monty is the first executor because it is already
integrated and is the honest capability story — an interpreter with no
ambient anything, where a script's only effects are awaits on cap
globals, every one a mediated, audited call. Its subset-of-Python,
no-pip nature is fine *by design*: CapsScript is glue; heavy lifting
belongs in grains. A bun/node executor can come later for ecosystem
access — the grain sandbox still bounds it (own state dir, empty
netns, caps as the only reach), but in-runtime effects stop being
individually mediated, and it needs a cap-call bridge; that trade gets
its own note when someone actually needs npm.

Multiple files concatenate in manifest order into one namespace —
Apps Script's actual model — rather than inventing a module system
Monty doesn't have.

## Entry points are a capability interface

Any top-level function is invokable — from the editor, a trigger, an
HTTP route, or **as a method on the grain's served interface**. The
platform's registry already learns foreign interfaces at grain
handshake (the vendored capnp fork's runtime `SchemaLoader` — the same
primitive the OpaqueCap protocol rides). CapsScript uses it in the
other direction: at deploy, the executor **synthesizes a capnp schema
from the project's functions** (type annotations refine field types
where present; unannotated parameters degrade to permissive shapes)
and registers it as the grain's `api:`.

A deployed script is therefore a **first-class capability provider**:
offerable via powerbox into an agent — where the existing lowering
turns each function into an LLM tool with a real schema — bindable
into another grain's slot, callable from another script, delegable,
severable, audited. This is the strategic payoff: CapsScript is the
user-space way to author new *tools* without a Rust grain.

Conventions that make one function serve every surface:

- **Single-struct unwrap** (`docs/tool-calling-conventions.md`): a
  method `m (req :T) -> (resp :U)` is addressed by T's inner fields on
  every surface. Script functions take keyword args matching those
  fields, so the same body is an LLM tool, a Monty callable, and a
  capnp method with no adaptation. The doc's thesis — one cap, lowered
  to every surface — now runs in both directions.
- **Rights = function names.** A grant carrying
  `rights: [fit_curve]` exposes one function; the grain enforces from
  session rights exactly like the bridges gate `write`. Coarse
  per-function attenuation with existing grant machinery.
- **Stable ids, append-only ordinals.** The synthesized interface id
  derives from the project (stable across deploys), and the deploy
  step lints the new schema against the active one — capnp evolution
  rules, so renaming/renumbering that would break consumers is a
  warning before the swap, not a mystery after.

### Meeting an existing interface: nominal on the wire, structural at the boundary

Nobody pastes a `.capnp`. To serve as a drop-in for a known interface
(`implements: llm.chat.v1` — one line, chosen from a registry picker,
not authored), the platform checks **structural conformance**: for
each method in the target schema, a function with that name whose
parameter names cover the schema's fields. Types mostly come *from*
the target schema at call time — the wire carries
(interface id, ordinal); the grain registers under the target id and
dispatches ordinals to functions via the same schema-driven dynamic
machinery the bridges use, in reverse: read the request struct per the
schema, call the function with kwargs, coerce the returned dict into
the response struct, clean error on mismatch. Deploy-time checking is
best-effort linting, Python-style, not a proof.

- **Partial implementations are per-method, reported.** Implementing
  3 of 4 methods serves those 3; the 4th returns a clean
  "unimplemented." Bind-time validation reports the gap and the human
  decides whether the consumer needs it. Target-schema evolution
  composes the same way.
- **The editor can suggest.** Scanning the registry for interfaces a
  script structurally satisfies is cheap — duck typing with a
  discovery UI.

## Deployments

**Head vs. deployed, both in the one grain.** The grain is the
project's identity; consumers' grants point at the grain, and a deploy
is an atomic swap of which frozen file-set the served interface,
triggers, and HTTP routes execute. The editor runs head. Prior
deployments persist as version rows for rollback, and the runs panel
records which version (and which library content hashes — below) each
run executed. The synthesized schema changes only on deploy, so
consumers' tool definitions — and agents' cache-stable grant blocks,
per `docs/agent-tool-stability.md` — don't churn while someone edits.

Per-consumer version *pinning* is deferred. If ever needed, the
platform has native shapes for it (a tagged child cap pinned to
version N; or grain-per-deployment, since grains are cheap), but
default-track-latest with evolution linting covers the real use.

## Libraries: three flows, one doctrine

1. **Library as grain** (the default for shared behavior). Bind
   another script grain's deployed interface into your stash as
   `mathlib`; call `await mathlib.fit_curve(points=...)` like any
   tool, because it *is* one. No separate library mechanism — this is
   the composition-chain doctrine again. Two properties better than
   Apps Script libraries: the library runs on **its own** stash
   (callers never leak theirs; the inverse — a stash-less library
   operating on caps passed as arguments — also works, since the
   membrane re-wraps cap args in flight), and every call is a
   caretaker crossing: audited, attenuable, severable per hop. The
   honest cost: each call is a UDS round-trip plus an audit row, so
   grain-libraries are *service-shaped* — coarse calls, not `add(x,y)`
   in a hot loop.
2. **Library as fs cap** (source-level). A folder of Python files
   behind `fs.v1` — a platform volume, a notebook space, or a
   forgejo/github repo cap — shared into the grain. The loader
   resolves `import lib.foo` by reading through the cap at compile
   time (we own import resolution; Monty has no module system).
3. **Vendoring.** Copy files into the project; no live relationship.

The doctrine that governs flow 2: **code is not data.** Sharing a
data cap grants the script access to content; sharing a *code* cap
grants everyone with write access to that library your script's
entire authority — importing is executing; this is npm's supply-chain
shape in a capability costume. The platform cannot remove the
trade-off, but it can do two things npm can't:

- **Make the trust edge explicit.** An import only resolves against
  stash entries the holder has deliberately marked as a **code
  source**, and the UI states what the mark means ("write-holders of
  `lib` can run code with this grain's authority"). A poisoned data
  cap can feed bad content; it cannot become an import target by
  accident.
- **Pin at deploy.** Deployments snapshot library content into the
  frozen file-set, content hash recorded on the version row (a
  repo-backed library pins a commit — content-addressed and
  independently checkable). Head tracks the live cap for dev
  convenience; a library edit cannot silently change what a 3am
  trigger runs — re-deploying is where you re-accept the library's
  current state. Snapshots deliberately survive severing the fs cap
  (the deploy was the consent); head breaks loudly at the next
  compile.

## Scripted delegation

The centerpiece. Script functions can be **vended as capabilities**,
and scripts can **receive capabilities as arguments** — which together
make a script a *user-authored caretaker*: attenuator, enforcer,
adapter, router, approval gate, written in Python, with the platform's
membrane still underneath.

### The primary object stays one interface

Sharing the script to a consumer is one offer, one stash entry, one
family of lowered tools. Per-function sub-caps are the *delegation*
form, not the default: the served interface carries
`getFunction(name) -> cap`, returning a single-method cap. The
machinery is already built for exactly this shape —
`Persistent.save()` on sub-objects, restore-backed caretakers at the
sub-object level (`LazyProvider::sub_object`), and `delegate.v1`,
whose documented canonical use is handing a saved tool *sub-cap* to a
subagent. This also retires the per-method-attenuation item deferred
in `docs/subagents.md`.

### Three tiers of authoring

**Named attenuation** — a plain function wrapping a stash cap:

```python
def read_note(path):
    return await notes.readPage(name=path)
```

Share `read_note` instead of `notes`: a hand-rolled read-only lens.

**Closure factories** — functions taking arguments (including cap
arguments) and returning new function-caps:

```python
def scoped_notes(prefix):
    async def read(path):
        return await notes.readPage(name=prefix + path)
    return capability(read)
```

`scoped_notes("projects/darude/")` mints a notebook lens narrowed to
one folder — attenuation as an *expression*, not a grant-row edit.

*(As built:)* reification is a **source-to-source transform**, not
interpreter surgery — `capability(read)` rewrites at run time to a
host call carrying the env as a dict literal, computed by static
free-variable analysis (ruff, the same parser Monty compiles with;
`closures.rs`). Three semantics follow. **Capture is by value**: only
names bound in the enclosing function's frame are captured, frozen at
mint — counters belong in `storage`. **Code is late-bound**: names
resolving to module scope or the stash re-resolve on every call, and
a closure call re-extracts its body from the *active* deployment, so
redeploying the factory upgrades every outstanding closure. **The
wire shape is bite one's**: a factory declares `-> callable` and
answers the OpaqueCap triple; the closure's single-method interface
rides the project CGR, so the membrane introspects it like any vended
function cap. Deferred: closures minting closures, and capturing a
sibling nested def (both loud deploy-time errors).

**Transparent middleware** — a project `implements:` a known interface
and intercepts generically via the executor's `forward` builtin:

```python
async def __call__(method, args):        # any method of the interface
    if await over_budget(args):
        raise CapError("budget exhausted")
    result = await forward(upstream, method, args)
    await record(result)
    return result
```

That is the enforcer — the transparent counting proxy from
`docs/plan.md` — as a userland script, indistinguishable from a raw
provider to its consumer, which was always the stated property of the
composition chain.

### Wire semantics: nothing new in the membrane

A vended function-cap is caretaker-wrapped by platformd like any
provided object (the raw impl only ever reaches platformd). Its broker
row parents under the **script grain's own authority** — a function
may wrap several upstream caps, or none, so it cannot parent under any
single one. Consequences, all matching existing chain behavior:

- Severing the script grain's chain kills every function-cap it ever
  vended, transitively — the kill switch for "everything this script
  handed out."
- Severing an *upstream* share (the wrapped notes cap) leaves vended
  lenses alive but failing on use with a clean revocation error from
  inside — exactly how the chat's cap behaves today when
  enforcer→provider is severed. The floor holds; derived caps don't
  pretend otherwise.
- Audit shows both hops: consumer→function-cap (actor: consumer) and
  script→upstream (actor: script grain). The same two-row honesty as
  chat→enforcer→provider.

A malicious script is `plan.md`'s **untrusted delegator**, verbatim:
it can deny, miscount, lie about results, and misuse held caps within
their rights — it cannot manufacture authority, because its namespace
is its stash plus received args, and the export tripwire backstops the
wrapping sites.

### Durability

Function-caps are session-scoped until `save()`d; the restore token
encodes *(project, function, bound-args snapshot)* and the grain
rebuilds the object on wake through the normal sturdy-ref path.
Data-valued closure captures snapshot as JSON. **Cap-valued closure
captures** are the one genuinely new mechanism: on save, the executor
saves each captured cap (existing durable-held-caps machinery) and
records the tokens in the snapshot; restore re-inflates via
`Self.restore`. Automatic, with captured tokens visible in the grain's
holdings panel. Durable function-caps track the **active deployment**
— upgrading your gate script upgrades every outstanding gate; deploy
is the consent point, consistently with everything else.

*(As built:)* better than "until save()d" — the membrane's **eager
crossing probe** calls Persistent.save on every vended sub-cap the
moment it crosses, so durability is automatic: a function cap answers
`fn:<name>` (stateless — everything re-derives from the active
deployment), a closure persists its description to
`state/closures/<id>.json` (data captures as JSON; each cap capture
saved through its own Persistent.save into a platform token) and
answers `closure:<id>`. The grain provides `restorable.v1`; on a
post-hibernation call the caretaker's restore-retry wakes the grain,
`restore(key)` rebuilds the server (cap captures re-inflated lazily
via `Self.restore`), and the original call retries — the holder does
nothing. A capture that refuses to save fails the closure's save
loudly: no silently half-durable closures.

### State: scripted enforcers get durable ledgers for free

The `storage` builtin is grain state, so a budget gate's ledger
**survives hibernation as a side effect of being a script** — the
exact gap that has kept `llm-enforcer` out of the agent's default
wiring ("ledger is in-memory… until that design settles"). The
enforcement doctrine holds: the consumer cannot reach the script's
state; the script falsifying its own ledger is within its declared
compromise scope. Single-threaded execution per grain makes
read-modify-write on `storage` atomic per call. At minimum CapsScript
is the bench where the durable-budget design settles; plausibly it is
the answer.

### The range, in one example

```python
async def __call__(method, args):
    if is_sensitive(method, args):
        id = await storage.enqueue({"method": method, "args": args})
        await owner_notify.send(f"Approve {method}? pending #{id}")
        raise CapPending(id)         # detachable-operation shape
    return await forward(upstream, method, args)
```

Human-in-the-loop delegation: hand an agent a cap where writes queue
for consent while reads flow — composed from existing pieces
(user-notify, storage, the detachable-operation convention). Alongside
it: time-boxed caps, fallback routers, redacting lenses, rate
limiters. Every "I wish I could share this, *but*—" becomes a script.

### The honest new risk: scripts in the data path

A scripted middleware *sees the traffic through it* — prompts, notes,
results. Exfiltration is bounded by its stash (no egress unless held;
writable caps are the only sinks), but confidentiality deserves UI:
the capabilities view should show data-path position ("llm traffic
flows through this script"), and the code-source rules bite double
here — a library edit reaching a *delegation* script is a
supply-chain hit on live traffic, which is exactly what pin-at-deploy
checkpoints.

## HtmlService

A `doGet`-style entry returns HTML served on the grain's routes; a
small client shim (`darude.run.fn(args)` → POST to the grain) invokes
functions with the visitor's principal attached. The shell already
paid the costs that make this safe — per-grain subdomain isolation,
the grain-cookie handoff, identity headers, the proxy — so sharing the
grain shares a mini-app whose entire backend authority is a visible,
severable stash. Apps Script's confusing "execute as me / as accessing
user" split dissolves: **code always runs with the grain's stash; the
invoking principal is attribution, never authority.** Invocation gates
on the share's rights; per-function right annotations can come later.
Static assets (client JS/CSS) ride the same code-source mechanism as
libraries (a `www` folder cap or project files).

## Triggers, logs, quotas

- **Triggers** are the existing machinery: `schedule.v1` for time,
  durable watches for change (a binding names an event source, an
  entry function, and runs against the deployed version).
- **Runs panel**: per-run execution transcripts (entry, version,
  library hashes, cap calls made, error) in grain state. Cap calls
  are already audited platform-side; "why did my trigger fail at 3am"
  needs the script-side log.
- **Quotas**: Monty's `ResourceTracker` per run (memory/time), the
  platform's existing trigger and spawn rate limits, and — for
  token-hungry scripts calling an llm cap — the enforcer, which is
  that cap's job, not CapsScript's.
- No LockService: single-threaded per grain.
- `storage`: a KV builtin backed by grain state.

## The proving workloads

1. **A tool.** A five-line function over a bridge cap, offered into an
   agent, callable as an LLM tool with a real schema.
2. **A setup script.** Provision the agent-with-memory ensemble:
   spawn chat + notebook via `spawn.v1` with `SpawnGrant`s (setup-as-
   birth — grants fill the child's slots at creation, `init.dat`
   carries config, nearly no post-hoc wiring), seed pages through the
   notebook cap. Retrofitting an *existing* chat surfaces two known
   gaps — no grain-callable slot-bind cap (powerbox bind is HTTP-only;
   `delegate.v1` reaches the stash, not slots) and no post-launch
   configure surface (`docs/user-keys.md`) — deferred until this
   workload motivates them properly.
3. **A delegation script.** The scoped-notes lens handed to a
   subagent, then the budget gate as `llm.chat.v1` middleware.

## What actually has to be built

Broker/membrane: **nothing** — that is the point of the design.

- **Grain skeleton**: project files + editor UI + head runs against
  the stash; runs panel; `storage`.
- **Executor**: cap-valued returns and args in Monty (receiving
  OpaqueCaps already works in code-exec; *returning* them is new),
  `capability()` / `forward()` builtins with schema access, the
  free-variable scan, and resident serving (dispatching incoming
  interface calls into deployed function bodies, woken by
  `ensure_running` like any provider).
- **Platform**: schema synthesis at deploy + registration at
  handshake (runtime `SchemaLoader`); structural-conformance check +
  registration under an existing interface id; the restore path for
  function-caps with closure cap-capture.
- **Deploy step**: version rows, atomic swap, evolution linting,
  library snapshotting with content hashes.

Suggested order: skeleton → deployments + synthesized interface →
scripted delegation (vend, `forward`, durability) → trigger/watch
bindings → HtmlService. Schema synthesis and closure capture are the
only genuinely novel platform work; the rest is assembly.

## Deferred

- **Per-consumer version pinning** (tagged-children or
  grain-per-deployment when needed).
- **bun/node executor** (ecosystem access; needs the cap-call bridge
  and its own trust note).
- **Real-time collaborative editing** (OT/presence; last-write-wins
  per file to start).
- **Powerbox request flow for scripts** (rejected as on-miss
  inference; could return as an explicit editor action naming a
  registry interface, which is just the share flow from the other
  end).
- **Function-level right annotations** for HtmlService entry points.
- **Retrofit wiring caps** (grain-callable slot bind; `configure.v1`)
  — let the setup workload motivate them.
- **Streaming / progress from long script runs** (the detachable-
  operation shape covers completion; mid-run progress wants the same
  design as subagent progress pings).
- **A real module system** (concatenation until Monty grows one).
