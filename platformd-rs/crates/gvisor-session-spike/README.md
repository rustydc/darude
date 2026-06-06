# Spike: real `session_bootstrap` under gVisor

Closes the main open item from `spikes/gvisor-bootstrap/` — "run an actual
Darude grain through the real session handshake under runsc." Where that
spike used a minimal stand-in interface and a hand-written grain, this runs
the **real** pieces:

- **Real grain:** `llm-fake`, unmodified, via `darude_runtime::serve_sessions`.
- **Real bundle builder:** `darude_sandbox::build_oci_config` (the function
  added to the sandbox crate for the gVisor isolation tier), driven by the
  `gen-bundle` bin.
- **Real protocol:** `session-host` dials with `darude-wire`'s actual
  `session_bootstrap` schema — Principal + rights + requires — then calls
  `llm.chat.v1.chat` across the gVisor boundary.

## Run

```sh
RUNSC=/path/to/runsc ./run-session-spike.sh   # needs runsc + sudo + capnp
```

Expected tail:

```
=== grain bound session.sock (host-visible) ===
srwxr-xr-x 1 root root 0 ... /tmp/gvisor-session/run/session.sock
=== dial it from the host and run the real handshake + chat() ===
HOST: handshake ok — grain provided llm.chat.v1
HOST: chat resp text="fake-echo: ping" model="gpt-4o-mini-fake"
SESSION_SPIKE_OK
SESSION SPIKE PASS: real session_bootstrap + llm.chat.v1 across the gVisor boundary
```

The grain's own log shows `serve_sessions: listening
socket=/darude/run/session.sock` from *inside* the sandbox — i.e. the
unmodified runtime bound the listener under gVisor and the host dialed the
socket the sandbox created (`--host-uds=all`, `--network=none`).

## What this establishes

The grain ABI is genuinely tier-agnostic: the same `serve_sessions` /
`session_bootstrap` path that platformd uses under bwrap works unchanged
under gVisor. So the supervisor can select bwrap vs. gVisor per the
admin-controlled tier (see `docs/isolation-tiers.md`) with no grain-side
changes.

## Still open (toward production)

- Drive it from **platformd's actual** dial path (`SessionPool`) rather than
  the standalone `session-host`, and select the launcher via `select_tier`.
- A grain with `requires:` caps and egress (bind-mounted proxy UDS under
  `--network=none`).
- **Rootless** runsc (no sudo) and enforced OCI resource limits on a
  cgroup-v2 host.

This is in-tree (it needs `darude-wire` + `darude-sandbox`) but is harness
code; the bins aren't wired into platformd.
