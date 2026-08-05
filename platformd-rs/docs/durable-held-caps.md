# Durable held caps: `save()`-forwarding + handshake re-vend

**Status: built and tested — all four policies, the save/forget lifecycle, the
handshake re-vend, the full restore-to-a-grain DeliverNow path (covered both
in-process AND by a real-sandboxed-grain smoke under bwrap *and* gVisor: a grain
SIGTERM-hibernated and woken by the restore to receive the notification), and
inbox-keyed batched delivery (one `trigger(List)` per inbox per drain). The
source-side bookkeeping is now a shared grain-runtime helper
(`darude_runtime::watch` — save/persist/re-arm/poll-and-fire once, generic over
an app scope), and eleven Sources are wired on it: `outline.watch`,
`memos.watch`, `miniflux.watch`, `forgejo.watch`, `mealie.watch` (each
+`changesSince`), `rustpad.watch`, `hedgedoc.watch`, `wave.watch`,
`grist.watch`, `nodered.watch`, and `workspace.Process.watch` (one-shot on
process exit — the durable counterpart to the live `wait()`). One Sink
(`basic-chat` self-notify) is wired. A live end-to-end (booted LLM + a real
backend) is the remaining validation.** A platform feature that lets a grain hold a peer's
capability across hibernation of *both* grains by writing the obvious code —
receive a persistable cap, `save()` it, later just *call* it — with the platform
owning the token/restore/wake machinery underneath. The first consumer is
`outline.watch` (see `apps/outline/notify-design.md`), but nothing here is
Outline-specific: any grain that wants durable cross-grain callbacks gets it.

## Why

A capability received through the membrane is a `GenericCaretaker` wrapper
**captured to the provider's session** (generic_caretaker.rs:64-68): when the
provider hibernates, the session dies and the wrapper is dead. To survive, the
holder must `save()` it to a SturdyRef token and `restore()` it later. The
plumbing for that exists and works — `Saver` (`saver.v1`), `restorable.v1`,
`Deliver` (`deliver.v1`), the broker `sturdy_refs` table — but it exposes a lot
of mechanism to every grain that wants a durable callback:

- the holder must hold a `Deliver` cap and call `deliver.deliver(token, …)`;
- the provider must hold a `Saver`, mint a token, name a sub-object by `objectId`,
  and implement `restorable.restore(objectId)`;
- the holder must persist the token itself and re-acquire it on its own wake;
- and there is **no lifecycle answer**: a hibernated holder's dropped wrapper is
  indistinguishable from an unsubscribe, so nothing can be GC'd safely.

The goal: collapse the app-visible model to **"receive a persistable cap,
`save()` it, later call it"** and answer the lifecycle question once, in the
platform.

## What changes (two mechanisms + one rule)

### Mechanism 1 — `save()` forwards to the provider for an `objectId`

Today `GenericCaretaker::handle_save` (generic_caretaker.rs:261) mints a SturdyRef
from the `(provider, interface, object_id)` the caretaker was *already* built
with. A cap passed as a call **argument** is captured with `object_id = None`, so
`save()` on it yields a token to the provider's *whole* bootstrap object — not to
the specific sub-object that was passed. That can't restore back to "this
particular `notifyMe`."

Change: when the holder calls `save()` on a captured wrapper with no `object_id`,
the caretaker **forwards `save()` to the provider's own `Persistent.save()`**, and
the provider returns the `objectId` (recreate key) for that sub-object. The
caretaker then mints **one** SturdyRef binding `(provider, interface, objectId)`,
parented to the membrane cap row of the shared cap. On restore, the existing path
(`restore_for_fire` → `LazyProvider::sub_object` → `restorable.restore(objectId)`)
reconstitutes it.

So the provider implements `Persistent.save()` to mean "hand back the bytes I need
to rebuild *this* sub-object," and `restorable.restore(objectId)` to rebuild it.
The holder never sees `objectId` — it just gets a token. This **unifies `Saver`
into `Persistent.save()`**: there is no longer a separate "save my own sub-object"
cap; the holder saves the cap it was given, and the forward fetches the key from
the owner.

