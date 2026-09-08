# Grain ABI v2: two subjects, one delivery, five interfaces

**Status: implemented through §Migration bites 1, 3 and 4, with bite 5's
additive half.** Interface claims re-keyed per (grain, name) with
`announce`/`retract` as the only writers (migrations 0049/0050); dial-in
registration over `platform.sock` (`schemas/grain-v2.capnp`,
`rpc/grain_v2.rs`, `runtime/sessions.rs`); runtime slots —
`declareSlot`/`retractSlot`, `slotBound`/`slotRevoked`, `many:` — with
`scripts/e2e-slot-rs.sh` driving them (migration 0051); and `Principal`
(`whoami`/`held`/`granted`/`restore`, the `embodied:` manifest flag,
migration 0052, `rpc/principal.rs`). Still open: bite 2's membrane `Cap`
surface beyond `describe`/attribution tagging; bite 4's manager rewiring
(spawner and notify remain `requires:`-only) and the `slots:` manifest
exit; bite 5's `Principal.sever`/`observe` (declared, answering
Unimplemented), the shell moving onto the capnp `Principal`, and the
`Self` retirement plus graveyard sweep; and the §Open questions. Written
after the scripted-delegation work
(docs/capscript.md bites one–three) surfaced the same seams from three
directions — offer provenance, `Self.announce`, and the saved-closure
attribution wart. This doc is the record of a long design conversation
that kept *deleting* things; the shape below is what refused to be
deleted. Companions: docs/self-discovery.md (which this subsumes and
finishes), docs/durable-held-caps.md and docs/membrane-completion.md
(whose machinery this keeps, verbatim, behind a smaller surface),
docs/tool-calling-conventions.md (whose OpaqueCap triple this demotes).

## Why

v1 grew four ways to move the same two facts around:

- **"grain G serves interface N"** travels as a side effect of every
  session handshake (`read_provided_list` → `interface_schemas`), AND
  via `Self.announce`, AND implicitly via manifest `api:` — three
  writers, no retraction, name-keyed with first-registrant-wins
  provenance that mis-shapes every shared interface (three grains
  serving `restorable.v1` = one owner and two tolerated "steal"
  errors).
- **"principal P holds cap C"** travels as a `requires:` push at every
  handshake (re-resolved per session, per principal), AND as powerbox
  offer rows pulled through `Self.held()`, AND as spawn grants
  re-projected into slots — the same grant rows, projected three ways,
  with `RebindRequires` nudging cached sessions whenever any
  projection went stale.

On top of that, the platform's per-cap surfaces (`Introspectable`,
`Persistent`, `Taggable`) are schema mixins each interface opts into —
so synthesized interfaces (capscript) fake them or lack them — while
the membrane actually *implements* them generically anyway. And caps
that cross the wire hand-carry their schemas (the OpaqueCap triple)
because a bare cap can't describe itself.

Each mechanism is locally reasonable. Together they are the same few
ideas, refracted. v2 is those ideas stated once.

## The ontology

Five nouns, one job each:

- A **row** is authority. Grants (who holds what, under which rights,
  parented how) and claims (who serves what) are broker rows. Rows are
  durable; everything live is a projection of them and can be rebuilt
  from them at any time. *The row is the delivery* — nothing is ever
  "sent" to a grain; rows are written and projections catch up.
- A **principal** is a node in the authority graph: it holds edges,
  grants edges onward, has an identity and an owner. Users are
  principals. Principals explore and prune their tree through the
  `Principal` interface.
- A **grain** is a machine: a sandboxed process with wiring (slots),
  sessions, and served interfaces. Grains are configured, not
  reflective.
- A **cap** is one edge in a holder's hand. Every platform-tracked cap
  answers the membrane-implemented `Cap` interface — describe,
  attenuate, save, drop — regardless of what its schema declares.
- An **embodiment** is a grain that embodies a principal: a grain
  whose manifest declares `embodied: true` and is therefore
  provisioned a `Principal` cap at registration. Embodiment is a
  structural property of the machine, the same genre as
  `egress: true` — reviewed at install time, provisioned by the
  platform at launch, changed only by relaunch. At runtime nothing
  consults the manifest: possession of the `Principal` is what
  governs, exactly as the veth (not the yaml) is what grants egress.
  One ABI either way; the register response just has one more field.

Grist is a machine without judgment: two slots, no `Principal`, never
enumerates anything. Basic-chat is both machine and principal:
`embodied: true`, an `llm` slot for wiring, a `tools` slot for its
working set — its whole job is judgment over what it holds. A user is
a principal without a machine. One ABI covers all three.

## Lifecycle: the grain dials in

