# Isolation tiers: gVisor by default, bwrap by admin grant

**Status:** implemented and **rolled out — gVisor is the default.** The gVisor
launcher was de-risked by two spikes: `platformd-rs/spikes/gvisor-bootstrap/`
(raw `--host-uds` + capnp-rpc mechanics) and
`platformd-rs/crates/gvisor-session-spike/` (the **real** `session_bootstrap`
+ `llm.chat.v1` through an unmodified `llm-fake` grain under runsc). All ten
build-order steps are wired and tested — control plane (1–2), launcher and
resolver (3–4), admin panel (5), multi-arg / workspace-binary runtimes (6),
proxied egress (7), rootless runsc (8), cgroup-v2 limit enforcement (9), and
single-OCI-image packaging (10) — and the operational rollout is done: runsc
(plus `skopeo`/`umoci` for image packaging) is provisioned in dev
(`scripts/setup-ubuntu.sh`), CI (`ci.yml`), and the deploy image
(`deploy/Dockerfile`); the catalog e2es run under gVisor; and the platform
default is the gVisor trust class with `DARUDE_DEFAULT_ISOLATION=bwrap` as the
explicit legacy opt-out (see "Rollout gate", below).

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

## Two axes: trust class × packaging → runtime

Isolation is **not** a single "tier" enum. It's the product of two
independent axes, owned by different parties, that the platform combines
into a concrete runtime (`darude_sandbox::{TrustClass, Packaging, Runtime,
resolve}`):

- **Trust class** — the *admin's* choice, the isolation axis.
  `Gvisor` (userspace kernel, the fail-safe default) or `HostKernel`
  (shared kernel, granted per content digest). `TrustClass::from_grant`
  maps any host-kernel grant — `"host-kernel"`, or the legacy
  `"bwrap"`/`"compose"` aliases — to `HostKernel`; absent/unknown → `Gvisor`.
- **Packaging** — the *author's* choice, declared in the manifest.
  `Binary` or `Image` (both **single-container**: one OCI bundle, run
  directly; they differ only in where the rootfs comes from) or `Compose`
  (**multi-container**: needs an orchestrator). A single `Image` takes the
  *same direct-bundle runtime* as `Binary` — never the compose path.

`resolve(class, packaging)` is **total** — every cell maps to a concrete
`Runtime`; whether a cell is *wired* in the supervisor is separate:

| | `Binary` | `Image` (single) | `Compose` (multi) |
| --- | --- | --- | --- |
| **HostKernel** (granted) | `Bwrap` ✅ | `Crun` ✅ | `PodmanCrun` ✅ |
| **Gvisor** (default) | `Runsc` ✅ | `Runsc` ✅ | `PodmanRunsc` ⏳ |

