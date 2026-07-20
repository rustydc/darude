# The egress domain ledger: auto-approved, remembered, blockable

Every proxied-egress grain already runs behind the per-grain forward
proxy: an empty network namespace whose only way out is a bind-mounted
socket, with the manifest allowlist, SSRF filtering, and per-connection
auditing on the host end. But the audit stream is a firehose — one row
per connection — and a manifest with an empty allowlist (`egress: true`)
permits *any* public host. Neither answers the operator's actual
question: **what does this grain really talk to?**

The `egress_domains` ledger does. For every connection the proxy
handles it upserts one row per *(instance, host)*:

- **Auto-approved (TOFU).** Recording changes nothing about what's
  permitted — whatever the allowlist and SSRF filter already allow
  keeps working. The ledger is trust-on-first-use *observation*: the
  first contact creates the row, later contacts bump `ok_count` /
  `denied_count` and `last_seen`. Denied attempts are recorded too —
  a grain repeatedly probing hosts it can't reach is exactly the
  signal you want surfaced.
- **Per instance, not per package** — same shape as `private_egress`
  grants: two users' instances of one app have separate ledgers.
- **Blockable.** Any entry can be flipped to *blocked* from the shell's
  egress tab (`POST /api/admin/egress/block`). Blocks are consulted
  live per connection, so a block cuts the grain's *next* connection to
  that host — the capability-sever discipline, no restart. A block
  overrides everything, including a private-egress grant. Blocks can
  also be created **pre-emptively** for a host the grain has never
  contacted, using the allowlist's syntax: an exact name, an IP
  literal, or a `*.example.com` wildcard.
- **Audited.** `egress_domain.block` / `egress_domain.unblock` land in
  the broker's audit stream next to the proxy's own `net.egress` rows.
  (Recording a contact does not emit an audit row — the proxy already
  audits every connection individually; the ledger is the deduplicated
  summary.)

Hosts are stored normalized (lowercase, FQDN trailing dot and IPv6
brackets stripped) so the proxy's recorded contacts and an admin's
block entries land on the same row.

## Where it shows up

The shell dashboard's **egress** tab lists the ledger under "domains
contacted": grain, host, allowed/denied counts, last contact, and a
block/unblock toggle, with a form for pre-emptive blocks. The API is
`GET /api/admin/egress` (the `domains` array) plus
`/api/admin/egress/block` and `/api/admin/egress/unblock`.

## What it is not

It is not enforcement-by-default. An empty-allowlist grain still
reaches any public host until someone blocks one; the manifest
allowlist remains the way to *pin* a grain to known hosts up front. The
ledger is the visibility layer that makes tightening informed: run the
grain, read its real egress surface off the ledger, then narrow the
manifest (or block the strays). A natural future step is a "pin" mode
that freezes the observed set into an enforced allowlist; the data
model already carries everything that needs.
