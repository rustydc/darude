# Grain init: one startup flow, two planes, secrets in `run/`

**Status:** design note (not yet implemented). Captures a decision to
collapse three accidental-feeling pieces of grain startup into one flow:
the `DARUDE_TEMPLATE_BUILD` app branch, the `.darude-provisioned`
sentinel marker, and the entanglement of `http.sock` with the readiness
signal. The throughline is that **the platform already has the right
boundaries — the `state/`/`run/` split and the `session.sock` handshake
— and the cruft exists only because a few things sit on the wrong side
of them.**

Companion to `docs/grain-templates.md` (the state-template feature this
simplifies) and `docs/isolation-tiers.md` (the sandbox model the sockets
live in).

## What this changes (summary)

1. **Readiness is grain-authoritative.** A grain declares itself ready by
   binding `session.sock` — its handshake listener — and it binds it
   **last, after provisioning**. `http.sock` is removed from the
   readiness path entirely.
2. **`http.sock` is a pure data plane**, proxied by the platform **only
   while the instance is `Ready`**. It may bind whenever (early is fine);
   its appearance carries no control meaning.
3. **`DARUDE_TEMPLATE_BUILD` and `.darude-provisioned` are deleted.** A
   template build is an ordinary cold start that the platform stops and
   seals at `session.sock` readiness. Apps run one flow; build-vs-instance
   knowledge stays entirely platform-side.
4. **Per-instance secrets live in `run/`, never `state/`**, referenced
   from `state/`-resident config via forgejo-style `*_URI` files. Because
   `run/` is never sealed, secrets are *never present* in a template —
   not scrubbed after the fact.

None of this merges the three sockets (see "Why not one socket"). It
sharpens their roles so each does one job.

## The three sockets, and why each stays

A running grain has up to three UDS in `<instance>/run/`. They are not
three of a kind — they are three planes:

| socket | binds | dials | direction | protocol | role |
|---|---|---|---|---|---|
| `session.sock` | grain (or its in-grain bridge) | platformd dials in, per `(principal, rights)` | ingress | capnp-rpc | **control plane** — handshake (= readiness + seal trigger), caps in/out, cross-grain RPC |
| `http.sock` | grain, or the static ingress bridge | platformd reverse-proxies in | ingress | HTTP/1 | **data plane** — browser bytes, proxied while `Ready` |
| `egress.sock` | platformd (forward proxy) | grain's egress bridge dials out | egress | CONNECT proxy | **outbound plane** — the grain's only path to the network |

The "different directions" are the security model, not accidental:

- **Ingress is platformd-initiated** so the platform owns connection
  lifecycle, per-session multiplexing, and identity injection (the
  `x-darude-*` headers on HTTP, the per-session `Principal` on RPC). The
  grain is a passive listener.
- **Egress is grain-initiated into a platform-owned proxy**, because the
  grain runs in an empty netns with no host network. The proxy is bound
  *before* the grain spawns; the grain reaches it only through the
  bind-mounted UDS. Flipping this direction breaks the no-host-network
  egress model.

### Why not one socket

`session.sock` and `http.sock` are both platformd-initiated ingress, so
"merge them" is the natural question. We don't, for two reasons that
survive the simplification:

- **Foreign apps don't speak capnp.** grist, forgejo, miniflux, hedgedoc
  serve plain HTTP on a TCP port; the static ingress bridge binds
  `http.sock` and forwards to that port. They need `http.sock` regardless
  of anything on the RPC plane, so a merge would only ever help native
  grains while keeping `http.sock` for the foreign ones.
- **They carry different protocols with different lifecycles** — short
  identity-stamped HTTP requests vs. long-lived per-principal capnp
  sessions. Multiplexing them onto one socket trades one file in a
  directory for protocol-demux in every native grain and a muddier
  reverse proxy.

The thing that made the two *feel* entangled was that `http.sock` did
double duty as a readiness signal **and** a data plane, and its readiness
half fired too early (below). Removing the readiness half is the
simplification; merging would re-entangle them.

