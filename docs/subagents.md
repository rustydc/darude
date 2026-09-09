# Attenuated subagents: spawn-time birth authority

**Status:** implemented. `spawn.v1` carries `SpawnGrant`s (birth
authority), `basic-chat` provides `subagent.v1` (the drive surface) and
vends a per-turn `subagent_mgr.v1` tool (the parent surface), and
`scripts/e2e-subagent-rs.sh` proves the four security properties
end-to-end. This note records the design and the reasoning; the schema
comments in `schemas/spawn.capnp` and `schemas/subagent.capnp` are the
API reference.

## What it is

The motivating use case from `docs/plan.md` — *an agent spawning
subagents with a subset of its authority* — as shipped:

- The chat grain's model gets one extra tool per turn,
  `subagent_spawn(task, tools, name)`. Calling it spawns a **sibling
  copy of the chat grain**, delegates the selected stash tools plus the
  llm backend to it, runs the task to completion in the child, and
  returns the child's final answer.
- Every delegated capability is a **fresh broker row**: subject = the
  child instance, parent = *the parent's own cap row*, rights ⊆ the
  parent's. Severing the child's row revokes only the child; severing
  the parent's row (or anything above it) cascades to the child
  transitively; the child's calls audit under the child's row — actor
  and authority stay distinct in the log.
- The child is an ordinary grain: it shows up in the shell nested under
  its parent, and its transcript is a normal conversation in its own
  UI — open the child grain and read exactly what the subagent did.
- Recursion comes free: the child holds its own (sibling-only,
  ownership-chained) spawn cap, depth-capped by
  `DARUDE_SUBAGENT_MAX_DEPTH` (default 3) via `init.dat`.

## Why caps ride spawn(), not a post-launch offer

`spawn()` takes the delegations as parameters (`grants
:List(SpawnGrant)`) and the platform mints the broker rows **before the
child boots**. Three reasons, in order of importance:

1. **Hibernation.** A cap a parent pushed into a running child's
   `accept_cap.v1` never gets its own grant row (the membrane's
   no-double-wrap dedup passes the parent's row through), so nothing
   re-delivers it when the child wakes — the toolbox would silently
   empty on every hibernation. Spawn-time grants are durable rows; the
   child's handshake dials the slot grants and the readiness replay
   re-delivers the stash grants, every wake, for free.
2. **Independent sever + honest audit.** Platform-side minting is what
   creates the *child's own* row parented to the parent's. Grain-side
   delivery can't: an already-wrapped cap crossing a caretaker is
   deliberately not re-wrapped, so the child would hold the parent's
   row — unrevocable independently, audited as the parent.
3. **Atomicity.** Grants validate fail-closed before `create_instance`'s
   process ever starts; a bad delegation aborts the spawn instead of
   leaving a half-provisioned orphan running.

`accept_cap.v1` remains the right channel for **mid-life** additions
(the user powerbox-sharing a new cap into a running subagent).

## Routing: slots vs stash

A `SpawnGrant` with a `slot` fills a manifest `requires:` entry — the
spawned chat's `llm` arrives exactly like a launch-wired binding, so a
spawned chat is indistinguishable from a launched one (no special
"spawned mode" in the app). A slot-less grant is delivered through
`accept_cap.v1` on readiness (display_tag `powerbox:spawn` rides the
existing auto-offer replay). Platform-synthesized interfaces
(`spawn.v1`, `schedule.v1`, …) can't be delegated through grants — the
child gets its own from its manifest, scoped by the platform.

## Where the pieces live

| Piece | Where |
| --- | --- |
| `SpawnGrant` schema + semantics | `schemas/spawn.capnp` |
| Grant validation + row minting | `crates/platformd/src/rpc/spawner.rs` (`mint_spawn_grant`; unit tests at the bottom) |
| `subagent.v1` / `subagent_mgr.v1` | `schemas/subagent.capnp` |
| Child drive surface (`run`) + parent tool (`spawn_and_run`) | `crates/apps/basic-chat/src/main.rs` |
| Deterministic model for tests (`!tool` directives) | `crates/apps/llm-fake/src/main.rs` |
| End-to-end proof | `scripts/e2e-subagent-rs.sh` |

## What the e2e asserts

1. The parent's model spawns a subagent that calls a **delegated** tool
   and the result rides back up through `run()` into the parent's reply.
2. The child's call audits under the **child's own cap row**, which is
   parented to the parent's row.
3. A tool the parent holds but did **not** delegate is unreachable in
   the child.
4. Severing the child's row leaves the parent's access intact;
   spawning with a severed cap fails loudly and leaves no orphan.

## Per-child budgets

**Status:** implemented, covered end to end by
`scripts/e2e-subagent-budget-rs.sh` (individually launched single-grain
packages — no fixture). The chat addresses the **standalone
`llm-enforcer` package by `packageId`**; its manifest spawner scope
names it (`spawn:llm-enforcer`, next to `spawn:basic-chat` for
subagent copies). If llm-enforcer isn't installed in the catalog, a
`budgetTokens > 0` spawn fails loudly at the enforcer-spawn step. With
no budget, a subagent's delegated llm cap is a plain delegation of the
parent's. Pass `budgetTokens` to `subagent_mgr.spawn` and the parent
spawns a **fresh enforcer for the child**:

```
child chat → child enforcer (budget) → parent enforcer → provider
```

- The parent spawns the standalone llm-enforcer package
  (package-addressed spawn: `spawn.v1`'s `packageId`), delegating
  its *own* llm cap as that enforcer's upstream. So the child's spend
  still flows through — and counts against — the parent's enforcer; the
  child enforcer adds a **tighter, independent cap on top**. A runaway
  child is bounded to its own allowance instead of draining the
  parent's whole budget.
- The child enforcer reads its budget from `init.dat`
  (`{"budgetTokens": N}`, the spawn `params` channel); `llm-enforcer`
  falls back to the `DARUDE_BUDGET_TOKENS` env then a default.
- The cap is a **hard ceiling**: the enforcer refuses to deliver a
  response whose tokens push usage past the budget (not just the *next*
  call), so a single over-budget turn fails cleanly. The e2e drives a
  34-token child turn against a 5-token budget and gets
  `budget exhausted (used 34/5)`, while a generous-budget child runs
  the identical turn to completion — and the parent keeps working
  either way.
- The child enforcer's ledger is **durable** (a one-row SQLite table in
  its own state dir, written through on every booked call), so its
  spend survives hibernation and restarts: an exhausted child stays
  exhausted, refused *before* the call (`budget exhausted (used 34/5);
  refusing before the call`). The e2e keeps a budgeted child
  (`keep: true`), stops its enforcer, and re-drives the child through
  the woken enforcer to prove it.
- `budgetTokens: 0` keeps the shared-enforcer behavior (no child
  enforcer spawned).

This needed one enabling change beyond the enforcer: `do_spawn` now
mints the spawned instance's ownership cap with the grain's declared
rights (not empty), so a spawned provider's cap is re-delegatable into
a consumer's typed slot exactly like a launch-wired one.

## Long-lived children (keep + re-drive)

**Status:** implemented (`scripts/e2e-subagent-keep-rs.sh`). By
default `subagent_mgr.spawn` stays one round trip (spawn → run →
answer; the child instance persists for audit but the parent keeps no
handle). Pass `keep: true` and the child becomes a **persistent,
assignable worker**:

- After the spawn call returns, the parent's stash holds the child's
  `subagent.v1` cap under the child's `name`, so the model has a
  `<name>_run` tool for follow-up tasks. No new mechanism: `spawn.v1`
  gained a `keep` flag, and the platform honors it by running the
  ordinary powerbox offer *back at the spawner* — a durable
  `powerbox:<child>` broker row, parented under the spawner's
  ownership row, delivered through the spawner's `accept_cap.v1`.
- Durability on both ends is the existing machinery. The parent's
  replay-on-ready re-delivers the row into its stash on every wake;
  the caretaker's LazyProvider dials (and wakes) the child on every
  call. The keep e2e proves the hold across a full platformd restart.
- **Re-drive keeps context.** `subagent.v1.run` gained
  `conversationId` (in and out): empty starts a fresh thread in the
  child (one run = one thread in its UI, as before); passing a prior
  run's id appends the task to that thread, so the child sees its
  earlier work. An unknown id fails loudly rather than silently
  forking.
- **Blobs travel.** `run` and `spawn` both take `blobs :List(Blob)`
  (the model passes `blob://` refs it holds; the loop resolves them at
  the boundary, docs/blobs.md) and they land as ordinary attachments
  on the child's task turn — size/type-policed by the same validation
  as composer uploads.
- **Sever is the leash.** The keep row chains under the ownership row,
  which chains under the parent's spawn authority — severing any of
  them cuts the re-drive path with a clean revocation error while the
  parent's own tools keep working. `keep` requires a non-empty `name`
  (it's the tool handle) and a spawner grain that provides
  `accept_cap.v1`; both are validated before the child exists.

One shared fix rode along: the powerbox default-interface pick (initial
offer *and* replay) now skips `restorable.v1` in addition to
`accept_cap.v1`, so offering a chat grain yields `subagent.v1` — the
drive surface — instead of the platform's wake-rebuild hook.

## Async runs (start + done trigger)

**Status:** implemented (`scripts/e2e-subagent-async-rs.sh`).
`subagent.v1` gained `start()` — the detached sibling of `run()` and
the reference implementation of the **detachable operation** shape
(docs/tool-calling-conventions.md):

```capnp
start @1 (task, model, conversationId, blobs, done :Trigger)
      -> (runId :Text, conversationId :Text);
```

- The parent's model mints a durable callback with its existing
  `self_notify` tool (`notifyMe(memo, wake) -> Trigger`) and passes it
  as `done` — a cap-ref tool argument, the same inbox pattern every
  watch source uses. No new parent-side machinery at all.
- The child `save()`s the trigger **before accepting the task**. A
  trigger whose save fails fails the whole call: a detached run whose
  completion ping can't outlive a nap is silent loss, not a degraded
  mode. The task turn (and its conversation, when fresh) is committed
  before `start()` returns, so the returned `conversationId` is
  immediately valid for watching the child's UI or a follow-up run.
- On completion the child fires `done` with
  `{runId, conversationId, ok, result|error}` (result bounded — the
  child's transcript is the full record). The fire routes through the
  platform's saved-cap delivery: restore dials the *parent's*
  `restorable.v1`, rebuilds its SelfTrigger, and re-enters the chat.
  Because a trigger-fired turn is unattended by definition, the
  owner's phone hears about it via the existing notify path.
- Both grains can hibernate mid-run and the completion still lands:
  `save()` flips the platform-side wrapper to durable routing (the
  captured-save flip, docs/durable-held-caps.md), and three platform
  fixes rode along to make the long-run case real — vat bookkeeping on
  captured saves (the membrane now tracks which vat a captured cap
  actually points into across nested crossings, so the sturdy ref
  restores against the grain that HOSTS the trigger — the parent — not
  whatever grain the wrapping caretaker fronted), a subject-side busy
  mark so a grain
  awaiting its own outbound calls isn't hibernated mid-task, and a
  busy-skip in user-session eviction so live caps vended into a
  working grain's session aren't cut from under it.

## Surfacing children to their humans (derived access)

**Status:** implemented (`scripts/e2e-subagent-surface-rs.sh`).
Spawned grains are **grain-held**: the ownership row's subject is the
spawning grain, and no user ever gets a capability row on the child.
Humans reach them anyway, by one rule evaluated live at each request:

> **Whoever can reach a grain can reach everything it spawned.**

`check_app_access_full` (and the shell's instance listing) fall back
to walking `app_instances.parent_id` upward; the nearest ancestor the
user holds a live grant on supplies the access — its **rights** (a
view-only collaborator on the chat is view-only in every child), its
**cap id** (onward shares of a child chain under — and sever with —
the user's own parent access), and its share tag. No rows are minted,
so nothing can drift: severing or attenuating the parent grant
re-shapes the whole subtree view at the next request, with per-child
bookkeeping structurally impossible to get wrong. It also means a
parent grain can never hide children from the human above it — an
anti-confinement guarantee, not a courtesy.

Two deliberate consequences, written down so nobody rediscovers them:

- **`app_instances.parent_id` is an authorization input now**, not
  just the shell's nesting hint. It is platform-written
  (`create_instance`, from the spawner id) and never grain-settable;
  unit tests pin the walk's cycle/tombstone behavior.
- **A severed child stays auditable.** The walk keys on the *user's*
  ancestor access, not the child's (possibly severed) ownership row —
  so after the kill switch, the child's caps are dead but its
  transcript is still readable. Post-mortem beats amnesia.

This is HTTP/shell-surface derivation only; the capnp membrane is
untouched — grains still reach nothing they weren't handed.

## See also

- **What a grain may spawn** — package scope, the owner-derived
  `spawn:*` universe, the `spawnMask` narrowing, platform
  depth/subtree/rate limits, and the owner-facing spawn ledger — is
  `docs/spawn-policy.md`. Everything in this note (grants, keep,
  budgets, surfacing) is about what happens *around* a spawn the
  scope already permits.

## Deferred

- **Per-method attenuation.** Rights stay grain-level; each tool being
  its own grain makes that adequate today.
- **Progress pings mid-run.** start() fires `done` once, at the end.
  A long child that should stream progress wants either periodic fires
  on the same trigger (the payload shape allows it) or a second
  `progress` trigger; neither is wired.
- **Private children.** The derivation rule makes "a grain with
  children its accessors can't see" impossible by construction. If a
  hide-from-collaborators story is ever wanted, it needs a different
  mechanism (UI-level hiding, not authorization).