One `platform.sock` per grain, bind-mounted into the run dir (the
established pattern — egress sockets already work this way). The grain
boots holding exactly one thing: that socket. Possession of it IS the
bootstrap capability — nothing listens on the grain side, nothing
trusts a dialer.

When — and only when — its initialization is done, the grain dials and
registers:

    bootstrap.registerGrain(grain) -> (ctl, slots)

**The register call arriving IS readiness.** Not socket-existence, not
a handshake retry loop, not `ready_secs` heuristics: the grain
declares readiness by performing it, at exactly the moment it is true.
The supervisor's readiness watcher becomes an accept plus a deadline.
Connection drop is grain-gone; re-dial after a wake is re-registration
and carries a fresh slot snapshot, which is the entire
hibernation-resync protocol.

Sessions are **objects, not connections**: the platform calls
`grain.initSession(...)` over the one registered connection and holds
the returned `Session` cap. Session churn is object creation; eviction
is dropping a reference; nothing re-dials. (Trade-off, accepted: a
wedged grain event loop stalls all its sessions at once — but they
share the grain's single LocalSet either way, so per-session
connections were isolation theater.)

## The interfaces

```capnp
# ---- the dial-in ---------------------------------------------------

interface Bootstrap {
  # Readiness, by definition. The returned ctl is the MACHINE's
  # platform handle; the slot list is the current wiring snapshot
  # (rows projected once, at the sync point — diffs follow as
  # callbacks while the registration lives); principal is null unless
  # the manifest declares `embodied: true` — identity is provisioned
  # at birth, not wired.
  registerGrain @0 (grain :Grain)
      -> (ctl :GrainCtl, slots :List(SlotBinding), principal :Principal);
}

# ---- grain-implemented ---------------------------------------------

interface Grain {
  # Serving context. principal/rights are DATA about who is calling —
  # render their view, enforce app logic — never an authority channel.
  # Session death = the platform dropping the returned cap.
  initSession @0 (principal :PrincipalInfo, rights :List(Text)) -> (session :Session);

  # Wiring diffs. Fired while the registration lives; a hibernated
  # grain misses them and reconciles from the snapshot at its next
  # registerGrain. Rows are the truth; these are notifications.
  slotBound   @1 (binding :SlotBinding) -> ();
  slotRevoked @2 (slot :Text, label :Text) -> ();
}

interface Session {
  # The pull that replaced the provides list. Nothing is snapshotted,
  # so nothing goes stale: an interface announced a moment ago is
  # servable on the next get. There is no rebind nudge because there
  # is nothing to re-deliver.
  get @0 (interface :Text) -> (cap :Capability, found :Bool);
}

# ---- platform-implemented ------------------------------------------

interface GrainCtl {
  # The machine's claims, both directions, written ONLY here and read
  # by everyone else as durable rows.
  #
  # Serves-claims: assert / retract what this grain serves (the
  # compiled wire schemas are the degenerate case — claims made at
  # platformd's own build). Same rules as today's Self.announce:
  # provenance is the caller, same name+id replaces bytes (schema
  # evolution on redeploy).
  announce @0 (name :Text, interfaceId :UInt64, schema :Data) -> ();
  retract  @1 (name :Text) -> ();

  # Needs-claims: declare / retract the slots others may wire. Slots
  # are NOT in the manifest — the code is the truth about its own
  # needs, and manifest declarations drift (the same argument that
  # killed manifest api: validation). Declared at boot, changeable at
  # runtime (a plugin host can grow a slot), persisted as rows so the
  # powerbox renders and validates offers with the grain ASLEEP —
  # discovery never wakes anything. Bindings are never gated on
  # declarations: rows tolerate skew (a spawn parent wires a child's
  # slots before the child ever boots; a retracted slot's bindings
  # become orphans — held, visible, no longer offer targets).
  declareSlot @2 (slot :SlotDecl) -> ();
  retractSlot @3 (name :Text) -> ();
}

struct SlotDecl {
  name      @0 :Text;
  interface @1 :Text;         # "" = untyped (accepts anything)
  rights    @2 :List(Text);   # minimum rights a binding needs
  many      @3 :Bool;
  doc       @4 :Text;         # powerbox hint ("formula tools")
}

interface Principal {
  # Explore a principal's tree. The SAME interface serves an embodied
  # grain's judgment loop and the shell's capabilities page — a user
  # is a principal whose client happens to be the shell.
  whoami  @0 () -> (info :PrincipalInfo);
  held    @1 () -> (entries :List(Entry));       # my in-edges, atomically
  granted @2 () -> (edges :List(GrantedEdge));   # my rooted subtree (NEW: v1
                                                 # could sever it, never see it)
  restore @3 (token :Text) -> (cap :Capability, found :Bool);
  sever   @4 (target :Capability) -> ();         # prune an edge I granted
  observe @5 (target :Capability, observer :Observer,
              capture :Bool, gate :Bool) -> ();

  struct Entry { desc @0 :Desc; schema @1 :Data; cap @2 :Capability; }
}

# ---- membrane-implemented: every platform-tracked cap ---------------
# No schema ever declares this. The caretaker intercepts the interface
# id on every wrapped cap, so it is true by construction — synthesized
# interfaces included, third parties can't get it wrong. Retires the
# Introspectable / Persistent / Taggable mixins.

interface Cap {
  # Self-description, answered from the grant row + claims table — no
  # grain wakes. A bare cap is enough on any wire; the OpaqueCap
  # triple (cap + interfaceId + schema) survives only as a receiver-
  # side cache, never as protocol.
  describe @0 () -> (desc :Desc, schema :Data);

  # Narrowed child of the edge you hold: rights must be a subset of
  # THIS grant's rights — attenuation never crosses a vocabulary,
  # because rights only mean anything inside the interface that
  # declared them. tag is attribution ("alice"), subsuming
  # Taggable.withTag. Child parents under this grant: severing you
  # severs it. Declarative attenuation; capscript closures remain the
  # programmable kind.
  attenuate @1 (rights :List(Text), tag :Text) -> (cap :Capability);

  # Durability. Holder-facing save always returns a real platform
  # token; the eager crossing probe, recreate keys, and restorable
  # rebuild (docs/durable-held-caps.md, capscript bite three) are
  # unchanged behind it.
  save   @2 () -> (token :Text, policy :WakeupPolicy, name :Text);
  forget @3 (token :Text) -> ();

  # Renounce the edge YOU hold. Always safe (authority-reducing),
  # needs no right. The dual of Principal.sever, which prunes edges
  # you GRANTED. Two verbs so the audit log never conflates them.
  drop @4 () -> ();
}

# ---- shared shapes --------------------------------------------------

# The description of one held edge — the row's projection, whoever is
# asking. Desc is cheap and inlines everywhere (audit views, powerbox
# UI); schema bytes ride NEXT to it, big and repeated without apology
# (no dedup lists, no hashes — see "decisions decided small").
struct Desc {
  label       @0 :Text;
  interface   @1 :Text;
  interfaceId @2 :UInt64;
  rights      @3 :List(Text);
  source      @4 :Source;        # grant | saved
  offerer     @5 :Text;
  tag         @6 :Text;
  slot        @7 :Text;          # "" = unslotted (runtime-acquired)
}
enum Source { grant @0; saved @1; }

struct SlotBinding { slot @0 :Text; label @1 :Text; cap @2 :Capability; }

struct PrincipalInfo {
  id      @0 :Text;    # instance id, or user id
  name    @1 :Text;    # display
  kind    @2 :Kind;    # user | grain | anonymous
  owner   @3 :Text;    # owning user, for grain principals
  package @4 :Text;    # "" for users
  enum Kind { user @0; grain @1; anonymous @2; }
}
```

