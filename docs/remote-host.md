# Remote host: a workspace-shaped grain over SSH

> **Status: implemented.** The grain is
> `platformd-rs/crates/apps/remote-host` — `config.rs` (credential +
> host-key state), `connect.rs` (the CONNECT dialer), `ssh.rs` (the
> SSH-backed process manager, live + detached), `workspace.rs` (the
> workspace.v1 capnp adapter), `config_ui.rs` (enrollment UI), `main.rs`
> (wiring). Packed static-musl by `scripts/pack-first-party.sh`.
>
> **Fidelity ladder (built):** non-interactive `launch()` runs
> **detached** — `setsid` on the host with a logfile/pidfile/exitfile —
> so a long job survives a network blip *and* a grain hibernation
> (detached procs are persisted and re-adopted on boot). Signals are an
> exact remote `kill(2)`. `watch` (durable exit notification) and
> `searchOutput` (spool regex) are implemented. Interactive (`pty`)
> launches and `exec()` stay on a live channel. What's *not* built:
> live stdin on a detached process (its stdin is `/dev/null` — launch
> with `pty` for that), and the shipped-helper "full fidelity" mode
> (`docs/remote-host.md` ladder) — both deliberate. See "Process
> lifetime" below.

The workspace grain is "a machine, as a capability": `workspace.v1`
(launch/exec/attach/read/write/search) with `[observe, control]`
rights, shareable, attenuable, severable, audited. The **remote-host**
grain is the same contract pointed at a machine darude doesn't run —
a home server, a router, a VPS — reached over SSH, with the credential
living as private grain state. One grain = one host, exactly as one
ha-bridge grain = one Home Assistant instance. The ha-bridge is the
precedent for everything trust-shaped here; the workspace is the
precedent for everything surface-shaped.

Status: **design sketch, nothing built.** Written to pin down what the
platform already supports (more than expected) and what a v1 would
actually require.

## Egress: no new machinery for TCP

The instinct is "SSH isn't HTTP, so this needs a new egress path." It
doesn't. The per-grain forward proxy's CONNECT handler
(`platformd-foundation/src/egress.rs`) is a **blind byte tunnel to any
host:port** — it never terminates TLS or parses the tunneled protocol,
and it doesn't restrict ports. `CONNECT home-server.example:22` passes
the same allowlist + SSRF + ledger checks as `:443` and then splices
bytes. The egress-bridge shim inside the sandbox is equally
protocol-blind (TCP↔UDS splice). So the grain's SSH client just speaks
CONNECT to `127.0.0.1:3128` first — either a Rust SSH library (russh)
dialing through a tiny CONNECT preamble, or stock OpenSSH with a
`ProxyCommand`. The ha-bridge already CONNECT-tunnels HA's WebSocket
this way; SSH is the same move on a different port.

Everything composes as-is:

- **Public hostname** (a VPS): `egress: true` in the manifest, and
  **prompt mode** is a natural default for this app — the owner
  approves exactly the one host the grain was configured with, and the
  ledger row *is* the per-instance host pin. (A manifest allowlist
  can't pin it: the target is user-configured, unknown at package
  time — the ha-bridge comment explains this exact shape.)
- **LAN target** (the common "admin my home server" case): an admin
  `private_egress` grant for the IP literal, per instance, revocable
  live (`docs/private-egress.md`). That the LAN needs an *admin*
  grant is a feature for this app, not friction — a remote-admin
  connection into the LAN is precisely what should require admin
  consent.
- **DNS** is resolved proxy-side; the grain never resolves names. SSH
  is also the rare protocol where proxy-position MITM is moot: host-key
  verification is end-to-end, so the tunnel needs no integrity of its
  own.
- **Audit**: every connection lands as `net.egress` (`CONNECT
  host:22`), deduplicated into the domain ledger like any other
  egress.

