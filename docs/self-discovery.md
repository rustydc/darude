# Self-discovery and the authority shelf

**Status: implemented through §Migration step 4.** `self.v1` is served
by the platform (`rpc/self_cap.rs`, `rpc/discovery.rs`): the read half
(`held`, `get`, slots), `sever` and `observe`, `announce` (which the
capscript grain's deploy path uses), and the compatibility shim that
projects it onto the old `requires:` resolver; basic-chat holds it.
Step 5's push-path retirement is mostly done too: the `restored`
re-vend push is deleted, and `RebindRequires` survives only as the
`EvictSessions` fallback behind an admin sever (`state.rs`). What this
doc calls `watch(cb)` was built and then retired — graveyard stage 2;
the `self.v1` method answers Unimplemented — in favour of the
platform-pushed `Grain.slotBound`/`slotRevoked` (docs/grain-abi-v2.md),
which basic-chat's `refresh_requires` rides. Still open: the deferred
`tag`/`spawn`/`attenuateAndDelegate` operations, platform-synthesized
caps via `get()` beyond `delegate`, and the manager slots (spawner,
notify) that remain `requires:`-only. This is the design of
record for a grain/agent/user's view of *its own authority* — how it
discovers the caps it holds, organizes them, and administers the subtree it
rooted. It unifies several things the platform does today in separate,
bespoke ways: the bootstrap handshake's push of bound caps, the
`restored`/replay-on-Ready re-push, `RebindRequires`, powerbox/offer
delivery, the shelf projection, and the admin-only observer attach. The
audit read-scope work (`Broker::subtree_cap_ids`, `observer_for`) already
poured the foundation; this is what it's for.

Nothing here ships yet; the last section stages the migration.

## Why: one thing solved five ways

A grain's relationship to its authority is currently a scatter of
mechanisms that are all really *"this principal's authority changed,
(re-)deliver it"*:

- **Handshake push.** `SessionBootstrap.handshake(principal, requires,
  restored) -> provides` (`schemas/session.capnp`) hands the grain its
  bound caps as *arguments*. Authority is a fixed set pushed in per session.
- **`restored`** re-vends durable (saved) caps at bootstrap — a second push.
- **`RebindRequires`** (`state.rs`) evicts a grain's sessions and re-runs
  the factory when a grant changes — a re-push on every change.
- **Powerbox / `accept_cap`** thread offered caps in through yet another
  channel.
- **The shelf** projects the *user's* home from the lattice — a read view,
  but only for users, and only in the shell.
- **Observer attach** (the audit work) is admin-only HTTP; a grain can't
  administer its own subtree.

Every one of these is "read or react to my authority." One discoverable,
watchable, administrable surface replaces all of them.

## The foundation: two structures, not one

The mistake to avoid is treating "the shelf" as a rendered view of the
delegation lattice. There are **two different structures** over the same
caps — and they differ in *shape*, not just in edge:

| | **Delegation lattice** | **Filing** |
| --- | --- | --- |
| Question | who granted this, who can revoke it | where do *I* keep it |
| Shape | **single-parent tree** — one granter per cap (`parent_id`), because "who revokes" must be unambiguous | **many-to-many membership** — a cap belongs to zero, one, or many shelves; shelves nest and can be multi-membered |
| Controlled by | the **granters** | the **holder** |
| Mutable by you | **no** — you can't re-file authority out from under the granter who can revoke it | **yes** — arrange freely |
| Drives | transitive sever, audit scope, metacap targets | discovery, the shelf, navigation |
| Walk | `subtree_cap_ids` (parent-descendants) | roots-first navigation |

They are orthogonal and meet in exactly one place: **the delegation lattice
is the source of truth for a cap's *existence*, so a cap that gets revoked
vanishes from all its filings at once.** Filing organizes real holdings; it
can never conjure or outlive one, but it *can* place one in several shelves.

Two consequences of the shape difference are worth stating up front, because
they dissolve puzzles that only appear if you (wrongly) make filing a
single-location tree:

- **Filing is multi-location.** The same grain in two shelves is *one cap
  with two membership edges*, not two grants. "Move" is remove-from-A +
  add-to-B; "also-file" (an alias/tag) keeps it in both.
- **Root is derived, not stored.** The root shelf is *not* an "unfiled
  bucket" you maintain, nor a flat projection of everything you transitively
  hold. It is exactly **the caps you hold that have no filing-parent** —
  `held − filed`. So filing a cap anywhere removes it from root
  automatically (it now has a parent in your tree); a newly-offered cap lands
  at root automatically (it has none); and deleting a shelf re-surfaces its
  now-orphaned members at root automatically (they lose their only edge).
  There is no stored root and no "spill" operation — just the projection.
- **Deleting a folder never revokes.** Folder-delete only drops membership
  edges; by the projection, orphaned caps re-surface at root and everything
  else survives untouched. *Severing* is the separate *delegation* op that
  actually revokes. They only look entangled if filing and delegation are
  conflated.

### Hold vs. rooted (get this precise)

A third relation — *who holds* a cap (`subject`) — selects *whose* shelf you
are looking at, and it does **not** coincide with the delegation subtree:

- **Held** (`subject = you`): what you can *use*. This is your shelf.
- **Rooted** (descendants of your root in the delegation lattice): authority
  you *granted*, whose exercise you can audit and whose caps you can sever.

These overlap but differ, and the difference is load-bearing:

- *Held ∩ rooted* — caps you own and use.
- *Held − rooted* — a cap **shared to you**: you hold it, but it's chained
  under the *sharer's* grant, so **they** revoke and audit it, not you. You
  can drop it; you can't sever it.
- *Rooted − held* — a cap you **delegated onward**: you rooted it (it's in
  your subtree, you can sever it), but a delegate is the holder.

So a cap Alice shares to Bob shows on **Bob's shelf** (he holds it) but in
**Alice's audit scope** (she rooted it) — Alice lent Bob her authority and
sees what he did with it; Bob's own subtree is unaffected. The shelf shows
*held*; the metacap's sever/observe act on *rooted*. This falls straight out
of the rooting rule (a share is "chained under the sharer's own cap").

## The one walk, rooted per principal

Discovery is a single function: *enumerate the caps a principal holds,
organized by its filing.* What differs is only the root:

| Principal | Discovery root | Sees |
| --- | --- | --- |
| **User** (console / shelf) | their (parentless) root | their held caps |
| **Agent** | its root (parented under its owner) | the agent's held caps |
| **Embodied grain** | *the agent's root*, via acts-as | the agent's drawer |
| **Normal grain** | itself | its own bound + offered caps |

The sharp point: **acts-as re-roots the walk.** Embodiment isn't a separate
delivery path — it's "discover as the agent." An embodied grain sees the
agent's holdings because its discovery root *is* the agent
(`X-Darude-Acts-As`, resolved live per request today). One function, a
root-resolution step, no `embodied`-vs-`normal` branch.

**Saved persistent caps merge in.** A principal's durable SturdyRefs (the
current `restored` list, `saved_caps`) appear in the same enumeration as
*restorable* entries — filtered to the live ones (a saved token whose grant
was severed doesn't appear), and **restored on `get`, not on list** (so
enumerating doesn't wake every saved provider). This retires `restored` as a
handshake argument: "caps I saved" is just another source the walk merges.

## The shelf is the filing graph

The shelf is **your roots, navigated** — not a flat projection of everything
you transitively hold. Root is derived: it's the caps you hold with no
filing-parent (`held − filed`), so it behaves as an inbox — new caps appear
there, and filing one anywhere removes it. From root you descend into
sub-shelves and agents to find the rest. Filing a cap adds a membership edge;
*moving* it is just remove-then-add, and a cap can be filed in several
shelves at once. This is all coherent because filing is holder-controlled
organization that changes *membership*, never delegation: the granter's power
to revoke is untouched no matter where you file — and because root is the
projection of the unfiled, it never needs its own bookkeeping.

### Three entry kinds

- **Leaf cap** — a grain/tool you use. Rendered as a leaf, though it still
  *has* a walkable authority for management.
- **Sub-principal** — an agent (or embodied body). Expands to *its* shelf
  (the walk re-rooted at it). Recursive.
- **Container** — either a **folder** (pure organization you own) or a
  **nested `shelf.v1` cap** (someone else's shelf you hold a cap into).
  Both expand.

Structurally every principal has a walkable subtree, but entries are
*rendered by role*: tools as leaves, agents and folders as expandable. Don't
force-expand a leaf tool into its plumbing.

### What filing does and doesn't do

Because filing is many-to-many membership and delegation is a single-parent
tree, the operations stay cleanly separated:

- **Revoke-while-filed.** A granter severs a cap you'd filed anywhere → it
  vanishes from *all* its filings at once. The delegation lattice is the
  source of truth for existence.
- **Delete a folder = unfile, never revoke.** Dropping a folder removes its
  membership edges; caps left with no edge re-surface at root by the
  projection, everything else is untouched, and nothing is revoked. Revoking
  is the *separate* sever op on the delegation lattice. No ownership-dependent
  cascade puzzle — the two are different structures.
- **Multi-location, not hardlinks.** The same grain in two shelves is *one
  cap with two membership edges*, not two grants. Aliasing is free; it costs
  no extra delegation.

### Agents have two faces

An agent entry is both *a drawer* (open it → its shelf, to see and prune
exactly what it can do, drill into a sub-agent) and *an actor* (a persona
you chat with, that runs a loop, that can be embodied). The shelf view is
**one projection** of the agent — its authority — not the whole of it.
"An agent is a shelf" is true structurally and misleading if taken to mean
the agent is *only* its caps.

## The `Self` metacap

Bootstrap hands a grain **one cap: `Self`** — the reflective handle on its
own authority. It has a **read half** (discovery) and an **operations half**
(the metacap from the prior design):

- `held()` / `get(label)` — navigate the filing graph; `get` restores saved
  caps and re-roots into sub-principals.
- `watch()` — a `trigger.v1` that fires on any authority change (a cap
  offered, shared, severed), so the holder re-enumerates.
- `observe(target, observer, capture, gate)` — attach an observer
  (docs/audit.md) to a cap you rooted.
- `sever(target)`, `tag(target, …)`, `spawn(package, …)`,
  `attenuateAndDelegate(target, rights, to)` — the reflective operations.

**Targeting reuses what exists.** A grain names a target by passing the cap
it holds; the platform recovers its broker id with
`hook.darude_caretaker_id()` — the exact move `spawner.rs:439` already makes
for spawn-passed caps — then checks the id is in the caller's *rooted*
subtree (`subtree_cap_ids`) before acting. `observe` then calls the same
`mint_sturdy_ref` + `set_observer_config` the admin attach already uses. The
machinery is built; `Self` is the grain-facing front door onto it.

**Not a god-cap.** The operations are attenuable by a rights vocabulary
(`[spawn, sever, observe, manage, delegate]`) — a `Self` with `rights:
[spawn, observe]` can't sever — and every operation is scoped to what the
walk returns: **you administer only authority you rooted, never outside your
own subtree.** That scoping is the whole safety story, and it's the same
`subtree_cap_ids` check throughout.

**In / out.** In: reflective ops over your subtree (spawn, sever, observe,
tag, attenuate-and-delegate) + discovery. Out: anything that reaches
*outside* your subtree — sharing to arbitrary users, acts-as binding,
node-wide admin — those stay owner/admin. Also out: interface-specific
metering (token budgets live in `llm.chat.v1` results, so they're a
specialized observer, not a generic metacap op — see docs/audit.md).

## The handshake rethink

Once a grain can *enumerate* its authority, it doesn't need it *pushed*. The
factory stops being `handshake(requires, restored) -> provides` and becomes:
bootstrap yields `Self`; the grain **pulls** its caps (`held`) and **watches**
for changes. `provides` stays declared (the platform must know what a grain
serves). What this retires:

- `Required` handshake args → `held()` / `get()`.
- `restored` re-vend → discovery merges saved caps, restored on `get`.
- `RebindRequires` (evict + re-handshake on every grant change) → a `watch`
  fire.
- `accept_cap` / powerbox delivery → offered caps simply appear in `held`.

Manifest `requires:` stays as **declared intent** — the launch dialog and
review still need "what this grain wants" up front. Discovery *delivers*
them; the manifest still *declares* them. And per-session rights filtering
(today a handshake argument) becomes a **filter on the query**.

## Migration

Do not rewrite the handshake first — that would migrate ~25 grains to
validate an unproven model. Sequence it so each step stands alone:

1. **Generalize the walk.** ✅ *Built.* `subtree_cap_ids` → a cap-*detail*
   enumeration (interface, label, rights, provenance), rooted per principal,
   rights-filtered, saved-caps merged. Two layers, held vs. rooted kept
   distinct: the broker walk (`Broker::held_caps(subject)` — grants + live
   saved-cap merge, projected to `CapDetail`; `Broker::rooted_caps(root)` —
   the subtree view for observe/sever targeting, severed caps filtered) and
   the platformd policy layer (`rpc::discovery::enumerate_held` — resolves a
   requires-bound cap's interface from the holder's manifest and applies the
   rights filter with the platform-synth exemption). Provisional: the
   per-session rights-filter semantics (an open question below).
2. **`Self` read** — ✅ *Built (read half).* `self.v1`
   (`rpc::self_cap::SelfImpl`, vended as a platform require like spawn/…):
   `held()` projects the walk and **inlines a live-but-lazy cap per entry** —
   a grant forwards to its provider; a saved cap is a *restore-backed*
   caretaker (`LazyProvider::sub_object`) that wakes the provider +
   `restore()`s the sub-object at its real interface on first call. Neither
   dials anything until called, so enumerating still wakes nothing — the
   earlier "restored on get, not list" split was a red herring (an eager
   restore we never actually did). `get(label)` is now just that same vend
   addressed by one label (schema packaged for lowering), for a caller that
   wants one cap without the list. A saved entry is labelled by a
   PROVIDER-OFFERED name — `Persistent.save()` returns a suggested display
   name (the provider is the only party that knows what its objectId means),
   recorded on the `saved_caps` row and used as the entry label (else the
   interface). Advisory only; the holder can override it later via the shelf.
   `watch(cb)` — *since retired* (graveyard stage 2: the method still
   exists in `self-v1.capnp` and answers Unimplemented; the platform now
   pushes `Grain.slotBound`/`slotRevoked` instead, docs/grain-abi-v2.md) —
   fired the callback (coalesced) on an authority change — a broker
   `subscribe` (a new removable-listener handle) bridged over an mpsc to a
   LocalSet task that owns the cap; the `Subscription` lives in that task,
   so a dead callback (grain gone) tears the watch down with no listener
   leak. A LIVE watch (connected sessions), not a durable wake — a
   hibernated holder isn't woken (that needs a durable callback, a later
   step). The operations half is landing incrementally (next item);
   vending platform-synth caps via `get()` stays deferred.
2a. **`Self` operations half** — ✅ *`sever` + `observe` built.* Both take a
   `target` by passing the cap the caller holds; `SelfImpl::target_cap_id`
   recovers the broker id (`spawner::caretaker_row_id`, the spawn move) and
   checks it is in the caller's rooted subtree (`Broker::is_rooted_by` — the
   union of `subtree_cap_ids` over the caller's held caps). Each op is
   attenuated by the Self grant's rights (`sever` / `observe`), which the
   manifest declares and `grant_self_caps` mints, so a Self minted without a
   right can't perform that op. `observe` reuses the admin attach verbatim
   (validate `observer.v1`, `mint_sturdy_ref` chained under the target grant,
   `set_observer_config`). Deferred: `tag` / `spawn` (redundant with
   `spawn.v1`) / `attenuateAndDelegate`.
3. **Prove it on the agent.** ✅ *Built (additive).* basic-chat holds a
   `Self` cap and, each turn, enumerates `held()` and lowers any leaf-tool
   grant not already in the stash (`AppCtx::lower_self_tools`) — so a cap it
   holds but that never rode the powerbox becomes callable. Additive and
   deduped: the stash stays primary; Self fills the gap. Re-enumeration is
   per-turn (the turn loop already rebuilds tools) pending `watch()`. Full
   replacement of the ad-hoc tool assembly is the eventual destination.
4. **Compatibility shim.** ✅ *Built.* `SupervisorRequiresResolver` now
   sources its cap enumeration from `rpc::discovery::enumerate_held` (the
   same held-grants walk `Self.held()` uses) instead of a separate
   `list_capabilities_for_subject`, picking the grants whose `logical` fills
   a manifest slot. Per-session `rights` is passed straight through as the
   discovery query filter — so "per-session rights filtering becomes a
   filter on the query" is now literally true (empty on the platform channel
   today, hence behaviour-preserving: same grant set + order, unchanged
   per-cap vending). The handshake and discovery share one walk, which is
   what lets step 5 retire the push paths. `provides` stays declared;
   grains are unchanged. Proven end to end by
   `tests/handshake_over_discovery.rs` (real install → wire → resolve).
