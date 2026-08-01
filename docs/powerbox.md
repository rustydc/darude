# Powerbox — asking for a capability

The membrane has always been able to *deliver* a capability a user
initiates: the powerbox offer (`accept-cap.capnp`) is how the user, in
a grain's UI, picks another grain to introduce. The missing half was
the grain *asking* for one it was never wired with. That's the powerbox
consent flow — the Sandstorm-defining interaction.

## The shape

```
  grain                     platform                    owner (shell)
   │  request("llm.chat.v1",   │                            │
   │    reason, label) ───────►│  record pending row        │
   │◄───────── requestId       │  poke SSE  ───────────────►│  consent card
   │                           │                            │  picks a source,
   │                           │◄──── approve {source} ─────┤  approves
   │                           │  offer_cap (the SAME        │
   │  accept(opaqueCap) ◄──────┤   machinery as a manual     │
   │                           │   offer)                    │
```

Three properties make it safe:

- **The grain names an interface, never a source.** It says "I want an
  `llm.chat.v1`"; it never sees or chooses which grain satisfies it.
  What it receives is always a broker-minted caretaker — audited,
  severable, attenuated to whatever the approver picked.
- **A human decides, asynchronously.** `request()` records a pending
  row and returns immediately; it never blocks on consent. The owner
  resolves it whenever they get to the shell (the request is
  SSE-pushed, badged on the powerbox tab).
- **Approval is just an offer.** It runs the exact `offer_cap` path a
  user-driven powerbox offer runs: a broker grant chained under the
  approver's *own* access to the source (revoke their access and the
  introduction severs transitively), caretaker-wrapped, delivered to
  the grain's `accept_cap.v1` channel — or bound into a named `many:`
  requires slot — and replayed on every grain restart. The
  `powerbox_requests` table is a queue and a consent audit trail, never
  a source of authority.

## Pieces

| Piece | Where |
| --- | --- |
| `powerbox_request.v1` schema (the grain-side `request()` door) | `schemas/powerbox-request.capnp` |
| Platform-served impl (records + pokes; grants nothing) | `crates/platformd/src/rpc/powerbox.rs` |
| Queue core (create/list/resolve; Send, Db-only) | `crates/platformd/src/powerbox.rs` |
| Launch-time grant (self-referenced, severable alone) | `install::grant_powerbox_caps` |
| Resolver branch (serves the cap at handshake) | `supervisor/resolvers.rs` (`powerbox_request.v1`) |
| Consent API (list / approve / deny) | `http.rs` (`/api/powerbox/requests…`) |
| Shell: consent cards + nav badge | `shell/app/dashboard.js` (`ConsentRequests`), `main.js` (`Nav`) |
| Launch-time slot picker (the pre-launch face) | `shell/app/main.js` (`LaunchDialog`) |
| Requester+receiver test grain | `crates/apps/cap-echo` (`requestCap` / `receivedCount`) |
| End-to-end proof | `scripts/e2e-powerbox-rs.sh` |

## Two faces of the same idea

A capability an app needs can be supplied at two moments:

- **Before launch** — the shell's `LaunchDialog` detects a package's
  unbound singular requires (interface-typed, not `many:`, no sibling
  `from:` wiring, not platform-synthesized) and makes the launcher pick
  a grain for each slot. The cap is wired before the process boots.
  This is what finally makes basic-chat launchable from the UI (its
  `llm` slot was unbound).
- **At runtime** — a running grain calls `powerbox_request.request()`
  and the owner approves later. The cap arrives on the accept channel
  (or a `many:` slot) mid-life.

Both end in the same broker grant + caretaker delivery; they differ
only in *when* the human is in the loop.

## Guardrails

- **Only the owner decides.** `list_pending` scopes to instances the
  user owns (via the `instance_owners` view — live owner caps, so a
  suspended owner's queue goes dark with their root). Admins see all.
- **The source must genuinely provide the interface**, and the approver
  must hold access to it — checked at approval for a clean refusal, and
  again by `offer_cap`.
- **Platform-synthesized interfaces can't be requested** (`spawn.v1`,
  `shelf.v1`, `factory.v1`, `powerbox_request.v1`, …): they're
  platform-granted at launch, and handing one over would be an
  authority-class jump.
- **Idempotent while pending.** Re-requesting an identical
  (interface, label, slot) returns the existing id — a grain that
  retries on restart doesn't spam its owner.
- **Deny grants nothing, severs nothing.** The grain may ask again; a
  fresh row.
- **The ability to ask is itself severable.** The `powerbox_request.v1`
  grant is a normal cap row — sever it and the grain can't even file a
  request.

## Deferred

- **Persisted denials / rate limiting.** A grain denied once can
  re-ask; there's no backoff or "don't ask again" yet.
- **Request expiry.** Pending rows live until resolved; no TTL.
- **Agent-initiated approval.** An owning agent (service account) can't
  yet auto-approve its bound grains' requests under a policy — today a
  human resolves every request.
