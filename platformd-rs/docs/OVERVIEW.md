# Darude — System Overview

Darude is a capability-oriented application runtime. It hosts mutually
distrusting applications ("grains"), gives each one only the authority it
was explicitly granted, mediates every cross-application interaction
through a revocable, auditable membrane, and confines each grain inside an
OS sandbox. The shape is deliberately Sandstorm-like: applications are
small, per-user, sleep when idle, and reach each other only by holding
capabilities — live object references that *are* the permission to use
them. There is no ambient authority and no global namespace an app can
reach into; if a grain holds a reference, it can act, and if it doesn't,
it cannot.

This document is the high-level map. It describes what the major
components are, who owns what, and how things come and go over time. The
detailed design rationale lives in [`../../docs/plan.md`](../../docs/plan.md)
and [`../../docs/agent-call-flow.md`](../../docs/agent-call-flow.md); this
is the orientation you read first.

## The authority model in one breath

Everything in the system is either a **principal** (a user, or a grain
acting on a user's behalf), an **object** (a grain instance, or a
sub-object inside one), or a **capability** connecting the two. A
capability is granted, can be delegated to form a child capability, and
can be severed — and severing transitively kills every descendant. The
broker is the durable record of all of this; the caretaker is the live
wrapper that enforces it on each call. Hold the reference and you hold the
authority; lose it, or have it severed, and the next call fails. That
single idea is the spine the rest of the system hangs from.

## The control plane: platformd

`platformd` is the trusted core — the one component that is not sandboxed
and not distrusted, because it *is* the thing enforcing distrust on
everyone else. It is a single process built around a `tokio` current-thread
`LocalSet`, because the capnp-rpc machinery it runs is `!Send`; the HTTP
server, every grain session, and all the RPC bookkeeping share that one
executor. Within it live several cooperating responsibilities.

The **supervisor** owns grain process lifecycle. It spawns each grain as a
`bubblewrap` subprocess, tracks its state through a small machine
(`Stopped → Starting → Ready → Stopping`), and wakes grains on demand: when
a call needs to reach a grain that isn't running, `ensure_running` starts
it (or waits for an in-flight start) before the call proceeds. It also runs
the **hibernation sweep**, a background loop that SIGTERMs grains that have
been idle past their manifest's `idle_secs`, escalating to SIGKILL if a
grain ignores the term within a grace window. Idleness is measured by
last-seen call time and an in-flight-call count, so a grain in the middle
of a long call is never reaped out from under it. A sibling **schedule
sweep** loop fires time-based triggers as they come due (see "Triggers,"
below).

The **broker** (`crates/broker`) is the durable authority ledger, backed by
SQLite with ordered migrations. It mints capability rows, records the
`parent_id` delegation chain, severs caps (and answers "is this cap or any
ancestor severed?" by walking that chain), writes the audit log, and stores
**SturdyRefs** — opaque tokens that name a saveable capability so it can be
reconstructed later. The broker is pure bookkeeping; it holds no live
object references and makes no RPC calls. It is also the only component
that is `Send + Sync` and outlives everything else's in-memory state, which
is why it is the system's source of truth across restarts.

The **caretaker** layer (`crates/platformd/src/rpc`) is the live half of
the membrane. Every capability a grain holds against another grain is, in
fact, a `GenericCaretaker` wrapping a `LazyProvider`. The caretaker
intercepts each call to check severance, write an audit row, and forward to
the upstream; it also intercepts the membrane-implemented `cap.v1` methods
— `Cap.save()` mints a SturdyRef, `Cap.attenuate()` mints a narrowed,
tagged child capability — so those work uniformly on any wrapped interface
without per-interface code. The `LazyProvider` underneath holds only identity
(provider grain id, interface name, optional sub-object blob) plus a
session binding, never a baked-in connection; on every call it re-resolves
through the session pool, which transparently wakes the provider if it has
hibernated. This is what lets caps survive grain restarts: the live
reference is reconstructed on use from durable identity, not kept alive in
memory.

The **HTTP server** is the user-facing edge: it owns all authentication
(grains never see passwords or login pages), serves the shell UI
(instances, the capability list with a sever button, the audit log), and
reverse-proxies `/app/<id>/*` to the target grain's HTTP socket, injecting
per-request identity as stripped-and-reinjected `X-Darude-*` headers. A
share is just a capability grant over a route; revoke it in the shell and
the next request fails through the same broker machinery as any app-to-app
cap.

## Grains: the applications

A grain is one application instance — per-user, sandboxed, and ordinarily
asleep. Grains are described by a manifest that declares the grain's capnp
surface (`api:` and friends — the served interfaces themselves are claimed
at registration via `GrainCtl.announce`), the platform-synthesized caps it
`requires` (self, spawner, …), its runtime (always `image` — one OCI
image), its HTTP routes, and its hibernation policy. Slots — the typed
purposes other grains' caps are offered into, singular or `many:`, grown
at runtime by powerbox offers routed into them — are declared by the
grain's own code at registration, not in the manifest.
Grains are mutually distrusting and isolated: the OCI bundle
(`crates/sandbox`) gives each one its own mount, pid and user namespaces —
run by `runsc` (gVisor, the default) or `crun` (host kernel, by admin
grant) — and `egress: false` means an empty network namespace, so a
no-egress grain physically cannot reach the network: isolation by
construction, not by policy check.

Every grain speaks exactly one bootstrap protocol to platformd: the ABI v2
**dial-in registration** (`docs/grain-abi-v2.md`). The supervisor binds a
per-grain `platform.sock` into the grain's run dir before spawning it;
when — and only when — its initialization is done, the grain dials that
socket and calls `Bootstrap.registerGrain`. **The register call arriving
is readiness** — no socket polling, no ready-file. The response carries
the grain's `GrainCtl` (for announcing served interfaces and declaring
slots) plus a snapshot of its current slot wiring; later wiring changes
arrive as `slotBound`/`slotRevoked` diffs on the same connection, and a
re-registration after hibernation carries a fresh snapshot. Sessions are
objects, not connections: platformd calls `initSession` once per
`(principal, rights)` tuple over the registered connection and pulls
interfaces from the returned session with `Session.get`. Per-session
state (cursors, identity) lives on the per-session server objects the
grain builds in `initSession` — two users of the same grain get two
independent object trees, with no shared state to race. A grain's
authority is exactly the union of what it can serve and the caps it was
handed; it has no other reach.

