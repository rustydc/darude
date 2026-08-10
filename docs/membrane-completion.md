# Membrane completion: every wire cap is a durable row

**Status:** implemented, staged in this order: Stage 1 (sever-time
subtree expansion), Stage 2 (delegation rows for branded caps crossing
the membrane, with the **generalized unwrap** — see below), and Stage
3 (eager recreate keys at crossing, restore-and-retry on a dead
captured session, `save()` served locally from the armed key, and
holder-side re-vend of keyed rows through the discovery walk).
Key-stability guidance lives in grain-authoring.md §5. Still open:
pruning keyed rows whose restore fails permanently (today they fail on
use, like severed caps, but are not GC'd), and folding the saved-token
vend path into the keyed-row vend path (two restore-backed vends
remain: `vend_saved` for tokens, `vend_grant` for keyed rows).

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

### The generalized unwrap: the nearest node you already are

Return-home and same-holder turned out to be two special cases of one
rule: **hand the destination the nearest node of the passed cap's
delegation chain it already is.**

- destination == an **ancestor row's subject** → re-mint a caretaker
  on *that* row (`Broker::nearest_ancestor_with_subject`, the
  `observer_for` chain-walk pattern). This is the ping-pong shape — a
  delegated copy flowing back toward its granter — and without it,
  every bounce would mint a fresh row chained under the intermediary,
  entangling the granter's access to its *own* cap with the
  intermediary's standing. Routing history is not authority. Safe by
  construction: an ancestor-subject match hands the destination only
  authority it already holds.
- destination == the **passed row itself** (its holder) → pass as-is;
  it already *is* that holder's handle (the loop-back shape the
  cross-connection tests pin).
- destination == the **hosting vat** at the root of every chain →
  return-home, pass as-is without a lookup. A grain handed its own
  object has nothing to mediate.

(In every as-is/re-mint case the cap stays branded: "unwrap" means "no
new row", never "strip the membrane" — a raw reference would trip the
export tripwire on the next crossing.)

### Platform-synth caps refuse to cross

A platform-synthesized cap (`spawn.v1`, `shelf.v1`, `self.v1`, …) is
launch-granted, scope-carrying machinery — the guardrails already keep
synth grants out of stash entries so a sweep can't turn a platform
manager into a model-facing tool. The same posture at the membrane:
a synth cap crossing a caretaker call is refused, not forwarded and
not re-rowed. Nothing legitimate does this today; anything that wants
to should be an explicit platform feature (spawnMask-style), not an
accident of forwarding.

## Stage 3 — eager durability keys (mechanism implemented)

`durable-held-caps.md` already names this in miniature: its
"Mechanism 1b" — the provider tags the recreate key when it *passes*
the cap, rather than answering a `save()` forward later. Stage 3 is 1b
promoted from an alternative to the default, for every cap on the
wire.

**The wire story is decided and built: the membrane saves eagerly.**
When a raw cap crosses (`wrap_cap`), the caretaker fires a detached
`Persistent.save()` at the provider-side hook. On success the recreate
key is armed in-memory on the caretaker (an `Rc` cell shared by any
delegation/re-mint siblings of the same underlying cap) and recorded
on the crossing row (`restore_key`, migration 0048). No wire-format
change, no grain-side helper needed for the grains that already
implement `Persistent.save()` — the eleven `darude_runtime::watch`
sources and the bridges compute exactly these keys today, just lazily.
A cap whose `save()` is unimplemented stays keyless: **captured,
session-bound semantics** — the honest escape hatch for caps that are
truly ephemeral (a streaming sink inside an in-flight `agent_stream`,
a mid-iteration cursor).

**Survival is a retry, not a resolver change.** A keyed captured cap
whose forward fails restores the sub-object at its *hosting* vat
(`upstream_vat` — not the crossing channel's provider, which differs
for a params-crossed cap), through the ordinary session pool +
`restorable.restore(key)`, waking the host if needed, then re-issues
the call — one clean invoked/ok audit pair, invisible to the caller.
The "captured" limitation in `generic_caretaker.rs`'s
known-limitations block is closed for keyed caps: provider hibernation
becomes transparent without anyone running the save dance.

**`save()` is served from the armed key.** The eager save captures the
provider's whole answer — key, wakeup policy, display name — so a
holder-side `Persistent.save()` on an armed caretaker mints its
SturdyRef and records the saved_cap *locally*: no provider round trip,
and it succeeds even after the captured session died (the forward
could not). The forward remains as the fallback for a save that races
ahead of the arming. The two-lifetimes rule from durable-held-caps.md
survives untouched: every cap is born *rehydratable*, but retention —
the saved_caps registry, wake policies, `forget()` — stays an explicit
act.

**Holder-side re-vend.** A keyed crossing row is a complete rebuild
recipe: `object_id` records the cap's HOSTING vat (not the crossing
channel's provider), `offer_interface` records what it vends, and
`restore_key` how to rebuild it — an ancestor's key counts, since a
delegation chain wraps one underlying cap
(`Broker::restore_key_for`). The discovery walk lists such a row like
any grant, and `vend_grant` vends it RESTORE-BACKED (the saved-cap
shape), so after the *holder's* restart it re-pulls the cap and the
first call restores at the host. Both sides of hibernation are now
symmetric: holder re-pulls, provider re-wakes.

**Retention, decided:** crossing rows are the delegation ledger — they
live until severed, like offer rows, bounded by distinct
(cap, destination) pairs via the durable dedup. There is no
session-scoped sweeping; a row whose restore fails permanently fails
on use (the same surface as sever) and pruning those is the one open
lifecycle item.

- **Failure is the existing failure.** Restore already fails (deleted
  object, state gone) and dead tokens are already GC'd on failed
  fires. Eager keys move those failures to arbitrary call sites — but
  call sites already handle exactly this class, because sever surfaces
  there. "Gone" and "severed" become one call-time error family.
- **Keys are a compatibility surface.** A key minted by package v1
  must restore under package v2 — stability discipline lives in
  `grain-authoring.md` §5.

What Stage 3 retires: the `save()`-forward RPC as the common path
(Mechanism 1a survives only as the unarmed fallback), and the
specialness of captured caps — a passed cap, a saved cap, and a
granted cap are now the same thing: a row with a rebuild recipe,
listed by the discovery walk, re-pulled after the holder's restart.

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
- **The wire story for keys — decided: eager membrane-side save.**
  Bare `Capability` fields in typed schemas can't carry inline data,
  so the key never rides the wire at all: the membrane calls the
  provider's own `Persistent.save()` at crossing time, detached. The
  key stays membrane metadata — the receiving grain never sees it.
- **Eager save changes *when* provider-side save effects run.** A
  provider whose `save()` persists bookkeeping (the watch sources'
  save/persist/re-arm) now does so at pass time rather than at the
  holder's save. Those paths are designed idempotent; a provider for
  which eager save would be wrong can refuse it (an error just leaves
  the cap ephemeral).
