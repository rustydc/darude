# Capability App Runtime — Engineering Plan

> **Status: historical design document.** This is the original engineering
> plan, kept for its rationale and threat model. It predates several shipped
> changes — most notably the isolation model: where this doc says
> "bubblewrap," the platform now runs grains under **gVisor/runsc by default**
> with a host-kernel tier (via `crun`) as an admin-granted opt-in, and the
> `runtime: command`/`runtime: compose` grain shapes have collapsed into a
> single OCI-image shape. For the current isolation model see
> [`isolation-tiers.md`](isolation-tiers.md); for the current system shape
> start from the top-level [`README.md`](../README.md).

## Core thesis

Apps never receive secrets. Apps receive unforgeable, revocable capability references.
A capability is a reference and nothing more: *the holder may invoke this object*. The
platform owns grants, audit, and revocation. Trusted components own secrets and egress.

The MVP proves the **grant / audit / revoke** control plane — implemented as a
**membrane** of platform-owned caretaker objects — plus a real **network-isolation
boundary** via bubblewrap. It does not prove VM-grade isolation, and the doc says so
plainly so no one demos it claiming more.

---

## The authority model

There are no trust *tiers*. "Trusted vs untrusted" is the wrong shape — it projects a
partial order onto a line, and most components are simply incomparable. "Calendar +
egress to weather.api" and "todo list + may fire Android notifications" do not rank;
they are different *sets* of authority.

So the model is a **set-inclusion lattice**. Every component is described by an explicit,
enumerable **authority set**:

```text
authority := {
  secret:  none | <secret-ref>
  egress:  false | true        # later: an allowlist of hosts
  caps:    [ <reference> , ... ]
}
```

The only honest cross-component statements are subset statements. `A ⊑ B` means A's
authority is a subset of B's. The **join** `A ⊔ B` is the union — what an attacker holds
if they compromise both. Incomparability is a first-class answer, not a problem.

Trust minimization is: **every component's declared authority set is as small as its job
allows, and the set is visible.** "Clear, explicit, auditable" is a property of that
enumeration being complete — not of a rank.

---

## Components

Everything except the broker is an **app**: manifest, instance, private state, route,
supervised process. "App" is a packaging concept, not a trust statement. What an app may
do is entirely its declared authority set.

```text
broker / membrane
  not an app; not in the lattice
  the set of platform-owned caretaker objects through which every
  capability is vended; mints caretakers, severs them, logs invocations
  holds no secret, no caps of its own

provider app  (LLM provider)
  authority: { secret: openai_key, egress: true, caps: [] }
  holds the sealed key; makes the outbound API call
  the trust terminus — secret + egress live here and nowhere else
  compromise scope: that one key, the prompts that transit it. Nothing else.

enforcer app  (LLM enforcer)
  authority: { secret: none, egress: false, caps: [llm.chat.v1 -> provider] }
  provides llm.chat.v1 AND consumes llm.chat.v1
  tracks tokens, enforces budgets/rates, relays the call
  compromise scope: can miscount, lie about budget, deny service.
  Cannot leak a key or reach OpenAI — physically has no egress.

chat app  (Basic Chat)
  authority: { secret: none, egress: false, caps: [llm.chat.v1 -> enforcer] }
  conversation list, history, context, search — all in private state
  pure consumer
```

Two facts make this work. **An app can serve an interface, not just `require` one** —
the enforcer is an ordinary no-secret/no-egress app whose manifest declares `api:
llm.chat.v1`. And **one secret = one provider app**: a provider is the minimal
secret-holding unit, never shared; two OpenAI keys means two provider apps with two
disjoint compromise scopes.

---

## The composition chain

```text
chat app ──llm.chat.v1──> enforcer ──llm.chat.v1──> provider ──HTTPS──> OpenAI
```

Every internal arrow is the **same interface**. The enforcer is a transparent proxy that
happens to count: it consumes `llm.chat.v1` and provides `llm.chat.v1`. The chat app
cannot tell whether it is wired to an enforcer or straight to a provider — that is the
property we want, and it is what makes the enforcer swappable. Anyone can write a
different enforcer (per-conversation budgets, fair-share, different accounting) and
neither the chat app nor the provider changes.