✅ wired today; ⏳ resolves but the supervisor refuses with a clear "not yet
wired" error (compose-under-gVisor `PodmanRunsc` is the last follow-up). The
host-kernel single-image cell `Crun` is now wired: an image grain at
`HostKernel` (a digest-granted package, or everything under the legacy
`DARUDE_DEFAULT_ISOLATION=bwrap` opt-out) runs by `crun` on the real kernel —
`build_crun_command`, same image ABI as the gVisor path but a per-instance
reflink-or-copy of the rootfs (no gVisor overlay) and a single-uid user
namespace for rootless. Unit-tested (`rootless_userns_adds_single_uid_map`),
e2e `scripts/e2e-crun-rs.sh` (self-skips where crun can't run, e.g. hybrid
cgroups). Single-image **under gVisor** (`Runsc`) is now
wired: a `runtime: image` grain's OCI image is pulled + unpacked to a shared,
digest-cached rootfs (`stage_image_rootfs`), launched read-only behind a runsc
overlay (`gvisor_oci_spec_image` + `--overlay2=root:memory`), with only the run
+ state dirs bound in. Proxied **egress** works via a statically linked (musl)
`darude-egress-bridge` bound into the image as the entrypoint (the glibc bridge
can't be assumed to run in a foreign rootfs) — same mediated, audited per-grain
proxy as every other tier.

The key properties: **nothing an author controls picks the trust class, and
nothing the admin controls picks the packaging** — the admin grants
`HostKernel`, the author declares the shape, and the *platform* derives
which of bwrap / crun / runsc / podman actually runs. "bwrap" is therefore
not a thing anyone selects; it's just the `(HostKernel, Binary)` cell — the
lightweight fast path for a trusted single binary. An ungranted `Compose`
resolves to `PodmanRunsc` (its intended gVisor runtime), which is refused
until wired — fail safe, loud, never silently host-kernel.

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

## Supervisor: resolving the cell

At spawn the supervisor derives the two axes and calls the pure
`resolve(class, packaging)` (implemented in `crates/sandbox/src/lib.rs`),
then dispatches on the concrete `Runtime`:

```rust
// Author axis (manifest): compose => multi-container, image => single OCI
// image, else a single host binary.
let packaging = if is_compose { Packaging::Compose }
                else if is_image { Packaging::Image }
                else { Packaging::Binary };

// Admin axis: gVisor by default, governed by the digest-grant whitelist.
// Only the explicit legacy opt-out (DARUDE_DEFAULT_ISOLATION=bwrap) makes
// everything HostKernel. Fail safe: absent/unknown grant => Gvisor.
let class = if darude_sandbox::gvisor_default(env) {
    let digest  = broker.content_digest_for_package(&pkg)?;
    let granted = broker.privileged_tier_for_digest(digest.as_deref())?;
    TrustClass::from_grant(granted.as_deref())
} else {
    TrustClass::HostKernel
};

match resolve(class, packaging) {
    Runtime::Bwrap       => /* build_bwrap_argv + bwrap          (wired) */,
    Runtime::PodmanCrun  => /* build_bwrap_argv + podman unshare (wired) */,
    Runtime::Runsc       => /* build_gvisor_command + runsc run  (wired:
                              binary rootfs over host /usr, OR an unpacked
                              image rootfs for Packaging::Image) */,
    Runtime::Crun        => /* build_crun_command + crun         (wired) */,
    Runtime::PodmanRunsc => /* refuse: compose-under-gVisor not yet wired */,
}
```

`resolve` is total and pure (unit-tested); the supervisor owns which cells
are *implemented*. Under the legacy opt-out `class = HostKernel` for all,
so binary→`Bwrap` and compose→`PodmanCrun` — identical to the pre-resolver
code.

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

The gate has **flipped**: the default is gVisor. The knobs:

- **`DARUDE_DEFAULT_ISOLATION`** (default `gvisor`) — by default
  `resolve(class, packaging)` + the digest-grant whitelist govern. Setting
  `bwrap` (or `hostkernel`/`host-kernel`) opts the whole platform back into
  the legacy everything-host-kernel behavior and never touches runsc — the
  dev fast path, and the escape hatch for hosts where runsc can't run.
  Fail-safe parsing (`darude_sandbox::gvisor_default`): unset, `gvisor`, or
  any unrecognized value all mean gVisor — ambiguity never resolves to the
  weaker sandbox.
- **`DARUDE_RUNSC`** / **`DARUDE_RUNSC_PLATFORM`** (default `systrap`) /
  **`DARUDE_RUNSC_IGNORE_CGROUPS`** — runsc binary + platform + the cgroup
  override. The cgroup knob now **auto-detects**: unset, the supervisor probes
  for a writable, delegated cgroup-v2 subtree and enforces the limits if one
  exists, else falls back to `--ignore-cgroups` (graceful, not a hard fail).
  `1`/`0` forces ignore/enforce.
- **`DARUDE_RUNSC_ROOTLESS`** — force runsc's unprivileged-userns mode on/off.
  Unset, the supervisor derives it from platformd's effective uid (non-root →
  rootless), so the *normal* deployment — platformd as a service user — is
  rootless without any knob. A gofer/sentry escape then lands as that
  unprivileged uid, not root.

