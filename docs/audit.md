# Audit → Observation: observation is a capability

**Status: implemented.** Every stage of the migration at the end of this
note has shipped: authority-scoped audit reads, cap-subtree scoping,
two-phase records, `observer.v1` `fire` (verified end to end by
`scripts/e2e-observer-rs.sh`), opt-in content capture, and `gate`. The
body below is kept as the rationale: it records where the original
audit path (the coalesced `audit_events` table + the per-call
`BrokerEvent::Audit`) fell short, why the shortfall was structural
rather than a missing feature, and the model that replaced it.

## What audit is today

Exactly one thing is recorded: a call that crosses a `GenericCaretaker`.
`GenericCaretakerHook::call` (`crates/platformd/src/rpc/generic_caretaker.rs`)
fires `Broker::audit` with `caretaker_id` (which grant), `subject_id` (the
holder doing the calling), `session_id`, `interface`, and `operation` =
`<interface>#<method_id>`, plus a status. `audit()` buffers the row in
memory; `flush_audit()` drains the buffer to SQLite in one batched,
coalescing transaction on a 250 ms timer (`crates/platformd-http/src/main.rs`),
before each audit read, and on shutdown. A live `BrokerEvent::Audit` fires
synchronously so real-time observers don't wait for the flush. The one
reader is the shell's audit tab, gated on `is_admin`.

It works, and the durability is defensible (WAL + `synchronous=NORMAL`, a
sub-250 ms loss window on a hard crash). But it is a *call-counter*, and
four things make it a hook rather than a solution:

1. **It is post-hoc.** The row is written only after the forward resolves
   (`generic_caretaker.rs`, the `req.send().promise.await` arms). The
   security-relevant fact — *this capability was invoked* — does not exist
   anywhere durable until the call **completes**. A long, hung, or
   streaming call is invisible while in flight, and a crash mid-call
   leaves no trace the call ever happened.

2. **It is best-effort and silently so.** The caretaker does
   `let _ = broker.audit(...)`. A call is never blocked, nor even flagged,
   because it couldn't be recorded. For a platform whose thesis is "every
   use is audited and revocable," audit is a discarded side effect — the
   opposite of the fail-closed discipline the export tripwire embodies.