> **Simpler alternative (Mechanism 1b):** instead of forwarding `save()` at
> save-time, the *provider* tags the `objectId` when it **passes** the cap (the
> runtime attaches it as the wrapper is created), so the captured caretaker
> carries a non-`None` `object_id` and today's `handle_save` already mints the
> right token — no new forward RPC. 1b is eager (every pass carries a key) and
> needs no provider-side `save()` impl; 1a is lazy (key computed only if/when
> saved) and lets the provider refuse. Pick one; 1b is less machinery, 1a matches
> "the cap knows how to save itself."

### Mechanism 2 — `saved_caps` registry, re-vended at the holder's handshake

Today the holder must persist its tokens and re-`restore` them on its own wake.
Change: when a holder `save()`s a cap, the platform records
`saved_caps(holder_grain, token)` (a new broker table, or a column on
`sturdy_refs`). At the holder's **next handshake**, the platform re-vends — in the
session, alongside `requires` — a **durable wrapper** for each of the holder's
saved tokens, keyed by token so the holder can correlate.

A *durable* wrapper differs from today's captured wrapper in one way: **on each
call it runs `restore_for_fire`** (token → `LazyProvider` → wake the provider →
fresh capture → forward the call), instead of using a dead session capture. So
calling a durable wrapper transparently wakes a hibernated provider
(Mechanism: this is exactly what `Deliver.deliver` does today, surfaced as an
ordinary method call). This **unifies `Deliver`** away: the holder doesn't call
`deliver.deliver(token, …)`; it calls the re-vended cap directly.

Net for the holder: across its own hibernation, it gets its durable caps back at
handshake and just calls them. Across the provider's hibernation, each call wakes
the provider. The holder still persists the *association* (which token is for
which of its own concerns — see "Irreducible residue").

### The rule — `save` creates durability, `forget` ends it

The lifecycle question — *a hibernated grain's dropped cap looks identical to an
unsubscribe* — is resolved by splitting a cap into **two independent lifetimes**:

- **Liveness** — capnp refcount / session capture. Drop it, it's gone; a
  hibernated holder's dying session GCs it. Normal, and unreliable across naps.
- **Durability** — the `sturdy_ref` row. Created **only** by `save()`, destroyed
  **only** by `forget()` (or sever).

> A cap is live and GC-able as usual **until `save()` is called.** `save()` mints
> the token *and* flips the wrapper from captured to durable. From then on,
> dropping the wrapper (or hibernating) does **not** end the subscription — only
> `forget(token)` (or a sever) does.

The flip is real, not just a next-handshake artifact: after a captured
`save()`, the platform caretaker routes subsequent `trigger.v1` fires and
`Persistent` calls through the durable trigger wrapper (policy + restore-based
delivery keyed by the token), so a fire that lands after the *recipient*
hibernates or its user session is idle-evicted still delivers. Calls on the
cap's own interface keep forwarding live; the holder's next handshake re-vends
the equivalent durable wrapper as before.

`forget` goes on `Persistent`, symmetric with `save`, intercepted by the same
caretaker:

```capnp
interface Persistent {
  save   @0 () -> (token :Data);
  forget @1 (token :Data) -> ();
}
```

- **`forget(token)` takes the token** (not bare): a cap may be saved more than
  once, so a no-arg form is ambiguous. The holder always has the token. The
  caretaker authorizes deletion the same way it minted — delete the row iff its
  `parent_cap_id == this caretaker's capability_id`.