The interface is purely the **wire signature**. It carries no constraint schema. Limits
(model allowlist, budget, rate) are private to whatever component enforces them — for the
LLM case, the enforcer — and never appear in the `llm.chat.v1` contract.

`llm.chat.v1`:

```ts
interface LlmChatV1 {
  complete(req: {
    messages: Array<{ role: "system" | "user" | "assistant"; content: string }>;
    model?: string;
    temperature?: number;
    maxOutputTokens?: number;
  }): Promise<{
    text: string;
    model: string;
    inputTokens?: number;
    outputTokens?: number;
    providerResponseId?: string;
  }>;
}
```

In the MVP, all three links of the chain are **bootstrap grants** — the broker mints a
caretaker for each at install/wiring time. The MVP app chain does not itself exercise
app-to-app delegation; delegation and attenuation are proven separately in the
de-risking slice (build step 3) and are the architecture's headline future capability.

---

## Transport: Cap'n Web

The transport is **Cap'n Web**, adopted up front. (This supersedes an earlier plan to
ship JSON-RPC behind a swappable seam.)

Cap'n Web is capability-native. A reference is unforgeable, and is acquired in exactly
three ways: it is in your bootstrap set, it is passed to or returned from a call you are
party to, or you already had it — "connectivity begets connectivity." That maps directly
onto the model: the bootstrap set is the grant, delegation is reference-passing, and the
membrane is built from caretaker objects wrapping references. Promise pipelining —
launching a call against the not-yet-resolved result of an earlier call — fits the
chat→enforcer→provider chain and agent trees well.

Two things Cap'n Web does **not** give you; you build them:

- **Revocation.** Plain references have no per-capability revoke; a session drop is
  all-or-nothing. Per-capability revocation is the caretaker/sever mechanism below.
- **Audit.** References do not log. The caretaker logs.

Cap'n Web references are **session-scoped**: on app restart or reconnect, references die
and the app re-acquires its bootstrap set. So the durable `capabilities` table does not
go away — it is the persistent record of an instance's bootstrap set, and the caretaker
is its live, session-time embodiment. Cap'n Web replaces the per-call *check*, not the
grant *record*.

---

## The broker is a membrane

The broker does not check permissions on every call. It is a **membrane**: a set of
platform-owned **caretaker** objects through which every capability is vended.

A caretaker is a small forwarding proxy. **Holding a caretaker reference *is* holding the
capability** — there is no separate grant record to consult at call time. Caretakers are
platform-side objects; an app holds only a remote reference into the membrane, so the
sever check and the logging run in trusted code the app cannot tamper with. Invoking a
caretaker does three things: check a local *severed?* boolean, append an audit line,
forward to the wrapped reference. No database query, no policy evaluation, no ACL. The
per-call authz check — the `SELECT ... WHERE subject AND object AND interface AND not
revoked` join — is **gone**. The capability row stopped being a query you run and became
an object you hold.

What the broker does: **mints** caretakers, **severs** them (revocation), and each
caretaker **logs** its own invocations (audit).

What the broker does **not** do: it does not gate delegation (an app holding a caretaker
can wrap it in its own caretaker and pass that onward — the broker is not consulted;
delegation is free), and it does not sit in app-to-app hops (C→B→A is unwatched; the
broker is not a checkpoint on hops).

### The invariant

> **The broker protects exactly the capabilities it granted — and nothing else.**

A capability is broker-protected if and only if a broker-minted caretaker is somewhere in
its reference chain. That is the whole rule. Everything else is a corollary:

- The broker mints caretakers at exactly two moments: **bootstrap** (an app instance's
  initial capability set, decided at install/wiring) and **user-approved introduction**
  (a later grant — a deferred milestone, below). Every capability to a real platform
  resource originates at one of these.
- The membrane is **transitive**: any reference crossing a broker caretaker — as an
  argument, a return value, or nested inside either — comes out still wrapped. An app
  therefore *never holds* a resource reference without the broker's caretaker beneath it,
  and cannot pass down something cleaner than it holds.