5. **Retire the push paths** — `RebindRequires`, `restored`, bespoke offer
   delivery — only once nothing depends on them. ✅ *Mostly done* (the
   per-path notes below are the audit trail, oldest first): the `restored`
   re-vend push arm is deleted; `RebindRequires` is reduced to the
   `EvictSessions` fallback behind an admin sever; offer delivery is
   slot-targeted (`slotBound`) rather than a re-push. The
   `RefreshTrigger`-on-`Self.watch` mechanism described next was itself
   superseded: basic-chat's `refresh_requires` is driven from the
   registration path (`Self.watch` is graveyard). Readiness, per path:

   - **`RebindRequires`** (evict + re-handshake on a requires-sever) — **one
     sender**: the admin `sever` endpoint (`http.rs`), only for a
     `logical`-bound cap; the powerbox `many:`-slot bind evicts inline, not
     through this. Its sole effect is refreshing a *connected* grain's
     pushed `requires` set. Retireable once grains re-pull requires via
     `Self.held()`/`watch()` instead of consuming `ctx.requires` at
     handshake. Smallest blast radius of the three. **In progress:**
     basic-chat's `RefreshTrigger` now re-pulls its *vendable* requires
     slots reactively on a `Self.watch` fire — `llm` (a grant leaf) and
     `delegate` (a platform-synth cap, made vendable through Self via
     `SelfImpl::vend_synth`) — through the generic
     `AppCtx::cap_from_self_by_slot`. **Everything-runtime wiring landed
     alongside:** boot-time requires are gone (launch never demands
     bindings; `requiresBindings` is optional sugar), and SINGULAR slots
     are powerbox-wired like `many:` ones — binding an occupied singular
     slot REPLACES it by UNBINDING the displaced grant (`logical`
     cleared; the authority stays live and held, severable explicitly —
     rebinding repoints the consumer, never destroys authority as a
     side effect), then re-handshakes. This is the sever → error →
     rewire loop as a first-class flow
     (`e2e-slot-rs.sh` pins launch-unbound → clean per-turn error →
     wire → rebind-replaces). Two rebind-consistency bugs fell out and
     are fixed in basic-chat: a stale in-flight `Self.watch` re-pull
     could clobber a fresher binding (now guarded by `requires_gen`,
     last-started-wins), and the `llm_for` delegation-tag cache kept
     `withTag` children of the replaced root (now cleared on every
     binding write). Blocker (a) — the *heavy* platform-synth managers —
     is CLOSED: the platform-channel `SelfImpl` now carries a `SynthCtx`
     (data_dir, cmd_tx, event bus, public scheme/host), so `vend_synth`
     builds spawn/user-notify/powerbox_request/shelf/self exactly as the
     requires resolver does, anchored on the enumerated grant's cap id
     with scope/rights from that grant row. Every platform-synth cap is
     now pullable through `Self.held()`/`get()`. (A handle minted
     WITHOUT the context — tests, attenuated re-vends — leaves them
     requires-only, listed with no inline cap.) Guardrail landed with
     it: platform-synth grants NEVER fall into the stash `entries` —
     they're slot machinery, visible only as slot bindings — so a raw
     spawn/shelf manager can't be lowered into an LLM tool by a stash
     sweep even when its slot isn't declared. **Blocker (b) is CLOSED:
     the requires push carries only the PLATFORM-SYNTH BOOTSTRAP.**
     `SupervisorRequiresResolver` no longer resolves provider-backed
     bindings — its LazyProvider/mint arm is deleted; it vends self and
     its synth siblings, nothing else. Grains pull their provider slots
     from `Self.held()` at factory time via the shared
     `SessionRequires::pull_from_self(sc)` (runtime): it merges each
     slot's bindings into `ctx.requires` REPLACING pushed entries,
     removes entries for now-empty slots (rewire-to-unbound is honest),
     skips under-righted bindings (the resolver's no-silent-downgrade
     rule, now consumer-side), and leaves the self.v1 slot to the
     caller. One vend path instead of two: the slot binding a grain
     wires is the same inline cap `held()` lists. Consumers on the
     pull: basic-chat (llm), llm-enforcer (llm), llm-router
     (providers), workspace-init (repos), workspace-monitor
     (workspaces), code-exec (web) — each declares a `self` require.
     `RebindRequires` (evict + reopen on an admin sever) SURVIVES but
     changed meaning: it no longer refreshes a push — it forces the
     grain's factory to re-pull, the same nudge the powerbox slot-bind
     does inline; a sever now lands as a clean UNBIND at the consumer
     (basic-chat reports "llm not bound", not a stale revoked-cap
     error — e2e-mvp pins it). `tests/handshake_over_discovery.rs`
     pins the contract: the resolver delivers `self` and NOT the
     provider binding; the same broker state projects that binding as
     a vendable `Self.held()` slot.
   - **`restored` re-vend — DONE, push arm DELETED.** All 14 bridge
     grains re-arm exclusively via the pull
     (outline/forgejo/wave/memos/miniflux/mealie/grist/nodered/hedgedoc/
     rustpad/silverbullet/ha/github/workspace): `self.v1`'s
     `restore(token)` — the holder presents a saved-cap TOKEN it owns and
     gets the live cap back (a trigger token restores as the
     wakeup-policy-aware `DurableTriggerHook`, anything else as the
     restore-backed caretaker at its real interface; a foreign token is
     `found=false`, never an oracle; a dead one is GC'd like the push
     did). `WatchSet::rearm_from_self(sc)` is the one re-arm — the
     push-based `WatchSet::rearm(ctx.restored)` fallback is gone, and so
     is the whole delivery arm: `SupervisorRestoredResolver`, the
     session-pool `RestoredResolver` plumbing, the handshake's
     `restored` list write, and the runtime's `SessionRestored` /
     `ctx.restored`. The wire schema's `restored` fields stay (unset,
     never read) for numbering stability. Durable-trigger e2e coverage:
     subagent-async/late-ready/observer exercise save + post-hibernation
     fire on the pull-only platform.
     (basic-chat does **not** consume `restored` — its `restore` hook is
     the separate `restorable.v1` rebuild path.)
   - **`accept_cap` / powerbox — DONE, push arm DELETED.** Every
     consumer is pull-first: basic-chat, cap-echo, nodered, and grist
     all dropped the hook; each projects its tool surface out of
     `Self.held()` entries, synced at every platform handshake and on
     each `Self.watch` poke (offered tools appear, severed ones
     DISAPPEAR — the push-era stash was append-only and kept stale
     hooks). The bridges' generic dispatch survives the pull: an entry
     whose interface id the bridge's compiled registry doesn't know
     fetches its CGR schema via `Self.get(label)` (the platform's
     registry learns foreign interfaces at their grain's handshake).
     Platform-side deletions: offer_cap's AcceptCap.accept call and
     offer-time caretaker mint (the grant row IS the delivery; the
     target is woken so a dormant grain's handshake sync lands it
     promptly), `replay_powerbox_offers_for_target` + its mark_ready
     and spawn-time callers (stash-grant rows exist before the child
     launches, so its factory pulls them during the readiness
     handshake), and the accept-vs-slot ambiguity in auto-routing
     (one matching slot now auto-binds). `hooks.accept_caps` is
     REJECTED at parse with a pointer to the pull path; keep-spawn
     preflight requires a self.v1 require. The accept_cap.v1 capnp
     schema stays (bridges use its Client as a phantom cast type).
     Going pull-first surfaced (and fixed) a real gap: SPAWNED grains
     were never granted their declared self/notify/delegate platform
     caps — the accept push had masked it.

   Status: ALL THREE push paths are retired. `accept_cap` and
   `restored` are deleted outright (consumers pull via
   `Self.held()`/`Self.restore`); the requires push is down to the
   platform-synth bootstrap (provider bindings are pulled; blockers
   (a) and (b) both closed) — `RebindRequires` survives only as a
   re-pull nudge.

The handshake rethink is the destination; discovery-on-the-agent is how you
reach it without a big-bang substrate rewrite.

## What already exists (the foundation is poured)

- **The generalized walk (migration step 1).** `Broker::held_caps(subject)`
  (the shelf: held grants + live saved-cap merge) and `Broker::rooted_caps(root)`
  (the subtree: observe/sever targets), both projected to `CapDetail`; plus
  `rpc::discovery::enumerate_held` (manifest interface resolution + rights
  filter). This is what `Self`'s read half (step 2) calls.
- **The `Self` read half (migration step 2).** `self.v1` /
  `rpc::self_cap::SelfImpl` — `held()` + `get(label)`, vended per-session and
  sever-anchored. `held()` returns the authority surface PARTITIONED in one
  response: `slots` (the manifest-declared requires slots, each with its
  current bindings — an EMPTY slot is representable, "declared and waiting")
  and `entries` (the stash: everything held outside a slot — offered tools,
  delegated caps, displaced former bindings, saved caps, orphans). The agent
  (basic-chat) re-pulls backends from `slots` by name
  (`AppCtx::cap_from_self_by_slot` — bound → refresh, declared-but-empty →
  drop, undeclared → mismatch/leave-alone) and sources leaf tools from
  `entries` (`AppCtx::lower_self_tools`, step 3). Both views vend a
  live-but-lazy cap per entry: a grant → caretaker over its provider, a
  saved cap → caretaker over a restore-backed provider, and a
  platform-synth cap → the same impl the requires resolver builds, via
  `SelfImpl::vend_synth` (the simple ones from broker + grant alone; the
  heavy ones — spawn/user-notify/powerbox_request/shelf/self — from the
  `SynthCtx` the platform-channel handle carries; a context-less handle
  lists them as bindings with no inline cap). Platform-synth grants are
  slot-only: they never appear in the stash `entries`, so a stash sweep
  can't turn a platform manager into a model-facing tool.
- `Broker::subtree_cap_ids(root)` — the rooted-subtree walk (audit scope).
- `Broker::observer_for` / `set_observer_config`, `mint_sturdy_ref` — the
  attach machinery `Self.observe` reuses.
- `hook.darude_caretaker_id()` at `spawner.rs:439` — the cap-id recovery
  `Self`'s targeting needs, already used by spawn.
- `shelf.v1` / `factory.v1`, the existing shelf — the user-facing precedent
  this generalizes to every principal.
- acts-as (`X-Darude-Acts-As`) — the re-rooting rule for embodiment.

## Honest caveats and open questions

- **Held vs. rooted must stay distinct in the code.** Discovery queries
  *held* (`subject`); sever/observe/audit act on *rooted* (subtree). Prior
  design notes fuzzed these; the implementation must not.
- **Keep folder-delete and sever separate.** Deleting a folder must only
  drop membership edges; if the code ever lets a folder-delete revoke a cap
  (because the folder happened to be an owned cap's delegation parent), it
  silently revokes authority a filing op should never touch. Filing and
  delegation are different structures — the implementation must not fuse them.
- **Deep / cyclic hierarchies.** Agents owning agents can nest deep; render
  lazily (don't walk a sub-principal until expanded). Cycles are bounded by
  the same guard `is_severed`/`subtree_cap_ids` already carry.
- **Per-session rights as a query filter.** Moving rights filtering from a
  handshake argument into a discovery filter is a real change to how a
  grain's *provides* are computed per principal+rights.
- **Watch semantics.** Reuse the coalesced `trigger.v1` delivery; a busy
  authority (many rapid shares/severs) should coalesce to one re-enumerate.
- **What exists and what doesn't** is the status line at the top: `Self`,
  the generalized walk, and the discovery handshake are built; the
  filing-tree store lives on as named shelves (docs/shelves.md); `watch`
  was built and retired. The caveats above are the caveats of the design
  as built.
