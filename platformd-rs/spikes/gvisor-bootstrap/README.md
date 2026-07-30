# Spike: gVisor (runsc) bootstrap for untrusted grains

**Question.** To run *untrusted, third-party* grains, can we swap the
isolation primitive from bwrap to gVisor/runsc *without disturbing the
capability layer above it*? The one thing that had to be proven first:
Darude grains **listen** on a UDS (`serve_sessions` binds
`DARUDE_SESSION_SOCKET`; platformd dials in), so the sandbox must be able
to **create a host-visible UDS the host can connect to** — the hard
direction for gVisor — and the exact RPC stack we use (the vendored
`capnp-rpc` fork, twoparty over a Unix socket) must survive the boundary.

**Result: proven.** `./run-spike.sh` runs a minimal grain under runsc and
dials it from the host. The grain reports `pid=1` and `uts="runsc"` (vs.
the host's hostname on a native run) — i.e. it really executed under
gVisor's userspace kernel, with `--network=none`, reachable only through
the passed-through socket — and the host completes the capnp-rpc bootstrap
handshake + a method call: `SPIKE_OK`.

```
$ ./run-spike.sh
...
=== socket the SANDBOX created is visible on the host ===
srwxr-xr-x 1 root root 0 ... /tmp/gvisor-spike/run/session.sock
=== dial it from the host (outside the sandbox) and call hello() ===
HOST: greeting="hello, gvisor — served from inside the sandbox"
HOST: grain pid=1 uts="runsc"
SPIKE_OK
SPIKE PASS: capnp-rpc bootstrap completed across the gVisor boundary
```

## What it exercises

- The **vendored `capnp-rpc`** (which needs the vendored `capnp` — it calls
  `ClientHook::darude_caretaker_id()`); the spike patches both, so it's the
  real transport, not a stand-in.
- Darude's grain **shape**: readonly rootfs + a writable, host-visible run
  dir **bind-mounted** in (where `session.sock` lands), no network, the
  socket as the single platform channel.
- The **listen-side** direction: the sandbox creates the socket; the host
  connects.

## The flags that matter (the real findings)

| flag | why |
| --- | --- |
| `--host-uds=all` | **The crux.** gVisor walls off host UDS by default. This lets the sandbox *create* (and open) a host-visible socket — the one controlled hole between grain and platform, which *is* the capability channel. |
| `--network=none` | The empty-netns analogue. The grain has no network; egress would ride a bind-mounted proxy UDS exactly like a process grain. |
| `--overlay2=none` | So gofer writes (the bound run dir) pass through to the host rather than into a throwaway overlay. We bind-mount the run dir, mirroring Darude. |
| `--platform=systrap` | Unprivileged platform — **no `/dev/kvm` required** (it wasn't available here). KVM is faster where present. |
| `--ignore-cgroups` | This (nested-container) host has no full cgroup-v2 hierarchy; runsc otherwise aborts at cgroup setup. A real host with cgroup-v2 doesn't need it — and that's where you'd *enforce* the per-grain memory/pids/cpu limits untrusted code makes mandatory. |

`runsc do` was a dead end on this release: it has no `--rootfs` (uses
`-root` + a host-fs overlay) and no mount surface, so the production path
is `runsc spec` → patch `config.json` → `runsc run` — which is what the
real launcher wants anyway (precise control of mounts, network, limits,
uid mapping).

## What this does NOT yet cover (next steps)

- **The real session bootstrap.** ✅ *Done* — see
  `crates/gvisor-session-spike/`, which runs the unmodified `llm-fake` grain
  (via `darude_runtime::serve_sessions`) under runsc and completes the real
  `session_bootstrap` handshake + an `llm.chat.v1` call, with the bundle
  built by the real `darude_sandbox::build_oci_config`. This spike (minimal
  `SpikeBootstrap`) remains as the standalone, dependency-free proof of the
  raw mechanics.
- **Egress parity.** Prove a bind-mounted egress-proxy UDS works from
  inside `--network=none` (should be the same `--host-uds` mechanism).
- **Rootless runsc.** Run unprivileged (no `sudo`) to match the
  no-setuid-root principle; here we used `sudo` for the spike.
- **Resource limits.** Wire OCI `linux.resources` (memory/pids/cpu) and a
  real cgroup-v2 host — load-bearing once grains are hostile.
- **Bundle generation in the supervisor.** The `sandbox` crate gains a
  sibling that emits this `config.json` + invokes `runsc`, selected by a
  manifest isolation tier (at the time: `runtime: command` = bwrap, first-party;
  `isolation: gvisor` = untrusted). Everything above the launcher —
  broker, caretakers, http/egress proxies — is unchanged.

## Files

- `schema/spike.capnp` — the minimal bootstrap interface.
- `src/bin/spike_grain.rs` — the sandboxed side (binds the UDS, serves it).
- `src/bin/spike_host.rs` — the platform side (dials, calls `hello`).
- `run-spike.sh` — the end-to-end harness (build → rootfs → bundle → run →
  dial → assert). Set `RUNSC=/path/to/runsc` if not on `PATH`.

This is a throwaway spike, kept in-tree as executable evidence; it's its
own Cargo workspace, so it does not touch the main build or CI.