- Therefore: severing a bootstrap caretaker cuts the entire delegation subtree beneath
  it, at any depth, because the broker's caretaker is the **floor** under everything that
  descended from it. And every call to a real resource is audited, at any delegation
  depth, because it passes the floor.

This is why the broker does **not** need to be in every hop — only in the floor, once,
transitively. Depth is free; a ten-deep agent tree is fine. App-to-app delegations stack
the delegator's own caretakers *on top* of the broker's — never underneath, never
instead of.

### What the broker does not protect — and that is intended

If B hands C a reference to a B-internal capability — an in-memory tool, B's own
function, a scratchpad — peer-to-peer, no broker involved: that capability has no broker
caretaker, and the broker neither audits nor can revoke it. Correct. There is no platform
resource, secret, or egress at stake; it is C's and B's business.

Protection is determined by **provenance**, not by resource type. The same interface
(`notes.v1`) is broker-protected if C obtained it through a broker-minted grant, and
unprotected if B handed it over peer-to-peer. "Is an X protected?" has no type-level
answer — only a provenance-level one: *did this reference descend from a broker grant?*

### Delegation and attenuated subagents

The motivating future use case — an agent spawning subagents with a *subset* of its
authority — is exactly the caretaker pattern. When A delegates to subagent B, A does not
hand B a raw reference; A hands B a caretaker exposing a subset of methods, which A (or
the platform) can later sever. Because the membrane is transitive, B handing it onward to
C yields C a still-membraned, still-severable, still-logging reference. Attenuated
subagents are safe *because of* the membrane, not in spite of it. B is an untrusted
delegator whose compromise is bounded: it can deny, miscount, or refuse — it cannot
manufacture a reference without the broker's caretaker beneath it, because it never held
one.

### The failure mode: a transitivity leak

There is exactly one catastrophic bug class. If a single reference crosses a broker
caretaker **unwrapped** — one wrapping site that forgets a capability nested in an
argument, one return value not re-membraned — that reference, and everything ever
delegated from it, is permanently outside platform reach: unrevocable, unauditable, and
nothing looks wrong. No error, no log.

So the security invariant in implementation terms is: **no reference without a broker
caretaker beneath it ever escapes into app space.** The membrane is only as good as its
most careless wrapping site. Cap'n Web gives you unforgeable references and disposal
primitives; it does not give you a membrane — you build the membrane on top, and
transitive wrapping in *both directions* is the thing to get exactly right. This is why
the de-risking slice (build step 3) must prove the membrane *with a real delegation hop*,
in week one.

---

## Sandboxing

**bubblewrap.** Small, designed to be safe as setuid, narrow attack surface. firejail was
considered and rejected: it is a large setuid-root program with a recurring history of
local-root CVEs, and for a platform whose reason to exist is an isolation boundary, the
sandbox tool being a root vector is close to disqualifying. firejail's one apparent
advantage — per-app network filtering — evaporates once egress is handled by netns +
proxy (below), so only its costs remain. Linux-only is accepted for the MVP.

**Filesystem.** Each instance gets a mount namespace containing only its own private
state directory and its one cap socket. The control-plane data dir and any secret
material are simply not in the namespace.

**Network is a capability.** Egress is declared in the manifest, granted in the shell,
revocable, and **default-off** — surfaced in the same grant UI and audit log as any other
capability. An app with `egress: false` gets an **empty network namespace** — no route
out at all: strong, free, impossible to misconfigure. An app with `egress: true` gets a
netns with a route. For the MVP, `egress: true` means **full outbound internet** —
written down honestly — so until the proxy lands the provider's authority set is
`{ secret: openai_key, egress: true }` with `true` meaning all hosts.