What genuinely *would* need new platform machinery — and is out of
scope for v1: **UDP** (Wake-on-LAN, SNMP, mDNS discovery) and **ICMP**
(ping). The UDS proxy protocol is stream-only. If those ever matter, a
SOCKS5-shaped UDP relay over the same UDS is the obvious follow-up;
WoL in particular is a tempting admin-grain feature ("power the box on,
then connect") but it is strictly additive later.

One real gap worth noting: allowlist entries and private-egress grants
are **host-scoped, not port-scoped**. A grain granted `192.168.1.5`
can CONNECT to any port on it. Same exposure the ha-bridge already
has, and the grain only dials its configured target anyway, so v1
accepts it — but an optional `host:port` grant syntax would be a
clean least-privilege tightening, and this app is the motivating
consumer.

## The credential: minted inside, never crosses the membrane

Follow `docs/user-keys.md` (grain-owned config, key never in the
control plane or audit), but SSH allows a strictly better move than
paste-a-secret: **generate the keypair inside the grain** on first
boot. The config UI (an ordinary grain HTTP face, `X-Darude-Permissions`
edit/owner-gated) shows the *public* key plus the one-liner to append
to the remote `authorized_keys`. The private key then exists in
exactly one place — the grain's private state — and was never known
to the platform, the browser, or even the owner. Enrollment is
performed *on the remote host*, by someone who already has access to
it, which is the correct direction for the trust bootstrap.

- Fallbacks: paste an existing private key; password auth (supported,
  discouraged, stored the same way).
- **Host key**: trust-on-first-use, pinned in private state, the
  fingerprint displayed in the config UI for out-of-band checking. A
  changed host key hard-fails and requires explicit re-acceptance in
  the UI — never auto-repin.
- **Rotation/teardown**: a "rotate key" button (mint new, show new
  public key, drop old after confirmation). And be honest in the UI
  about the one thing sever can't do: severing shares cuts every
  *darude-side* path to the host, but deleting the grain does not
  un-enroll the public key remotely — surface "remove this key from
  authorized_keys" as the final step of decommissioning.

## Surface: provide workspace.v1, literally

Not "something like" `workspace.v1` — the same interface, so the
existing ecosystem attaches with zero new schema:

- **workspace-monitor** takes this grain in its `workspaces` slot
  unchanged (`many: true`, `observe`) — local workspaces and remote
  hosts on one dashboard.
- **Agents** get remote exec/read/search tools for free via the
  OpaqueCap lowering — and subagent attenuation means "diagnose the
  disk-space alert" can be delegated `observe`-only: read files, page
  process output, search logs, *no command execution*. That
  attenuation is the whole reason to do this as a grain instead of
  handing an agent an SSH key.
- The **rights vocabulary stays `[observe, control]`** — slot
  compatibility depends on it, and the split already means the right
  thing (look vs. touch).

The method mapping, with the honest caveats:

| workspace.v1 | remote-host backing |
| --- | --- |
| `launch` (pty) / `exec` | live SSH exec/PTY channel; output → a local spool + broadcast tail (as workspace-init) |
| `launch` (non-pty) | **detached**: `setsid` on the host, output → a host logfile; tracked by pid (see "Process lifetime") |
| `write` / `resize` | channel stdin / window-change (live only; a detached proc has no stdin — clear error) |
| `closeStdin` | channel EOF (live non-PTY; idempotent). Detached: no-op Ok — stdin was `/dev/null` from launch. PTY: in-band refusal, send the VEOF byte via `write` instead |
| `signal` | live: SSH signal message; **detached: an exact `kill(2)`** on the host process group |
| `readFile` / `readLines` / `writeFile` | SFTP, with an exec (`tail`/`cat`/`tee`) fallback for appliance sshds |
| `stat` / `listDir` | SFTP metadata/readdir (no exec fallback yet, like fs.v1's); stat's missing-path answer is `exists = false` |
| `search` / `glob` | remote `rg` when present, degrade to `grep -rn` / `find`. `includeIgnored` steers rg (`--no-ignore --hidden`, `.git` pruned); the grep/find fallbacks never filtered in the first place |
| `searchOutput` | in-grain regex scan over the paged output (local spool or host logfile), real byte offsets + context |
| `list` / `open` / `output` | grain-tracked launches only (what it launched, not remote `ps`) — detached procs re-adopted after a grain restart |
| `watch` | the durable-Trigger flow (`darude_runtime::watch`), fires on observed exit, `lost = "true"` if a re-adopted proc is gone |

**Process lifetime — the split that matters.** A workspace's processes
live in the grain's sandbox and survive a WebSocket blip within a grain
lifetime; a naive SSH child dies on any disconnect (SIGHUP + lost
stdio). So the remote-host splits by launch kind:

- **Interactive (`pty`) launches and `exec()`** stay on a **live
  channel** — low latency, live stdin, full PTY. Connection-scoped: a
  transport drop ends them (you were driving them, so you were
  connected).
- **Non-interactive `launch()`** runs **detached**: `setsid` escapes the
  SSH session (no SIGHUP), stdio goes to a host logfile (survives the
  channel closing), and a pidfile/exitfile track it. `output()` pages
  the logfile, `signal` is an exact `kill(2)`, `wait`/`watch` come from
  a liveness poller. It survives a network blip **and** a grain
  hibernation: detached procs are persisted to the grain state dir and
  re-adopted on boot, so the poller re-checks the real host state (still
  running → still durable; gone → `watch` fires). The honest cost:
  **no live stdin** on a detached proc (its stdin is `/dev/null`) —
  launch with `pty` for an interactive session.

The remaining rung — a shipped host helper for live stdin *and*
durability at once, structured `rg`, and clean exit reaping over one
channel — is the deliberate opt-in "full fidelity" mode, kept off by
default so remote-host stays "SSH access as a capability" against any
sshd (including a router), not "deploy our agent everywhere."

A small sibling `remotehost.v1` can carry what workspace has no slot
for: `status()` (connected/authenticated/host-key fingerprint, for
dashboards) and, someday, `powerOn()` (WoL — needs the UDP story).
Keep it separate so the workspace.v1 face stays pin-compatible.

**Terminal UI**: same trick as the workspace package — bundle ttyd,
but its command is a thin in-grain client that opens a PTY launch
*through the grain's own tracked-process machinery* (not a bare `ssh`
subprocess), so browser terminal sessions show up in `list()`, the
monitor, and the spool like every other process.

## The flows, concretely

### Enrollment: how the host grants access

The remote host grants access the way it grants any SSH access — an
`authorized_keys` line. There is no darude software on the host and no
darude-shaped handshake; the grant is performed by someone who already
has access, using the access they already have:

1. Launch the grain (keyless, like a provider). First boot mints an
   ed25519 keypair into private state.
2. Open the grain's config UI: enter host, port, username. The UI
   shows the **public key** and the one-liner to run on the host
   (`echo 'ssh-ed25519 AAAA… darude:<instance>' >>
   ~/.ssh/authorized_keys`).
3. The owner (or the host's admin) runs that line over their existing
   access — laptop SSH session, console, whatever. That *is* the
   grant.
4. Egress consent, by target class: public name → the grain's first
   CONNECT parks a prompt-mode approval card for the owner; LAN IP →
   an admin `private_egress` grant from the shell's egress tab.
5. First successful connection records the host-key fingerprint
   (TOFU); the UI displays it for out-of-band comparison against
   `ssh-keygen -lf` on the host.

Revocation is symmetric and independent on the two sides: darude-side
sever cuts any delegate (or all of them) at the next call; host-side,
deleting the `authorized_keys` line cuts the grain itself. The comment
tag on the key line (`darude:<instance>`) exists so the host admin can
see and remove exactly this grant.

The host can also *attenuate* the grant with stock sshd machinery,
and the config UI should suggest it: a dedicated user with a scoped
sudo policy, and `authorized_keys` options —
`from="<darude box's address>"` pins the source,
`no-agent-forwarding,no-X11-forwarding` (and `no-port-forwarding`
until the forwarding story exists) strip channel types the grain
doesn't use. Remote-side policy stays the remote admin's; the grain
never needs more than "what this unix user may do."

### Per-call: where the bytes go

One long-lived SSH transport per grain (SSH multiplexes channels
natively — exec, SFTP, PTYs all ride one connection), so the CONNECT
dance happens at connect/reconnect time, not per command:

```mermaid
sequenceDiagram
    participant C as consumer (agent / monitor / UI)
    participant K as caretaker
    participant G as remote-host grain
    participant B as egress-bridge (in sandbox)
    participant P as platformd proxy
    participant H as remote sshd

    C->>K: workspace.v1 exec("df -h")
    K->>K: sever check + audit row (workspace.v1#4)
    K->>G: forward (capnp over session UDS)
    Note over G,H: transport already up? skip to the exec channel
    G->>B: TCP 127.0.0.1:3128 — "CONNECT host:22"
    B->>P: splice onto the bind-mounted egress UDS
    P->>P: allowlist / grant / block / resolve / SSRF checks
    P->>H: TCP dial, "200", then blind byte splice
    G-->>H: SSH handshake + auth (END-TO-END — proxy sees ciphertext)
    G->>H: open exec channel, run command
    H-->>G: stdout/stderr stream (encrypted on the wire)
    G->>G: spool bytes (same 64 MiB head spool as workspace)
    G-->>K: exit status + output blob (plaintext capnp)
    K-->>C: forward
```

So yes — **every byte flows back through the platform, twice, in two
different trust postures**: once as SSH ciphertext through the proxy's
blind splice (the platform learns only "this grain ↔ host:22, N
connections, when"), and once as plaintext capnp payloads crossing
the caretaker from grain to consumer (audited per call, spooled in
the grain, attenuated by rights). Only the grain sees both sides;
that's what "trust terminus" means here. Streaming (`attach`) is the
same path with TextWriter/ByteWriter chunks instead of one blob.

Throughput-wise this is three userspace splices on one node (grain →
bridge TCP/loopback → UDS → host TCP) — fine for admin traffic and
log paging; nobody should back up a NAS through it.

### What the remote host needs installed: nothing

The remote end is a stock sshd. Requirements, in degrading order:

- **exec + PTY**: any sshd (OpenSSH, dropbear on routers) — this is
  the whole `launch`/`exec`/terminal surface.
- **SFTP subsystem** for `readFile`/`writeFile` — default-on for
  OpenSSH everywhere; often *absent* on dropbear/appliance builds, so
  file ops should degrade to exec-based transport (`cat` out, `tee`
  in, sizes via `wc -c`) when the subsystem is missing. Slower,
  byte-identical, keeps routers in scope.
- **`rg` if present, else `grep`/`find`** for `search`/`glob` —
  detected, never required.

No daemon, no agent binary, nothing to version or update on the host
— deliberately. The alternative design (ship a remote agent speaking
something richer than SSH) buys structured results at the cost of a
deploy-and-update problem on every target and a bigger remote attack
surface; the grain being the only smart end is the point.

## What the grain is, security-wise

This grain is a **credential terminus with a real blast radius** — a
key to an actual machine, possibly root on it. Thoughts, in order of
how much they matter:

- **The value proposition is revocable delegation.** A raw SSH key,
  once shared, cannot be un-shared. A remote-host cap can: every
  delegate — a co-admin's share, an agent's tool, a subagent's
  attenuated handle — is a caretaker over a broker row, and sever cuts
  it (transitively) at the next call. Audit gives per-call attribution
  (`workspace.v1#4` by principal) that `authorized_keys` never could.
  "SSH access as a capability" is the pitch in five words.
- **Audit sees calls, not commands.** The generic caretaker logs
  interface#ordinal, so an `exec` is one audited row, and an
  interactive PTY is `attach` + `write`s — semantically blind. That's
  the same as the workspace, but it matters more on a real host. The
  spool already retains output (64 MiB head) for forensics; if
  command-level audit is ever wanted, it's a grain-side ledger (argv
  of each exec/launch in private state), not a platform change.
- **Isolation tier**: default gVisor, no reason for host-kernel. The
  grain needs no privilege caps at all (unlike the workspace's
  SETUID/SETGID/CHOWN — there's no devcontainer tooling inside it; the
  interesting uid switching happens on the remote host under sudo,
  which is remote policy, not ours).
- **Single-target discipline**: like the ha-bridge, the grain dials
  only its configured host. Defense in depth on top of the proxy — a
  compromised grain still can't roam even the allowlisted egress,
  because prompt-mode approval / the private grant name one host.
- **`observe` is not harmless here.** Reading files as the remote
  user (possibly root) is real authority — `/etc/shadow` is a
  readFile away. The share dialog copy should say "read files and
  output on <host> as <user>", not "view".

## How v1 was built

Platform: **nothing** for the TCP path — as predicted, the whole
feature landed as one new app crate (`apps/remote-host`) with zero
platform changes.

On the "factor out a shared crate vs. copy" question the sketch raised:
v1 **does not** share a crate with workspace-init, and that turned out
to be the right call. The reusable surface is narrower than it looks.
workspace-init's `process.rs`/`pty.rs`/`search.rs` are all about *local*
I/O — fork/exec, a host PTY via `openpty`, ripgrep's engine over a local
tree. Every one of those is replaced wholesale here: a launch is an SSH
exec/PTY channel, search is a remote `rg`/`grep` over an exec channel,
files are SFTP. What genuinely transfers is the *shape* — the
registry + replay-buffer + broadcast-tail + on-disk-spool discipline in
`process.rs`, and the capnp marshalling in `workspace.rs` — and that
shape is small enough that mirroring it (with the byte source swapped for
russh channels) is clearer than a trait-generic core threaded through two
very different backends. `ssh.rs` deliberately keeps `process.rs`'s
method names and the identical `push_chunk` spool discipline so the two
read as siblings; if a third workspace.v1 backend ever appears, *that's*
the moment to extract the common core, with three data points instead of
a guess.

The one real dependency risk — russh's crypto under static-musl — is a
non-issue: russh 0.54 + russh-sftp are pure-Rust and ring-backed, and
the catalog's musl toolchain already builds ring for rustls/sqlite.

Optional platform follow-ups this app motivates, none blocking:
port-scoped egress grants (`192.168.1.5:22`); a UDP relay for WoL;
and — if remote admin UIs matter — an answer to "expose one remote
TCP port through the grain's HTTP face" (an SSH local-forward serving
a router's admin page as a shareable, severable grain route: powerful,
attenuation-shaped, and enough of a can of worms to be its own design
note).
