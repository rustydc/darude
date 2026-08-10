# Membrane completion: every wire cap is a durable row

**Status:** design of record, staged. Stage 1 (sever-time subtree
expansion) and Stage 2 (delegation rows for branded caps crossing the
membrane, return-home unwrap) land together with this note. Stage 3
(eager durability keys) is designed here, not yet implemented.

The platform's stated invariant (docs/cap-lifecycle.md) is:

> The durable grant row is the authoritative record; the live caretaker
> is a cheap, disposable projection minted from it.

Three places fall short of that invariant today, and they are one
story: a **caretaker-branded cap passed through another caretaker**
keeps its original row (wrong subject, no delegation record); a
**captured cap** (returned from or passed into a call) is valid only
for the provider session that produced it unless someone runs the
save dance; and the **sever check** does an ancestor walk on the hot
path when the rare operation (sever) could pay that cost instead.
This note closes all three, in dependency order.

## Stage 1 — sever expands the subtree; the call path does a set lookup

`Broker::is_severed` never touches SQLite — it walks the in-memory
`parent_of` map looking for a severed ancestor, bounded at
`MAX_SEVER_WALK` hops, holding the read lock (broker/src/lib.rs). The
walk is cheap, but it puts depth-dependence and the cycle guard on the
common path to serve the rare one. Inverted:

