# Private egress: the admin-controlled LAN whitelist

> **Superseded and retired.** Egress is now a first-class capability
> ([`egress-caps.md`](egress-caps.md)), and LAN access is an ordinary
> capability with `reach: lan` — the platform's own dial with private
> ranges permitted, scoped to the hosts the capability names, rooted
> under an admin's LAN root and severable like anything else.
>
> The `private_egress` table is no longer consulted by the proxy. Live
> rows are carried over to LAN capabilities automatically, per instance,
> the next time each grain launches (`migrate_private_egress_grants`),
> so an existing install keeps working with no operator step. The admin
> endpoints (`/api/admin/egress/grant` and `/revoke`) still exist and
> still admin-gate, but now mint and sever capabilities.
>
> **The security posture is unchanged**, and that is the point: a
> manifest still cannot open the LAN, because a manifest only seeds a
> grain's *platform*-reach capability. Only an admin can mint a LAN root,
> and it starts scoped to nothing.
>
> One correction to the plan in `egress-caps.md`: it proposed the LAN as
> a *transport grain*, like the tailnet. That cannot work. A transport
> grain reaches its network from inside the sandbox, and `egress-tailscale`
> manages it only because tailscale's control and DERP servers are
> *public* — it tunnels to them through the platform proxy and the tailnet
> peers live inside that tunnel. A LAN grain would have to dial
> `192.168.1.50` directly, and its own egress goes through the same proxy
> that floors private ranges, so it would need a platform exception —
> `private_egress` under another name. The platform, however, is already
> on the LAN: `reach: lan` is a dial it can simply perform, gated by a
> capability instead of a bespoke table.
>
> Everything below describes the retired mechanism, kept for its threat
> model and rationale, which carry over unchanged.

The per-grain forward proxy SSRF-filters every resolved target, which
blanket-refuses private ranges (RFC1918, CGNAT 100.64/10, ULA fc00::/7)
alongside the hard-blocked ones (loopback, link-local — including the
169.254.169.254 cloud metadata endpoint — multicast, reserved). That's
the right default, but it makes legitimate LAN destinations — a Home
Assistant box, a NAS, a printer — unreachable even for a grain whose
whole job is talking to one.

The manifest is not the place to fix that. `egress: [hosts]` is written
by the app author and accepted by whoever installs the app, and on a
multi-user darude *any* user can install an app. If a manifest could
open a private range, "install this helpful app" would be a LAN
foothold. So:

**A manifest can never open a private range.** A private literal in an
`egress:` allowlist passes the name-side check and then resolves
blocked, same as any other private target.

**An admin grant is the only override.** A `private_egress` row in the
control plane authorizes *one instance* to reach *one private IP
literal*:

- **Per instance, not per package** — different users' instances of the
  same app target different LAN hosts; a package-wide grant would leak
  one user's authorization to every install.
- **IP literals only, validated at grant time** (`egress::
  private_egress_grantable`). Names are refused — the proxy resolves
  names itself and refuses private resolutions, which is exactly the
  DNS-rebinding defense, and a granted *name* would re-open it. Public
  addresses are refused (that's what the manifest allowlist is for).
  Hard-blocked addresses are never grantable: loopback reaches platform
  sockets, link-local reaches cloud credentials.
- **Consulted live, per connection.** The proxy re-reads the instance's
  grants on every proxied connection, so a revoke cuts the *next*
  connection — the same discipline as severing a capability, no grain
  restart involved. (One indexed SQLite lookup per connection; egress
  connections are not that hot.)
- **Audited both ways.** Granting and revoking emit `private_egress.*`
  audit rows next to the `net.egress` connection log, so "who opened
  the LAN to this grain, when, and what did it reach" is one audit
  stream.

## Operating it

Shell → **egress** tab, "private egress" section. The tab itself is
owner-scoped (every user sees their own grains' egress — modes, the
domain ledger; see `docs/egress-ledger.md`), but the LAN grant
controls in it are admin-only: pick an egress-capable grain, enter the
private IP, give a reason, grant. Revoke from the same table. Owners
see grants touching their grains read-only. Or over HTTP:

```
GET  /api/egress                       → { grants, instances, domains }  # owner-scoped; admins see all
POST /api/admin/egress/grant          { instanceId, host, reason }       # admin-only
POST /api/admin/egress/revoke         { instanceId, host? }   # host omitted = all; admin-only
```

The grain still needs `egress: true` (or an allowlist) in its manifest
— a grant adds a reachable private host to an egress-capable grain; it
does not conjure egress for a grain that declared none. Both checks
apply: the connection must pass the manifest allowlist shape (an IP
literal is admissible either by being granted or by being allowlisted)
*and* the resolve-side filter (private only when granted).

First consumer: the **home-assistant** bridge grain
(`platformd-rs/crates/apps/ha-bridge`), whose base URL is a
user-configured LAN address in the common self-hosted case.