3. **It is a call-counter, not an effects ledger.** The record is
   `<interface>#<method_id>` + status — no method name, no argument, no
   result, no effect. Coalescing then collapses identical calls to a count,
   so per-call timeline, latency, and interleaving are gone. The effects a
   principal actually cares about — which egress host, how many tokens,
   what was written — live in *separate* side-ledgers (the egress ledger,
   the enforcer's in-memory token ledger). Three logs, none of which is the
   causal record.

4. **It is addressed to nobody.** The only reader is the admin, reading a
   flat global list. But in this system the admin is not the root of
   authority — each user's root cap is parentless; the admin's power is one
   sever, not ownership. A global admin-readable log of everyone's cap
   exercises is authority the admin does not have, presented as if it were
   his to review. The audit table quietly reintroduces the ambient-authority
   overseer the platform exists to abolish.

The deepest problem is (4). It is why the log feels like a demo: it answers
a question no principal in the model is entitled to ask.

## The reframe: observation is a capability

Stop treating audit as a platform subsystem that logs to SQLite. Treat it
as the observation-side dual of the property sharing already has. Sharing
gives each principal a **visible, severable** subtree of authority.
Observation should give each principal an **observable** one — and by the
same machinery, not a parallel one.

The unit is not "a method fired." It is **an exercise of authority,
attributed to (actor, authority-cap), delivered to whoever holds the
right to watch that authority.** And "the right to watch" is not a role
(`is_admin`); it is a capability, minted and attenuated and severed like
every other.

This is not new infrastructure. Two of the three pieces already ship:

- **The caretaker is the choke point.** Every mediated call already passes
  through `GenericCaretakerHook::call`. That is the only place observation
  needs to live, and it is already there.
- **`trigger.v1` is the delivery primitive** (`schemas/trigger-v1.capnp`).
  One method, fire-and-forget, carrying an open-ended cap-bearing
  `TriggerValue`; batch-capable and coalescing; `extends(Persistent)` so it
  survives hibernation on both ends; with an existing lowering path to
  JSON / `cap://N` for an agent or a Monty script. It is, verbatim, "a
  provided trigger cap."
- **`llm-enforcer` is the proof of concept** (`crates/apps/llm-enforcer`).
  It "provides AND consumes `llm.chat.v1`," interposes on every call with a
  `precheck` (pre-call gate) and `record_and_cap` (post-call veto), and the
  chat grain cannot tell it from a raw provider. That is a per-call
  observer-that-can-veto — hand-rolled today as a bespoke grain.

So the proposal is small to state: **promote the enforcer's trick to a
platform primitive.** Let a delegation carry an observer cap; have the
caretaker fire it on each call. Audit stops being a feature and becomes a
pattern — *delegate with an observer attached* — and the enforcer becomes
its first consumer instead of its lookalike.

## Record (pull) vs. react (push) — and why audit is a pull

Before the observer-cap machinery, notice a split that makes most of it
unnecessary for audit itself. There are two things a principal might want
from an exercise, and they have very different costs:

- **Record** — "let me *read*, later, what my authority did." A log.
- **React** — "*do something* the instant it happens." Notify my phone;
  veto this call.

The whole save/token/wakeup-policy apparatus (see "Hibernation" below)
exists only because **react is a push into a grain that may be asleep.**
Record has no such need: nobody requires the row to *arrive* the moment it
happens, only to *be there when they look* — and the reader is awake by
definition when it reads. So **audit is a pull, not a push**, and the pull
version needs none of the observer-cap durability story:

> Record every exercise into a durable, **subtree-keyed** store the
> platform owns, and let each principal **pull** their subtree when awake.
> No `save()`, no token, no wakeup policy, no re-vend.

This is not just simpler; it is strictly better than a pushed observer on
three axes: the hot path is an **in-process append** (not a cross-grain
RPC per call), nothing is **dropped while a reader sleeps**, and the save
story disappears. And it is not the "ambient overseer" the current table
is, because the objection to that table was never *hosting* — it was
*addressing* (a global log read by the admin, authority he does not hold).
A platform-hosted store that is **keyed to the grant subtree and readable
only by the holder of that authority** is the same shape as the
`capabilities` table itself: globally stored, per-principal projected. See
"The one platform-wide thing" below.

Push — the observer cap, `fire`/`gate` — is then the *advanced, opt-in*
path, needed only for genuinely **reactive** observers (notify, enforce).
The rest of this document specifies push; keep in mind that the default
audit path does not use it.

## The primitive (push: reactive observers)

A grant may carry an **observer**: a `trigger.v1` cap (or the richer
`observer.v1` sketched below), attached at delegation time next to the
existing `display_tag` on `GrantParams` (`crates/broker/src/lib.rs`). When
present, the caretaker minted for that grant is an *observing* caretaker:
on each call it delivers a descriptor of the exercise to the observer.

Because the observer is passed in at grant time, it is chained under the
grant. It therefore inherits every property the membrane already
guarantees:

- **Severable with the delegation.** Sever the grant and the observation
  dies with it — no orphaned watcher, no separate teardown.
- **Attributed.** The observer knows which grant (and thus which actor and
  which authority path) it is watching.
- **Attenuable.** A delegate can narrow what its *children* emit (see
  "Content capture and attenuation").

Storage, retention, redaction, and presentation are the observer's
problem, in the observer's own grain, under the observer's own authority.
The platform ships the *primitive* and keeps none of the *policy*.

### Two shapes: `fire` (observation) and `gate` (enforcement)

The single word "trigger" hides two couplings, and they should be named
distinctly because their cost is different:

- **`fire` — post-call, async, fire-and-forget.** Delivered after the
  forward, carrying the outcome (status, error, optional redacted
  params/results). It cannot block or veto the call, and it cannot
  *guarantee* the call was recorded before it happened. This is the audit,
  notification, and activity-history answer. It is cheap because it rides
  the existing durable-trigger delivery path (below) and never sits in the
  synchronous call path.

- **`gate` — pre-call, awaited, may error.** Delivered before the forward;
  its result decides whether the call proceeds. This is the enforcement
  answer (the enforcer's `precheck`), and optionally a post-call gate that
  can refuse the *response* (the enforcer's `record_and_cap`, which caps a
  runaway turn by rejecting the over-budget result rather than delivering
  it). A gate is powerful — it generalizes the enforcer to arbitrary policy
  — but it puts the observer grain in the **synchronous call path**, with
  all the liveness and latency cost that implies.

Ship `fire` first. Add `gate` only when you are ready to retire the
enforcer onto it (see migration).

A minimal `observer.v1` is just `trigger.v1` with the outcome shape pinned:

```
interface Observer {
  # Post-call, async. `events` batches coalesced exercises for one grant's
  # subtree, mirroring trigger.v1's batch/coalesce delivery.
  fire   @0 (events :List(Exercise)) -> ();
  # Pre-call, awaited. Returning an error refuses the call. Optional: a
  # grant with no gate wired skips this entirely (the audit-only case).
  gate   @1 (event :Exercise) -> (allow :Bool, reason :Text);
}
```

`fire` can literally *be* `trigger.v1` (the `Exercise` descriptor lowered
into a `TriggerValue`), so an audit-only observer needs no new interface at
all — it is a `trigger.v1` sink, and the existing lowering hands an agent a
plain JSON event with cap-refs where caps were.

## What the observer receives: an inert descriptor

The one rule that keeps observation from becoming an authority leak:
**the descriptor is inert. It never carries a live cap the observer could
use.**

Params and results carry capabilities — that is *why* the caretaker walks
the method schema, to re-wrap them. If the caretaker handed those live caps
to the observer, the observer would gain the very authority it was only
meant to watch. So the `Exercise` carries:

- `actor` + `authority` — the acts-as persona (if any) and the grant path,
  so the record distinguishes *who acted* from *whose authority they used*
  (the actor/authority split the embodiment model already makes, which the
  current `AuditInput` collapses);
- `interface`, `method` (resolved name, not a bare id), `status`, `error`;
- `started_at` / `ended_at` (the two-phase timing that makes in-flight and
  crashed calls visible);
- caps that appeared in params/results rendered as **placeholders**
  (`<cap:childId>` + interface), never as live references.

The caretaker's schema walk already knows exactly which fields are caps, so
it already has what it needs to redact them.

### Content capture and attenuation

By default the descriptor is the lean invocation record above — no argument
or result *content*. Content capture (recording params/results the way the
agent chat records its tool calls) is opt-in on the delegation, for one
reason worth stating plainly:

The caretaker already *sees* params in cleartext — it copies them
(`req.get().set_as(params.get()?)`). What it does not do is *persist* them.
The day a `llm.chat.v1` grant captures content, its observer's log becomes a
plaintext archive of every prompt and completion under that grant — the
richest trove of personal data the exercise touches. That is a real move,
not a free upgrade, so it is a *choice the owning principal makes*, not a
platform default. Because content capture is opted in on a grant the
principal rooted, the content captured is captured by the authority that
already owns it, stored addressed to that principal, and severed with the
grant.

Capture must **attenuate downward**. If Alice delegates to Bob with content
capture on, and Bob then adds his own secret to a call, Alice's observer
would capture Bob's secret. So a delegate can narrow capture for their
*children* (turn content off, or redact fields) — capture is a right that
attenuates like every other. Without this, accepting delegated authority
would silently expose everything you then do with it.

## The one platform-wide thing: the shared exercise store

The pull store forces exactly one piece of genuinely shared, platform-wide
state, and it is worth naming the boundary precisely because everything
else stays per-principal.

Exercises are recorded **keyed by cap-id**, and the read is "give me
exercises under caps I hold." The thing you index by — the cap/grant tree —
is itself platform-global (it lives in `capabilities`; the parent-chain is
platform-owned). So the store *cannot* be sharded per-grain without losing
subtree projection: a subtree of caps spans many grains, and the index that
says which caps are under your authority is platform-wide. The store
follows the index — one shared append-only table in the control plane, next
to `capabilities`, projected per-principal by the same parent-chain walk.

**You already have that table.** `audit_events` + `flush_audit` is most of
the pull store already: it is keyed on `caretaker_id` (the cap the subtree
walk keys on), and the batched, coalescing `flush_audit` is exactly the
right shared write path (in-process append, one transaction). What was
wrong with it was never the storage — it was the **addressing**: the
`is_admin` global read. So the change is small:

- **Read: `is_admin` gate → subtree scope.** Reuse the authority walk the
  shell already uses everywhere else (`owners::list_instances_for_user` for
  the instance-scoped first cut; the cap-subtree walk that mirrors
  `is_severed` for the precise version). This is the whole "pull" story.
- **Key: already present** (`caretaker_id`) — no new index.
- **Write path: keep it.** The coalescing buffer + `flush_audit` stay as
  the cheap rollup; add a two-phase / per-call lane only where fidelity or
  content is wanted.

The platform-wide surface is exactly three things — the same trio
`capabilities` already carries: **the table, the subtree read predicate,
and a stable cursor/sequence** (a monotonic rowid so pull-since-cursor is
totally ordered). Retention, content-capture choice, presentation, and
reaction are all per-principal / per-grant and are *not* shared.

The cost of the one shared thing: concentrating every principal's exercises
in one table makes the **subtree read predicate the single global
containment boundary** — a bug there is a cross-principal leak, exactly as
the `is_admin` gate is the boundary today. That means it must be tested like
the sever walk and the export tripwire are. The mitigating fact is that it
*is* the sever walk — the same bounded `parent_of` traversal already trusted
to collapse a subtree — so it reuses a trust primitive rather than
introducing one.

## Delivery (push only): ride the durable-trigger path

This section applies to **reactive** observers (notify, enforce). The pull
audit path above needs no delivery at all — the reader pulls. A pushed
`fire` should not be a naive synchronous RPC per call — that would put the
observer grain in the hot path and re-introduce the per-call cost the
current buffer exists to avoid. It should ride the delivery machinery
`trigger.v1` already has:

- **Coalesced and batched.** `Trigger.trigger` already takes a *list* of
  payloads and coalesces a sink's pending pokes across watches into one
  re-entry (`schemas/trigger-v1.capnp`; `persistent.capnp`'s "wake +
  deliver on every (coalesced) fire"). For a reactive observer, coalescing
  lives in the delivery layer rather than a table.
- **Hibernation-safe — but only via the saved-cap path, not for free.**
  `Trigger extends(Persistent)` means an observer *can* be saved; it does
  not make a held observer durable. `watch.rs` is the ground truth (it
  exists because doing this correctly is "~250 lines"): `register` must
  `save()` the observer, whereupon the caretaker forwards `save()` to the
  Sink, which returns a durable **token** plus its wakeup policy — and only
  then do "fires through this handle survive the Sink's hibernation (policy
  + restore-based delivery)." A *live-only* observer reference is
  session-scoped and goes stale the moment either end cycles, and a provider
  that doesn't implement `Persistent` inherits defaults that *error*. So the
  observing caretaker must `save()` the observer at grant time and persist
  its token; a live-only observer is not durable.

  Two things make the observer case *easier* than a general watch, though:
  (a) **the source side is free** — a watch needs a poll-and-fire loop that
  only runs while the source grain is awake, but an observer fires on a
  *call*, which means the source is awake by definition; no poll loop, no
  source-side re-arm. (b) **the grant is already the token's durable home**
  — watch.rs had to invent a `watches.json` sidecar, but an observer hangs
  off a grant, which is already a durable `capabilities` row re-minted on
  replay-on-Ready, so the observer token rides the grant row and is
  re-vended on the same path as the observing caretaker itself. Only the
  observer (Sink) side needs the durable-delivery + wakeup-policy
  treatment.

The cost tradeoff is honest and worth naming: an in-process `BrokerEvent`
is a function call; firing an observer cap is cross-grain delivery. That is
fine for cool-rate delegated authority (a shared grain used occasionally)
and heavy for a hot agent loop hammering its llm. Two mitigations, both
in-model: coalesced batch delivery (above), and keeping the cheap
in-process `BrokerEvent` as the platform's *own* internal tap (it is what
the `note_call` liveness guard already needs) while userland observation
rides triggers.

## Who it is for, and the read model

The observer is whoever provided the trigger. That is the entire "by whom"
answer, and it falls out of the delegation:

- A **grain owner** attaches an observer (a log grain they hold, or a
  notify sink — the `self-notify-v1` pattern) when they launch or share a
  grain, and sees exactly what that authority did.
- A **delegator** attaches one when they share — "what did Bob's use of my
  grain do" is answered because Bob's caps are chained under Alice's share,
  so Alice's observer sees Bob's exercises of it.
- An **agent's owner** attaches one to the agent's grants and gets the
  agent's cross-grain activity as history — the chat-transcript experience
  extended past the grain boundary. This is the honest answer to who audit
  is *for*: the owner and the agent-as-principal, reading their own subtree,
  as activity/memory — not an admin, as compliance.

The end-state ideal is no `is_admin` gate anywhere: an admin who wants to
observe holds root caps and observes from the root — authority, not a role.
But note a pragmatic reality about *this* codebase: it scopes authority
views by `is_admin`-as-role **everywhere** today (`require_instance_manager`,
`instances_payload` — admin gets the unfiltered set, everyone else gets
`list_instances_for_user`). So the first implementation keeps that
convention — **admin sees all, every other principal sees their subtree** —
because making audit alone "authority not role" while the rest of the shell
stays role-gated would be inconsistent, not principled. Removing the
role shortcut is a separate, cross-cutting cleanup; audit should follow the
shell's convention until then. Node-wide forensics as a *first-class* feature
(observe-from-root for a hosted multi-tenant future) remains distinct and
deferred.

## What this absorbs

- **Notification** is an observer that pings ("your agent just wrote HA
  config").
- **Activity history / agent memory** is an observer that records
  (content-captured) exercises into the owner's state.
- **Policy gates** — deny by method/actor/interface, rate/call-count limits,
  a kill switch — are observers with a `gate`.

One primitive; the rest is userland.

**Where it stops: the enforcer.** An earlier draft imagined `llm-enforcer`
becoming "an observer with a gate." It can't, cleanly: the enforcer meters
**tokens**, which are interface-specific data in the `llm.chat.v1` *result*,
and a generic `gate` sees only the `Exercise`. The gate could veto on
call-*count*, but not on token budget without the membrane learning to read
`llm.chat.v1` results — exactly the interface coupling the generic caretaker
exists to avoid. So the enforcer stays a bespoke `llm.chat.v1` proxy. The
honest boundary: observers absorb the *interface-agnostic* policies (audit,
notify, method/rate gating); interface-specific metering stays a typed
proxy.

## What we give up

The unconditional global log. Only *observed* caps fire, so "what did the
whole node do" is no longer answerable by default. That is the correct
loss — it is exactly the authority-the-admin-does-not-hold from problem (4)
— but it should be stated, not discovered. A hosted multi-tenant future
that genuinely needs node-wide forensics can add observe-from-root as its
own feature with its own justification; it is not the personal-platform
default.

## Migration

The pull story is the near-term work and it *reuses* the existing table
rather than retiring it. Push is a later, opt-in addition.

1. **Scope the audit read to the caller's authority.** ✅ **Implemented.**
   `route_api_audit` no longer returns all of `audit_events` behind an
   `is_admin` gate; a non-admin now reads only exercises within their own
   authority, admin unchanged. This is the pull story's essence — each
   principal reads their own subtree — reusing the shell's authority
   conventions.
2. **Sharpen the scope to the cap subtree.** ✅ **Implemented.** The read
   scopes by `caretaker_id` under the caller's root cap, via
   `Broker::subtree_cap_ids` (the `is_severed` walk in reverse: down from a
   root to enumerate descendants). This captures both the caller's own
   grains' calls *and* exercises by grains delegated to *another* principal —
   those carry a foreign subject but a caretaker cap chained under the
   caller's share, which a subject-based scope would miss. The caller's root
   is resolved read-only (`users::user_root_cap_id`); any failure fails
   closed to the empty set.
3. **Two-phase records.** ✅ **Implemented.** The caretaker records an
   `invoked` before the forward and the `ok`/`error` after
   (`generic_caretaker.rs`; `AuditStatus::Invoked`). An `invoked` with no
   matching completion for the same key is a call still in flight or lost to
   a crash mid-forward — the case the completion-only record could not show.
   Coalescing keeps the two phases as separate keyed rows, so the rollup
   stays bounded.
4. **Keep the cheap in-process `BrokerEvent::Audit`.** It is the platform's
   internal tap (`note_call` liveness) and costs nothing; nothing here
   removes it.
5. **Ship `fire`.** ✅ **Implemented and verified end to end.** `observer.v1`
   (schema + wire), grant-row `observer_token` (migration 0040), and the
   observing caretaker: on each completed forward it reports an inert
   `Exercise` to the grant's Observer, detached (`spawn_observer_fire` →
   `fire_observer`, reusing `restore_for_fire`), best-effort, and guarded
   against self-observation (`observer_to_fire` skips the fire-delivery
   session). Observation resolves up the parent chain
   (`Broker::observer_token_for`): attaching to a grant covers the child
   caretakers actually minted for its calls, just as severing does. Inertness
   is guaranteed by construction — the fire path's only input is
   `ExerciseData`, plain data with no capability field. **Attach:** `POST
   /api/capabilities/:id/observer` validates the grain exports `observer.v1`,
   mints a durable ref chained under the grant, and records the token
   (`SupervisorCmd::AttachObserver`). Nothing fires until a grant carries an
   observer (a safe default). **Verified:** `scripts/e2e-observer-rs.sh`
   attaches an `observer-probe` grain to a live chat→llm grant, drives a turn,
   and asserts the probe recorded an inert `llm.chat.v1` exercise
   (caps as a count, no live cap).
6. **Content capture.** ✅ **Implemented and verified.** Opt-in per grant
   (`observer_capture`, migration 0041; `capture` on the attach endpoint).
   When on, the caretaker lowers the call's params and (on success) results
   to redacted JSON via `struct_to_value` + `value_to_redacted_json`, carried
   in the `Exercise`'s `paramsJson`/`resultsJson`. **Inert by return type:**
   the redaction produces a `serde_json::Value`, which structurally cannot
   hold a `ClientHook`, so any captured cap can only become the `"«cap»"`
   string — never a live reference. The e2e attaches with `capture:true` and
   asserts the prompt content round-trips into the probe's log. *Attenuation
   note:* capture is set on the grant the observer is attached to; a child
   with its *own* observer shadows an ancestor's (the walk-up-to-nearest in
   `observer_for`), which is the narrowing mechanism. Fuller
   downward attenuation without re-attaching is future work.
