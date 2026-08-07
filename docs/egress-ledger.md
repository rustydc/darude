# The egress domain ledger: approved, remembered, blockable

Every proxied-egress grain already runs behind the per-grain forward
proxy: an empty network namespace whose only way out is a bind-mounted
socket, with the manifest allowlist, SSRF filtering, and per-connection
auditing on the host end. But the audit stream is a firehose — one row
per connection — and a manifest with an empty allowlist (`egress: true`)
permits *any* public host. Neither answers the operator's actual
question: **what does this grain really talk to?**

The `egress_domains` ledger does. For every connection the proxy
handles it upserts one row per *(instance, host)*, and every row
carries an **approval** — who let this host through. How that approval
gets stamped is the instance's **egress mode**:

- **auto** (the default): trust-on-first-use. The first allowed
  contact stamps its own approval (`approved_by = 'auto'`); nothing
  the allowlist and SSRF filter already permit stops working. The
  ledger is, precisely, the audit trail of those auto-approvals.
- **prompt**: the same flow with a human in the loop. A host that
  would be allowed *only because the manifest says "any host"* is
  refused (`403 Egress Approval Pending`) and parked as pending; the
  instance's **owner** gets a consent card on the shell's instances
  tab and a Web Push ping (same machinery as powerbox consent
  requests). Approving adds the host to the grain's effective
  allowlist — honored on the next connection; blocking answers no.
  Hosts the manifest allowlists (author-declared, installer-accepted:
  `approved_by = 'manifest'`) and admin-granted private literals
  (`'admin-grant'`) never prompt — that consent already happened at
  install/grant time. Flipping a grain back to auto retires its stale
  prompts.
- **all**: the recording opt-out. Enforcement is unchanged — the
  allowlist, SSRF filter, and blocks still apply per connection — but
  allowed connections leave no per-connection audit row and no ledger
  row. This is for grains whose egress is a peer swarm (a torrent
  client talking to thousands of ephemeral IPs): per-host rows are
  noise at that cardinality, and a ledger write per dial is real cost.
  Denied attempts are still audited and recorded — rare and
  high-signal — and the mode flip itself lands in the audit stream
  (`egress.mode all`), so the *decision* to stop watching stays
  visible even though the traffic doesn't. Pre-emptive blocks keep
  working (they're consulted live, not derived from the ledger).

In the recording modes (auto/prompt), the row also records: `first_seen` / `last_seen`,
`ok_count` / `denied_count` (denied attempts are recorded too — a
grain repeatedly probing hosts it can't reach is exactly the signal
you want surfaced), and blocks:

- **Per instance, not per package** — same shape as `private_egress`
  grants: two users' instances of one app have separate ledgers and
  separate modes.
- **Blockable.** Any entry can be flipped to *blocked* from the shell's
  egress tab or an approval card (`POST /api/egress/block`,
  owner-or-admin) — blocking is also the "no" answer to a prompt.
  Blocks are consulted live per connection, so a block cuts the
  grain's *next* connection to that host — the capability-sever
  discipline, no restart. A block overrides everything, including an
  approval or a private-egress grant. Blocks and approvals can also be
  created **pre-emptively** for a host the grain has never contacted,
  using the allowlist's syntax: an exact name, an IP literal, or a
  `*.example.com` wildcard.
- **Audited.** `egress_domain.approve` / `.block` / `.unblock` and
  `egress.mode` land in the broker's audit stream next to the proxy's
  own `net.egress` rows. (Recording a contact does not emit an audit
  row — the proxy already audits every connection individually; the
  ledger is the deduplicated summary.)

Hosts are stored normalized (lowercase, FQDN trailing dot and IPv6
brackets stripped) so the proxy's recorded contacts and an admin's
block/approve entries land on the same row.

## Where it shows up

Per-grain egress is the grain **owner's** authority, and the surfaces
are scoped accordingly (admins see every instance):

- Pending prompts appear as an approval card on the shell's
  **instances** tab (allow / block per host), live over SSE, plus a Web
  Push ping when a new prompt lands and a dismiss when the queue
  empties.
- The **egress** tab — visible to every user, scoped to the grains
  they manage — carries the per-grain mode toggle and the full ledger
  under "domains contacted": grain, host, allowed/denied counts,
  approval provenance, last contact, and approve/block/unblock
  actions, with a form for pre-emptive blocks. The tab's private-egress
  (LAN) section is the one admin-only control in it: owners see grants
  touching their grains, but granting/revoking the LAN stays admin
  (`docs/private-egress.md`).

API: `GET /api/egress` (the caller's instances with modes, `domains`,
and visible `grants`), `GET /api/egress/pending`, and `POST
/api/egress/approve` / `block` / `unblock` / `mode` — all
owner-or-admin per instance. Admin-only: `POST /api/admin/egress/grant`
/ `revoke` for private-egress grants.

## Scope notes

Prompt mode gates exactly the any-host hole: for a grain whose
manifest pins an explicit allowlist, prompt mode changes nothing (the
allowlist already refuses everything else, and allowlisted hosts were
consented to at install). The manifest allowlist thus remains the way
to pin known hosts up front; prompt mode is for the grains that can't
be pinned — agents, fetchers — where the owner would rather approve
domains one at a time than grant the whole public internet. And the
ledger stays the visibility layer that makes later tightening
informed: run the grain in auto, read its real egress surface, then
flip to prompt (already-approved rows keep working) or narrow the
manifest.

UDP egress (the proxy's `ASSOCIATE` relay) records through the same
approval flow, but its unit is the distinct host per association, not
the datagram — and a swarm-scale UDP grain is exactly what **all**
mode exists for. Two prompt-mode notes: a *named* UDP destination
parks pending like any TCP host, while a bare-IP destination under an
any-host manifest is refused outright rather than parked — a peer
swarm would flood the consent queue with addresses nobody can review.