## Readiness: the grain opens `session.sock` when it is actually ready

### The contract

> A grain signals readiness by binding `session.sock`. It binds it
> **last** — after first-boot provisioning is complete. The platform
> marks the instance `Ready` on `session.sock` appearance and proxies
> HTTP only while `Ready`.

This is already how the in-grain bridges behave: forgejo launches
`forgejo-bridge` (which binds `session.sock`) in step 7 of its
`start.sh`, *after* repo creation in step 6; grist launches `grist-bridge`
in step 5, *after* the doc bootstrap in section 4. So `session.sock` is
already bound post-provisioning — it is *already* grain-authoritative.
The only reason readiness was ever dishonest is that it **also** keyed on
`http.sock`, which the ingress bridge binds as soon as the app's TCP port
is up — before provisioning finishes.

### Supervisor change

Today the readiness task fires on `http.sock` **or** `session.sock`,
whichever appears first. The change: for a grain that serves RPC, fire on
`session.sock` only — `http.sock` existence no longer satisfies
readiness. A pure-HTTP grain with no cap surface (no `session.sock`)
keeps `http.sock` as its readiness signal; that is the lone exception,
and for it "bind `http.sock` after the app's port is up" already
suffices.

### Why this is honest for free

For every templated app, the in-grain bridge binds `session.sock` after
its loopback provisioning completes. So `Ready` now means "provisioned
and all planes up," with no extra signal. The `.darude-provisioned`
marker existed *solely* to express "provisioning done" because
`http.sock` (the old readiness signal) couldn't — and once readiness
moves to `session.sock`, that fact is encoded by the bridge launch order.
The marker has nothing left to say.

## HTTP is proxied only while `Ready`

This is the invariant that makes "`http.sock` may bind whenever" safe.

Today the HTTP path (`http.rs`) gates on socket existence: if `http.sock`
exists it proxies immediately with no readiness check; if it's missing it
calls `ensure_running` (which waits for `Ready`) then proxies. Once
`http.sock` is demoted to a data plane that can bind before provisioning,
proxying on its existence would forward a browser into a half-built
grain.

So the gate moves from **"`http.sock` exists"** to **"instance is
`Ready`"**:

- The warm fast-path reads `Ready` from the Send+Sync `SupervisorSnapshot`
  mirror (which already carries status), so a warm grain still pays no
  command round-trip.
- A not-yet-`Ready` grain routes through `ensure_running`, which already
  blocks on `Ready`. No new mechanism — a stricter predicate.

Two properties keep this clean:

- **No deadlock.** Grains self-provision over **loopback**, not through
  the platform's `http.sock` (grist: `curl 127.0.0.1:8484`; forgejo:
  `curl 127.0.0.1:3000`). Gating the platform proxy on `session.sock`
  never blocks the provisioning chain — the bridge binds `session.sock`
  *after* that loopback work, and only then does browser traffic flow.
- **Pure-HTTP grains unaffected.** With no `session.sock`, `Ready`
  resolves to `http.sock` for them — identical to today.

> **Invariant:** `http.sock` is a data plane proxied only while the
> instance is `Ready`; `session.sock` readiness is the gate.

## One startup flow: delete build mode and the marker

`DARUDE_TEMPLATE_BUILD` was doing two unrelated jobs. Only one belonged
to the app, and it is removed:

- **Platform-side build orchestration** — a synthetic, never-persisted
  instance row; caps withheld (no grant rows for the synthetic id);
  egress forced off; a longer readiness budget; SIGTERM → seal. This is
  driven by the supervisor's `template_builds` set, **not** the env var,
  and it is legitimately the platform's business. **Kept, unchanged.**
- **App-side branching on the env var** — touching the marker, and
  scrubbing secrets. **Deleted.** With readiness on `session.sock` the
  marker is gone, and with secrets in `run/` (below) the scrub is gone.

The result is a single app flow, identical for cold start, clone boot,
and template build:

1. Boot. Generate per-instance secrets into `run/` (below).
2. Provision **if absent** — the idempotency apps already have
   (`if [ ! -s "$DOC_ID_FILE" ]`, `migrate` as a version check, a
   `409 already exists` on repo create). A clone finds the work done and
   no-ops; a cold boot does it for real.
3. Bind `session.sock` (launch the in-grain bridge) → `Ready`.
4. Serve until SIGTERM; trap it, flush datastores, exit 0.

The platform decides whether to seal what comes out. The app never knows
which case it is in. (The build still runs capless and egressless by
construction — authority is *unavailable*, not policy-suppressed — so the
flow being identical doesn't weaken the template's security story; see
`grain-templates.md`.)

The seal is then: drive a normal start, wait for `Ready` (= `session.sock`,
which for these apps means provisioned), SIGTERM through the hibernation
path, require a clean exit-0 stop, **scrub declared secret paths if any
are still under `state/`** (belt-and-suspenders; with `*_URI` there are
none), seal `state/`. The clean stop is the *capture* mechanism (you
cannot consistently copy a live Postgres/SQLite) and is unchanged from
`grain-templates.md`.

## Secrets: `state/` vs `run/` *is* the template boundary

The platform already gives each instance two dirs:

- **`state/`** — persistent, **sealed into the template** = the
  shareable, package-generic provisioned data (the repo, the home DB, the
  constant namespace account).
- **`run/`** — per-instance, **never sealed**, cleared each boot = the
  ephemeral plane (sockets, pidfiles, and — the point — secrets).

A per-instance secret only ever lands in a template if the app writes it
into `state/`. The fix is to write secret **values** into `run/` and keep
only a **reference** in `state/`-resident config.

There is no tension with "no instance authority before the handshake":
that rule forbids the *platform* from delivering per-instance **authority**
pre-handshake. A grain **self-generating** per-instance **entropy** at
boot is not platform-delivered authority — it is local randomness, and it
is fine. Each clone mints its own secret into `run/` on first boot.

### Worked example: forgejo (`*_URI`)

forgejo today generates `SECRET_KEY` and `INTERNAL_TOKEN` on first boot
and writes them **inline** into `app.ini`, which lives under `state/` —
so a naive seal bakes a **shared** secret into every clone, which is why
the build-mode TERM trap deletes `app.ini` before sealing.

What those secrets actually protect in our locked-down config:

- **`SECRET_KEY`** — forgejo's AES key for at-rest fields: 2FA secrets,
  login-source secrets, mirror/migration credentials. Our config has
  **none** of those (proxy-auth only, no login sources, `OFFLINE_MODE`,
  `egress:false`), so it encrypts nothing that is ever written.
- **`INTERNAL_TOKEN`** — bearer token the git hook binary uses to call
  back into the web server's `/api/internal/*` on every push. This one is
  **live**, but it is **loopback within a single grain**, and forgejo
  reads it from config at hook-exec time (not baked into repo hooks), so
  it can differ per-instance/per-boot with no consequence.
- **`[oauth2] JWT_SECRET`** — signs OAuth2-provider and LFS tokens; both
  disabled here, so it signs nothing. forgejo self-writes it on first
  run, which is the only reason the scrub deleted the whole file.

The platform side (`forgejo-bridge`, `forgejo-git-shim`, the authz patch)
uses **none** of these — it authenticates purely via `X-Darude-Username` /
`X-Darude-Permissions` forward-auth. So the platform's trust in the grain
does not ride on these secrets at all.

The change:

```ini
[security]
SECRET_KEY_URI     = file:/darude/run/forgejo-secret-key
INTERNAL_TOKEN_URI = file:/darude/run/forgejo-internal-token

[oauth2]
ENABLE = false        ; provider unused; stops JWT_SECRET from materializing
```

`start.sh` writes those two run-dir files at the **top of boot**, before
`forgejo web` — so the secret exists before the process needs it, is
per-instance (run-dir is per-instance), and is excluded from the template
(run-dir is never sealed). No env-var branch, no scrub, no shared key, and
the secret is *never present* in the template rather than scrubbed out.