The gVisor launch path now mirrors bwrap's view of a grain: the host `/usr`
is bound read-only behind the merged-usr symlinks (so interpreters and shared
libs resolve), the workspace is bound read-only at `/darude/workspace`, the
cwd is the grain's app dir, and the manifest's extra `binds` come along — so a
grain's `command`, single-binary or multi-arg (e.g. `[java, -cp, dist, Main]`,
`[/bin/bash, ./start.sh]`), runs unmodified. Proxied egress works too: the
`darude-egress-bridge` listens on `127.0.0.1` (gVisor's netstack `lo`, up under
`--network=none`) and splices to the host forward-proxy UDS via
`--host-uds=all`, so an egress grain reaches the network only through the same
mediated, audited proxy it does under bwrap. And it runs rootless: when
platformd is non-root the supervisor passes `--rootless`, so runsc remaps into
an unprivileged userns (host uid → root inside) — proven end-to-end with
platformd dropped to a service user. And the OCI resource limits are enforced
wherever the host can: the supervisor probes for a writable, delegated
cgroup-v2 subtree, nests the grain's cgroup under it (`cgroupsPath`), and drops
`--ignore-cgroups`; on a host without one (legacy v1, or rootless without
`Delegate=yes`) it falls back to `--ignore-cgroups` so the launch degrades to
limit-less rather than hard-failing. So the whole gVisor tier is functionally
complete and is the shipped default: runsc is provisioned in dev/CI and the
deploy image, the catalog e2es run under it, and only the explicit
`DARUDE_DEFAULT_ISOLATION=bwrap` opt-out reaches the legacy host-kernel path.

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
4. ✅ `resolve(class,packaging)` + dispatch at the launcher fork in `supervisor.rs`
   (`build_gvisor_command`), behind the `DARUDE_DEFAULT_ISOLATION` gate.
   **Proven inside a running platformd** by `scripts/e2e-gvisor-rs.sh`
   (launches the real llm-fake grain under `runtime=Runsc`, asserts the real
   `session_bootstrap` completes). runsc is provisioned by
   `scripts/setup-ubuntu.sh`. The default has since flipped to gVisor
   (`darude_sandbox::gvisor_default`); `DARUDE_DEFAULT_ISOLATION=bwrap` is
   the explicit legacy opt-out.
5. ✅ Admin shell panel — `GET/POST /api/admin/isolation[/grant|/revoke]`
   + the dashboard "isolation" tab (list / grant / revoke / count).
6. ✅ Multi-arg / workspace-binary runtimes — `build_gvisor_command` +
   `gvisor_oci_spec` give a grain the same view bwrap does (host `/usr` ro
   behind the merged-usr symlinks, workspace ro at `/darude/workspace`, app-dir
   cwd, `$PATH`-resolved argv[0], manifest `binds`, PATH/HOME/NODE_PATH
   defaults), so any `command` grain — single binary or multi-arg — runs
   unmodified. Unit-tested (`gvisor_oci_spec`, `stage_usr_rootfs`) and asserted
   end-to-end by `scripts/e2e-gvisor-rs.sh` (the generated OCI bundle carries
   the bwrap-parity binds).
7. ✅ Egress parity under gVisor — `build_gvisor_command` no longer refuses a
   proxied-egress grain; the `darude-egress-bridge` listens on netstack `lo`
   (`--network=none`) and splices to the host forward-proxy UDS
   (`--host-uds=all`), and `gvisor_oci_spec` binds the host trust store for the
   grain's end-to-end TLS. Unit-tested (`gvisor_spec_egress_binds_host_trust_store`)
   and proven end-to-end by `scripts/e2e-gvisor-rs.sh` (the real web-fetch grain
   reaches ready under runsc inside its bridge, handshakes, and its bundle wires
   bridge → egress.sock → `/etc/ssl`). The bridge is a single **static (musl)**
   binary shared by every tier (it must run inside an image rootfs too; a static
   link also runs over host /usr, so binary/bwrap grains use the same artifact)
   — built by `scripts/build-egress-bridge-static.sh`, wired into `pnpm build` /
   `dev-setup.sh` / CI; the supervisor refuses any bridged grain loudly if it's
   missing.
