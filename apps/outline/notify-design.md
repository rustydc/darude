# `outline.v1` change notification — design + as-built

Status: **implemented (source/bridge side) via the durable-held-caps sugar.**
Adds hibernation-correct change notification to `outline.v1`. The proposed
platform feature this doc anticipated — `platformd-rs/docs/durable-held-caps.md`
— **landed**, so `outline.watch` is its first consumer and the explicit
`Saver`/`Deliver`/token bookkeeping sketched below has collapsed into "receive a
persistable cap → `save()` it → call it → `forget()`."

> **As built** (`crates/apps/outline-bridge/`, `outline-v1.capnp`):
> - `watch(notifyMe :Capability, collectionId, sinceMillis) -> (watch :Watch)`
>   — the caller passes its own persistable `Trigger`; the bridge `save()`s it
>   (the caretaker forwards to the caller, returning its **wakeup policy**),
>   persists a row to `run/watches.json`, and registers it.
> - `Watch.stop()` — `forget(token)`, drops the row. Idempotent.
> - `changesSince(req) -> (resp)` — the idempotent drain a woken Sink calls.
> - A background poller (`poll_loop`) checks `events.list` while the grain is
>   awake and fires each watch's `Trigger` with the new cursor; the **platform**
>   applies the Sink's wakeup policy (immediate/debounce/digest/piggyback), so
>   the bridge just fires the latest cursor — no `Deliver`, no `Saver`, no
>   install-time `deliver.v1` auto-grant (the old prerequisite is **gone**).
> - On the bridge's own wake, `ctx.restored` re-vends a durable `Trigger` per
>   saved token; the factory re-arms each persisted watch with it.
>
> The remaining unbuilt piece is the **Sink side** (an agent grain that owns a
> `Trigger`, implements `restorable.v1`, calls `watch`, and drains via
> `changesSince`) and a live end-to-end run against a booted Outline. The
> sections below are the original explicit-primitives design, kept for the
> rationale (tiers, coalescing, cursor model); read them as the *why*, with the
> bullet list above as the *what shipped*.

## The problem (recap)

A live `subscribe(ChangeListener)` cap is transient: the hibernation sweep
(`supervisor.rs:1618`) SIGTERMs an idle `Ready` grain with `active_calls == 0`,
and a returned-then-callback subscription holds no `CallGuard`, so the source
sleeps out from under it and the cap breaks. Same if the consumer sleeps. So a
purely-live listener silently dies on every nap. We want notification that
survives hibernation on **both** ends.

## Two tiers

| tier | primitive | survives hibernation | latency | cost |
|---|---|---|---|---|
| **durable** (default) | saved `Trigger` token + `changesSince` cursor | yes — restore *wakes* the consumer | one cold-boot per coalesced batch | a persisted token row |
| **live** (optimization) | transient `ChangeListener` | no | instant | none |

The durable tier is the source of truth; the live tier is "stop polling while
we're both awake," and on its death the consumer falls back to the cursor with
no lost events.

## Schema additions (`outline-v1.capnp`)

```capnp
using Trigger = import "/trigger-v1.capnp".Trigger;
using ChangeListener = import "/change-listener.capnp".ChangeListener;
using Subscription = import "/change-listener.capnp".Subscription;

interface OutlineV1 {
  # ... existing read+write methods ...

  # --- durable cursor: the authoritative "what changed" read --------------
  # `sinceMillis` = the event createdAt the caller last drained (0 = "just
  # give me the current cursor, no backlog"). Returns changes strictly after
  # it plus the new cursor. Idempotent and replayable: safe to call on every
  # wake. (require: read)
  changesSince @6 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # --- durable notify: "wake me when there are changes" -------------------
  # `triggerToken` is a SturdyRef the CALLER minted for a Trigger it owns
  # (caller-side: saver.save("trigger.v1", objectId)). The bridge persists it;
  # on a coalesced change it fires the token via its Deliver cap
  # (deliver.deliver(token, payload)) — the platform restores it, waking the
  # caller, and calls Trigger.trigger(). Call Watch.stop() (or sever the token's
  # grant) to end it and delete the persisted token. (require: read)
  watch @7 (req :WatchRequest) -> (watch :Watch);

  # --- live notify: low-latency while both ends are awake -----------------
  # Dies on hibernation; the caller then falls back to changesSince from its
  # last cursor. (require: read)
  listen @8 (listener :ChangeListener) -> (subscription :Subscription);

  struct ChangesSinceRequest {
    sinceMillis  @0 :Int64;   # 0 = current cursor only, no backlog
    collectionId @1 :Text;    # optional scope; empty = whole workspace
    pageSize     @2 :UInt32;  # 0 = bridge default
  }
  struct ChangesSinceResponse {
    changes    @0 :List(Change);
    nextCursor @1 :Int64;     # pass back as sinceMillis next time
    more       @2 :Bool;      # true => page again before sleeping
  }
  struct Change {
    documentId   @0 :Text;
    collectionId @1 :Text;
    kind         @2 :ChangeKind;
    actor        @3 :Text;    # principal who made the change
    at           @4 :Int64;   # event createdAt, unix millis
  }
  enum ChangeKind { created @0; updated @1; deleted @2; }

  struct WatchRequest {
    triggerToken @0 :Data;    # caller's saved Trigger SturdyRef
    sinceMillis  @1 :Int64;   # cursor the caller has drained to
    collectionId @2 :Text;    # optional scope
  }
  # Explicit teardown. The watch is DURABLE (a saved token survives both grains
  # hibernating), so drop-to-cancel is unreliable — a hibernated caller's dropped
  # cap is indistinguishable from an unsubscribe. stop() is the deliberate end:
  # the bridge forgets the token and deletes the run/ row. (Severing the token's
  # grant is the provider-side equivalent.) See platformd-rs/docs/durable-held-caps.md.
  interface Watch {
    stop @0 () -> ();
  }
}
```

