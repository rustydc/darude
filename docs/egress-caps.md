# Egress as a capability

> **Status: implemented.** Egress authority is now a capability. This doc
> is both the rationale and the record; where the original plan turned
> out to be wrong, the correction is called out inline rather than
> rewritten away (see [Sequencing](#sequencing), steps 4 and 5).
>
> It supersedes the authority model in
> [`private-egress.md`](private-egress.md) and
> [`egress-providers.md`](egress-providers.md), both now marked as
> retired mechanisms. [`egress-ledger.md`](egress-ledger.md) (modes,
> the TOFU domain ledger) and [`tailnet-egress.md`](tailnet-egress.md)
> (the tailnet grain itself) still describe live behavior.
>
> **Not verified end to end.** The unit suite covers the authority model
> thoroughly, but the e2e scripts that exercise a live proxy need
> `runsc`/`skopeo` and were not run for this work.

Paths below are relative to `platformd-rs/crates/`.

## The diagnosis

Every authority in Darude is a capability — owning a grain, a share, a
powerbox introduction, an agent's delegated repo access. All of them are
rows in the same `capabilities` table, chained by `parent_id`, severed
transitively, audited per call. [`cap-lifecycle.md`](cap-lifecycle.md)
walks one through its whole life.

**Egress is the exception.** A grain's egress is a Unix socket bound into
its sandbox, served by a forward proxy whose policy — the manifest
allowlist — is baked in at launch. Holding the socket *is* holding the
authority (that part is right, and physically enforced), but the policy
attached to it lives outside the capability lattice. It cannot be
attenuated, cannot be delegated, cannot be severed, and does not appear
in the capabilities tab.

Every known wart follows from that one gap:

- **Routing drops the allowlist.** An owner routing a grain's egress
  through a provider gets `spawn_egress_route_splice` — a raw
  `copy_bidirectional` to the provider's socket, dialed by filesystem
  path, outside the broker. The consumer's allowlist, ledger, and audit
  rows all vanish because the connection never crosses the membrane.
- **`egress-filter` exists at all.** Its entire value is a *runtime-
  editable, severable allowlist*. To deliver that it stands up a whole
  grain with its own egress, receives the consumer's bytes, filters
  them, and forwards them out through a second copy of the same platform
  proxy it was duplicating. It is a workaround for having no way to plug
  owner policy into egress.
- **Admin `private_egress` grants.** A separate, admin-only,
  IP-literal-shaped authorization mechanism, invented because the
  allowlist could not express "reach this one LAN host" safely.

Make egress a capability and all three dissolve.

`docs/plan.md` reserved exactly this. Its authority model is
`authority := { secret, egress: false | true, caps: [...] }` — with
"later: an allowlist of hosts" — over a set-inclusion lattice where "the
only honest cross-component statements are subset statements." The
allowlist *is* the attenuation axis. This completes the original design
rather than adding to it.

## The capability

An egress capability is a pair:

```text
egress cap := {
  scope : any | [host patterns]   # what the holder may ASK for
  reach : platform | transport(G) # which network it bottoms out on
}
```

The two axes are orthogonal, and conflating them was the original
mistake.

- **Scope** is an authority statement: which hosts this holder is
  permitted to name. Pure strings — names, wildcards, IP literals. It is
  the attenuation axis, and it is checked as pure set logic.
- **Reach** is a physical fact: which network the bytes actually leave
  on. `platform` is the platform's own dial, which is SSRF/LAN-floored.
  `transport(G)` is a grain-provided netstack (a tailnet, a VPN) that
  reaches whatever *it* can reach.

Scope never needs to know about private ranges, metadata endpoints, or
any other floor concern. See [The floor is physics](#the-floor-is-physics).

**One exception, and it is a deliberate one.** `reach: lan` unlocks the
private ranges only for an IP **literal** the scope names explicitly —
never for a name, even on the same capability. A public name resolving to
a private address is the DNS-rebinding attack; a literal is its own
address, so nothing is resolved on the grain's behalf and there is no
window. The retired `private_egress` design got this right by only ever
granting literals, and moving the decision from the target to the reach
must not lose it.

## Roots

Roots are per **(user, reach)**. There is no single global egress root,
because the authority for "the public internet" and the authority for
"my tailnet" come from different places.

| Root | Parent | Scope | Minted |
| --- | --- | --- | --- |
| `egress-root(user)` | the user's root cap | `any` (public, floored) | at signup, beside `insert_root_cap` |
| `egress-root(user, G)` | **the user's owner cap on grain G** | `any` (on G's network) | lazily, on first delegation of G's reach |

The platform root is minted at signup, exactly like the user root
itself — one row, same moment, same pattern. Suspending a user severs
their user root, which cascades to their egress root, which cascades to
every egress cap they ever minted or shared. That falls out of the
existing machinery.

A transport's root chains under **grain ownership**, because that is
where the authority actually comes from: holding the tailnet grain *is*
holding the tailnet. Sever your ownership of `G` and every cap you
handed out over `G`'s network dies with it, without touching your public
egress.

**Cross-reach attenuation is not a thing.** A platform-reach cap cannot
be narrowed into a transport-reach cap; they are separate trees over
separate networks. `reach` is fixed at the root and inherited unchanged
by every descendant.

### Why a distinct egress root, rather than implying it from the user root

Because the subset check needs a parent scope to check against. If a
user's first egress cap chained directly under the user root, its parent
would have no scope — a user root is a principal anchor, not an egress
object — so the invariant would acquire a base case ("caps parented to a
user root may have any scope, unchecked"). That asymmetry leaks into the
code as an `Option<Scope>` and a branch on every mint.

With an egress root, **every** egress cap has an egress-cap parent and
the invariant is total.

It also buys two operations that are otherwise unreachable:

- **Kill switch.** One sever turns off all of a user's egress. Without
  it, the only single-sever option is the user root, which also destroys
  grain ownership and everything else.
- **Account-wide narrow.** Narrowing the root narrows every derived cap
  at once (see the intersection rule below) — "my whole account is
  restricted to these domains" is one edit.

## Attenuation

A child's scope must be a **subset** of its parent's, checked at mint.
This is the same shape as `delegate_held` (`broker/src/lib.rs`), which
already mints an attenuated child chained under the holder's anchor; the
difference is that the attenuation axis is a host set rather than a
rights list.

Subset is pure set logic over host patterns:

- `any` contains everything.
- `*.example.com` contains `api.example.com`.
- A literal contains only itself.

Nothing about private-ness enters this check. A child scoped to
`192.168.1.50` under an `any` parent is subset-legal; whether it
*resolves* is decided at reach, not at mint.

**Effective scope is the intersection down the live chain**, computed
per connection. Narrowing a parent immediately narrows everything
derived from it, and severing any ancestor kills the leaf. This is a
deliberate departure from textbook ocap (where a delegated cap is
independent once granted), and it is consistent with what the platform
already does everywhere else: `check_app_access` is re-checked on every
grain request, caretakers check a severed flag on every call. Authority
here only ever shrinks.

**Widening is not attenuation.** An owner adding a host their grain's
manifest never declared cannot be a child cap — it mints a *new* root
grant. That is a legitimate operation (the app declared
`api.example.com`, you also want your mirror), but it is structurally
distinct, separately audited, and should read that way in the UI.

## Sharing, severing, auditing

All inherited, no new mechanism:

- **Share** an egress cap to a user, a grain, or an agent through the
  same powerbox/share flow as any other cap, chained under the sharer's
  own hold.
- **Sever** any hop and the subtree below it dies on the next
  connection — the same transitive cascade as everything else in the
  `capabilities` table.
- **Audit** rides the caretaker chain. A multi-hop delegation
  (A holds a cap rooted at transport B) is a delegation chain in the
  broker, so each hop already checks severed-ness and writes its own
  row. "The platform checks and logs each hop" is not a feature to
  build; it is what a caretaker chain does.

The egress caps appear in the shell's capabilities tab, in the app
forest, with sever buttons, like everything else.

## Enforcement

The physical layer does not change. A grain gets one `egress.sock` bound
into an otherwise-empty network namespace; take the socket away and it
cannot reach the network at all. The grain's ABI is unchanged — it makes
an ordinary HTTP `CONNECT`.

What changes is how the host end decides. Per connection:

1. Collect the grain's **held egress caps** (live rows, unsevered).
2. **Admit**: the destination must be covered by the effective scope of
   the grain's capability — intersection down its chain. Ledger blocks
   and prompt-mode consent apply here, as today.
3. **Audit** under the grain's own subject, before any dial.
4. **Reach** on the capability's network: the platform's floored dial
   (`platform`), the same dial with private ranges unlocked for
   explicitly-scoped IP literals (`lan`), or a splice to
   `transport(G)`.

**A grain holds exactly one egress capability.** Minting replaces rather
than adds (`replace_egress_cap`), which is what keeps "which network do
these bytes leave on" a question with one answer. Several capabilities
would mean a grain could hold, say, a tailnet capability and an any-host
platform one, and which network a given request took would depend on
which capability was consulted first — all of them authorized, so not an
escalation, but not a decision either. The old routing model agreed:
`egress_routes` carried a UNIQUE index on the consumer, so one network
per grain was always the shape.

So routing a grain to a transport MOVES it there rather than adding a
network, and an egress capability is not something that accumulates in a
grain by delegation — it is a property its owner sets.

This is the `admit` / `reach` seam — worth factoring first as a pure
refactor (see [Sequencing](#sequencing)), since it is the shape the rest
hangs on.

## The floor is physics

The SSRF/LAN filter — loopback, link-local and the 169.254.169.254
metadata endpoint, RFC1918, CGNAT, ULA, multicast — is **not an
authority statement and is not part of any scope.** It is a property of
one network: the platform's own dial refuses those destinations, always,
for everyone, with no override. It is invisible to the authority model
in the same way that a tailnet netstack's inability to reach the
platform's containers is invisible.

This is what lets scopes stay pure. There is no private-literal rule, no
admin escape hatch, no interaction between attenuation and addressing. A
cap scoped to a LAN address is a perfectly legal cap; on platform reach
it simply fails, and on a transport that reaches that address it works.

**It still needs a voice** — done. A scope that silently does nothing is
a footgun, so `Deny::BlockedAddress` (which already writes an audited,
ledger-counted refusal the egress tab renders) now names the fix:

```text
target is a private or reserved address, unreachable on this
capability's network — hold a capability with LAN reach, or one
rooted at a transport that reaches it
```

An existing row, an existing tab, one better string.

**One correction.** The floor is a property of the DIAL, and the platform
can perform two kinds: `reach: platform` refuses private ranges,
`reach: lan` permits them. Both refuse the hard block (loopback,
169.254.169.254, multicast) always. So the floor is still not an
authority statement and still absent from every scope — but "the
platform's dial" is not a single thing, and `reach: lan` is how the LAN
is authorized without a bespoke grant table. See the migration section.

## Transports: the only remaining provider

A transport grain is the one thing the platform genuinely cannot absorb,
because it carries an authority the platform does not have — your key,
your tailnet, your VPN.

```capnp
@0x<generate>;
# egress.transport.v1 — a network the platform egress engine dispatches
# to for the REACH step, when the platform itself has no route.
#
# The engine has already ADMITTED and AUDITED the connection against the
# holder's cap chain. The transport does NOT re-check policy: it is
# reachable only through the engine, so it trusts the engine's decision
# and simply dials on its own network. A tailnet name won't resolve on
# the platform — that is precisely why reach is delegated.

interface EgressTransportV1 {
  # Liveness + presentation for the egress tab. A failure fails the
  # holder's egress CLOSED — never a fallback to un-transported egress.
  ready @0 () -> (info :TransportInfo);
  struct TransportInfo {
    ok     @0 :Bool;
    kind   @1 :Text;   # "tailnet" | "vpn" | ... (presentation only)
    detail @2 :Text;   # e.g. the tailnet name, for the UI
  }

  # Open one outbound connection. Returns a freshly-bound, single-use
  # UDS in the transport grain's run dir; the engine connects to it and
  # splices, and both ends tear down on EOF. `error` is in-band
  # (unreachable/refused), never a capnp exception, so the engine can
  # turn it into a clean 502 for the grain.
  connect @1 (target :Target) -> (result :DialResult);
  struct Target { host @0 :Text; port @1 :UInt16; proto @2 :Proto; }
  enum Proto { tcp @0; udp @1; }
  struct DialResult {
    ok     @0 :Bool;
    error  @1 :Text;
    socket @2 :Text;   # on ok: absolute path of the per-dial UDS
  }
}
```

A per-dial UDS rather than a capnp `ByteStream` keeps tunnel throughput
off the RPC path; the socket lives in the platform-managed run dir, so
nothing is exposed. The data plane is membraned at the **decision**
layer — every `connect` is an audited, severable call — rather than
per byte, which is the honest boundary for a tunnel.

## What this deletes

Status as implemented — the plan called for more deletion than actually
happened, and the difference is recorded here rather than quietly
dropped.

| Thing | Status |
| --- | --- |
| `spawn_egress_route_splice` (raw path dial, outside the broker) | **deleted.** This was the membrane bypass; every connection now crosses it. |
| `Target::PrivateGranted` + the per-connection `private_allow` read | **deleted.** A LAN literal in a scope classifies like any other; the reach decides the floor. |
| Admin `private_egress` grants | **retired.** The table is no longer read; live rows migrate to LAN capabilities at each grain's next launch. |
| `/api/admin/egress/grant` + `/revoke` | **kept, re-backed.** Same URLs, same admin gate, now minting and severing capabilities. |
| `set_egress_route` / `clear_egress_route` | **kept, re-backed.** Routing mints a transport-reach capability; clearing severs it. |
| the `egress_routes` table | **dropped** (migration 0045). A live route row carried no authority to preserve — the transport capability is minted afresh — so there was nothing to migrate, only a stale mapping. |
| the `private_egress` table | **kept, unread by the proxy.** Unlike routes, its rows still carry authority: they are translated to LAN capabilities lazily at each grain's next launch, so dropping it would strand un-launched grains. |
| `egress-filter` grain | **deleted.** Its whole value was a runtime-editable, severable allowlist, which is exactly what an attenuated capability is. Edit a grain's scope in the egress tab instead. |
| `egress_provider: true` manifest marker | **kept, reframed.** No longer a routing concept: it marks a grain as a TRANSPORT (it carries a network the platform lacks) and gates which grains the shell offers to root one under. Renaming it would churn every shipped manifest. |
| `egress.transport.v1` capnp interface | **not built.** Transports still speak CONNECT-over-UDS on `egress-out.sock`; see step 4. |
| `Deny::BlockedAddress` reason string | **reworded** to name LAN reach and transports. |

`egress-tailscale` survives, thinner: it keeps the netstack and loses
any allowlist/ledger reasoning, becoming a pure transport.

## Migration: private egress → LAN transport

This is the one real behavior change, and it should be called by name.

Removing admin-granted LAN access means the platform's own dial floors
*everything* private, always, with no escape hatch. LAN destinations
stop being reachable through platform egress at all. Today's flow — an
admin authorizes one grain to reach one LAN IP
([`private-egress.md`](private-egress.md)) — has no successor in that
form.

The replacement is that **the LAN becomes just another transport.** A
LAN-reach transport grain (same shape as `egress-tailscale`, network =
the local segment) is stood up once; the owner then attenuates and
shares caps over it exactly as they would for a tailnet. "Reach my
house" and "reach my tailnet" become the same pattern, and the admin
stops minting IP literals entirely.

The affected consumer is **home-assistant**
(`apps/ha-bridge`), whose base URL is a LAN address in the common
self-hosted case. Its setup instructions change from "ask an admin for a
private-egress grant" to "hold a cap rooted at your LAN transport,
scoped to the HA box."

The trade, stated plainly: on a single-host box where platformd already
sits on the LAN, this swaps "admin ticks one IP" for "someone runs a LAN
transport grain." That is more setup for that one case, in exchange for
deleting a bespoke authorization mechanism and folding its job into the
capability model. Worth it, but it is a decision rather than a
refactor — and it wants its own migration note for existing installs
carrying `private_egress` rows.

## Storage

Almost all reuse. `GrantParams { subject_id, object_id, rights,
parent_id, ... }` already carries the chaining and the attenuation
slot; sever, audit, and replay all work unchanged.

The one genuinely new piece is **a host set per cap row**.
`rights: Vec<String>` is the wrong container for hostname patterns
(it is a fixed vocabulary of verbs, matched exactly), so scope wants its
own column or side table keyed by `cap_id`, plus the subset predicate
over patterns.

## Sequencing

1. ~~**Factor `admit` / `reach`**~~ — **done.** `admit` (pure authority
   decision) and `reach_direct` (DNS + floor + dial) in
   `platformd-foundation/src/egress.rs`, composed by `resolve_checked`.
   Collapsed the duplicate `Target → via` match the TCP and UDP paths
   each carried, and made the authority decision unit-testable without a
   network.
2. ~~**Scope-carrying cap rows.**~~ — **done, and live.**
   - `egress_scopes` (migration 0044); the scope algebra
     (`broker/src/egress_scope.rs` — subset, union, intersection, pattern
     containment, fail-closed decode); `mint_egress_root` /
     `attenuate_egress_cap` with the subset check; `effective_egress_scope`
     folding the live chain; the per-user egress root
     (`users::ensure_user_egress_root`).
   - `egress::ensure_instance_egress_cap` mints a grain's cap from its
     manifest allowlist at launch, attenuated under the owner's root and
     trimmed to `manifest ∩ owner-root` — so an owner who narrowed their
     own root binds a grain whose manifest asks for more, instead of
     failing the launch.
   - The forward proxy resolves its allowlist per connection from the
     capability (`resolve_policy`), so severing or narrowing applies to
     the next connection with no restart. Long-lived UDP associations
     re-resolve on their refresh tick.

   **The capability is the only authority.** There is no manifest
   fallback: `egress_authority` returns the scope or `None`, and `None`
   denies — whether the cap was severed or never minted. A fallback would
   mean revoking a grain's last egress capability silently restored the
   manifest's authority, failing open on the one operation whose purpose
   is taking authority away; it would also mean egress is only
   *sometimes* a capability. The proxy therefore carries no allowlist of
   its own at all — `start()` takes no policy.

   **Owner resolution must be a subtree walk.** A spawned grain's
   ownership row is held by the spawning *instance* with `logical: None`,
   so it never appears in `instance_owners` and `owners::get_owner`
   returns nothing for it. Seeding caps off that lookup silently denies
   egress to every spawned tool grain — `web-fetch` and `web-search`
   among them, which exist precisely to make outbound calls. The
   supervisor uses `resolve_subtree_owner`, which checks the instance
   itself and then walks up to the launched ancestor's user owner.

   **Upgrade behavior.** Grains carry no egress capability until they
   next start, and a grain with no capability has no egress. Because
   `ensure_instance_egress_cap` runs on the launch path — which wake and
   restart both go through — every grain mints its cap from its own
   manifest the next time it starts, and lands on the allowlist it always
   had. The exposure is the window between upgrading and a grain's next
   start; a grain running across the upgrade loses egress at its next
   connection, since the proxy resolves per connection. Restarting
   platformd after the upgrade closes it in one step.

   Two implementation notes worth carrying forward:
   - The egress root is minted **through the broker**, not by raw SQL
     beside `insert_root_cap`. The broker's in-memory `parent_of` map —
     the one `is_severed` walks — is only updated by `grant_capability`,
     so a raw INSERT of a parented row is invisible to the sever walk
     until restart, which would silently break the very cascade the root
     exists for. Hence lazy-ensure rather than threading a `Broker`
     through user creation.
   - Root-minting and attenuation are **separately named entry points**.
     Only `attenuate_egress_cap` enforces the subset invariant;
     `mint_egress_root` creates unconstrained authority and its
     authorization is the caller's job. One function with an implicit
     "is the parent an egress cap?" branch would make bypassing the
     invariant a plausible accident.
3. **Shell surface.** Attenuate / widen / share / sever egress caps in
   the capabilities tab; the egress tab keeps modes and the ledger.
4. **Transports.** — **the membrane bypass is closed; the capnp
   interface is not built.**
   - A capability's `reach` may name a transport grain
     (`transport:<instance>`), inherited by everything derived from it.
     `users::ensure_transport_egress_root` roots one under the owner's
     OWNERSHIP cap on that grain, so severing the ownership kills every
     cap over its network without touching public egress.
   - The proxy dispatches reach per DESTINATION, not per grain: a grain
     holding both a platform cap and a transport cap reaches some hosts
     over the tailnet and the rest over the internet, decided by
     whichever capability admits the host.
   - `spawn_egress_route_splice` is **deleted**. Routing used to hand the
     consumer's raw socket to the provider at launch — dialed by
     filesystem path, outside the broker — so the consumer's scope,
     ledger, and every `net.egress` row vanished the moment a grain was
     routed. Every connection now crosses the membrane first: admitted
     against the consumer's own scope and audited under the consumer's
     subject, *then* forwarded to the transport.
   - `/api/egress/route` mints a transport-reach capability instead of
     writing a route row (and severs the consumer's platform caps, since
     holding both would union into "the tailnet OR the open internet").
     Clearing a route is just severing those caps.

   **Deliberately not done, and why.** The transport still speaks
   CONNECT-over-UDS on `egress-out.sock` — the protocol it already
   serves — rather than the `egress.transport.v1` capnp interface
   sketched above. That interface buys `ready()` liveness and a per-dial
   socket; it does not change the security property, which is that the
   connection is admitted and audited before the transport sees it. Using
   the existing protocol meant `egress-tailscale` needed no changes at
   all, which matters because its tailnet path cannot be exercised by the
   test suite here. The capnp interface remains the right refinement.

   Also still standing: the `egress_routes` table (now unread — no
   migration drops it yet), the `egress-filter` grain, and the
   `egress_provider` manifest marker, which still gates which grains the
   route picker offers.
5. ~~**Migration.**~~ — **done, with one correction to this plan.**

   The plan above said "the LAN becomes just another transport." **That
   cannot work.** A transport grain reaches its network from inside the
   sandbox, and `egress-tailscale` only manages it because tailscale's
   control and DERP servers are *public*: it tunnels to them through the
   platform proxy, and tailnet peers live inside that tunnel. A LAN grain
   would have to dial `192.168.1.50` directly, and its own egress goes
   through the same proxy that floors private ranges — so it would need a
   platform exception, which is `private_egress` under another name.

   The platform is already on the LAN, so the answer is simpler:
   **`reach: lan`**, a dial the platform performs with private ranges
   permitted, authorized by an ordinary capability.

   - `users::ensure_lan_egress_root` mints a LAN root under the user's
     root, scoped to **nothing** by default — a LAN root that granted
     everything would be the hole it replaces. Minting one is admin-gated
     at the HTTP layer, exactly where `private_egress` was gated: the
     broker cannot tell who may open the LAN.
   - `/api/admin/egress/grant` and `/revoke` keep their URLs and their
     admin gate, but mint and sever capabilities.
   - `migrate_private_egress_grants` carries live `private_egress` rows
     over to LAN capabilities lazily, at each grain's next launch, rooted
     under the admin who granted them. An existing install keeps working
     with no operator step.
   - `Target::PrivateGranted` and the per-connection `private_allow` read
     are **gone**. A LAN literal in a scope classifies exactly like a
     public one; only the reach differs. That is the simplification the
     capability model promised.

   Still standing: the `private_egress` table itself (unread after
   migration; no migration drops it), alongside the equally unread
   `egress_routes`. The `egress-filter` grain and the `egress_provider`
   marker also remain.

Steps 1–2 stand alone and already close the audit hole; 4 is what makes
routing ordinary delegation; 5 is the behavior change and should land
last, with its own note.

## Open questions

- **Default root scope.** `any` (public, floored) matches today's
  `egress: true` and keeps narrowing as the deliberate act. The
  alternative — default-closed roots — is safer but makes every fresh
  install a permissions exercise.
- **Prompt mode across a delegation chain.** Whose consent queue does an
  unapproved host park in — the leaf holder's owner, or the root's? Leaf
  seems right (it is their grain), but a chain crossing users needs a
  stated rule.
- ~~**UDP.**~~ Done, and it needed a correction. Transport-reach
  capabilities briefly refused UDP outright, on the reasoning that "a
  datagram cannot be tunnelled through a CONNECT proxy." That was wrong:
  a transport speaks `ASSOCIATE` as well as `CONNECT` —
  `egress-tailscale` implements it precisely so UDP services on the
  tailnet (DNS, syncthing discovery, game servers) are reachable from a
  routed grain — so refusing it disabled a shipped feature. The platform
  now relays the association to the transport, admitting and auditing
  each destination on the way out. It deliberately does NOT resolve on
  that path: a tailnet name means nothing to the platform's resolver and
  MagicDNS resolves inside the transport grain, so the scope check is
  name-side and destinations pass through as written.
- **Retiring existing `private_egress` rows.** Auto-translate to a LAN
  transport cap where one exists, or refuse to start and make the
  operator do it deliberately?