The enforcement principle (the same one that governs the budget ledger): **the thing
being constrained must not be the thing enforcing the constraint.** The allowlist is
therefore not baked into per-app sandbox profiles. **Implemented:** an egress-capable
*process* grain runs in the *same* empty netns as a no-egress grain; its only path out is
a Unix-domain socket bind-mounted into its run dir, served on the host by a per-grain
**forward proxy** (`crates/platformd/src/egress.rs`). A tiny supervisor-injected entrypoint
(`crates/egress-bridge`) brings up `lo` and bridges the grain's `HTTPS_PROXY`
(`127.0.0.1:3128`) onto that UDS. The proxy enforces the host allowlist, blocks
SSRF/metadata targets on the *resolved* address, rejects bare IP-literal targets unless
allowlisted, resolves DNS itself (the grain never does), and audits every connection. It
does not terminate TLS — `CONNECT` is a blind tunnel. Refining `egress: true` into
`egress: [api.openai.com]` is a tightening of an already-enumerated capability, parsed by
the manifest and handed to the proxy as that grain's allowlist — not new surface.

Egress is thus literally a held capability: a bind-mounted socket. Don't mount it / don't
run the proxy and the grain physically cannot reach the network. **Compose grains** are
covered too: rootless podman runs inside the grain's empty netns (slirp4netns does its
container networking in userspace against that netns, so container traffic has no route
of its own), and containers reach the same per-grain proxy through slirp's
host-loopback gateway (`compose-runner` pins `slirp4netns` + `allow_host_loopback` in
containers.conf and exports the container-visible proxy address for compose-file
interpolation). Residual: host-level allowlisting only (no per-path/content DLP, no TLS
interception).

In the MVP: chat app and enforcer get `egress: false` (empty netns); the provider gets
`egress: true` (any host, but proxied + SSRF-filtered + audited).

---

## Datastores

Two kinds of store. The rule: **anything an app could falsify to its own benefit lives
outside that app's reach.**

```text
control-plane DB   (~/.darude/control.sqlite)
  platformd-owned. objects, app_packages, app_instances,
  capabilities, audit_events, secrets.
  no app ever opens it.

per-app private state   (inside each instance's sandbox)
  per-instance SQLite in the instance's private dir, bind-mounted in.
  the app runs its own migrations. platformd never opens it.
```

The enforcer's **budget ledger and rate counters are simply the enforcer's own private
state.** The *consumer* could benefit from falsifying a budget — but the consumer cannot
reach the enforcer's state; they are separate sandboxed apps. The enforcer falsifying its
own ledger only causes the enforcer to miscount, which is within its declared compromise
scope. So the ledger needs no special home — it is ordinary app state.

Platform **observability** is separate from enforcer **enforcement state**. Caretakers
(platform-side) write audit events into the control-plane `audit_events`; the enforcer
keeps its own ledger for the distinct purpose of *enforcing* limits.

`secrets.sealed_value` — back this with the OS keychain, or rename the column
`encrypted_value` and write down the honest threat model. The word "sealed" must not do
work the code does not.

Minimal control-plane schema (`capabilities` is the durable bootstrap-grant record; the
caretaker is its live session-time embodiment):

```sql
CREATE TABLE objects (
  id TEXT PRIMARY KEY,
  type TEXT NOT NULL,
  name TEXT,
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL
);
-- rule: every capability subject and object has an objects row;
-- typed tables hang off it.

CREATE TABLE app_packages (
  id TEXT PRIMARY KEY,
  source_url TEXT NOT NULL,
  source_ref TEXT NOT NULL,
  resolved_commit TEXT NOT NULL,
  manifest_json TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
-- near-vestigial for the MVP: install-from-Git is deferred,
-- so packages are hand-inserted rows.

CREATE TABLE app_instances (
  id TEXT PRIMARY KEY,
  package_id TEXT NOT NULL,
  name TEXT NOT NULL,
  state_path TEXT NOT NULL,
  route_path TEXT NOT NULL,
  status TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE capabilities (
  id TEXT PRIMARY KEY,
  subject_id TEXT NOT NULL,        -- instance the caretaker was minted for
  object_id TEXT NOT NULL,         -- resource it wraps
  interface TEXT NOT NULL,
  rights_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER,
  revoked_at INTEGER               -- set on sever
);

CREATE TABLE audit_events (
  id TEXT PRIMARY KEY,
  ts INTEGER NOT NULL,
  caretaker_id TEXT NOT NULL,      -- which caretaker logged this
  subject_id TEXT NOT NULL,        -- instance the caretaker was minted for
  session_id TEXT,                 -- session the call actually arrived on
  interface TEXT,
  operation TEXT NOT NULL,
  model TEXT,
  input_tokens INTEGER,
  output_tokens INTEGER,
  status TEXT NOT NULL,
  error TEXT
);

CREATE TABLE secrets (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  sealed_value BLOB NOT NULL,      -- see note on "sealed" above
  created_at INTEGER NOT NULL
);
```