- **`sever()` expands.** Severing a row inserts the row *and every
  descendant* into the in-memory severed set — the downward walk
  `subtree_cap_ids` already implements ("the `is_severed` walk in
  reverse"). O(subtree) once, at sever time.
- **`is_severed()` is one lookup.** No walk, no depth bound, no cycle
  guard on the call path.
- **Mint under a severed parent refuses.** The up-walk used to catch a
  row minted after its ancestor was severed; with eager expansion,
  `grant_capability` must refuse a parent whose chain is severed. This
  was arguably a bug before — every path that mints (offers, shares,
  crossings, spawns) has already sever-checked the authority it mints
  under, so a severed parent at mint time means a racing revocation,
  and fail-closed is correct.
- **The database is untouched.** `revoked_at` stays stamped only on
  the directly-severed row; descendants stay logically severed. The
  audit doctrine ("the honest check is behavioral — the next use
  fails") survives verbatim. Boot rehydration re-expands the
  transitive set from the direct-severed rows plus the parent map, one
  pass, no schema change.

Cycles (nothing in the schema forbids a `parent_id` cycle, though the
API can't create one — `parent_id` is written once, at INSERT) keep
the old fail-closed posture where the walks now live: the expansion
walks carry visited sets, and rehydration **quarantines** any id whose
ancestor chain never reaches a root into the severed set, which is
what the per-call walk's hop-bound used to guarantee.

## Stage 2 — a branded cap crossing the membrane mints a delegation row

`generic_caretaker.rs` re-wraps caps crossing a forwarded call in both
directions — but in two arms with different honesty:

- A **raw cap** (a grain-local object) is wrapped in a child caretaker
  whose broker row is parented to the caretaker it crossed through,
  deduped by hook identity. This arm matches the doctrine.
- An **already-branded cap** (anything carrying a
  `darude_caretaker_id`) was passed **as-is** — "never double-wrap a
  cap that's already inside the membrane."

The as-is arm avoided double-audit and wrap chains, but it lost three
things the delegation tree provides everywhere else:

- **Attribution.** The destination exercises a row whose `subject_id`
  is the original holder. When the agent forwards its rustpad cap into
  code-exec, code-exec's edits audit against the *agent's* grant,
  indistinguishable from the agent calling directly.
- **Revocation granularity.** No row records "A handed this to B", so
  B's access cannot be severed without severing A's.
- **Visibility and durability.** No row means the passed cap never
  appears in B's `Self.held()` and dies with the session — against the
  grain of the pull-first model, where the row *is* the delivery.

### The rule

A branded cap crossing a caretaker mints (or reuses) a **delegation
row**:

- **Parent = the passed cap's own row** — not the crossing channel.
  "Re-sharing chains under the sharer's cap" is already the doctrine
  for `viaAgent` shares and agent deliveries; grain-to-grain passing
  is the same act. Transitive sever from the original grant reaches
  the delegation for free; the delegation alone is severable without
  touching the passer.
- **Subject = the destination grain.** Audit rows land where the
  authority is exercised. The passer stays visible as provenance (the
  parent chain), not as the subject.
- **Rights copy verbatim.** A bare pass can't widen and doesn't
  attenuate; attenuation stays an explicit act (`delegate`, share
  dialogs, offer pickers).
- **Dedup by row identity, not pointer identity.** The branded case
  hands us something better than `get_ptr`: the crossing dedups on
  `(passed row id, destination subject)` and reuses a live existing
  child row. Durable dedup — the same pass after a hibernation cycle
  finds the same row — with no allocation-address ABA hazard and no
  cache pinning.
- **One interposition on the call path.** The child caretaker forwards
  to the same upstream as its parent (`LazyProvider` identity copied),
  not through the parent caretaker object — one hop, one audit row per
  call, while the delegation *tree* records the full chain. This is
  how `withTag` children already behave.

### Return-home unwrap

A cap passed back to the grain that is its object (the loop-back the
caretaker tests pin) is not a delegation — it's the cap going home.
Classic membrane behavior applies: when `destination ==
row.object_id`, pass without minting a row. The membrane exists to
mediate between mutually distrusting parties; a grain calling itself
through its own cap has nothing to mediate.

(We pass the branded cap as-is rather than unwrapping to the raw hook:
as-is keeps the sever check and audit on the existing row, costs one
interposition, and avoids handing a grain a raw reference that would
trip the export tripwire if it ever re-crossed. "Unwrap" here means
"no new row", not "strip the membrane".)

### Platform-synth caps refuse to cross

A platform-synthesized cap (`spawn.v1`, `shelf.v1`, `self.v1`, …) is
launch-granted, scope-carrying machinery — the guardrails already keep
synth grants out of stash entries so a sweep can't turn a platform
manager into a model-facing tool. The same posture at the membrane:
a synth cap crossing a caretaker call is refused, not forwarded and
not re-rowed. Nothing legitimate does this today; anything that wants
to should be an explicit platform feature (spawnMask-style), not an
accident of forwarding.

## Stage 3 — eager durability keys (designed, not yet implemented)

`durable-held-caps.md` already names this in miniature: its
"Mechanism 1b" — the provider tags the recreate key when it *passes*
the cap, rather than answering a `save()` forward later. Stage 3 is 1b
promoted from an alternative to the default, for every cap on the
wire:

- **At vend**, the grain-side runtime attaches a rebuild key to each
  cap it exports — provides caps, result caps, param caps alike. One
  closure per cap type (`pad:default`, `conversation:42`,
  `watch:<inbox>`); the Sources wired on `darude_runtime::watch`
  compute exactly these keys today, just lazily. The export helper
  takes `Option<key>`: **a cap vended without a key keeps captured
  (session-bound) semantics** — the honest escape hatch for caps that
  are truly ephemeral (a streaming sink inside an in-flight
  `agent_stream`, a mid-iteration cursor).
- **At the membrane**, the crossing stores the key on the row it mints
  (Stage 2), so every caretaker is born as what the durable wrapper is
  today: a restore-backed `LazyProvider::sub_object` that reuses the
  live session when there is one and otherwise wakes the provider and
  `restore(key)`s. The "captured" limitation in
  `generic_caretaker.rs`'s known-limitations block disappears:
  provider hibernation becomes transparent on every keyed cap, not
  only ones somebody remembered to `save()`.
- **`save()` becomes a retention flag.** The two-lifetimes rule from
  durable-held-caps.md survives — it must, because a hibernated
  holder's dropped wrapper is still indistinguishable from an
  unsubscribe. Every cap is born *rehydratable*, but a crossing row's
  default lifetime stays session-ish; `save()` — now a free, local,
  infallible flag-flip on a row the platform already holds — is what
  marks "keep this across my naps", and `forget()`/sever end it.
  Rehydratability is a property of the wire form; retention stays an
  explicit act.
- **Failure is the existing failure.** Restore already fails (deleted
  object, state gone) and dead tokens are already GC'd on failed
  fires. Eager keys move those failures to arbitrary call sites — but
  call sites already handle exactly this class, because sever surfaces
  there. "Gone" and "severed" become one call-time error family.
- **Keys are a compatibility surface.** A key minted by package v1
  must restore under package v2 — keys need the same stability
  discipline as schemas (stable names, not memory addresses; version
  them if the shape changes). One paragraph for
  `grain-authoring.md` when this lands.

What Stage 3 retires: the `save()`-forward RPC (Mechanism 1a), the
remaining specialness of saved caps in discovery (a passed cap, a
saved cap, and a granted cap become the same thing — a row with a
rebuild recipe, listed by `Self.held()`, re-pulled after the holder's
restart), and — combined with Stage 2 — the asymmetry between the two
sides of hibernation: holder re-pulls, provider re-wakes.

## Hazards, written down

- **Row growth.** Stage 2 mints one row per `(passed cap, destination)`
  pair — bounded by the dedup, and the honest ledger anyway. The GC
  question (when does a delegation row for a dropped pass die?) is
  Stage 3's retention rule; until then, delegation rows live until
  severed, like offer rows.
- **Double audit is avoided, not risked.** The child forwards directly
  to the parent's upstream; only the child's row audits the call. The
  parent's row still audits calls the *parent's holder* makes.
- **A racing sever at mint.** Stage 1's refuse-on-severed-parent
  closes the only ordering gap eager expansion opens. The refusal is
  fail-closed and unreachable except mid-revocation.
- **Stage 3 needs a wire story for keys.** Bare `Capability` fields in
  typed schemas can't carry inline data; the key travels either as a
  session-protocol side channel (the export table answers "key for
  export N", one cheap round trip per first crossing, deduped) or as
  an eager membrane-side `Persistent.save()` call at crossing time.
  Decide when implementing; nothing in Stages 1–2 depends on the
  choice.
