# Isolation tiers: gVisor by default, bwrap by admin grant

**Status:** design note. The gVisor launcher is de-risked by two spikes:
`platformd-rs/spikes/gvisor-bootstrap/` (raw `--host-uds` + capnp-rpc
mechanics) and `platformd-rs/crates/gvisor-session-spike/` (the **real**
`session_bootstrap` + `llm.chat.v1` through an unmodified `llm-fake` grain
under runsc). Step 3 below — `darude_sandbox::build_oci_config` — is
**implemented** (`crates/sandbox/src/lib.rs`) and exercised by that spike;
the rest is still a plan.

## Motivation

Darude is moving from a first-party-only catalog to **untrusted users
deploying their own grains**. bwrap (namespaces + seccomp, *shared host
kernel*) is the right floor for cooperative first-party code but not for
hostile code: a kernel LPE escapes it. gVisor/runsc (an intercepting
userspace kernel) gives a second boundary at a compat/perf cost.

We keep **both**. The decision is which sandbox a given package runs under,
and the governing rule is a **fail-safe default**:

> Every package runs under **gVisor** unless an **admin** has explicitly
> granted it a privileged (host-kernel) tier. The grant is keyed to the
> package's content, audited, and revocable — exactly like a capability.

Nothing an app author writes can change its own tier. There is no manifest
"request"; the admin alone decides.

## Tiers