*To verify against the pinned forgejo build:* that `SECRET_KEY_URI` /
`INTERNAL_TOKEN_URI` with the `file:` scheme are honored and take
precedence over inline keys. If they were not supported, the fallback is
to **share** the key deliberately — legitimate here, since (per the
analysis above) nothing the secret protects crosses a grain boundary and
the platform assumes no in-grain encryption. That fallback trades a
structural guarantee ("not present") for a conditional one ("unreachable
while isolation holds"), so `*_URI` is preferred.

### Worked example: grist, miniflux, hedgedoc

- **grist** generates no entropy secret of its own that needs sharing;
  its provisioning is the doc/workspace bootstrap, which is package-
  generic and *belongs* in the template (`state/`). It already self-
  provisions over loopback and binds `session.sock` (the bridge) last, so
  it needs only the readiness/marker changes, no secret move.
- **miniflux** has no self-generated secret (Postgres `system_identifier`
  is a benign non-secret residual, already accepted in
  `grain-templates.md`). Readiness/marker changes only.
- **hedgedoc**'s throwaway session-signing secret is the same move as
  forgejo's: generate into `run/`, reference from `state/` config. Each
  instance gets its own, so there is no shared cookie-forging key — the
  current "throwaway secret in build mode" branch is replaced by "secret
  in `run/`," no build-mode knowledge needed.

## What stays exactly as it is

- **The clean-SIGTERM-then-seal capture.** You cannot snapshot a live
  datastore; the graceful stop (entrypoint traps TERM, flushes, exits 0;
  supervisor delivers TERM to the grain entrypoint, not the bwrap/runsc
  monitor) is unchanged and load-bearing. Readiness is the seal
  *trigger*; the clean stop is the *capture*.
- **Platform-side build orchestration** — synthetic row, withheld
  caps/egress, longer readiness budget, single-flight per digest, fail-
  loud on a dirty stop. Unchanged.
- **`egress.sock`** and the forward-proxy model. Untouched.
- **The three-socket topology.** Kept; only `http.sock`'s readiness role
  is removed.

## Build order

```text
1. Supervisor: readiness fires on session.sock only for RPC grains
   (http.sock dropped from the readiness path). Pure-HTTP grains keep
   http.sock readiness.
2. HTTP dispatch: gate proxying on Ready (read from the snapshot mirror)
   instead of http.sock existence. Warm fast-path preserved.
3. forgejo: move SECRET_KEY / INTERNAL_TOKEN to run-dir *_URI files,
   disable the oauth2 provider; delete the build-mode branch, the marker
   touch, and the app.ini scrub. (First vertical slice — proves
   "secrets in run/ ⇒ build mode and the marker both disappear.")
4. grist / miniflux / hedgedoc: delete build-mode branches + marker
   touches; hedgedoc's session secret → run/. Verify clones still skip
   provisioning and builds still seal at session.sock readiness.
5. state_templates.rs: drop the .darude-provisioned wait; seal at Ready.
   Remove DARUDE_TEMPLATE_BUILD from the injected env. Keep an optional
   declarative seal-time scrub for any state/-resident secret an app
   can't move (none expected after step 3/4).
6. Reconcile docs: fold the stale "bind http.sock early" / "defer the
   socket" passages in grain-templates.md and the app start.sh comments
   into this note's model.
```

## Security invariants (delta from `grain-templates.md`)

1. **`http.sock` is proxied only while `Ready`** (= `session.sock` for RPC
   grains). Early/whenever `http.sock` binding never exposes a
   half-provisioned grain.
2. **Per-instance secrets live in `run/`, never `state/`** — so they are
   *never present* in a template, by construction, not by scrub. An app
   that cannot move a secret out of `state/` either shares it
   deliberately (justified per app) or is caught by the optional seal-time
   scrub; neither requires an app-side build branch.
3. Everything in `grain-templates.md` still holds: builds run capless and
   egressless; templates are immutable, platform-owned, content-digest
   keyed; failure fails the launch loudly; seal only after a clean
   exit-0 stop.
