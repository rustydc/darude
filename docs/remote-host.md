# Remote host: a workspace-shaped grain over SSH (design sketch)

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
| `launch` (pty) / `exec` | SSH exec channel (PTY when asked); same spool/ring machinery as workspace-init |
| `write` / `resize` | channel stdin / window-change |
| `signal` | SSH signal message — support varies by server (OpenSSH gained it late); fall back to a clear error, never a silent no-op |
| `readFile` / `readLines` / `writeFile` | SFTP |
| `search` / `glob` | remote `rg` when present, degrade to `grep -rn` / `find`; report which engine answered |
| `list` / `open` / `output` | grain-tracked launches only — same semantics as workspace (it tracks what it launched, not remote `ps`) |
| `watch` | same durable-trigger flow; see the caveat below |

**Process lifetime is the one semantic difference to document
loudly.** A workspace's processes live in the grain's sandbox; a
remote-host's processes live on the other machine, tied to an SSH
channel. Grain hibernation (or any connection drop) kills the channel,
and the remote process gets SIGHUP unless it detached itself. So:
processes are connection-scoped in v1, `watch` fires `lost = "true"`
on reconnection exactly as workspace does across a grain restart, and
long-running remote work should be launched detached (`nohup`,
`systemd-run`, tmux) by the *caller's* choice. A later opt-in — run
tracked launches under a remote tmux/mux session and re-adopt on
reconnect — is the durable-processes upgrade, and it changes nothing
in the contract.

A small sibling `remotehost.v1` can carry what workspace has no slot
for: `status()` (connected/authenticated/host-key fingerprint, for
dashboards) and, someday, `powerOn()` (WoL — needs the UDP story).
Keep it separate so the workspace.v1 face stays pin-compatible.

**Terminal UI**: same trick as the workspace package — bundle ttyd,
but its command is a thin in-grain client that opens a PTY launch
*through the grain's own tracked-process machinery* (not a bare `ssh`
subprocess), so browser terminal sessions show up in `list()`, the
monitor, and the spool like every other process.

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

## What v1 actually requires

Platform: **nothing** for the TCP path. The whole feature is one new
app crate (`apps/remote-host`): russh + SFTP + a CONNECT dialer,
the config/enrollment UI, and the workspace.v1 provider glue — where
the process/spool/PTY/search plumbing should be **factored out of
workspace-init into a shared crate** rather than copied; workspace-init
already separates `process.rs`/`pty.rs`/`search.rs` cleanly, and the
only difference is what's on the other end of the byte streams.

Optional platform follow-ups this app motivates, none blocking:
port-scoped egress grants (`192.168.1.5:22`); a UDP relay for WoL;
and — if remote admin UIs matter — an answer to "expose one remote
TCP port through the grain's HTTP face" (an SSH local-forward serving
a router's admin page as a shareable, severable grain route: powerful,
attenuation-shaped, and enough of a can of worms to be its own design
note).
