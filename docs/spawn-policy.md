# Spawn policy: the owner's catalog, derived live

**Status:** implemented. `spawn.v1` caps carry a *scope* instead of a
static allowlist, the derived (`spawn:*`) scope is evaluated live
against the owning user's launch authority, the platform enforces
depth/subtree/rate limits on every spawn, and a per-grain **spawn
ledger** records every attempt and takes per-package blocks. Unit
tests pin each mechanism (`crates/platformd/src/rpc/spawner.rs`,
bottom). The schema comments in `schemas/spawn.capnp` are the API
reference; this note records the design and the reasoning.

## The rule

> **An agent may spawn whatever its owning user may launch** — apps
> the platform published, apps somebody shared with them, apps they
> installed themselves — **evaluated live, bounded by platform
> resource limits, recorded in an owner-visible ledger.**

This replaces the previous posture, where `spawn.v1` was sibling-only
with "wider scopes minted out-of-band (admin / UI)" — a widening path
that never existed. Agents needed a legitimate way to spawn across the
catalog; the answer was already in the schema: `may_launch_package`
(the launch policy from migration 0028: `published` ⇒ any real user,
`restricted` ⇒ launch-grant holders, admins always) is exactly
"public, or shared with me, or mine." Spawn's gate now asks it.

## Scope: two vocabularies, one rights_json

A Spawn cap's grant row carries its scope in the same `spawn:` rights
vocabulary as before (`SpawnScope::from_rights_json`):

- **`spawn:<package_id>` — explicit.** This package, statically, no
  further checks. The entry *is* the grant. An entry may name either
  identity: the install-minted package ROW id (a uuid) or the
  manifest-stable APP id (`id:` in the yaml) — a manifest-declared
  entry like `spawn:llm-enforcer` uses the app id, since row ids are
  per-install and unknowable statically. `spawn()`'s `packageId`
  parameter resolves both forms the same way. The manifest default is
  one explicit entry, the grain's own package (self-spawn only,
  exactly the old behavior — existing packages are unchanged).
- **`spawn:*` — derived.** Whatever the grain's **owning user** may
  currently launch. Nothing is enumerated, nothing stored: `spawn()`
  resolves the owner and asks the launch policy per call.

Derive-don't-store is the point, and it is the same design move as
the shelf ("the shelf is not a thing, it is a view") and derived
shell access. Consequences that fall out with no bookkeeping:

- Share an app with the user → their agent can spawn it on the next
  call. Restrict a package → every agent's ability dies at the same
  moment. Nothing to sync, nothing to revoke by hand.
- Suspend the user → ownership caps sever with their root → owner
  resolution fails → the star grants **nothing**. Fail-closed.
- An orphan subtree (no live owning user) can spawn only its explicit
  entries. Fail-closed again.

**Who is "the owner"?** Spawned grains are grain-held, so the spawner
usually has no user owner of its own. `resolve_subtree_owner` walks
`app_instances.parent_id` upward to the nearest instance a user holds
a live ownership cap on — the same walk (and the same authorization
stance: platform-written parent links, tombstones don't conduct,
severed caps checked through the broker's in-memory chain) as derived
shell access in owners.rs.

**Opting in** is a manifest declaration, visible at install time like
any other declared authority:

```yaml
requires:
  spawner:
    interface: spawn.v1
    rights: ["spawn:*"]     # omit rights for the sibling-only default
```

The agent package's chat grain declares exactly this.

## Delegation only narrows: the spawnMask

A spawned child's own spawn caps are minted as

```
child's manifest-declared scope ∩ parent's scope ∩ parent's spawnMask
```

- The **manifest declaration** is the child's request (clamped, not
  refused — the child's vocabulary is not the parent's fault).
- The **parent's scope** rides along automatically: a sibling-only
  parent can never mint a star child, at any recursion depth.