`audit_events` records both `subject_id` (who the caretaker was minted for) and
`session_id` (who actually invoked it) — so the log can show "capability minted for A,
invoked over B's session," which is the useful shape once delegation exists.

**The attribution model, in full.** Three mechanisms cover the three kinds of actor,
with no per-user requires delivery anywhere:

- **User sessions** — a consumer acting AS a user dials the provider through a
  per-(principal, rights) session; the provider sees the identity, the audit row's
  `session_id` carries it.
- **Tagged caretaker children** (`Taggable.withTag`) — a multi-user grain doing work
  *on behalf of* a user through its own instance-level binding tags the cap per user
  (basic-chat tags its llm cap "alice" per turn); the tagged child is its own severable
  grant row, so per-user attribution AND per-user revocation ride the lattice itself.
- **The platform channel** — platform work (powerbox delivery, replay, restores, spawn
  provisioning) acts as the platform and now says so (`session_id = "platform-channel"`
  / `"platform:powerbox"`), never wearing a borrowed owner principal.

---

## App manifest

`darude.app.yaml`. `requires:` is heterogeneous — interface capabilities and platform
capabilities (`net`) — and the manifest schema and grant UI treat all of them uniformly
as capabilities. A grain declares at most ONE peer-facing interface as `api:` (scalar
by design — one offerable interface per grain is doctrine; a grain wanting two splits
into two grains), and opts into platform mechanisms under `hooks:` (semantic flags —
`accept_caps` for the powerbox delivery inlet, `restore` for durable-cap wake rebuild;
the platform owns the mapping to wire interfaces, so manifests never name
`accept_cap.v1`/`restorable.v1`).

```yaml
id: llm-enforcer
name: LLM Enforcer
version: 0.1.0

runtime:
  type: command
  command: ["{{workspace}}/apps/llm-enforcer/dist/server"]

routes:
  - path: /
    type: http

storage:
  sqlite:
    migrations: migrations/

api: llm.chat.v1
rights: [complete]

requires:
  llm:
    interface: llm.chat.v1
    rights: [complete]
  # net.egress omitted -> default false -> empty netns
```

---

## Platform capabilities

**There is no ambient platform API.** If an app could call the platform — `platform.spawn(...)`,
`platform.publish(...)` — merely by being an app, that is ambient authority, the exact
thing capabilities exist to replace. So there are no "platform RPCs." Each platform
operation is an **object**; an app holds a reference to it or it does not; that reference
sits in the authority-set lattice exactly like `llm.chat.v1`. There is also **no
god-object `platform` reference** — holding that would be ambient authority in a
capability costume. Platform capabilities are discrete and narrow, each granted, visible,
revocable, and audited.

The four operations one might expect — publish a service, request a service, spawn a
subagent, launch an app service — sort into three bins, and only one is a runtime
capability.

### Publish a service — not an RPC

The served surface (`api:` + `hooks:`) is static, declared in the manifest, known at
install. An app never calls "publish." The runtime interaction is split across two
channels with different lifecycles:

```text
PLATFORM CHANNEL (one per process boot; principal-less; the actor is the platform):
  platform -> app : { logical_name -> caretaker }   for each `requires:`,
                    plus re-vended durable held caps (restored)
  app -> platform : { interface -> impl_object }     for the api + each hook
  completing it (with every declared export present) IS readiness;
  platform work — powerbox delivery into the accept hook, restores,
  spawn provisioning — rides this channel, never a borrowed user principal

USER SESSIONS (per principal+rights; ephemeral; many):
  platform -> app : principal + rights only
  app -> platform : the rights-filtered provides view
  the attribution vehicle for consuming a grain — cheap, never a
  delivery vehicle
```