| tier | launcher | kernel boundary | who gets it |
| --- | --- | --- | --- |
| `gvisor` *(default)* | `runsc run` + generated OCI bundle (see spike) | userspace kernel (Sentry) | **everything, unless granted otherwise** |
| `bwrap` | `build_bwrap_argv` + `bwrap` (today's process path) | shared host kernel | admin-granted, for compat/perf |
| `compose` | `podman unshare -- bwrap …` (today's compose path) | shared host kernel + host net | admin-granted; compose can't run under gVisor at all |

`bwrap` and `compose` are both **privileged**: they hand the package the
host kernel (and, for compose, host networking — the existing residual).
They are gated by the *same* admin grant. The package's `RuntimeSpec`
(`Command` vs `Compose`, in `crates/platformd/src/manifest.rs`) already
determines bwrap-vs-podman; the grant only authorizes "this package may use
its host-kernel runtime instead of gVisor." A granted `Command` package
runs under bwrap; a granted `Compose` package runs under podman; an
*ungranted* `Compose` package does not run (compose has no gVisor path —
fail safe, loud).

## Identity: grant the digest, never the name

The single most important rule. An untrusted author controls their
manifest — `id`, name, everything — so the grant must key on something they
cannot forge and the admin controls: the **package content digest**.

`app_packages` today has `resolved_commit` (git-ref based, and not every
package is from git). Add a stable content hash:

```sql
-- migration 0022_package_content_digest.sql
ALTER TABLE app_packages ADD COLUMN content_digest TEXT;  -- sha256 of the
-- resolved package tree / artifact; the forgery-resistant identity an admin
-- grant references. Backfilled for existing packages.
```

A privileged grant references `content_digest`, not `app_packages.id` and
not the manifest `id`. When a package updates, its digest changes, so it
**falls off** the grant until re-approved (see ops trade-offs).

## Control plane: a privileged-isolation grant table

Mirror the `capabilities` pattern (grant row + `revoked_at` soft-revoke +
audit). Admin-managed, platform-owned, no grain can reach it.

```sql
-- migration 0023_privileged_isolation.sql
CREATE TABLE privileged_isolation (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- the package this grant authorizes
  tier            TEXT NOT NULL,        -- 'bwrap' | 'compose'
  reason          TEXT NOT NULL,        -- admin's justification (shown in UI/audit)
  granted_by      TEXT NOT NULL,        -- admin user id
  created_at      INTEGER NOT NULL,
  revoked_at      INTEGER               -- set on revoke; next launch falls back to gVisor
);
CREATE INDEX idx_privesc_digest ON privileged_isolation(content_digest)
  WHERE revoked_at IS NULL;
```

Grant and revoke each emit an `audit_events` row (it's a security-relevant
admin action — the same stream caretaker calls and egress connections write
to), so "who downgraded what, when, and why" is in the log.

## Supervisor: tier selection

One pure function, defaulting to gVisor, consulted at spawn. Plugs in at
`supervisor.rs` where the launcher is chosen today (the `build_bwrap_argv` /
`podman unshare -- bwrap` / `bwrap` fork around lines 520–565):

```rust
enum Tier { Gvisor, Bwrap, Compose }

fn select_tier(broker: &Broker, pkg: &AppPackage, runtime: &RuntimeSpec) -> Tier {
    // Fail safe: no grant (or unparsable / revoked) => gVisor.
    let granted = broker.privileged_grant_for(&pkg.content_digest); // None if absent/revoked
    match (runtime, granted) {
        (RuntimeSpec::Compose { .. }, Some(Tier::Compose)) => Tier::Compose,
        (RuntimeSpec::Compose { .. }, _)                   => /* refuse to launch:
            compose has no gVisor path and isn't granted — loud error, not a downgrade */,
        (_, Some(Tier::Bwrap))                             => Tier::Bwrap,
        _                                                  => Tier::Gvisor,   // the default
    }
}
```

Then dispatch:

- `Tier::Gvisor` → new `darude_sandbox::build_oci_bundle(&SandboxSpec) ->
  Bundle` sibling (lifted from the spike: readonly rootfs + bind-mounted run
  dir, `--network=none`, `--host-uds`), launched via `runsc run`.
- `Tier::Bwrap` → today's `build_bwrap_argv` + `bwrap`.
- `Tier::Compose` → today's `podman unshare -- bwrap …`.

`SandboxSpec` (the existing `crates/sandbox` input — state dir, run dir,
egress, unshare_net) is **tier-agnostic**: the same spec drives either
launcher. That keeps the grain ABI identical across tiers (same sockets,
same `session_bootstrap`), so moving a package between tiers is transparent
to the app — a pure ops decision.

## Admin surface (shell)

A new admin-only panel (`user.is_admin`, as the existing admin routes in
`http.rs` already gate):

- **Packages**, each showing: current effective tier, `content_digest`,
  and whether it's running under gVisor or a privileged tier *right now*.
- **Grant / revoke** a privileged tier for a digest, with a required reason
  (audited). Revoke takes effect on next launch.
- A standing **"privileged packages" count** surfaced like other authority
  in the shell — because the health signal for this whole design is *that
  number staying small*. A large privileged list silently rebuilds
  "everything is trusted."

## Ops trade-offs (decide deliberately)

- **Update = re-approval.** Digest-keyed grants mean a package *falls off*
  the list when it updates. This is a feature (privileged packages get
  re-reviewed on every change) with a friction cost (admin toil). Lean into
  it; make re-approval one click and show a "was granted at digest X, now
  Y" diff.
- **Discover the need by breakage, not by privilege.** A package that needs
  bwrap but isn't granted runs under gVisor and may malfunction. That's a
  loud, safe failure the admin sees and can act on — never a silent
  downgrade.
- **Revoke is cheap and safe.** Remove the grant → next launch is gVisor.
  If the app then breaks, you've learned it genuinely needed the host
  kernel; if it doesn't, the grant was unnecessary.

## Non-goals / invariants

- **No manifest request.** The tier is admin state only; manifests never
  influence it. (Decided: simpler, and removes a forgeable input.)
- **Default is always the stronger sandbox.** Any ambiguity — missing
  digest, unparsable grant, revoked grant, unknown package — resolves to
  gVisor.
- **The capability layer is unchanged.** Broker, caretakers, the membrane,
  the http/egress proxies sit above the launcher and don't know which tier
  ran. This note is only about the isolation primitive underneath the cap
  socket.

## Rollout gate

Flipping the default to gVisor is itself gated, because runsc isn't yet a
provisioned dependency in dev/CI and the in-supervisor launch path isn't
e2e-proven inside platformd (only the standalone spikes are). So:

- **`DARUDE_DEFAULT_ISOLATION`** (default `bwrap`) — until set to `gvisor`,
  the supervisor keeps the exact legacy bwrap/compose behavior and never
  touches runsc. With `gvisor`, `select_tier` + the whitelist govern.
- **`DARUDE_RUNSC`** / **`DARUDE_RUNSC_PLATFORM`** (default `systrap`) /
  **`DARUDE_RUNSC_IGNORE_CGROUPS`** — runsc binary + platform + the
  cgroup-v2 knob (a real host with cgroup-v2 leaves it off so limits apply).

The gVisor launch path is intentionally narrow today: a single
self-contained binary grain, no egress. Egress (the bind-mounted proxy UDS
under `--network=none`) and node/multi-file runtimes are refused, not run
wrong.

## Build order

1. ✅ `content_digest` on `app_packages` — migration 0022 + broker
   `set_package_content_digest` / `content_digest_for_package`, **computed at
   install** (`install::manifest_content_digest`, unit-tested).
2. ✅ `privileged_isolation` table (migration 0023) + broker
   `grant_/revoke_/privileged_tier_for_digest` with audit emission, mirroring
   the capabilities-grant code (unit-tested).
3. ✅ `darude_sandbox::build_oci_config` + `runsc_global_flags` — done in
   `crates/sandbox/src/lib.rs` (unit-tested; exercised end-to-end by
   `crates/gvisor-session-spike`).
4. ✅ `select_tier` + dispatch at the launcher fork in `supervisor.rs`
   (`build_gvisor_command` + `stage_binary_rootfs`), behind the
   `DARUDE_DEFAULT_ISOLATION` gate. **Proven inside a running platformd** by
   `scripts/e2e-gvisor-rs.sh` (launches the real llm-fake grain under
   `tier=Gvisor`, asserts the real `session_bootstrap` completes). runsc is
   provisioned by `scripts/setup-ubuntu.sh`. Remaining: flip the *default*
   once the catalog runs under gVisor (needs the step-6 items).
5. ✅ Admin shell panel — `GET/POST /api/admin/isolation[/grant|/revoke]`
   + the dashboard "isolation" tab (list / grant / revoke / count).
6. Rootless runsc, enforced OCI resource limits on a cgroup-v2 host,
   egress-UDS parity under `--network=none`, node/multi-file runtimes.
```