7. **`gate`.** ✅ **Implemented and verified.** Opt-in per grant
   (`observer_gate`; `gate` on the attach endpoint). Before the forward, the
   caretaker consults the observer's `gate(Exercise)` and refuses on veto
   (`gate_observer`). **Fail-closed:** anything short of an explicit
   `allow=true` — a dead token, an unreachable/again-hibernating observer, a
   gate-call error — denies the call (a gate you attached is a security
   control; `restore_for_fire` still wakes a merely-hibernated observer). It
   puts the observer grain in the synchronous call path, so it is separate
   from `fire`. The e2e attaches with `gate:true` and drives a veto through
   ordinary chat content. **On the enforcer:** the doc originally imagined
   migrating `llm-enforcer` onto `gate`, but a generic gate sees only the
   `Exercise`, not the interface-specific token counts the enforcer meters —
   so token budgeting is *not* a clean fit and the enforcer stays as-is. The
   gate is for policies expressible from the exercise (deny by
   method/actor/interface, rate/call-count limits, kill switch), which is a
   large and useful class.

Note the dependency to keep working through all of this: the tags e2e
queries `audit_events` directly, and the shell has an audit tab — the table
stays; only its *read scope* changes.

## Open questions

- **Immutable or toggleable capture?** Is content capture fixed at grant
  time (you consent to being recorded when you accept the authority) or
  toggleable by the holder after? Grant-time-immutable is simpler and
  safer; the delegate attenuating their *children* covers the flexibility
  that matters. Leaning immutable.
- **Gate liveness.** A `gate` on a hibernated observer grain must wake it on
  every call. Is that acceptable for the enforcer's rate, or does the gate
  want a platform-hosted fast path for the common "numeric budget" case?
- **Self-observation loop.** Firing an observer is itself a call; an
  observed observer must not recurse. The membrane's cycle guard covers the
  cap graph, but the fire path specifically must be a platform-internal
  delivery that does not re-enter the observation layer.

## Honest caveats

- This is a **design proposal**. None of `observer.v1`, the `GrantParams`
  observer field, the observing caretaker, or the enforcer migration exists
  yet.
- `fire` is best-effort by construction (fire-and-forget over a coalescing,
  hibernation-crossing delivery path). It is a large improvement on today's
  post-hoc, silently-dropped record, but it is not a guarantee that every
  exercise is durably recorded before it happens. The version that *is* a
  guarantee is `gate` (audit as a precondition of exercise), at the cost of
  the observer sitting in the synchronous path. Pick per grant, not
  globally.
- Observation is only as complete as the caps that are observed. Authority
  handed out raw (the brand-0 platform caps — `spawn`, `schedule`, the
  saver, bootstrap) does not cross an observing caretaker and so is not
  seen, exactly as it is not audited today.
