# Audit → Observation: observation is a capability

**Status: design proposal, not yet implemented.** This supersedes the
current audit path (the coalesced `audit_events` table + the per-call
`BrokerEvent::Audit`). It records where that path falls short, why the
shortfall is structural rather than a missing feature, and the model we
mean to replace it with. Nothing here ships yet; the last section stages
the migration.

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

## The primitive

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

## Delivery: ride the durable-trigger path

`fire` should not be a naive synchronous RPC per call — that would put the
observer grain in the hot path and re-introduce the per-call cost the
current buffer exists to avoid. It should ride the delivery machinery
`trigger.v1` already has:

- **Coalesced and batched.** `Trigger.trigger` already takes a *list* of
  payloads and coalesces a sink's pending pokes across watches into one
  re-entry (`schemas/trigger-v1.capnp`; `persistent.capnp`'s "wake +
  deliver on every (coalesced) fire"). Coalescing moves out of the audit
  table and into the delivery layer, where it belongs — and the platform
  sheds `audit_events`, the memory buffer, the flush timer, and the
  retention sweep entirely.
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

There is no `is_admin` gate anywhere. An admin who wants to observe holds
root caps and can attach observers from the root; that is authority, not a
role. Node-wide forensics — "what did the *whole* node do" — is a distinct,
later feature (observe-everything from the root), not the default, and its
absence is correct: it is authority the default admin does not hold.

## What this absorbs

- **The enforcer** becomes "an observer with a `gate`" — `precheck` is the
  pre-call gate, `record_and_cap` is the post-call response gate. It stops
  being a bespoke grain that speaks both sides of `llm.chat.v1` and becomes
  a small policy consumer of the primitive. The codebase shrinks.
- **Notification** is an observer that pings ("your agent just wrote HA
  config").
- **Activity history / agent memory** is an observer that records
  (content-captured) exercises into the owner's state.
- **Metering** is an observer that counts.

One primitive; the rest is userland.

## What we give up

The unconditional global log. Only *observed* caps fire, so "what did the
whole node do" is no longer answerable by default. That is the correct
loss — it is exactly the authority-the-admin-does-not-hold from problem (4)
— but it should be stated, not discovered. A hosted multi-tenant future
that genuinely needs node-wide forensics can add observe-from-root as its
own feature with its own justification; it is not the personal-platform
default.

## Migration

1. **Keep the cheap in-process `BrokerEvent::Audit`.** It is the platform's
   internal tap and costs nothing; nothing here removes it.
2. **Ship `fire`.** Add an optional observer to `GrantParams`; have the
   observing caretaker deliver an inert `Exercise` via the existing
   `trigger.v1` batch/coalesce path. Two-phase (started/ended) so in-flight
   and crashed calls are visible. Prove it with an audit-log observer and a
   notification observer.
3. **Retire `audit_events`.** Once a log-grain observer exists, demote the
   coalesced table to a dev-only debug view (or delete it) and drop the
   `is_admin` audit tab. Note the one real dependency to unwind: the tags
   e2e queries `audit_events` directly (`crates/platformd-http/src/http.rs`),
   and the shell has an audit tab — this is a small teardown, not a delete.
4. **Add content capture.** Opt-in on the grant, attenuable downward, caps
   always rendered as placeholders.
5. **Add `gate`, migrate the enforcer.** Only once `fire` is proven, since
   `gate` is the piece that puts an observer grain in the synchronous call
   path.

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