`changesSince` maps onto Outline's `POST /api/events.list` (filterable by
`documentId`/`collectionId`/`actorId`/`events[]`, sorted by `createdAt`). Cursor
= `createdAt` millis. Caveat: `createdAt` isn't strictly monotonic across ties,
so delivery is **at-least-once** — the bridge queries `createdAt >= sinceMillis`
and the consumer dedupes by `(documentId, at)`. Cheap and correct.

## The durable flow — exact call trace

**Subscribe (consumer = an agent grain):**
1. Consumer `provides: restorable.v1` and `requires: saver.v1`. It owns a
   `Trigger` sub-object named by opaque bytes (`objectId = "outline-watch"`),
   with `restore("outline-watch") -> that Trigger`.
2. `token = saver.save("trigger.v1", "outline-watch")` — the broker mints a
   SturdyRef row `(provider = consumer, interface = "trigger.v1", objectId)`;
   `parent_cap_id` is the consumer's Saver grant, so severing it revokes every
   token it minted. The token is **plain bytes — no live cap crosses** (this is
   why it's `Saver`, not `Persistent.save()`; see "Persistent vs Saver" below).
3. `watch = outline.watch({ triggerToken: token, sinceMillis: lastCursor,
   collectionId })`.
4. Bridge persists `(watchId, token, sinceMillis, collectionId)` in **`run/`**
   (per-instance, survives the outline grain's own hibernation across restart,
   and — critically — is **never sealed into the template**, so a fresh
   workspace clone starts with zero watches). Returns the `Watch` cap.

**On change (bridge, while the outline grain is awake):**
5. The bridge watches Outline's events (poll `events.list` since its own
   last-seen cursor on a short timer, or tail the collab websocket). It
   **coalesces**: a per-watch `pending` flag, debounced ~2–5 s.
6. For each watch whose scope matched new events and isn't already `pending`,
   the bridge calls its **`Deliver`** cap (held via `requires: deliver.v1`):
   `deliver.deliver(token, payload)`. **The bridge never touches restore/wake.**
   Internally the platform (`triggers::deliver` → `restore_for_fire`) does a
   privileged SturdyRef lookup (sever-checked), builds a `LazyProvider` that
   **wakes the consumer grain** and reconstitutes the Trigger via the consumer's
   `restorable.restore("outline-watch")`, wraps it in a caretaker (audit + sever
   apply), and calls `Trigger.trigger(payload)` on it.
