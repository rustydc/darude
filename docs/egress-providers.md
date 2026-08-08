# Egress providers: point one grain's egress at another grain

> **Retired.** Egress is a capability now ([`egress-caps.md`](egress-caps.md)).
> "Route A through B" is ordinary delegation: A holds an egress capability
> whose `reach` names B, rooted under the owner's ownership of B, and every
> connection is admitted against A's own scope and audited under A's subject
> *before* B is dialed. The raw `spawn_egress_route_splice` this doc
> described — which bypassed the broker entirely and is why a routed grain
> lost its allowlist, ledger, and audit trail — is deleted, along with the
> `egress_routes` table.
>
> The `egress-filter` grain is **deleted** too: its whole value was a
> runtime-editable, severable allowlist, which is precisely what an
> attenuated capability is. Edit a grain's scope in the shell's egress tab
> instead.
>
> `egress-tailscale` survives as a **transport** — the one kind of provider
> the platform genuinely cannot absorb, because it carries a network
> (your key, your tailnet) the platform does not have.
>
> Everything below describes the retired mechanism, kept for its rationale.


darude's founding claim is that "network egress is a held capability
rather than ambient authority" — but egress was the one authority that
*wasn't* a brokered thing you point grains at. Every other service (LLM
backends, repos, Home Assistant) is a grain bound into a consumer's
`requires:` slot. Egress was a manifest boolean enforced by the platform
forward proxy. **Egress providers** close that gap: a grain can *provide*
egress, and an owner can route another grain's egress through it.

## The data plane is a socket, not capnp

The load-bearing decision: the binding is a control-plane concern, but
the **bytes flow over a Unix socket, spliced in the kernel** — never over
capnp RPC. (Framing every network byte through capnp would be slow and
pointless; darude already separates control from data elsewhere — the
workspace serves git over a loopback shim, not over a cap.)

Today a proxied-egress grain's only way out is a bind-mounted
`egress.sock` that its in-sandbox `egress-bridge` splices TCP→UDS to; the
host end is served by the platform forward proxy. An egress route changes
only *what serves that socket*:

```
consumer TCP → egress-bridge → egress.sock ┬─ (no route) → platform forward proxy → out
                                           └─ (routed)   → splice → provider's egress-out.sock
                                                                     → provider grain → its transport → out
```

- **No route (the common case):** the platform's direct forward proxy —
  allowlist + SSRF filter + audit — exactly as before. Nothing changes.
- **Routed:** the supervisor splices the consumer's `egress.sock` to the
  provider grain's `egress-out.sock` with `copy_bidirectional`
  (`launch.rs::spawn_egress_route_splice`). Protocol-blind: the
  consumer's `CONNECT host:port` bytes land on the provider, which
  terminates them, applies its own policy, and dials the target through
  **its** egress. The provider decides how the bytes actually leave.

The provider serves `egress-out.sock` inside its own sandbox; under
`--host-uds=all` that's a host-visible socket (the same mechanism as
`session.sock`, which the grain binds and the host connects to). The
splice re-dials the provider socket **per connection**, so a provider
restart is transparent to already-launched consumers, and a provider
that's down simply fails that connection — the consumer gets **no egress
rather than falling through to un-filtered direct egress** (fail-closed).

## The control plane is a broker row (owner-scoped, not admin)

A route is one row in `egress_routes` (`crates/broker`, modeled on
`private_egress`): `consumer_id → provider_id`, soft-revoke, audited, one
live route per consumer. Set/cleared via `POST /api/egress/route` /
`/api/egress/route/clear`, which restart the consumer so the supervisor
re-wires its data plane.

It is **owner-scoped, deliberately not admin.** `private_egress` (opening
the LAN) is admin-only because the LAN is the *operator's shared
network*. An egress route names **two of the owner's own grains** and
reaches only what the provider reaches — there's no shared-resource
foothold, so it sits in the self-service tier alongside sharing a cap.
The API requires the caller to manage *both* the consumer and the
provider.

**Safety floor is preserved.** A provider grain is itself sandboxed; its
*own* egress still bottoms out at the platform forward proxy's SSRF/LAN
filter. So no matter how providers stack, a routed consumer can't reach
operator resources the platform wouldn't already permit — unless a
provider brings its own transport to a *user-owned* network (a tailnet),
which is the user's own authority (the SSH-key tier). A one-hop routing
cycle is rejected at set time; the supervisor also ignores a self-route.