The asymmetry preserves the floor. On the *requires* side the app receives a caretaker
(already membraned). On the *provides* side the app hands the platform a **raw** impl
object — but that raw reference only ever goes to platformd, which is trusted, and
platformd immediately wraps it in a caretaker before vending it to any consumer. The
thing that reaches a *consumer* is always a platform caretaker, in both directions. A
provider never hands its impl object to a consumer directly.

The handshake is session setup, **not** a capability — it is how an instance's already-
decided bootstrap set is delivered.

### Request a service — not an RPC in the MVP

`requires:` is static, wired at install, delivered in the bootstrap set. A *dynamic*
request — an app asking for a capability it did not declare — is exactly the deferred
**dynamic post-bootstrap introduction** milestone (it drags a consent flow and registry
semantics). So the MVP has no publish/request RPC surface at all: services are entirely
static — manifest declares, install wires, handshake exchanges references.

### Spawn a subagent / launch an app service — the one genuine platform capability

Spawning cannot be statically declared, so it is necessarily a runtime operation — but it
is a *capability*, not an ambient call. An app that may spawn holds `app.spawn.v1` in its
bootstrap set; an app without it simply cannot spawn, because there is no API to reach
for. The chat app does not hold it; an orchestrator agent does.

```text
spawn(package, caps) -> reference to the new instance's provided service

  package : which app package to instantiate
  caps    : a map of capabilities for the subagent's bootstrap set,
            drawn from the caller's OWN held caps (optionally attenuated)
```

The ocap rule applies: you can only delegate what you hold — an agent cannot give a
subagent a capability the agent lacks. The security work is automatic, not special-cased:
the caps passed in `caps` are *arguments to a call on the spawn caretaker*, so they cross
the membrane and are re-wrapped; the subagent's bootstrap set is membraned by
construction, at any spawn depth, by the same transitivity property. Spawn installs
whatever membraned references it was handed — it does nothing clever.

Two revoke granularities fall out for free: sever the agent's own bootstrap caretaker and
the whole subtree dies; sever the per-subagent wrapper minted when a cap crossed into
`spawn` and just that subagent dies. Attenuation is the existing caretaker pattern.

Two open questions inside `spawn`, flagged not answered: whether disposing the spawn-
result reference should tear down the subagent process (couples reference lifetime to
process lifetime — elegant, not always wanted); and whether short-lived subagents get
`app_instances` rows or are ephemeral (a per-request task subagent should not litter the
control DB).

### Launch / readiness

A provided service is not callable the instant the platform mints a caretaker to it — it
is callable once the providing process is up *and has completed its handshake* (exported
its api object). Caretakers to a provided service must therefore be **readiness-
gated**: queue or error cleanly until the provider has exported. For the MVP chain this
means dependency-ordered startup (provider, then enforcer, then chat) or lazy/retrying
caretakers. This is part of the app-supervisor open item.

### MVP scope

The MVP needs **zero** platform-capability surface: everything is static manifest wiring
plus the bootstrap handshake. `app.spawn.v1` is the first platform capability and arrives
with the agent/subagent milestone, not the MVP.

---

## Build order

The novel, highest-risk part — the membrane, including transitive wrapping under
delegation — is built first as a thin end-to-end slice. The well-understood plumbing
backfills after.

```text
1. control-plane SQLite migrations
2. platformd HTTP server
     data dir, migrations, /healthz, /api/objects, /api/audit, serves shell
3. Cap'n Web membrane slice  ← the de-risking step
     a. broker mints a caretaker; stub app holds a remote reference,
        invokes it; caretaker logs the call
     b. broker severs the caretaker; the next invoke fails with a clean
        revocation error
     c. stub app delegates the caretaker to a stub subagent; the
        subagent's call is still logged; severing the parent caretaker
        also cuts the subagent  (transitivity / the floor)
     d. stub app hands the subagent a stub-app-internal object
        peer-to-peer; the broker does NOT see or log it
     checks (a)-(c) witness the invariant; (d) witnesses "the broker
     protects what it granted, not other stuff"
4. bubblewrap sandbox
     empty netns for no-egress apps; netns + route for egress apps
     filesystem: bind-mount state dir + cap socket only
5. provider app (real OpenAI)
     separate sandboxed app, egress: true, holds sealed key
6. enforcer app
     separate sandboxed app, no egress, no secret
     provides + consumes llm.chat.v1, ledger in its own private state
7. chat app (Basic Chat)
     one chat page, history in private SQLite, no OpenAI SDK in the app
8. shell UI
     install/wire apps, grant dialog (interface caps AND net),
     audit log, revoke
```