8. ✅ Rootless runsc — the supervisor derives `--rootless` from platformd's
   effective uid (non-root → on; `DARUDE_RUNSC_ROOTLESS` overrides), so runsc
   remaps into an unprivileged userns via a single-uid `/proc/self/uid_map` (no
   `/etc/subuid` ranges, no `newuidmap` helper). Unit-tested
   (`runsc_flags_realize_the_isolation_model`) and proven end-to-end by
   `scripts/e2e-gvisor-rs.sh`, which drops platformd to a service user and
   asserts the grain (incl. egress) runs `--rootless`.
9. ✅ Enforced OCI resource limits — the supervisor's `cgroup2_enforceable`
   probes for a unified cgroup-v2 hierarchy whose subtree platformd may write
   (a systemd slice with `Delegate=yes`, or root on a complete cgroup2 host)
   and that delegates the memory+pids controllers. When present it sets the OCI
   `cgroupsPath` to nest the grain's cgroup under platformd's own and drops
   `--ignore-cgroups` (limits bite); when absent it keeps `--ignore-cgroups` so
   the launch degrades gracefully instead of hard-failing. `1`/`0` forces
   either way. Unit-tested (`cgroup2_enforceable_*`, `oci_config_cgroups_path_*`)
   and the graceful fallback is asserted by `scripts/e2e-gvisor-rs.sh`; actual
   enforcement is gVisor's contract on a delegated cgroup-v2 host (not the CI
   container, whose cgroup layout is incomplete).