**But the consumer's own allowlist is NOT preserved.** Routing splices the
consumer's CONNECT bytes straight to the provider (`launch.rs`), so the
consumer's *own* manifest `egress: [hosts]` allowlist, its SSRF filter, and
its per-connection `net.egress` audit rows no longer apply — only the
provider's egress does. A grain that declared a narrow `egress:
[api.example.com]` and is then routed through a provider with a broader (or
empty) allowlist is **widened** to whatever the provider permits, and its
per-domain ledger goes quiet (the provider keeps its own). The SSRF/LAN
*floor* above still holds; the per-consumer *ceiling* is handed to the
provider. Routing is an owner action, so this is a deliberate delegation of
the consumer's egress policy — but it is a widening, not a narrowing, and
should be read that way when choosing a provider.

## Providing egress: the manifest + the socket

A provider grain declares `egress_provider: true` (lets the route API
validate a named provider, and documents intent) and serves a
CONNECT-over-UDS forward proxy on `egress-out.sock`. It still needs its
own `net: egress` (or its own transport) to reach anything.

The worked example is **`apps/egress-filter`**: it forwards through its
own platform egress but enforces an **owner-set allowlist** (its web UI).
Route a grain through it and that grain reaches only the allowlisted
hosts, only through the filter — attenuated, shareable, severable egress
with **no change to the consumer's manifest**. Empty allowlist = a pure
pass-through (useful for proving the wiring, or for a provider whose value
is purely its *transport*).

## What this unlocks

- **BYO transport is a catalog concern, not platform code.** A tailnet
  provider, a VPN gateway, a Tor provider, a corporate proxy — each is a
  new grain, not a platform change.
- **Egress joins the membrane.** It's now delegable and attenuable: hand
  an agent a route through a tight filter provider and it reaches exactly
  that provider's allowlist, severably.
- **The platform proxy is just the default provider.** `net: egress:
  true` desugars to "direct egress"; a route swaps in a grain.

## Validated end-to-end

Exercised under real gVisor (runsc), not just unit tests: `egress-filter`
+ `remote-host` packed as image grains, routed via `POST
/api/egress/route`. With the filter's allowlist set to exclude the
target, remote-host's `POST /api/test` (an SSH CONNECT through its egress)
returns **`403 Blocked by egress filter`** in ~25 ms — that string can
only come from the provider grain, proving the consumer's `egress.sock`
was spliced to the provider's `egress-out.sock`, the CONNECT was
terminated there, and the allowlist enforced. Allowlisting the target
live (no restart) lets the connection proceed past the filter. `GET
/api/egress` returns the provider + the per-grain route the shell
dropdown reads. (The gVisor `--host-uds=all` passthrough that lets a
provider grain bind a host-visible `egress-out.sock` is the same
mechanism as `session.sock`.)

## v1 scope / honest edges

- **Route change restarts the consumer** (the egress wiring is at process
  launch). Fine for a rare config action; a future version could make the
  splice re-resolve per connection to apply live, like `private_egress`.
  (Applying it does require a real stop→start — a bare `StartInstance` is
  a no-op on a running grain; `restart_instance` sends both.)
- **Audit granularity.** The platform proxy audits the *provider*
  reaching a host (the provider is the one connecting), not the consumer.
  Stitching the chain across the two grains' audit rows (they're parented
  by the route) is a shell-view follow-up; a provider can also log which
  consumer it served grain-side.
- **Deep cycle detection** is one-hop at the API; a longer A→B→C→A cycle
  is the owner's to avoid (and ultimately bounded by `ensure_running`
  idempotence + fail-closed dials).
- **UDP.** The platform proxy speaks an `ASSOCIATE` verb (datagram
  frames over the same UDS — `platformd-foundation/src/egress.rs`),
  and the splice is protocol-blind, so a routed consumer's UDP lands
  on the provider too. A provider that doesn't implement ASSOCIATE
  simply fails the association — fail-closed, like everything else.
  `egress-tailscale` terminates it (one tailnet-side UDP socket per
  association — UDP services on tailnet peers are reachable from a
  routed grain, and with an **exit node** configured the association
  follows the default route out to the *public* internet, so public
  UDP-over-tailnet works — DHT, UDP trackers — from the exit node's IP);
  `egress-filter` doesn't yet.
- **The fast tier is intentionally skipped.** The ASSOCIATE relay is
  the *slow* UDP tier — every datagram crosses the UDS chokepoint,
  which DHT-scale traffic doesn't mind. Native-speed UDP via
  netns-sharing or `SCM_RIGHTS` fd-passing (docs discussion) costs the
  per-connection chokepoint, needs `CAP_NET_ADMIN`, and fights gVisor —
  reserved for an explicit trusted-gateway mode, not this.

## The tailnet provider (implemented)

Bring-your-own Tailscale is an egress provider, not a bolt-on:
**`apps/egress-tailscale`** is the same grain shape as `egress-filter`
with the upstream dial swapped from "this grain's platform egress" to "a
peer on the user's tailnet." The user pastes their own auth key in the
grain's config UI (grain-private, never seen by the platform), the grain
joins the tailnet as an ephemeral leaf node, and its `egress-out.sock`
dials each `CONNECT host:port` **over the tailnet**. Route a grain through
it and that grain reaches the user's tailnet peers — a home NAS, a homelab
box behind NAT — with no port-forward and no public exposure. Admin-free
for the reason above: the credential and the tailnet are the user's own.
It's the payoff of egress-as-a-provider — one mechanism, many transports —
without baking a VPN client into `remote-host`. Full write-up:
[docs/tailnet-egress.md](tailnet-egress.md).

It is **pure Rust**, not `tailscaled` + SOCKS: it embeds
[tailscale-rs](https://github.com/GeiserX/tailscale-rs) (userspace
[smoltcp](https://github.com/smoltcp-rs/smoltcp) netstack, no tun, no
`CAP_NET_ADMIN`) via a small **vendored fork** — the fork routes
tailscale's own control + DERP TCP dials through the grain's HTTP CONNECT
proxy (`vendor/geiserx_ts_*` + the workspace `[patch.crates-io]`), because
a sandboxed grain's only egress *is* that proxy. **Security caveat:**
tailscale-rs's cryptography is UNAUDITED and EXPERIMENTAL — the grain's UI
says so in a banner, and it's strictly opt-in. Don't route sensitive
traffic through it until tailscale-rs is audited; for a battle-tested
crypto path, a `tailscaled` + userspace-SOCKS variant remains a valid
alternative grain.