Unchanged supporting cast: `Trigger`, `Observer`, `WakeupPolicy`, the
managers (`Spawn`, `Schedule`, `Shelf`, …), and the grain-side rebuild
contract — with one cleanup: `persistent.capnp`'s dual-role `token`
splits. Holder-facing `Cap.save` always returns a platform token;
the provider-facing recreate contract becomes an explicit
`Recreatable.key() -> (objectId, policy, name)` that the membrane's
eager probe calls, and `Restorable.restore(objectId)` rebuilds from.
"Token sometimes means objectId" ends.

Field typing note: cap-valued fields are declared bare `:Capability`
everywhere. In capnp a cast is not an operation — pointers are
untyped, calls carry `(interfaceId, ordinal)`, and the receiver either
serves or answers unimplemented — so there is no privileged base type
to downcast from. The membrane guarantee ("every platform cap also
answers `Cap`") lives in this doc and in client sugar: dynamic
surfaces (Monty, agent lowering, console) already treat one object as
many interfaces; typed Rust gets a `Held<T>` wrapper in darude-runtime
exposing `.client()` (the interface facet) and `.edge()` (the `Cap`
facet) off one value. No `getInterface` round trip that returns the
cap you're already holding.

## Slots: the one delivery mechanism

Every user-visible delivery is an offer targeting a **declared slot**:
pick grain → pick slot → label. A slot is a typed *purpose* — the same
`llm.chat.v1` cap means different things dropped into grist's `llm`
slot ("my provider") versus its `tools` slot ("a formula tool"). The
old stash-share is not removed so much as reified: a `many:` slot
(conventionally named `tools`, but "tools" is culture, not platform
magic — the platform knows `many:` slots, never the string) IS the
stash with a name, a declaration, and the same share flow as
everything else. `offer.rs`'s existing fork — bind-a-slot vs "the tool
channel, a plain stash grant" — is deleted by making the second branch
an instance of the first.

Slots are **runtime declarations** (`GrainCtl.declareSlot`), not
manifest entries — needs-claims mirroring the serves-claims, same
single-writer discipline, same read-as-rows availability. With that,
the manifest reaches its terminal form: **pure sandbox structure** —
`runtime`, `routes`, `egress`, `embodied` — everything the platform
must build before the code runs, and nothing the running code is the
better authority on. (Natural follow-on, noted but not decided:
`rights:` — the serving-side rights vocabulary — arguably belongs on
the announce claim per interface, by the same argument.)

Delivery semantics, in full: an offer writes a grant row carrying
`(slot, label)`. If the grain is registered, `slotBound` fires — a
typed diff. If it is hibernated, nothing fires; the next
`registerGrain` returns the full current snapshot. Snapshot at the
sync point, diffs while live, rows as truth: no delivery queue, no
redelivery state, no rebind nudge. Typed slots are validated against
their declared interface at offer time (the declaration is the
consent); `many:` untyped slots accept anything (an optional
offer-review hook is deferred — see open questions).

Spawn-time wiring and cluster `from:` bindings were always rows with
logical names; they are slot bindings already and change only in
vocabulary.

**What slots deliver includes the platform's own managers.** Spawn,
schedule, shelf are platform-served caps wired through slots like any
dependency — exactly as v1's `requires:` delivered them, minus the
per-session re-resolution. A backup grain declares a `schedule` slot
without being an inch more "embodied" for it; a user's principal holds
spawn with no grain anywhere (installing is spawning).

**The unslotted residue.** Authority a grain *acquired* rather than
was *given* — a cap returned from a call, a saved token restored, a
spawned child's handle — has no slot. It appears in `held()` with
`slot = ""` and is never a share target. Slots organize what others
put in your hands; `held()` additionally shows what you picked up
yourself. Only embodiments accumulate this residue, and they
re-enumerate anyway.

## Two idioms, worked

**Grist (machine only).** Declares `llm` (typed, singular) and `tools`
(`many:`) at boot via `declareSlot` — its bridge code was always the
real authority on its needs; now nothing else pretends to be. Implements `slotBound`/`slotRevoked`: llm binding → swap
provider; tools binding → register `TOOLS.<label>` for formulas,
revocation → formulas error cleanly. Needs the callbacks for liveness
(a formula referencing `TOOLS.summarize` starts resolving the moment
the binding lands). Never calls `held()`. Never holds a `Principal`.
The *sharer* curates: placing a cap in the tools slot IS the act of
making it a tool.

**Basic-chat (machine + principal).** Declares `embodied: true` plus
`llm` and `tools` slots. The agent re-runs `held()` each turn and
*judges* — what it
holds is not what it exposes; the lowering choice is its intelligence.
Slot callbacks are optional UX ("a new tool appeared" mid-
conversation); correctness never depends on them because the pull
happens per turn. The *grain* curates.

The idioms compose across grains: an embodiment attenuates a cap out
of its own tree (`sheet.attenuate(rights=["read"], tag="grist")`, or a
capscript closure lens) and offers it into another grain's tools slot.
Embodied judgment upstream, mechanical lowering downstream, one grant
row between them.

## Agents under v2

The agent stack maps onto the ontology without any agent-specific
platform machinery.

**Subagents are unembodied — structurally blind, not politely
constrained.** A subagent's authority is its wiring; with no
`Principal` there is no `held()`, no tree walk, no discovering what
the parent didn't hand over. Confinement is construction, not prompt
discipline. Two flavors, one sentence each: an *in-process* subagent
is a lowering scope inside the parent's grain (no platform object at
all); a *detached* subagent is an ordinary unembodied grain whose
`tools` bindings the parent writes at spawn — the pre-boot slot
wiring the slots section already guarantees. The parent curates at
delegation time (`Cap.attenuate(rights, tag)`, or a capscript closure
lens for anything conditional). Embodiment is the explicit
**escalation dial**: a parent that wants a recursively-delegating
child spawns an `embodied: true` package, and that trust decision is
visible as the provisioning of a `Principal` — an auditable act, not
a prompt nuance.