## The wire: schemas and dynamic introspection

All inter-component protocol is Cap'n Proto. `crates/wire` compiles every
`schemas/*.capnp` file at build time into typed Rust modules, and *also*
emits each schema's serialized `CodeGeneratorRequest` bytes as a constant.
That second artifact is what makes the system's most distinctive trick
possible. When a cap must cross a boundary to a consumer that doesn't know
its interface at compile time — most importantly an LLM agent that needs a
tool-use schema — it travels as an **OpaqueCap**: the live capability plus
its interface id plus (on first send per connection) the schema bytes. The
receiver parses those bytes with a runtime `SchemaLoader` and can then
enumerate the interface's methods, marshal arguments into the right struct,
dispatch the call, and read results back — all without any compile-time
binding. `crates/runtime`'s `introspect` module is the engine for this; its
neutral `Value` tree (a JSON-like type that can also carry live caps) is the
bridge that lowers a capnp interface to LLM-facing JSON and back, with no
central schema registry — the bytes always arrive inline and are cached
per connection.

## Persistence and the lifecycle of a reference

Because grains sleep and restart constantly, a capability cannot be "a live
connection you keep." The durable form is a **SturdyRef**: a random token
the broker stores against `(provider grain, interface, optional sub-object
blob, owning subject, parent capability)`. A grain mints one by calling
`save()` on a caretaker-wrapped cap; later, restoring the token walks the
parent chain for severance, opens (waking, if needed) the owning grain, and
— for a sub-object ref — calls the grain's `restorable.v1` to reconstitute
the specific cap from the opaque blob the grain itself defined. The result
is wrapped in a fresh caretaker before it reaches the requester, so audit
and sever apply uniformly. The blob is the key idea that keeps storage out
of the subscriber: the grain hands the platform self-describing bytes and
implements one `restore(blob)` reconstructor, rather than maintaining a
table of live references.

The same machinery keeps cross-grain relationships alive across sleep
without anyone holding a connection open. When a receiver grain reaches
`Ready`, the supervisor **replays** the powerbox-offered capability grants
recorded for it — re-minting fresh caretakers from the durable broker rows
and re-delivering them — so an in-memory cap stash lost to a restart is
repopulated from the source of truth rather than requiring the user to
re-share anything.

## Triggers: notification and scheduling

The newest subsystem generalizes "tell something that an event happened" to
a small, capability-safe primitive. A **`trigger.v1.Trigger`** is a
fire-and-forget cap taking an open-ended, JSON-like `TriggerValue` payload
(which may itself carry caps). A grain that wants to be triggered later
hands out its `Trigger` not as a live cap but as a **saved-Trigger token**
(via `saver.v1`), so the thing crossing the wire is opaque bytes, not a
reference the membrane would have to chase. Firing a token means restoring
it — privileged, sever-checked, owner-check-skipped because the platform is
acting on the holder's behalf — into a live caretaker-wrapped `Trigger` and
calling it; the target grain wakes for the duration.

That single fire path has two drivers, split by who owns the firing
condition. **Time** belongs to the platform, because only platformd has a
clock that runs while every grain sleeps: `schedule.v1` records a row in the
broker's one trigger table (`at` / `after` / `every`), and the schedule
sweep restores-and-fires due rows, re-arming repeats and pruning dead or
severed ones. **Events** belong to the source grain, because only it knows
when its own object changed: it holds its subscribers' tokens on its own
state and calls `deliver.v1` to fire them. The platform stays out of event
subscriptions entirely — it stores only the clock table and never learns
what a token targets or why it fired. Revocation is free in both cases:
every token and scheduled row is anchored to a parent grant, so severing
the original share stops the firing and prunes the row.

## How a request actually flows

Putting the pieces in motion: a user hits `/app/<chat>/` through the HTTP
edge, which authenticates and proxies into the chat grain (waking it if
asleep). The chat grain, to answer, calls the `llm.chat.v1` cap it was
handed in its `requires` — a caretaker that audits the call and lazily
resolves through the session pool to the enforcer grain, which in turn holds
its own caretaker to the provider grain, which alone holds the OpenAI key
and egress. Each hop is a broker-minted caretaker in the membrane; each logs
its own invocation; any one of them can be severed from the shell to break
the chain at that point. No grain in the chain sees the user's credentials,
the key it isn't supposed to have, or any authority beyond the specific caps
it was granted — which is the whole point.
