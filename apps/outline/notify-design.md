# `outline.v1` change notification — design draft

Status: **draft for review.** Adds hibernation-correct change notification to
`outline.v1`. Builds entirely on existing platform primitives (SturdyRefs via
`BootstrapApi.saveSubObject`/`restore`, the generic `Trigger`, `restorable.v1`,
`ChangeListener`); nothing new in the broker.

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
  # (caller-side: bootstrap.saveSubObject("trigger.v1", objectId)). The bridge
  # persists it; on a coalesced change it restore()s the token — waking the
  # caller — and fires the Trigger. Drop the returned Watch (or sever) to stop
  # and delete the persisted token. (require: read)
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
  # Methodless handle: its lifetime IS the durable watch. Dropping it (capnp
  # release reaches the bridge) deletes the persisted token row.
  interface Watch {}
}
```

`changesSince` maps onto Outline's `POST /api/events.list` (filterable by
`documentId`/`collectionId`/`actorId`/`events[]`, sorted by `createdAt`). Cursor
= `createdAt` millis. Caveat: `createdAt` isn't strictly monotonic across ties,
so delivery is **at-least-once** — the bridge queries `createdAt >= sinceMillis`
and the consumer dedupes by `(documentId, at)`. Cheap and correct.

## The durable flow — exact call trace

**Subscribe (consumer = an agent grain):**
1. Consumer owns a `Trigger` sub-object and `provides: restorable.v1`, with
   `restore("outline-watch") -> that Trigger`.
2. `token = bootstrap.saveSubObject("trigger.v1", "outline-watch")` — broker
   mints a SturdyRef row `(provider = consumer grain, interface, objectId)`;
   parent_cap_id is bound to the consumer's Saver grant, so sever revokes it.
   The token is **plain bytes** (no live cap crosses).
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
6. For each watch whose scope matched new events and isn't already `pending`:
   `cap = bootstrap.restore(token)` → the platform routes to the **consumer's**
   `restorable.restore("outline-watch")`, **waking the consumer grain** if
   hibernated, and returns the live Trigger wrapped in a caretaker (audit +
   sever still apply).
7. `cap.trigger({ object: [("kind", "outline.changed"),
   ("nextCursor", uint <newMillis>), ("collectionId", text)] })`. **Edge-
   triggered** — just "you have changes up to N," no per-event payload.
8. Consumer's Trigger handler fires on wake → it calls
   `outline.changesSince({ sinceMillis: itsCursor })`, drains the real changes,
   advances its cursor, clears nothing on the bridge (the bridge clears
   `pending` when it next observes the consumer has caught up, or after a min
   interval).

**Teardown:** drop the `Watch` cap → bridge deletes the `run/` row. Defensive:
if `restore(token)` fails K times (consumer gone/severed), drop the watch.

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
  `read`). The bridge needs `BootstrapApi.restore` — confirm the runtime exposes
  `restore`/`saveSubObject` to a grain process (restorable.capnp says "any grain
  calls `BootstrapApi.restore(token)`", so it's ambient on the bootstrap surface
  — verify `darude-runtime` hands the bridge that handle).
- **consumer grain** (not ours): must `provides: restorable.v1`, hold a `Saver`
  (or the `saveSubObject` bootstrap method), and implement a `Trigger` whose
  `restore` re-vends it. That's the agent author's side, not the Outline port.

## Open questions for review

1. **Token store**: hand-rolled `run/` table in the bridge, or is a
   platform-managed "event watch" registry worth adding to the broker (parallel
   to `scheduled_trigger`, but edge- not time-driven)? Hand-rolled is less code
   now; a registry would let the platform GC orphaned watches centrally.
2. **Detection**: poll `events.list` (simple, ~1–5 s granularity, no extra
   connection) vs. tail the collab websocket (instant, but a second long-lived
   connection in the grain). Start with polling; the cursor makes it lossless
   regardless.
3. **`changesSince` without `watch`** is independently useful (an agent that
   just polls on its own schedule). Ship `changesSince` first; `watch`/`listen`
   can follow.