- The **`spawnMask` spawn() parameter** is the parent's deliberate
  attenuation: package ids, `"*"` (the parent's whole scope), or the
  literal `"none"` for no spawn authority at all. Empty = inherit. A
  mask entry outside the parent's own scope is **refused, not
  clamped** — you can't delegate what you don't hold, and the caller
  should learn (the SpawnGrant rights posture, applied to spawn
  authority itself).

Because the star is *derived*, delegating it is not delegating an
enumerated set: a child holding `spawn:*` still resolves the same
subtree owner and the same live policy. Attenuation composes with
liveness instead of fighting it.

## Platform limits: what makes a permissive scope safe

A spawn cap must never be a fork-bomb license, whatever its package
scope says. `enforce_spawn_limits` runs in the platform, before any
instance row exists, on **every** spawn:

| Limit | Default | Knob |
| --- | --- | --- |
| Ancestor-chain depth of the new child | 8 | `DARUDE_SPAWN_MAX_DEPTH` |
| Live instances in the spawner's whole tree | 64 | `DARUDE_SPAWN_MAX_SUBTREE` |
| Children created per spawner per minute | 10 | `DARUDE_SPAWN_RATE_PER_MIN` |

The rate window counts every created row, including since-deleted
ones, so create/delete spinning doesn't evade it. These supersede the
advisory, app-side `DARUDE_SUBAGENT_MAX_DEPTH` counter in basic-chat
(which remains, for its friendlier in-band tool error, but is no
longer the enforcement).

## The spawn ledger: egress-ledger discipline for spawning

`spawn(pkg)` is authority acquisition: the child arrives with
everything its manifest self-provides (spawn `web-fetch` and you have
acquired `egress: true`, even if nobody ever offered you a fetch
tool). That is by design — the package's authority is the package's,
and the egress proxy still audits and gates it — but it is exactly why
the owner needs *visibility* and a *veto*, the same two things the
egress ledger provides for hosts:

- **Record.** Every spawn attempt upserts a `(spawning grain,
  package)` row — performed and refused alike, with counts and
  timestamps (`spawn_ledger`, migration 0039). The owner sees what a
  grain *tried*, not just what it did.
- **Block.** Any row can be flipped to blocked — pre-emptively too —
  and `spawn()` consults blocks live, on the spawner **and every
  ancestor**: a block placed on the agent covers its whole subagent
  subtree, because the subtree is the unit an owner reasons about.
- **Surface.** `GET /api/spawn` (rows on trees the caller owns;
  admins see all), `POST /api/spawn/block`, `POST /api/spawn/unblock`.
  Managership is subtree-derived (`require_subtree_manager`), since
  the spawning grains are usually grain-held.

## Discovery: `spawn.list()`

How does an agent know what it can spawn? `spawn.v1` gained `list()`:
explicit entries verbatim, plus — for a star cap — every visible
(non-hidden) package the owner may currently launch, with each
grain's `api` so the model can pick `interface`/`grainId` without
out-of-band knowledge. It is the same projection the owner's shelf
shows *them* (visible ∧ launch policy), so agent and human read one
catalog; ledger-blocked packages are filtered out, so the list is
honest about what a spawn would allow.

## What deliberately did NOT change

- **Ownership shape.** Spawned children remain **grain-owned**:
  chained under the spawner's caps, transitively severable, surfaced
  to humans by derived access. The owner-derived rule answers *what*
  may be spawned, never *how the child hangs*. The shelf/factory door
  (user-owned, full-authority launch) remains the human's door — and
  agents no longer have a reason to want `home:`.
- **Fail-closed everywhere.** Empty scope spawns nothing; malformed
  rights parse to deny-all; no owner means no star; grant validation
  still aborts before the process exists.
- **Audit.** Child calls still audit under the child's own rows;
  ledger blocks/unblocks are audited like egress blocks.

## Hazards, written down

- **Self-uploaded code.** Today package upload is admin-only, so
  "apps I installed myself" adds nothing an admin didn't vet. The
  moment non-admin upload exists, an agent that can spawn anything
  its owner uploaded can effectively run code it authored (write
  package via a tool, spawn it). Rule to adopt then: self-uploaded /
  unsigned packages default to `restricted` (or a prompt-mode spawn
  ledger) rather than `published`.
- **Sever ≠ process teardown.** Severing a subtree kills its caps,
  not its processes; hibernation collects idle ones eventually.
  Fan-out makes this worth closing properly (below).

## Deferred

- **Prompt mode.** The egress ledger's second posture — hold each
  first (grain, package) for per-package owner consent instead of
  record-and-allow. The table shape supports it; the queue/consent
  card plumbing (egress's `pending_at` + modes) is not wired for
  spawns yet.
- **Shell UI.** The ledger is API-only (`/api/spawn`); a card on the
  egress page's pattern is the natural home.
- **Reaping finished children.** One-shot subagents persist for
  audit, forever. An archival state (kill process, drop state dir,
  keep transcript) and/or a parent-driven "tidy" is the missing
  lifecycle piece.
- **Subtree teardown on sever.** Cutting a subtree's caps should be
  able to stop its processes too.
- **Promotion.** "Agent scaffolds it, user keeps it": re-parenting a
  grain-held child's ownership to the user's root, as an explicit,
  consented operation — the factory door's semantics as a promotion
  instead of a default.
