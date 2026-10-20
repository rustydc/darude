# Tailnet egress: reach your own tailnet through a grain

> **Status: implemented.** The grain is
> `platformd-rs/crates/apps/egress-tailscale` — `main.rs` (settings, join
> lifecycle, config UI) and `proxy.rs` (the CONNECT-over-UDS forward proxy
> whose upstream dial goes over the tailnet). Built on a vendored fork of
> [tailscale-rs](https://github.com/GeiserX/tailscale-rs)
> (`platformd-rs/vendor/geiserx_ts_*` + the workspace `[patch.crates-io]`;
> `ts_magicsock` is vendored too, for the direct-path underlay seam below).
> Packed static-musl by `scripts/pack-first-party.sh`.
>
> **The NAT-traversal underlay runs over the platform's SOCKS5 UDP relay
> (`vendor/geiserx_ts_magicsock`, the `darude_underlay` module), so direct
> paths are now *possible*. Whether a given peer is reached directly still
> depends on both ends' NAT, and unreachable peers still fall back to
> DERP — which is the ordinary tailscale outcome, not a grain limitation.**
>
> The problem it solves. `geiserx_ts_runtime` ships the real machinery
> (`direct.rs`, disco, STUN endpoint discovery, `working_udp` reporting),
> but hole punching needs a UDP socket with a stable external endpoint, and
> a grain's empty network namespace has none. Upstream `MagicSock` binds a
> raw `tokio::net::UdpSocket`, which in that namespace goes nowhere: the
> endpoint set came up empty and every peer was reached over DERP.
>
> The seam. The socket a `MagicSock` sends and receives on is now an
> `Underlay` enum — a real `UdpSocket` by default, or a `Socks5Relay` when
> `DARUDE_SOCKS_PROXY` is set (which it is inside every egress grain). The
> relay speaks SOCKS5 UDP to the egress bridge, which already translates it
> to the platform proxy's `ASSOCIATE` verb over the bind-mounted UDS. STUN
> sent through it is reflected by the *platform's* egress endpoint — this
> node's true external address — and an unsolicited peer datagram to that
> endpoint is relayed back in. That is exactly what disco needs.
>
> The fork stayed minimal: only `ts_magicsock` is vendored. `MagicSock`'s
> socket field, its `bind`, and its `rebind` route through `darude_underlay`;
> `[patch.crates-io]` redirects `ts_runtime`'s edge onto the vendored copy,
> so `ts_runtime`, `tsnet`, and `ts_control` are untouched — no config
> threading, no new API. The env gate means unset (upstream, tests) is
> byte-for-byte the old `UdpSocket::bind`.
>
> **What is proven, and what is not.** The SOCKS5 client is tested end to
> end against a stand-in relay
> (`crates/apps/egress-tailscale/tests/underlay.rs`): a datagram round-trips
> and the true peer source is decoded from the response header. That
> verifies the datagram transport the underlay rides. It does **not** verify
> a live hole-punch: that needs two real tailnet peers, a control server,
> and cooperating NAT — none of which the test suite here has. The honest
> claim is "direct paths are now reachable in principle and the transport
> underneath them works", not "P2P is confirmed against a real peer".
>
> Costs and limits that remain. The host's own NAT type still governs
> success — behind symmetric NAT the platform's reflexive port varies per
> destination and hole punching fails, falling back to DERP, as it would
> for any tailscale node. DERP was never a confidentiality cost (it carries
> ciphertext; WireGuard keys are endpoint-to-endpoint), so this is a
> latency/throughput win, not a security one.

> **Security: EXPERIMENTAL, UNAUDITED cryptography.** tailscale-rs is
> pre-audit; its README says to assume traffic could be exposed in the
> clear. The grain's config UI carries a red banner saying so. It is
> strictly opt-in. Don't route sensitive traffic through it until
> tailscale-rs is audited.

## What it is

An [egress provider](egress-providers.md) grain that joins **your own**
Tailscale or Headscale tailnet and lets you route *another* grain's egress
onto it. Route a grain through `egress-tailscale` and its outbound
`CONNECT host:port` is dialed over the tailnet — reaching your tailnet
peers (a home NAS, a homelab box behind NAT, a private service) with **no
port-forward, no public exposure, and no platform admin**. The credential
is your own auth key, the tailnet is your own; that's why it sits in the
self-service (owner-scoped) tier, not the admin tier — exactly the
reasoning in [egress-providers.md](egress-providers.md#the-control-plane-is-a-broker-row-owner-scoped-not-admin).

It is the same grain shape as [`egress-filter`](egress-providers.md) with
one thing swapped: where the filter dials the target through *its own*
platform egress, this grain dials the target **over the tailnet**.

## How it works

Two faces, like every provider grain:

```
consumer egress ─(routed)→ egress-out.sock ─→ egress-tailscale ─→ tailnet peer
                                                 │
                                    control + DERP TCP dials
                                                 │
                                                 ↓
                                 grain's HTTP CONNECT proxy (platform egress)
                                                 │
                                                 ↓
                              controlplane.tailscale.com / DERP relays (or Headscale)
```

- **`egress-out.sock`** — the data plane. Each `CONNECT host:port` from a
  routed consumer is terminated here and dialed over the tailnet with
  `tailscale::Device::dial_tcp` (a userspace [smoltcp] netstack stream),
  then spliced to the consumer with `copy_bidirectional`. The platform
  proxy's UDP verb is terminated too: each `ASSOCIATE` gets one
  tailnet-side UDP socket (`Device::listen_packet`) relaying the
  datagram frames — so a routed grain reaches UDP services on tailnet
  peers (DNS on the NAS, WireGuard behind NAT, syncthing discovery),
  with MagicDNS names resolved in-process. Before a node has joined,
  both verbs fail-clear with `503 Tailnet Not Connected` — never a
  hang, never a fallthrough to un-tunnelled egress.
- **`http.sock`** — the config UI. Paste an auth key (grain-private, never
  echoed back), optionally a Headscale control URL and node hostname, hit
  **Connect**. Status (`connecting` / `connected as 100.x.y.z` / `failed:
  …`) is surfaced so a failed join isn't a silent no-op.

The node joins as an **ephemeral leaf**: `advertise_exit_node = false`,
`ephemeral = true`, and by default `accept_routes = false` — it reaches
peers, it doesn't reshape your tailnet, and an abandoned grain reaps its
own node. The node key persists in the grain's state dir, so a restart
rejoins as the same node.

## Your LAN: accepting subnet routes

A leaf reaches only peers that run tailscale themselves. To reach the
rest of a LAN — a printer, a NAS without a client — tick **Accept subnet
routes** in the config UI. A peer that advertises the subnet (`tailscale
up --advertise-routes=192.168.1.0/24`, the route approved in the admin
console or Headscale) then carries the traffic: the runtime installs that
peer's advertised routes into the netstack (`routes_to_install`), so a
routed consumer's `CONNECT 192.168.1.50:8123` is dialed over the tailnet
to the subnet router and out onto its LAN.

It is still fenced twice. On the platform side, a consumer reaches a LAN
literal only through a capability scoped to it and rooted at this
transport (the private-range floor belongs to the platform's own dial;
see [egress-caps.md](egress-caps.md#the-floor-is-physics)). On the
tailnet side, the ACL decides which LAN hosts this node's tag may reach
— write it narrowly (`tag:darude-egress` → `192.168.1.50:8123`, not the
whole /24). The toggle never makes this node a router or exit node, and
it is off for every node saved before it existed.

### Two things that bite on a real network

**The ACL must admit the replies.** This fork's packet filter is
stateless (`ts_packetfilter`'s `ShieldsUpFilter` docs say so): it has no
TCP-flow tracking, so a reply to a connection this node opened is
admitted only if the ACL would admit a new connection in that direction.
Go clients let any non-SYN TCP through and never notice. So alongside the
rule that lets the node reach the LAN, add its reverse:

```hujson
{"action": "accept", "src": ["tag:darude-egress"], "dst": ["192.168.1.0/24:*"]},
{"action": "accept", "src": ["192.168.1.0/24"], "dst": ["tag:darude-egress:*"]},
```

Without it the SYN reaches the LAN host and its SYN-ACK reaches the
tunnel, but the node drops it and the dial times out. The reverse rule
opens nothing: the node's netstack has no listeners.

**Keep the tailnet out of the subnet router's CGNAT.** Tailscale's
addresses are carved from `100.64.0.0/10`, which is also what CGNAT ISPs
(Starlink, cellular, many fixed-wireless) hand a home router's WAN. If
the router's WAN gateway shares an address with a tailnet node, the
router routes its own uplink into `tailscale0` and the whole LAN goes
down. Give the control server a narrow block well clear of the ISP's
gateway (Headscale: `prefixes.v4: 100.127.0.0/16`), and run the router
with `--netfilter-mode=off`: Tailscale's own rules drop `100.64.0.0/10`
arriving on any other interface, which includes the ISP's gateway. As
the LAN's default gateway, the router gets the replies without them.

## Full-tunnel: public egress via an exit node

By default a leaf reaches only tailnet-local addresses — peers and their
MagicDNS names. Set the config's optional **exit node** field (an exit
node's tailnet IP or MagicDNS name — a peer that ran `tailscale up
--advertise-exit-node`) and the fork installs that peer's advertised
default route (`0.0.0.0/0`): now *public* internet traffic egresses
through the exit node's origin IP instead of being dropped as un-routed.
This is the answer to "can I route public UDP over the tailnet?" — yes,
through an exit node, and because the default route lives in the smoltcp
netstack it covers **both** transports at once: the provider's `CONNECT`
TCP dials and the `ASSOCIATE` UDP relay both follow it with no data-plane
change. So a grain routed through a tailnet provider whose exit node is
set gets a full tunnel — public DHT, UDP trackers, arbitrary TCP — out
of the exit node's IP, with the consumer's home/platform IP never in the
swarm.

Selection is `exit_node`-only (independent of `accept_routes` — the
default route rides the exit-node pick, not the subnet-route accept), and the selector is re-resolved against the live
peer set on each netmap change. A typo'd or absent exit node resolves to
nothing and **fails closed**: public traffic is dropped while tailnet
peers stay reachable — never a fallthrough to un-tunnelled egress. It is
still the user's own tailnet and own exit node (admin-free, the SSH-key
authority tier), and the unaudited-crypto caveat above applies with more
force the moment real internet traffic rides it.

## Why a vendored fork

A sandboxed grain runs in an empty netns; its **only** route out is the
platform's HTTP `CONNECT` proxy on `HTTPS_PROXY` (SSRF-filtered, audited).
Stock tailscale-rs dials its control server and DERP relays with a direct
`TcpStream::connect`, which has no route inside a grain. The fork adds one
shared helper — `ts_http_util::dial(host, port)` — that routes through the
`CONNECT` proxy when one is set (else a direct connect, upstream
behavior), and points the three outbound connect sites at it:

- `geiserx_ts_http_util` — the control-key fetch + the shared `dial`.
- `geiserx_ts_control` — the control-server dialer.
- `geiserx_ts_derp` — the DERP relay dialer.

Only those three crates (the ones with outbound connects) are vendored;
the rest of the `geiserx_ts_*` tree resolves from crates.io. The redirect
is a workspace `[patch.crates-io]` (the same mechanism darude already uses
to vendor `capnp`). So tailscale's control + DERP path traverses the
grain's audited egress like any other grain's traffic — no netns escape,
no `CAP_NET_ADMIN`, no tun.

## Pure Rust vs. `tailscaled` + SOCKS

This grain embeds pure-Rust tailscale-rs rather than shipping the Go
`tailscaled` and dialing its userspace SOCKS. The upside: one static-musl
binary, no second process, no Go toolchain, and the control/DERP dials go
through the same `dial` choke point as everything else. The downside is
the load-bearing caveat above — **tailscale-rs's crypto is unaudited.**
A `tailscaled` + userspace-networking-SOCKS variant (battle-tested crypto,
heavier image) is a valid *alternative* grain with the identical
`egress-out.sock` contract; the provider mechanism doesn't care which one
serves the socket. Mullvad or a plain WireGuard gateway would be yet
another grain, same shape.

## Using it

1. Install the `egress-tailscale` grain (you own it).
2. Open its UI (shell → the grain's route `/`). Read the banner. Paste a
   Tailscale auth key (or set a Headscale control URL + key). Connect.
   Confirm the status line shows `connected as 100.x.y.z`.
3. In the shell's **egress tab**, set another grain's *"routed through ▾"*
   to this grain. That grain's egress now goes over your tailnet.
4. To sever: clear the route (egress tab) — the consumer drops back to its
   own egress on its next launch.

## Validation ceiling (honest edges)

- **Validated here:** compiles (native + static-musl), boots, binds both
  sockets, the UI serves with the unaudited-crypto banner, and the proxy
  fail-clears `503` before a node joins. The vendored fork's `dial` was
  separately proven to fetch the Tailscale control key and reach a DERP
  relay *through* the grain's CONNECT proxy.
- **Not validated here:** a live tailnet join and an end-to-end dial to a
  real peer — that needs a real Tailscale/Headscale auth key, which must
  not be fabricated in a test. The join path is exercised the moment an
  owner pastes a real key; the status line reports success or the exact
  failure.
- **Crypto is unaudited** (restated because it's the whole caveat). Opt-in
  only.

[smoltcp]: https://github.com/smoltcp-rs/smoltcp