7. `payload = { object: [("kind", "outline.changed"),
   ("nextCursor", uint <newMillis>), ("collectionId", text)] }`. **Edge-
   triggered** — just "you have changes up to N," no per-event payload. If
   `deliver` returns `delivered = false` (token unknown / severed / consumer
   can't reconstitute), the bridge drops the watch.
8. Consumer's Trigger handler fires on wake → it calls
   `outline.changesSince({ sinceMillis: itsCursor })`, drains the real changes,
   advances its cursor, clears nothing on the bridge (the bridge clears
   `pending` when it next observes the consumer has caught up, or after a min
   interval).

**Teardown:** call `Watch.stop()` → the bridge forgets the token and deletes the
`run/` row. (Drop-to-cancel is *not* used: the watch is durable, so a hibernated
consumer's dropped cap can't be told apart from an unsubscribe — see the
`save`/`forget` lifecycle in `platformd-rs/docs/durable-held-caps.md`.) Provider-
side equivalent: sever the token's grant. Defensive backstop: if `deliver`
returns `false` K times (consumer gone/severed), drop the watch.

## `Persistent` vs `Saver` — why the consumer uses `Saver`

darude has two ways to mint a SturdyRef, for opposite directions:

- **`Persistent.save()`** (`schemas/persistent.capnp`; interfaces opt in with
  `extends(Persistent)`) — for persisting a cap you **hold** (a *foreign* object
  you received through the membrane). The `GenericCaretaker` intercepts `save()`
  and mints a ref to that whole object, no per-interface plumbing. A live cap
  already crossed; you're saving the wrapper.
- **`Saver.save(interface, objectId)`** (`schemas/saver.capnp`, `requires:
  saver.v1`) — for minting a ref to one of your **own** sub-objects. Your own
  caps are *local* — there's no caretaker on them to intercept `save()` — so this
  is the explicit broker endpoint, and `objectId` names the thing (reconstituted
  later via your `restorable.v1`). **No live cap crosses; only bytes.**

The watch flow is the own-sub-object case: the consumer persists a ref to *its
own* Trigger and hands the source opaque bytes. That can't be `Persistent.save()`
(the Trigger is the consumer's local server object — nothing membrane-wrapped to
call `.save()` on), and `Saver`'s "no live cap crosses" is exactly what makes the
token clean to stash and hibernation-proof. So: consumer → `Saver`; a grain
saving a cap it *received* → `Persistent.save()`.

## Coalescing is mandatory, not optional

Waking a grain is a **cold boot** (for an Outline consumer: spawning Postgres +
Node, seconds). One wake *per event* on an actively-edited doc would thrash the
consumer and cost more than it saves. Rules:
- At most one outstanding fire per watch (the `pending` flag).
- A floor interval between wakes per watch (default ~30 s; configurable) — the
  "digest vs instant" knob. Default debounced-eager.
- The fire carries only a cursor, so any number of coalesced edits collapse into
  one wake + one `changesSince` drain.

## Who's awake to fire?

Only the source's own awake window matters: Outline emits events **only while
running**, and an edit (HTTP/UI) bumps the outline grain's `last_seen_at`, so
the bridge has the full `idle_secs` window to detect + fire. While the outline
grain sleeps, nothing changes, so there's nothing to deliver — correct by
construction. The bridge should fire promptly (within seconds of detecting),
well inside that window.

## Manifest / requires implications

- **outline grain**: `outline.v1` gains `changesSince`/`watch`/`listen` (all
  `read`), and the manifest declares **`requires: deliver.v1`**. The platform
  vends `Deliver` directly (the resolver synthesizes `DeliverImpl`,
  `supervisor.rs:3537`) — no other grain has to offer it. The bridge just calls
  `deliver.deliver(token, payload)`; restore + wake + caretaker are the
  platform's job.
- **consumer grain** (not ours): `provides: restorable.v1`, `requires: saver.v1`,
  and implements a `Trigger` whose `restore(objectId)` re-vends it. The agent
  author's side, not the Outline port.

## Prerequisite: auto-grant for the platform-vended caps

`requires: deliver.v1` resolves only if a **grant row** exists for the grain —
the resolver loops over `list_capabilities_for_subject` keyed by the `requires`
logical name and uses `cap.id` as the `authority_cap_id` (the sever/audit
handle). Today **only `spawn.v1` is auto-granted at install** (`grant_spawn_caps`,
`install.rs:539`, which `continue`s on anything else); `schedule`/`saver`/
`deliver` have resolver support but **no auto-grant**, and **no shipped manifest
uses them** — this whole path is built but not yet exercised. So before `watch`
works, generalize `grant_spawn_caps` → a `grant_platform_caps` that auto-grants
the platform interfaces, with per-interface scope:
- `spawn.v1` → sibling-scoped (unchanged — dangerous on its own),
- `saver.v1` / `deliver.v1` / `schedule.v1` → **unscoped** (safe: inert without
  tokens; the real authority is in the tokens, which require consumer consent to
  obtain and are severable via the consumer's Saver grant).

Outline would be the **first consumer** of the trigger/saver path — lighting up a
dormant subsystem, so expect first-use rough edges.

## Open questions for review

1. **Auto-grant scope** (see prerequisite above): `saver.v1`/`deliver.v1`
   unscoped from the manifest, or behind an explicit admin grant? Unscoped makes
   `watch` "just work"; admin-gated is more conservative but breaks the
   self-serve manifest.
2. **First-consumer risk**: wire the dormant trigger/saver path straight into
   Outline, or prove it on a throwaway `cap-echo`-style grain first?
3. **Token store**: hand-rolled `run/` table in the bridge, or a platform-managed
   "event watch" registry in the broker (parallel to `scheduled_trigger`, but
   edge- not time-driven)? Hand-rolled is less code now; a registry would let the
   platform GC orphaned watches centrally.
4. **Detection**: poll `events.list` (simple, ~1–5 s granularity, no extra
   connection) vs. tail the collab websocket (instant, but a second long-lived
   connection in the grain). Start with polling; the cursor makes it lossless
   regardless.
5. **`changesSince` without `watch`** is independently useful (an agent that
   just polls on its own schedule), and has **no `deliver.v1`/auto-grant
   dependency**. Ship `changesSince` first; `watch`/`listen` follow.