10. ✅ Image packaging under gVisor (`(Gvisor, Image) → Runsc`) — a
    `runtime: image` manifest variant (`RuntimeSpec::Image { image, archive,
    command, port }`), `Packaging::Image` selection, `stage_image_rootfs`
    (`skopeo copy` → **digest-verify against the pin** → `umoci unpack`, cached
    at `<data>/runsc/images/<digest>/` and shared read-only), and
    `gvisor_oci_spec_image` (image rootfs as root,
    overlay-writable via `--overlay2=root:memory`, no host `/usr`/workspace
    binds, `HOME`/XDG → the persistent state dir). Unit-tested
    (`parses_image_runtime`, `image_spec_*`, `runsc_flags_realize_the_isolation_model`).
    **Proxied egress works:** the shared static grain bridge (step 7) is bound
    into the image and run as the entrypoint, so an image grain reaches the
    network only through the same mediated, audited per-grain proxy as every
    other tier — the image carries its own CA trust store, so no host `/etc` is
    bound. **HTTP ingress works:** a foreign app
    that serves HTTP on a TCP port (declared as `runtime.port`) doesn't bind
    `$DARUDE_HTTP_SOCKET` itself, so the same bridge — extended with an
    `--http-sock`/`--http-to` mode (the mirror of egress: UDS→TCP) — binds the
    socket and forwards to the app's port, binding it only once the app's port
    is up so the readiness signal tracks the app. One bridge process (PID 1)
    carries egress, ingress, and signal relay. Unit-tested
    (`splice_duplex_pumps_both_ways`).

    **Install model — local archive by default, no control-plane egress.** The
    image bytes come from `runtime.archive` (a path under the app dir to an OCI
    archive/layout that ships with the app); `stage_image_rootfs` copies from
    there, so the control plane makes *no* outbound connection — the
    single-node, air-gap-friendly path. A registry pull of `image` is the
    fallback, **off by default** (it gives the control plane ambient egress,
    outside the per-grain proxy) and enabled with `DARUDE_ALLOW_REGISTRY_PULL=1`
    (proxying that pull is a follow-up). Either way the staged manifest digest
    is **verified against the `@sha256:` pin, fail-closed** — so we run exactly
    the bytes the manifest names (the identity an admin grants a tier against),
    regardless of source. Unit-tested (`oci_copy_source_picks_transport_by_kind`,
    `read_oci_index_digest_reads_manifest_digest`).

    **Uploading a package.** `POST /api/apps/upload` (admin-only) takes a
    tar(.gz) of the app dir — `darude.app.yaml` + the `runtime.archive` image +
    any state templates at the tar root. The body is streamed to disk (a
    multi-GB image doesn't buffer in memory), extracted into the platform's
    **data dir** (`<data>/packages/<id>/`, which the control plane owns and can
    write — unlike the possibly read-only workspace), and installed via
    `install_app_external`, which is restricted to self-contained **image**
    packages (a `command`/`compose` grain resolves files relative to the
    workspace, so it stays in-tree). So a package + its image install in one
    upload, with no registry and no workspace write. Unit-tested
    (`external_install_requires_image_grains`).

    **Proven end-to-end** by `scripts/e2e-gvisor-rs.sh`: it builds a real local
    OCI image (umoci, no registry) from a static busybox httpd, **uploads the
    package as a tarball** to `/api/apps/upload`, and asserts it installs
    (external, image-only), stages from the archive + digest-verifies, reaches
    ready under runsc, its bundle has the image-rootfs shape + unified bridge,
    and a live request through `http.sock` is served by busybox inside the
    image. **Remaining for a useful image grain:** reading the image's own
    CMD/WORKDIR (the manifest states argv + port explicitly for now).
    Devcontainer-as-image build is a further follow-up.

    **Packing a binary into an image (no Docker).** `scripts/pack-oci.sh`
    turns a binary into an OCI archive with umoci + skopeo — daemonless, no
    Dockerfile. For a *static* binary the result is a `FROM scratch` image
    (rootfs = the binary), so a first-party grain images at ~its binary size
    with no base-layer weight: `llm-fake` static-musl packs to a 1.2 MB archive
    / 2.7 MB rootfs (vs. the 4.5 MB glibc binary), needs no host `/usr`, and
    runs host-kernel under crun (or gVisor) at ~bwrap speed. Proven by the
    `e2e-gvisor-rs.sh` A/B: the *same* grain, binary vs. packed scratch image,
    both reach ready and complete the `llm.chat.v1` `session_bootstrap`. This is
    the path for moving the catalog off `runtime: command` onto images without a
    container-build pipeline or per-grain base images.

    **First-party catalog ported to images.** The first-party grains
    (`basic-chat`, `llm-enforcer`, `llm-router`, both LLM providers,
    `web-search`, `cap-echo`, and the `agent` cluster's grains) now ship as
    `runtime: image` with an **un-pinned** local archive: their binary changes
    every build, so the checked-in manifest carries no digest pin — instead
    `stage_image_rootfs` *discovers* the digest from the locally-built archive
    (first-party, trusted; the pin/verify path remains for uploads + registry).
    `scripts/pack-first-party.sh` builds each grain static-musl and packs its
    archive (a gitignored build artifact; `pnpm build`, `dev-setup.sh`, and CI
    run it; needs `musl-tools` for the sqlite/ring C deps). Exceptions kept as
    `runtime: command`: `code-exec` (Monty/Python doesn't build static-musl) and
    the hidden e2e fixtures `llm-fake` (binary-path probe) + `web-fetch`
    (binary-egress probe). Consequence — **image grains run under crun/runsc,
    not bwrap**, so the imaged catalog needs the gVisor gate (or crun where it
    works); `dev-setup.sh` and the chat-chain e2es default
    `DARUDE_DEFAULT_ISOLATION=gvisor`. A native imaged grain (e.g. `basic-chat`)
    still binds `$DARUDE_HTTP_SOCKET` itself — ingress-bridging is keyed on a
    declared `runtime.port` (foreign TCP apps), not on having http routes.
    Verified end-to-end: `e2e-mvp-rs.sh` runs the imaged `basic-chat`+`enforcer`
    membrane chain under runsc, and `e2e-gvisor-rs.sh` boots the seeded
    image-packaged `cap-echo`.

With 1–10 done the gVisor tier runs the real catalog, mediates egress, runs
rootless, enforces limits where the host allows, and launches self-contained
OCI images — and the operational rollout is complete: runsc (and
`skopeo`/`umoci`) are provisioned in dev (`scripts/setup-ubuntu.sh`), CI
(`.github/workflows/ci.yml`), and the deploy image (`deploy/Dockerfile`); the
catalog e2es default to gVisor; and the supervisor's default trust class is
gVisor, with `DARUDE_DEFAULT_ISOLATION=bwrap` as the explicit host-kernel
opt-out.
```
