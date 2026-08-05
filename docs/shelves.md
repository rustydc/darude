# Named shelves — shareable, labeled collections of grains

Migration 0038; core in `platformd-rs/crates/platformd-foundation/src/shelves.rs`;
the access leg in `owners.rs::check_app_access_full`; REST in
`platformd-http/src/http.rs`; UI in the shell sidebar.

## Doctrine: grains have no names

A grain has an identity (`instance_id`) and no name. Every *reference*
to a grain carries its own label — an **edge name**, like a directory
entry over an inode:

| edge | label | where |
| --- | --- | --- |
| home-shelf entry | per-user alias (`shelf_entries.label`) | migration 0031 |
| powerbox binding | `offer_label`, frozen at offer time | migration 0018 |
| named-shelf item | `shelf_items.label`, frozen at add time | migration 0038 |

`app_instances.name` survives as **the owner's default label** — the
fallback other labels derive from, and what audit/tombstone views show.
Renaming anything relabels one edge; nothing propagates, because there
is nothing to propagate to. No name is ever delivered to a grain
(env, headers, or handshake) — apps name their internal artifacts
themselves (forgejo's constant `forgejo.grain/repo` is the model).

## The shelf object

A named shelf is a platform object (not a grain): a `shelves` row, an
`objects` row (type `shelf`), and an **owner cap** — an ordinary
capability row (subject = owner, object = shelf, logical = `owner`)
parented to the owner's root cap, so account suspension severs the
shelf and everything chained beneath it.

* **Items** (`shelf_items`) are labeled edges to instances. Each rides
  the **authority cap** its adder held at add time (their owner cap or
  share cap on the grain), and conveys a rights subset chosen at add
  time (never `owner`).
* **Sharing** a shelf is an ordinary grant on the shelf object, chained
  under the granter's own shelf cap. Rights vocabulary on the shelf:
  `view` (list + open items) and `edit` (add/remove/relabel/reorder).
  Edit is a delegation amplifier — adding a grain shares it with every
  holder — and the UI says so at share time and add time.

## Access: live walk, no materialization, no cache

Shelf-mediated access to a grain is a **conjunction of two chains**:

    holder's live shelf cap            (unshare / shelf delete / owner suspension)
  ∧ item row present                   (item removal)
  ∧ item's authority cap alive         (adder losing their own grant)
  → rights = item.rights ∩ authority cap's live rights, minus 'owner'

`check_app_access_full` evaluates this per request as its third grant
source (after the direct grant, inside the ancestor loop — so a shelf
containing a grain also reaches what that grain spawned). Nothing is
materialized at share or "redeem" time:

* A single-parent capability tree cannot express the conjunction — a
  materialized grant could chain under the holder's shelf cap *or* the
  item's authority, and the other revocation path would need manual
  fan-out bookkeeping.
* Live evaluation is the codebase's standing choice: `Broker::sever`
  marks one cap and `is_severed` walks; the spawned-grain ancestor rule
  is a per-request walk "so severing or attenuating the ancestor grant
  re-shapes the whole subtree view with no per-child bookkeeping."
* No result cache: a stale positive is a security hole, and the
  invalidation surface (sever, transitive sever, item removal, rights
  attenuation, unshare) is exactly the kind that breeds them. The walk
  is one indexed query plus in-RAM sever checks. If profiling ever
  disagrees, the safe retrofit is a per-(user, instance) cache keyed on
  a global generation counter bumped by any broker write.

Effective rights intersect the authority cap's rights **at check
time**, so attenuating the adder's grant narrows every holder on their
next request. Onward delegation by a holder chains under their *shelf
cap* (`AccessGrant.cap_id`), so unsharing the shelf transitively severs
whatever they passed on.

`list_instances_for_user` folds shelf-reachable instances in (before
the descendant pass), so shelf-shared grains appear in the holder's
instance list, home projection, and sidebar like any other access.

## Surfaces

REST (session-cookie auth, same gates as the grain routes):

    GET    /api/shelves                          my shelves (owned + shared)
    POST   /api/shelves                          {name}
    PATCH  /api/shelves/:id                      {name}           owner/admin
    DELETE /api/shelves/:id                                       owner/admin
    POST   /api/shelves/:id/items                {instanceId, label?, rights?}   edit + own grain access
    PATCH  /api/shelves/:id/items/:item          {label}          edit
    DELETE /api/shelves/:id/items/:item                           edit
    POST   /api/shelves/:id/reorder              {itemIds}        edit
    POST   /api/shelves/:id/share                {handle, rights} any holder (capped to own rights)
    DELETE /api/shelves/:id/shares/:capId                         owner/admin

Shell UI: a sidebar section per shelf (collapsible, labeled items,
shared-by attribution), "+ new shelf", "add to *shelf*" in the grain's
topbar menu (with the amplification warning), and a manage dialog
(rename, relabel/remove items, share by handle OR with a grain, with
view/edit, revoke, delete). All mutations emit `BusEvent::Shelf`, so
open shells refresh
over the existing SSE stream.

## Deferred

* **Nested shelves** (shelf items pointing at shelves) — the walk gets
  a bounded recursion like the instance ancestor loop; flat-only today.
* **capnp `shelf.v1` face for named shelves** — the schema's Shelf
  interface anticipates it (`Entry.cap` "could be … another Shelf");
  today the capnp shelf is the home projection only.
* **Share-links for shelves** — the grain share-link flow generalizes;
  not wired yet.

## The agent leg — sharing a shelf with a grain

A shelf can be shared with a GRAIN (`share_shelf_with_grain` /
`POST /api/shelves/:id/share {instanceId, rights}`; the manage dialog's
"share with a grain" row). The grant's subject is the instance, its
interface is **`shelves.v1`** — the same capnp `Shelf` type as the home
shelf under its own dotted name, deliberately NOT platform-synth — so
it lands in the grain's `Self.held()` **stash**, where an agent's
stash sync lowers it into the model's tool list under the shelf's name
(frozen at share time, edge-name doctrine). One extra gate: the granter
must hold the target grain — you provision your own agent, you don't
push shelves into someone else's.

The platform serves the cap (`rpc::shelf::NamedShelfImpl`, vended by
`SelfImpl::vend_named_shelf`):

* `list()` projects the live items, each entry carrying a
  live-but-lazy cap onto the item's grain at the item's EFFECTIVE
  rights (item ∩ adder's authority, at call time, never `owner`),
  dialed as the adder. Item caps anchor on the adder's authority row,
  so severing/attenuating the adder's grant kills/narrows them live.
* `add(cap, label)` / `remove(entryId)` / `reorder` gate on the
  share's `edit` right, read fresh per call. `add` takes a cap the
  GRAIN holds (caretaker recovery — the SpawnGrant membrane rule) and
  conveys that row's rights minus `owner`. Unlike the home shelf's
  presentation-only remove, removing a named-shelf item removes the
  EDGE for every holder.
* Every method checks the share grant's liveness, so unsharing kills
  the surface on the next call. (One conjunction caveat, mirroring the
  no-materialization argument above: an item cap vended BEFORE the
  unshare anchors on the adder's chain and survives until the holding
  session ends; the shelf-side chain re-asserts at the next `list()`.)

This is the curated alternative to handing an agent the whole home:
adding a grain to the shelf — with the amplification warning — IS the
consent act, per-item rights attenuation is built in, and every
revocation path (unshare, remove item, sever the adder's grant,
suspend the owner) converges live. Pinned end to end by
`e2e-shelf-rs.sh` §8: share → tool appears in the chat's stash → the
model lists the shelf through the lowered tool → view-only refuses
mutation → revoke removes the tool.