Step 3's checks are derived from the invariant, not assumed. The provider is a
**separately sandboxed app from step 5**, never in-process: in-process, its authority set
would collapse into platformd's and it would not be a node in the lattice at all.

---

## MVP success criterion

```text
Install Basic Chat, the LLM enforcer, and the OpenAI provider.
Wire chat -> enforcer -> provider; each link is a broker-minted caretaker.
Grant the provider app its net egress capability.
Use chat successfully.
See both hops in the audit log.
Revoke = sever the chat app's caretaker; the next call gets a clean
  CapabilityRevoked error. The enforcer and provider are unaffected.
The OpenAI key never leaves the provider app.
```

Honest caveat for the doc: this proves the grant / audit / revoke control plane (the
membrane) and a real bubblewrap network-isolation boundary. It does not prove VM-grade
isolation, and `egress: true` currently means full outbound internet.

---

## Open items to pin down

```text
sever vs in-flight pipelined call
  Cap'n Web pipelining launches calls against not-yet-resolved
  results, so a sever can land mid-chain. Define: clean revocation
  error at each depth, no partial-result leak. Nail before step 3.

platformd auth
  admin endpoints store the OpenAI key. Bind 127.0.0.1 and add a
  Host/Origin check or a local token (DNS rebinding reaches localhost).

secret sealing
  real OS keychain / KMS, or rename the column and document the
  actual threat model.

objects table
  every capability subject/object has an objects row; typed tables
  hang off it.

app supervisor scope
  crash/restart policy, port-vs-socket for an app's own HTTP, health
  check before routing, reconciling instance status after a platformd
  restart, re-establishing the bootstrap reference set on reconnect
  (Cap'n Web references are session-scoped), and readiness-gating
  caretakers to a provided service until the provider has completed
  its handshake (queue or error cleanly until exported).

macOS
  bubblewrap is Linux-only. Devs on Mac need a Linux VM, or a loud
  unsandboxed-with-warning mode.
```

---

## Deferred

```text
dynamic post-bootstrap introduction        ✅ BUILT (docs/powerbox.md)
  A grain requests an interface it wasn't wired with; its owner
  grants it in the shell; approval rides the ordinary offer
  machinery (a broker grant chained under the approver's own access,
  caretaker-wrapped, replayed). The grain names an interface, never a
  source; a human decides asynchronously; the broker's caretaker is
  the floor. powerbox_request.v1 + the consent queue + the shell
  cards. Deferred within it: persisted denials / rate limiting,
  request expiry, agent-policy auto-approval.

app.spawn.v1 and the platform-capability surface
  the first runtime platform capability; lets a holder spawn
  subagents/app services with an attenuated subset of its own caps.
  Arrives with the agent/subagent milestone. The MVP has zero
  platform-capability surface (static manifest wiring only).

install-from-Git and app build      (build = arbitrary code execution;
                                      needs heavy sandboxing of its own)
distributed capability handoff      (cross-node; single-node delegation
                                      is core, via the membrane)
containers / workerd
agent sandboxes beyond bubblewrap
Forge, repo write caps, app store, self-update
browser automation
email / calendar / Home Assistant
```

Note: single-node delegation and attenuated subagents are **core**, not deferred — the
membrane is built for them. Only *cross-node* capability handoff is deferred.

The invariant is what matters: the broker protects exactly the capabilities it granted;
every such capability carries a broker-minted caretaker; the membrane is transitive, so
no reference to a real resource ever escapes the floor; every component's authority set
is explicit and minimal.