- **`save()` dedups per `(cap, holder)`** — return the existing token if this
  wrapper already minted one for this holder, so it's 1:1 and `forget` is
  unambiguous (and a chatty caller doesn't sprawl rows).
- **`forget()` is idempotent** — unknown/already-forgotten token is a no-op, not
  an error (robust to retries across a crash).

The two teardown authorities reconcile with no coordination:

- **holder side:** `forget(token)` — "I'm done."
- **provider side:** **sever** the offer grant — "I revoke you." (existing path)

The row dies on the *first* of those.

### Wakeup policy — the Sink decides how disruptable it is

Waking a hibernated grain is a cold boot. The naive model wakes the Sink on every
fire, so coalescing is mandatory — but it belongs to the **Sink**, not the
source: the Sink bears the wake cost, so the Sink declares its tolerance, and the
**platform enforces it**. The source just fires; it carries no debounce logic.

The Sink attaches a **wakeup policy** to the persistable ref when it registers it
(a field on the `saved_caps` row). On a fire, the platform updates a
`pending_payload` (the latest cursor — coalescing falls out: each fire overwrites
it) and routes per policy:

| policy | on fire | wakes the Sink |
|---|---|---|
| `immediate` (default) | wake + deliver now | every coalesced batch |
| `debounce(d)` | set pending; schedule a drain at `last_delivered + d` | ≤ once per `d` |
| `digest(p)` | set pending; a periodic sweep drains every `p` | once per `p`, only if pending |
| `piggyback` | set pending; **never** wake | **zero extra** — drains on the Sink's next handshake |

This composes with exactly the two mechanisms A already needs:

- **`piggyback` drains on the handshake re-vend** (Mechanism 2): when the Sink
  wakes for *any* reason, the platform is already enumerating its `saved_caps` —
  deliver anything `pending` then. Store-and-forward for free, no extra wakes.
- **`debounce`/`digest` ride the existing `schedule.v1` sweep** — the same
  clock-driven trigger machinery, scheduling a future drain instead of waking now.

So the durable-wrapper "fire" never directly wakes the Sink; it writes
`pending_payload` and applies the policy. `immediate` is the only path that wakes
synchronously. This turns the doc's old open question #3 ("per-call cost / live vs
durable") into a first-class, Sink-controlled knob.

### Inboxes — one batch per `notifyMe` cap, across all its sources

The Sink mints a callback by calling `SelfNotify.notifyMe(memo, wake)`; the cap
it gets back **is an inbox**. Concretely an inbox is the Sink-side Trigger
sub-object `(provider_id, object_id)` — the `object_id` is the `memo_id` the
mint tool generated. The Sink can hand that *one* cap to *several* sources
(`outline.watch(cb)`, `memos.watch(cb)`, …); each source independently
`save()`s it, which mints a **distinct token per source**, but all those tokens
share the same `(provider_id, object_id)` inbox. Calling `notifyMe` again gives
a *different* `memo_id` — an independent inbox.

Two consequences fall out of "the cap is the inbox":

- **One policy per inbox.** `save()` returns the Sink's wakeup policy for *this*
  cap, so every source that saves the same cap registers the same policy.
  Coalescing/scheduling therefore stay **per-token** (each source overwrites its
  own `pending_payload`, latest-cursor-wins) with no cross-source contention —
  the tokens already agree on cadence.
- **One batch per inbox at delivery.** When any token in the inbox drains
  (DeliverNow, a scheduled `debounce`/`digest` drain, or a `piggyback` handshake
  drain), the platform **gathers the whole inbox**: it sweeps *every* token's
  pending for the same `(provider_id, object_id)`, concatenates them, and
  delivers them as a single `trigger(List(TriggerValue))` call. The sibling
  tokens' own later drains then find nothing pending and no-op.

So a Sink that subscribed one callback to three sources is re-entered **once**
per drain with all three sources' latest cursors in one batch — not three
separate wakes, and not three turns. The Sink's `trigger(payloads)` handler
runs a single turn over the batch (basic-chat renders the deduped pokes into one
`[notification]` turn and lets the agent drain each source's specifics itself).

Mechanically: `trigger` takes `List(TriggerValue)` (so one call carries the
batch); the broker exposes `inbox_for_token(token) -> (provider, object_id)` and
`take_inbox_pending(provider, object_id)` (sweep + clear every token in the
inbox); platformd's `take_batch` resolves the inbox, decodes the blobs, and
hands the merged list to `deliver`. A token with no `object_id` (a whole-
bootstrap ref, not a sub-object inbox) falls back to draining just its own
pending.

## End-to-end, with the new model

Source (`outline`) provides a `watch` method; Sink (an agent) holds `source.v1`.

1. Sink calls `source.watch(notifyMe)`, passing a persistable `Trigger` it owns.
   The membrane captures it; Source receives a wrapper.
2. Source calls `notifyMe.save()` → caretaker forwards to Sink's `Persistent.save()`
   → Sink returns its `objectId` → caretaker mints one SturdyRef (parented to the
   `notifyMe` offer), records `saved_caps(Source, token)`, returns `token` to
   Source. **The wrapper is now durable.**
3. Source persists `(subscription → token)` in `run/` (the association — see
   below) and drops the live wrapper if it likes; durability is the row now.
4. **On a change:** Source calls the durable cap — `notifyMe.trigger(payload)`.
   If Sink is asleep, the call's `restore_for_fire` **wakes** it and reconstitutes
   `notifyMe` via Sink's `restorable.restore(objectId)`, then delivers. (Coalesced
   — see notify-design.md; waking is a cold boot.)
5. **On Source's own wake:** the platform re-vends the durable cap in Source's
   handshake, keyed by token; Source matches it to its persisted association and
   carries on.
6. **Teardown:** Source calls `notifyMe.forget(token)` (or `Watch.stop()` lowers
   to it) → row deleted, `saved_caps` row deleted. Or Sink severs the offer.

App-visible surface: **receive, `save()`, call, `forget()`.** No `Saver`, no
`Deliver`, no manual `restore`, no token-restore bookkeeping.

## Irreducible residue (what the platform still can't invent)

1. **The holder persists the association.** The platform re-vends caps *keyed by
   token*, but only the holder knows *which* token is for *which* of its concerns
   (which doc/cursor/subscription). That mapping is app state. The platform
   relieves the holder of restore *mechanics*, not of knowing which cap is which.
2. **The provider's rebuild logic.** "Given `objectId` K, reconstruct *this*
   callback" is the provider's own code (`restorable.restore`), whether invoked
   lazily per-fire or at handshake. Can't be magicked.
3. **Explicit `forget` / sever.** Because durability means *unreachable ≠ gone*,
   GC-on-drop is unavailable by construction; teardown is explicit. Backstops for
   abnormal exits (below) bound the leak but don't replace `forget`.

## Authorization, sever, leak backstops

- **Token parenting.** The minted token's `parent_cap_id` is the membrane cap row
  of the shared cap (the offer). Severing that — provider revokes the offer, or
  the holder's grant is torn down — kills the token via the existing
  `restore_sturdy_ref_privileged` sever walk. So both ends' revocation is one
  mechanism.
- **Crash-without-`forget` leak.** Two backstops: (a) **cascade-sever on grain
  uninstall** — if tearing down a grain severs its grants, every token parented to
  them dies (confirm the platform cascades; if so, holder-crash is handled for
  free); (b) **failure-count TTL** — a durable cap whose calls fail K times
  (provider gone) is dropped and its `saved_caps` row GC'd.
- **No new ambient authority.** A durable wrapper fires nothing the holder wasn't
  already given — it's the *same* cap, now persistent. `save()` is gated by the
  membrane cap (you can only save a cap you legitimately hold); `forget`/sever are
  gated by the same chain.

## Relationship to the existing primitives

This does **not** delete `Saver`/`Deliver`/`restorable` — it *wraps* them:

- `Persistent.save()`-forwarding subsumes the *holder-facing* role of `Saver`
  (mint a sub-object ref) by sourcing the `objectId` from the provider.
- The durable wrapper subsumes `Deliver` (call-instead-of-`deliver.deliver`).
- `restorable.v1` stays as the provider's rebuild hook.

So the lower-level caps remain available for grains that want explicit control;
"receive, save, call, forget" is the sugar most grains use. We can ship the sugar
without removing the primitives, and migrate callers opportunistically.

## Open questions

1. **Mechanism 1a vs 1b** (forward `save()` at save-time vs. tag `objectId` at
   pass-time). 1a is decided (forward at save-time). The real trade is
   round-trip-on-save (1a) vs. a new export-tag channel (1b); 1a reuses the
   caretaker's existing method-forwarding, so it's the cheaper *protocol* change.
2. **`saved_caps` storage** — new table vs. a `holder_id` column on `sturdy_refs`
   plus a "re-vend at handshake" flag. (In 1a the token's `owner_subject` is the
   *provider*, so the holder↔token link is not already recorded — leaning toward a
   dedicated `saved_caps` table carrying the holder, policy, and pending state.)
3. **Per-call cost — resolved by the wakeup policy** (above): the Sink declares
   `immediate`/`debounce`/`digest`/`piggyback`, so a fire only wakes per the
   Sink's tolerance. A holder may still keep a live (non-durable) wrapper while
   both ends are awake as a latency optimization, falling back to the durable one.
4. **Handshake bloat.** A holder with many saved caps re-vends them all at every
   handshake. Lazy re-vend (vend a token list; the holder asks for the ones it
   needs) may be better than eager.
5. **First consumer.** Light this up directly with `outline.watch`, or prove it on
   a throwaway `cap-echo`-style pair first (it's a dormant subsystem — expect
   first-use rough edges).

## Implementation status (what's built)

All of the below is landed behind in-process component tests (real broker +
capnp + test session listeners), including the full restore-to-a-grain
DeliverNow path (`fire_durable_delivers_now_through_restore_to_a_grain`: a real
`SessionPool` dial → `restorable.restore(objectId)` → caretaker-wrapped Trigger
→ delivery). That same path is *also* covered against a **real sandboxed grain**
by `tests/durable_gvisor_smoke.rs` (gated on `DARUDE_SMOKE_GRAIN=1`): the grain
is launched under the supervisor, SIGTERM-hibernated, and woken by the restore
to receive the notification — passing under both bwrap and gVisor (runsc).

- **Schema.** `persistent.capnp`: `forget` + `WakeupPolicy` (returned from
  `save()`). `session.capnp`: `handshake` gains `restored :List(Restored
  {token, cap})`.
- **Broker.** `saved_caps` table (holder, token, policy, pending, timestamps) +
  `record/list/set_pending/take_pending/route_saved_cap_fire/delete`;
  `forget_sturdy_ref` (owner-checked) and `forget_sturdy_ref_privileged` (the
  1a holder-teardown path); `pending_piggyback_for_target` (the natural-wake
  join).
- **Caretaker** (`generic_caretaker.rs`). `handle_save` records the saved_cap
  (direct = `immediate`); `handle_captured_save` forwards `save()` to the
  provider for its **objectId** (recreate key) and **mints the SturdyRef
  platform-side** (`mint_sturdy_ref(provider, interface, objectId, owner=
  provider, parent=offer)`) — so a Sink needs **no `Saver`**, it just returns
  recreate bytes; `handle_forget` (direct) + captured/forget dispatch.
- **Trigger is `Persistent`.** `trigger-v1.capnp` has `Trigger
  extends(Persistent)`, so a `trigger::Client` dispatches `save`/`forget` to the
  Sink — required for the captured-save forward to reach the Sink's Trigger.
- **Durable wrapper** (`triggers.rs`). `DurableTriggerHook` — the cap a Source
  holds and *calls*; `trigger()` routes through `fire_durable` (policy →
  DeliverNow / Defer / Hold); `forget()` drops both rows. `drain_durable`
  delivers the coalesced pending for a Defer drain. `DURABLE_DRAIN_METHOD`
  marks those rows for the schedule sweep.
- **Handshake re-vend** (`session_pool.rs` + supervisor). `RestoredResolver`
  vends one `DurableTriggerHook` per saved_cap at the holder's handshake, keyed
  by token; the runtime surfaces them as `SessionContext.restored`.
- **Delivery sweeps** (supervisor). The schedule sweep routes
  `DURABLE_DRAIN_METHOD` rows through `drain_durable`; `mark_ready` drains
  piggyback pending for the waking target.
- **Batched delivery (the inbox).** `trigger.v1`'s method takes
  `List(TriggerValue)`, so one call carries a batch. The broker's
  `inbox_for_token` + `take_inbox_pending` sweep every token sharing an inbox
  `(provider_id, object_id)`; platformd's `take_batch` resolves the inbox,
  decodes + merges the blobs, and `fire_durable`/`drain_durable` deliver them as
  one `trigger(List)`. So a callback subscribed to N sources is re-entered once
  per drain with all N latest cursors; sibling tokens' later drains no-op.
- **Consumers.** *Source side:* the per-bridge bookkeeping (persist rows to
  `run/watches.json`, reload cap-less, re-arm from `ctx.restored`, poll and
  fire with a `{kind, nextCursor}` payload) lives once in
  `darude_runtime::watch::WatchSet` — a bridge supplies a serializable scope
  type and a change-probe closure. On it: `outline.watch`/`changesSince`
  (events.list cursor), `memos.watch`/`changesSince` (create/update-time
  cursor), `miniflux.watch`/`changesSince` (`changed_after` entry cursor —
  new-entry notifications, the RSS reader's whole point),
  `forgejo.watch`/`changesSince` (repo activities/feeds cursor — pushes,
  issues, comments, PRs), `mealie.watch`/`changesSince` (shopping-list item
  `updateAt` cursor — "wake my agent when someone adds to the grocery
  list"), content/state-signal watches for the editors —
  `rustpad.watch`/`hedgedoc.watch` (FNV content hash; the payload cursor is
  detection time, the drain is `getText`) and `wave.watch` (max blip/digest
  `lastModified`; the drain is `search`/`getWave`) — plus `grist.watch` (doc
  `updatedAt` cursor; the drain is `sql`/`listTables`/`getTable`),
  `nodered.watch` (flows `rev` change per deploy, the new rev in the payload;
  the drain is `getFlows`), and `workspace.Process.watch` (ONE-SHOT: fires
  when the launched process exits, carrying processId/exitCode/signal — the
  durable counterpart to the live `wait()` promise, so "launch a build,
  hibernate, get woken when it finishes" works; a workspace-grain restart
  fires it with exitCode -1 and lost=true, since children die with the
  grain).
  *Sink side:* `basic-chat` (`apps/basic-chat/src/notify.rs`) — a generic
  `self_notify.v1` mint tool (`notifyMe(memo, wake) -> Trigger`) the LLM calls
  to mint a memo-carrying `SelfTrigger` (its `memo_id` is the inbox's
  `object_id`); it hands the resulting cap-ref to any sink (e.g.
  `outline.watch`, `memos.watch`), and `restorable.v1` rebuilds it on wake to
  re-enter **one** chat turn over the whole batch. The Sink needs no `Saver`
  (see caretaker above).

Resolved open questions: #1 (1a chosen), #2 (dedicated `saved_caps` table), #3
(wakeup policy), #5 (first consumer — `outline.watch` source side +
`basic-chat` sink side). Still open: #4 (handshake bloat / lazy re-vend) and
the crash-without-`forget` backstops under "leak backstops"
(cascade-sever-on-uninstall / failure-count TTL — not yet implemented). A live
end-to-end (booted LLM + Outline) is the remaining validation; the RPC wiring
is compile-verified and the restore-to-grain path is gVisor-smoked.

## Held-cap delegation (`delegate.v1`)

A saved cap is durable and holder-keyed, but until now only its *original*
holder could hold it. Held-cap delegation lets a holder share a saved sub-cap
it holds with **another grain** — primarily an agent handing one of its saved
tool sub-caps to a subagent it spawned.

A live cap can't cross into a grain you don't share a session with, and a raw
SturdyRef token isn't authority on its own (restore is owner-scoped), so
delegation is a platform act. `Broker::delegate_held(holder, source_token,
recipient, rights)`:

1. **authorizes** — the `(holder, source_token)` `saved_caps` row is the proof
   the holder actually holds it;
2. **mints the recipient its own grant** for the same sub-object, chained under
   the holder's anchor cap (`source_token`'s `parent_cap_id`);
3. **mints the recipient its own SturdyRef** for the same `(provider,
   interface, objectId)`, owned by the recipient and anchored on that grant;
4. **records `saved_caps(recipient, new_token)`** with the source's wakeup
   policy (same sink, same tolerance).

The recipient then picks the cap up through the **unchanged** per-holder
re-vend (Mechanism 2): on its next handshake the platform enumerates *its*
`saved_caps` and re-vends the delegated cap keyed by `new_token`, exactly like
any saved cap it minted itself. Nothing on the re-vend/restore/wake path
changes — a delegated cap is just a saved cap with a different holder.

Because the recipient's grant chains under the holder's hold:

- severing the **recipient's** grant revokes only the recipient;
- severing the **holder's** hold (or any ancestor) cascades to it — the
  recipient's `restore_sturdy_ref` walks the parent chain and returns `None`,
  so a fire reports not-delivered and the row is GC'd;
- the recipient's calls audit under the recipient's **own** row.

Delegation only ever narrows: `rights` attenuates (empty inherits the source
grant's rights), and you can't hand out more than you hold.

**Surfaces.** The primitive is `Broker::delegate_held`. The grain-facing cap is
`delegate.v1` (`Delegate.delegate(token, recipient, rights) -> recipientToken`),
a platform-served cap (`rpc::delegate::DelegateImpl`, vended at handshake like
`schedule.v1`/`saver.v1`, launch-granted by `install::grant_delegate_caps`).
The returned `recipientToken` is the string the recipient will see keyed in its
`restored` handshake map — an identifier to pass along, not extra authority.

For agents, the token is hidden behind a **handle-based** tool. An agent grain
declares `requires: { delegate: { interface: delegate.v1 } }`, and the chat
grain exposes it as a `delegate` method on its per-turn subagent manager
(`subagent_mgr.v1`). The model names a stashed **tool handle** + a recipient
instance id (e.g. a kept subagent's `instanceId`); the parent side (`basic-chat`
`delegate_tool`) resolves the handle, `save()`s that cap to a token — a direct
caretaker mints one in-broker with no provider Persistent needed — and calls
`delegate.v1` under the covers. The model never touches a raw token. This is
delegation of a *durable* hold, distinct from `spawn`'s `tools` (a live cap
handed to the child at birth): the child re-vends the delegated tool at its own
handshake and keeps it across its own hibernation.

Coverage: `delegate_held` broker test (mint + inherit policy + independent and
cascade sever + authorization refusal); three `DelegateImpl` RPC tests
(share / refuse-unheld / refuse-when-severed); a lowering test that
`subagent_mgr.v1` exposes both `spawn` and `delegate` to the model (basic-chat);
`delegated_cap_delivers_across_a_wake_then_severs` — the delegated cap delivers
through a real SessionPool dial to a grain (the wake path) and then stops once
the holder's hold is severed (cascade), the full membrane path minus the
sandbox, in-process and CI-runnable; and `delegate_gvisor_smoke` — the same
delegate → wake → sever path against a **real SIGTERM-hibernated sandboxed
grain** (gated on `DARUDE_SMOKE_GRAIN=1` like `durable_gvisor_smoke`; accepts a
prebuilt static-musl binary via `DARUDE_SMOKE_BIN`).

## Sizing

- Schema: add `forget` to `persistent.capnp`.
- Caretaker: `handle_forget`; `handle_save` dedup + (1a) the provider forward or
  (1b) carry a passed-in `object_id`; the durable-wrapper call path
  (`restore_for_fire` per call) — much of which `Deliver` already implements.
- Broker: `saved_caps` table + GC; cascade-sever-on-uninstall if not already.
- Handshake: re-vend durable wrappers for the holder's `saved_caps`, keyed by
  token, alongside `requires` resolution.
- Runtime: a thin grain-side helper so the app writes `receive → save → call →
  forget` without touching tokens directly.