**The model never sees the `Principal` API; the tool surface is made
from it.** Pre-turn, the harness reads `held()` (bulk describe,
atomic) and builds the roster: collapsed entries are `Desc` plus the
schema doc's first paragraph — cheap tokens, straight from the
docs-in-the-bytes convention. Mid-turn, *judgment* is tool-shaped: a
small meta-toolset backed by `Principal`/`Cap` rather than lowered
from them — `expand_tool(handle)` (promote a collapsed entry to a
full tool; the existing expandedHandles mechanism, model-driven) and
eventually `delegate(handle, rights, tag)` (`attenuate` + hand to a
subagent). Assembly is mechanical and pre-turn; judgment is a visible
tool call in the transcript AND a row in the platform.

**The principal is the agent; grains are its bodies.** The durable
persona — system prompt, pinned memory notes, model preference — lives
on the principal ROW, not in grain state. Consequences: the agent
survives its bodies (upgrade or replace the chat grain — same
principal, same tree, same persona: re-embodiment); the owner manages
it from the shell's principal page without entering any grain's UI;
and rights split naturally on the row — the owner edits the prompt,
the agent may edit its own pinned notes (the tool-driven memory write,
landed on the platform's most durable object). Injection is
grain-side: agent-core reads its persona via `Principal` at
conversation start and prepends. Unembodied subagents, having no row
to read, get their instructions as spawn config from the parent —
which is right anyway: a subagent's prompt is the parent's
delegation, not a durable identity. Scope guard: the row holds the
*pinned* bits as small text fields; the full memory apparatus (delta
blocks, recall, hooks) stays grain/capscript territory reading and
writing those fields.

## The registry: claims, and who may write them

One table: **claims**, keyed `(grain, name) → (interfaceId, bytes,
updated_at)`. Multiple grains claiming `restorable.v1` is the normal
case, not a tolerated error — the first-registrant-wins guard is
deleted, not patched. The offer-pin check ("does this grain serve
that name") becomes a primary-key lookup. Wire-known interfaces stop
being re-registered by every grain that serves them: the compiled
registry is their claim, made at platformd's build; a grain's runtime
claim for them carries the serving fact and no bytes.

**`announce` is the only writer.** Claims are authenticated assertions
by the serving grain (the `GrainCtl` is per-grain; the claim can't be
forged). Bytes observed in flight — an inline triple, a relayed
describe — are data someone showed you and never touch the registry.
`retract` gives the fact a lifecycle; nothing accretes forever.

Everything else is a **read facade over the same rows**: `describe()`
for one edge in hand; `held()` as *bulk describe* — one atomic
snapshot, because lowering a tool set from N independent point reads
can assemble a set that never existed (a concurrent revoke between
describes); direct table reads for the platform's own internals (the
membrane resolving a forward is platformd reading its own claims —
it does not phone itself). Same bytes, three doors, one writer.

The interface id names a **type lineage**, not a bytes version —
capnp ids are deliberately stable across compatible evolution, which
is precisely what makes capscript's live redeploy work. So id is for
dispatch; the bytes on a claim (or frozen onto a sturdy ref at save
time) are for description; and nothing anywhere compares schemas to
authorize anything. Schema bytes are description, never authority.

## Attribution

There is no per-session authority projection. The rejected design —
a session-scoped Principal whose `get` auto-attenuates by the
session's rights — died on principle: rights are declared per
interface, so "read" on a notebook and "read" on an LLM share a
spelling, not a meaning, and automatic cross-cap attenuation would
require a universal rights vocabulary that does not exist. Attribution
and attenuation are **explicit acts on one grant's own vocabulary**:

- A grain acting for a session's principal tags the edge it uses:
  `llm.attenuate(tag = session.principal)` — one visible line, one
  tagged child row, honest audit. (The `withTag` machinery, renamed.)
- Ingress-derived acts-as (attributing by the causality the platform
  can see itself: whose HTTP request, whose session call) remains the
  planned refinement, unchanged by this doc — it is attribution where
  it is *verifiable*, which grain self-report never is.

## Invariants

1. **The row is the delivery.** Offers, wiring, spawn grants, saves:
   all writes; projections (snapshots, callbacks, caretakers) catch
   up. A hibernated grain misses only notifications, never facts.
2. **`announce` is the claims table's only writer.** All reads —
   `describe`, `held`, internal query — are facades over it.
3. **The membrane implements `Cap` on every tracked cap.** Schemas
   never declare platform surfaces; synthesized interfaces get the
   full surface with zero synthesis work.
4. **Attenuation subsets one grant's own rights.** Never translated,
   never automatic, never cross-vocabulary.
5. **Attribution is explicit (tag) or ingress-derived; never
   ambient.** No API's meaning depends on which invisible binding of
   it you hold.
6. **Readiness is registration.** The grain performs it; the platform
   observes it.
7. **Dispatch is `(interfaceId, ordinal)`; bytes are description.**
   No schema comparison ever authorizes anything.
8. **Embodiment is possession of a `Principal` cap**, provisioned at
   registration from `embodied: true` — a structural manifest
   property like `egress:`, install-reviewed, relaunch-changed. At
   runtime only possession is ever checked. One ABI either way.
9. **Nothing platform-special about "tools".** The platform knows
   `many:` slots; names are culture.
10. **Push notifies, pull reads.** Callbacks are diffs over rows;
    every consumer can reconstruct from a snapshot; correctness never
    depends on having heard a notification.

## Decisions decided small (so nobody re-litigates them by accident)

- **No schema dedup, no hashes.** `held()` inlines bytes per entry;
  redundant bytes on a unix socket are cheap, and the protocol stays
  negotiation-free. The one hot path (capscript re-enumerating per
  run) is fine today; if profiling ever disagrees, a *private*
  consumer cache is invisible to the wire. Saved caps freeze the
  bytes themselves onto the sturdy ref at save time — self-contained,
  no dangling reference.
- **No `getInterface` on `Cap`.** A wire method returning the cap you
  already hold, implying a checked conversion nobody performs. A
  checked cast is `describe()` + compare — real information, already
  there.
- **`drop` vs `sever` stay two verbs.** Renouncing an edge you hold
  (always safe, no right) and pruning an edge you granted
  (rights-gated) must never share an audit word.
- **`Desc` is one struct, used by both doors.** `Entry` is literally
  `(Desc, schema, cap)`; a field added to `Desc` appears in point and
  bulk reads automatically. Description is small and repeats; bytes
  are big and ride alongside.
- **`Principal` is not a slot.** Considered and rejected: a slot is an
  offer target — something *others* wire, listed by the powerbox,
  rebindable over the grain's life. Nobody offers a grain its
  identity; the platform would fill that slot exactly once, at birth,
  mandatorily, making every piece of slot machinery dead weight on
  it. Identity is constitutional, so it's a manifest property
  (`embodied: true`, the same genre as `egress:`), provisioned in the
  register response, changed by relaunch. Install review is its
  consent point — and `embodied` next to `egress` in one manifest is
  exactly the pairing an installer should squint at (capscript.md,
  "scripts in the data path").

## Graveyard

Sweep status: staged, in coupling order, now that the fleet is v2.
Stage 1 LANDED — `RebindRequires` is dead (renamed `EvictSessions`,
evict-only; announce evicts directly on the LocalSet; the v1 eager
re-handshake deleted). Stage 2 LANDED; its noted tail — DIRECT
grant mints emitting no slot diff — is CLOSED: shelf shares to a
grain and delegations now slot-target after the mint
(`offer::slot_target_grant`: auto-route the row's interface against
the target's declared slots, stamp `logical`, push the slotBound diff
/ evict, else wake the target for its stash pull). Only `many:` slots
are eligible — a direct mint accumulating into a collection slot is
safe, but auto-displacing a SINGULAR binding (a delegated llm
silently rewiring a chat's backend) stays a user-driven powerbox
move. Spawn deliveries need no diff: slot grants land before the
child boots (the registration snapshot carries them) and the parent
receives its child cap in the spawn result itself. Pull-on-read views
remain as reconciliation, not the delivery. Stage 3
LANDED — the v1 handshake + session.sock are deleted end to end: the
runtime's `serve_sessions_at` listener and `SessionBootstrap` server
are gone (`serve_grain` hard-errors without `DARUDE_PLATFORM_SOCKET`),
the pool is v2-only (an unregistered grain fails with "no v2
registration"), the launch watcher no longer polls session.sock or
opens a v1 platform channel, `DARUDE_SESSION_SOCKET` is no longer
injected, and the `abi:` manifest key itself is deleted — the capnp
surface (api/exports/hooks/interface requires, `grain_needs_rpc`) IS
the dial-in signal: the supervisor binds platform.sock and treats
registration as readiness for exactly those grains, with no knob to
get out of sync with the facts. Code identifiers keep the "v2" name
(`serve_grain_v2`, `grain_v2.rs`, `is_v2`) as the generation label of
the surviving protocol. platformd's unit tests build fake grains in-process
(`rpc::test_grain` registers a local `grain::Server` into the pool —
no sockets, production semantics). `session.capnp` stays in
darude-wire only for two v1-era standalone dev tools
(gvisor-session-spike, forgejo-git-shim's dial binary), each marked
with a graveyard note. Stage 4 LANDED — the sweep is complete:
`interface Persistent`, `interface Taggable`, and
`interface Introspectable` are deleted (persistent.capnp keeps only
`WakeupPolicy`; taggable.capnp is gone; introspectable.capnp keeps
only the `OpaqueCap` struct, a receiver-side cache shape), and no
schema `extends` anything. Holder-facing durability and tagging are
`cap.v1` save/forget/attenuate exclusively — the membrane's dispatch,
the durable wrapper, and every holder call site (watch sets, volume
watches, subagent start, delegate, capscript closure captures) moved
onto them. The dual-role token split: the provider-facing recreate
contract is the new `Recreatable.key() -> (objectId, policy, name)`
(restorable.capnp), which the membrane's eager crossing probe and the
captured-save fallback call; `Restorable.restore(objectId)` rebuilds
from it, and "token sometimes means objectId" ends. Providers vending
rebuildable sub-objects serve two faces on one cap without `extends`
via `darude_runtime::multiface` (a by-interface-id dispatcher —
basic-chat's SelfTrigger, capscript's vended function/closure servers
are the exemplars). The driver's universal methods already spoke
cap.v1 and are untouched.

Each corpse, with cause of death:

- **`platformHandshake` / `handshake` as distinct methods, and the
  `platform_channels` side-map** — the platform channel was an
  ordinary session with the grain as principal, plus policies
  (eviction exemption) that become predicates on the one pool.
- **`requires:` end to end** (manifest slots as *delivery*, the
  resolver, `RequiredCap`, per-session re-push) — rows were already
  the truth; slots return as runtime declarations + snapshot + diffs,
  without the second projection.
- **Slots in the manifest at all** — LANDED for provider slots: the
  code is the authority on its own needs, declared as `SlotDecl`s
  carried IN `registerGrain` (recorded before readiness fires, so an
  offer that awaited a cold target's registration routes immediately;
  `declareSlot` remains for slots grown later — plugin hosts). The
  fleet's llm/web/providers/workspaces/repos slots moved into
  `GrainProfile`; claims persist across hibernation, so routing never
  wakes a previously-run grain. What legitimately stays in the
  manifest is install-reviewed authority and sandbox structure:
  platform-synth requires (self/spawner/notify/delegate — grants the
  installer consents to), `net:` egress, and `mount:` slots (bind
  mounts need pre-boot structure). Spawn slot deliveries land under
  the spawner's asserted name pre-boot; the child's own declaration
  binds them at registration, and the consumer-side pull enforces its
  declared rights minimum. A launch-dialog picker for a never-run
  package would need slot knowledge before first boot — deliberately
  NOT solved by learning from the fleet; later, a package template
  may record its registration info.
- **The provides/exports lists and their reader** — replaced by
  `Session.get` pull + `announce`. Nothing snapshotted, nothing
  stale.
- **`RebindRequires`** — existed to poke stale snapshots. No
  snapshots, no pokes.
- **`Self`** — split along its real seam: tree ops to `Principal`
  (which users share), serving ops to `GrainCtl`, delivery to slots.
- **"Darude", the everything-cap** — this design's own intermediate
  junk drawer. Emptied by the split above; deleted before birth.
- **`Introspectable` / `Persistent` / `Taggable` mixins** — partial,
  opt-in spellings of what the membrane guarantees universally as
  `Cap`.
- **The OpaqueCap triple as protocol** — demoted to receiver-side
  cache; a bare cap self-describes.
- **`Self.watch`, then `authorityChanged`** — session-scoped
  subscription, then its replacement; both obsoleted when slot diffs
  covered every delivery and embodiments pull per turn anyway.
- **Stash-share as a distinct flow** — reified as `many:` slots;
  `offer.rs`'s slot/tool-channel fork closes.
- **First-registrant-wins provenance** — wrong-shaped for shared
  names; claims are per-(grain, name).
- **Socket-existence readiness + `ready_secs` heuristics** —
  registration is readiness.
- **Launch-time wiring (`requiresBindings` / `grant_bindings`)** —
  boot was the last "special" wiring moment. Every slot launches
  unbound and is wired afterwards through the powerbox offer path
  (the shell's launch dialog still asks, but its picks are ordinary
  post-launch slot-targeted offers). One wiring mechanism, one code
  path, and the manifest-exit's launch-ordering problem dissolves.
- **`persistent.capnp`'s dual-role token** — split into `Cap.save`
  (platform token) and `Recreatable.key` (recreate bytes).
- **The `abi: 2` manifest key** — a version knob for a migration that
  finished before anything shipped. The capnp surface in the manifest
  (`api:`, `exports:`, `hooks:`, an interface-typed require —
  `grain_needs_rpc`) IS the dial-in signal, so the key could only ever
  restate it or contradict it. Deleted outright: platform.sock binds
  for exactly the grains with a surface, registration is their
  readiness, and surface-less web apps keep http.sock readiness. Code
  identifiers keep "v2" as the generation label of the surviving
  protocol.

## Open questions

- **`granted()`'s shape.** The subtree can be large and the shell
  wants a tree view; flat list vs. cursor vs. depth-limited walk.
  Decide when the shell actually moves onto it.
- **Offer review for `many:` slots.** Typed slots consent by
  declaration; untyped slots might want a `reviewOffer` hook
  (validate/rename/refuse at offer time — advisory, row still the
  delivery). Additive; defer until a grain wants it.
- **`PrincipalInfo` for `initSession`** — how much identity a serving
  grain gets about its caller (display name lookup? just id + kind?).
  Privacy-flavored; decide with a real multi-user consumer.
- **Saved caps and slots** — should `save()` optionally target a slot
  ("save into tools"), or is unslotted residue + explicit re-offer
  enough? Current lean: the residue is fine.
- **The persona surface on `Principal`** — DECIDED, minimal:
  `profile() -> (persona, notes)` and `updateNotes(notes)` on
  `Principal`. `persona` is OWNER-controlled (shell PUT
  /api/instances/:id/profile), injected by the grain as a leading
  system prompt; `notes` is the agent's own brief pinned text
  ("Humor setting: 75%"), written through its tool
  (`agent_notes.v1`, an in-process shim over `updateNotes`). Both
  small text fields on a `principal_profiles` row, a few KB cap —
  the memory apparatus stays grain territory. The MEMORY GRAIN's
  lifecycle is deliberately deferred: until it's obvious, memory is
  an ordinary grain shared with the agent (tool channel) or wired
  into a `memory` slot on the chat grain — no platform machinery.
- **Wedged-grain containment** — sessions-as-objects share one
  connection; if a pathological grain needs per-session isolation
  back, that's a supervisor policy (kill + re-register), not an ABI
  change. Watch, don't pre-build.

## Migration

Five bites, each shippable and testable alone, ordered so every bite
survives the next. Run v1 and v2 side by side: grain-side, both ABIs
live behind `darude-runtime`'s `serve_sessions` seam (a v2 grain dials
and registers; a v1 grain binds and listens); platform-side, the
supervisor speaks whichever the grain's runtime speaks. Convert
first-party grains one at a time; delete v1 when the last one moves.

1. **Claims.** Re-key `interface_schemas` → claims `(grain, name)`;
   `announce`/`retract` become the only writers; `read_provided_list`
   stops writing (shimmed behind a warning first); wire-known
   interfaces stop shipping bytes; the steal-guard dies. Capscript
   announces its fn/closure sub-interfaces under derived names —
   which fixes the saved-closure attribution wart from bite three as
   a side effect.
2. **Membrane `Cap`.** New caretaker interception arm (`describe`,
   `attenuate` generalizing tagged-children, `save`/`forget`
   relocating Persistent, `drop`); driver's universal methods on cap
   dataclasses (`lens.save()` from scripts); `Held<T>` sugar;
   `Self.get`/`getFunction` results keep the triple as compat cache.
3. **Dial-in.** `platform.sock` + `Bootstrap.registerGrain`;
   readiness = registration for v2 grains; `Session.get` pull
   replaces the provides list; sessions become objects. The
   supervisor's poll-and-retry readiness path remains only for v1
   grains.
4. **Slots.** `declareSlot`/`retractSlot` + the needs-claims rows;
   slot-targeted offers only, validated against declarations; `many:`
   slots for chat/capscript (`tools`); `slotBound`/`slotRevoked`; the
   stash-share UI and `offer.rs`'s fork close; managers move from
   requires-delivery to slot wiring; `slots:` leaves the manifest.
   (Landed: declarations as rows, offer routing validates typed
   claims and explicit-picks untyped ones, the `slotBound` push to
   registered grains, capscript's `tools` declaration, and `held()`
   projecting runtime claims as slots — capscript's stash is now
   literally the `tools` slot's bindings plus the loose entries.
   Still open in this bite: the manager rewiring and the manifest
   exit.)
5. **Principal.** `embodied: true` provisioning the `Principal` at
   registration; `whoami`/`held`/`granted`;
   the shell's capabilities and audit pages move onto `Principal`
   (proving the users-are-principals claim); `Self` deleted;
   graveyard swept (mixins out of schemas, `watch`, the v1 handshake
   methods, `RebindRequires`) when the last v1 grain converts.
   (Additive half landed: the manifest flag, the Principal interface
   in grain-v2.capnp — whoami/held/granted/restore implemented over
   the Self machinery, sever/observe declared but Unimplemented until
   the membrane's cap→row reverse map — provisioned in the
   registerGrain response and delivered grain-side via
   GrainProfile.on_registered. Still open: a first embodied consumer,
   the shell moving onto Principal, the Self deletion + sweep.)
