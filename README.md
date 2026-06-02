# Darude

Capability App Runtime. **Darude** is the platform — the membrane,
runtime, sandbox, sharing, identity. **Noisestorm** is the (eventual)
agentic framework that lives inside it; today that's the three-app
LLM chain (provider → enforcer → chat).

The design lives in [`docs/plan.md`](docs/plan.md); this README is the
operator's view. For a hosted demo on AWS, see
[`deploy/README.md`](deploy/README.md) — one EC2 box, Docker Compose,
Caddy with wildcard TLS via Route 53.

```text
chat app ──llm.chat.v1──> enforcer ──llm.chat.v1──> provider ──HTTPS──> OpenAI
```

Every internal arrow is a broker-minted **caretaker** in a **membrane**:
holding the reference *is* holding the capability; the broker mints, severs
(revoke), and each caretaker logs its own invocations. Apps run under
`bubblewrap`; `egress: false` means an empty network namespace (`ENETUNREACH`).
The OpenAI key lives only in the provider's process env.

## Components

- `packages/platformd` — control plane: SQLite migrations, the broker
  (the membrane), the supervisor (spawns apps under bwrap, runs the
  Cap'n Web bootstrap handshake), the HTTP server, and the shell UI.
- `packages/runtime` — shared interfaces (`llm.chat.v1`), manifest schema,
  and the app-side `connectToPlatform` bootstrap helper.
- `apps/llm-openai-provider` — holds the OpenAI key, has egress.
- `apps/llm-enforcer` — no secret, no egress; provides AND consumes
  `llm.chat.v1`. Budget ledger is private state.
- `apps/basic-chat` — pure consumer; HTTP UI; no egress.
- `apps/collab-notes` — a small **Java** collaborative-notes app
  demonstrating the `runtime: command` manifest shape (any binary, not
  just Node) and per-user attribution via the proxy's identity headers.
- `apps/wave` — **real Apache Wave 0.4.0-incubating**, the last release
  before the project retired. Runs on OpenJDK 8 under bwrap with
  `socat` bridging UDS↔TCP-loopback. See `apps/wave/README.md` for the
  modernization notes (no Wave source changes; just JDK pin + sandbox
  wiring).

## Multi-user model (Sandstorm-style)

- **The shell owns all auth.** Apps have no login pages, see no passwords.
- **Grains are per-user.** Provider + enforcer are platform-shared. Each
  user gets their own chat grain on signup.
- **Per-request identity reaches apps as HTTP headers** injected by the
  `/app/<id>/*` reverse proxy:
  - `X-Darude-User-Id` — opaque, **per-instance** (unlinkable across
    grains), derived from a server salt + instance id + user id.
  - `X-Darude-Username`, `X-Darude-Display-Name`
  - `X-Darude-Permissions` — comma-separated, from the `http.route.v1`
    capability's `rights`.
  - `X-Darude-Tab-Id` — per-browser-tab identifier.
  Any inbound `X-Darude-*` headers are stripped before forwarding.
- **Per-grain subdomain routing with cookie isolation.** Each grain
  with HTTP routes gets a hostname slug (`<app>-<random>.localhost`)
  stored in `app_instances.route_host`. A single TCP listener routes
  by `Host` header. The shell session cookie is host-only on
  `localhost` and is *not* sent to `*.localhost`; a separate
  HMAC-signed `darude_grain` cookie is set on each grain subdomain
  via a brief shell→grain handoff dance. A compromised grain server
  cannot impersonate the user against the shell.
- **Sharing is a capability.** A share = grant a user-subject a
  `http.route.v1` capability over an instance-object. Sever it from the
  shell's capabilities tab and the next request fails — same broker
  machinery as the app-to-app caps.
- **Delegation tags.** A capability row carries an optional
  `display_tag` ("agent", "automation", "review link"). Shares can be
  labeled; apps can label sub-caps via `cap.withTag(name)`. The audit
  log shows the tag inline ("alice [agent]"); tagged children are
  severable independently of the parent, so revoking the [agent] sub-cap
  does not revoke alice's own direct access.
- **Sharing by URL (Sandstorm-style).** Owner generates `/shared/<token>`
  with permissions + an optional tag; the URL itself is the capability.
  Each recipient who clicks it creates a CHILD capability row parented
  to the token's row. Revoke a single recipient by severing their child
  cap; revoke the link itself by severing the parent — the membrane's
  transitive sever drops every redemption at once.
- **Anonymous redemption + signup-via-link.** When the link is created
  the owner can mark `allowAnonymous` (logged-out visitors get an
  ephemeral anonymous user + session, distinct opaque per-instance id
  per visitor, still unlinkable across grains) and/or `allowSignup`
  (logged-out visitors land on a token-gated signup form that creates a
  real account and redeems in one shot). Default is login-required.
- **Ambient vs. consent.** The per-instance opaque user id, username,
  display name, permissions, and tab id are ambient. Richer info (email,
  picture, cross-grain identity) would go through a separately-granted
  `user.identity.v1` capability — designed but not implemented yet.

## Quickstart

```sh
pnpm install
pnpm build

# The four de-risking membrane invariants:
pnpm membrane:check

# End-to-end multi-user success criterion (provisions admin + bob, shares
# alice's chat with view-only access, severs the share):
pnpm e2e

# Run platformd. First boot prints a setup URL on stdout — visit it to
# create the admin. From then on, sessions are cookies.
DARUDE_FAKE_OPENAI=1 pnpm platformd
#   → http://127.0.0.1:7777/setup?token=...   (one-time, create admin)
#   → http://127.0.0.1:7777/login             (subsequent logins)
#   → http://127.0.0.1:7777/shell/            (admin shell, after login)

# With a real OpenAI key:
OPENAI_API_KEY=sk-... pnpm platformd
```

The shell UI at `/shell/` lists the current user's instances (or all,
if admin), the membrane's capabilities (with a sever button), and the
audit log. The chat UI is at `/app/<chat-instance-id>/`, linked from the
instances tab.

## How it maps to the plan

| Plan step                                    | What's here                                                                   |
| -------------------------------------------- | ----------------------------------------------------------------------------- |
| 1. control-plane SQLite migrations           | `packages/platformd/src/migrations/`                                          |
| 2. platformd HTTP server                     | `packages/platformd/src/server.ts` + `index.ts`                               |
| 3. **Cap'n Web membrane slice** (de-risking) | `broker.ts`, `caretakers.ts`, `membrane-check.ts` — all four invariants PASS  |
| 4. bubblewrap sandbox                        | `sandbox.ts` — empty netns for no-egress, full netns for egress               |
| 5. provider app                              | `apps/llm-openai-provider` (with `DARUDE_FAKE_OPENAI=1` fake mode for tests) |
| 6. enforcer app                              | `apps/llm-enforcer` — provides + consumes `llm.chat.v1`, in-memory ledger     |
| 7. chat app                                  | `apps/basic-chat` — chat UI, SQLite-durable history + auto-compaction, no OpenAI SDK |
| 8. shell UI                                  | `packages/platformd/src/shell/` — instances · capabilities · audit            |

## What's intentionally *not* here

This proves the grant / audit / revoke control plane (the membrane) and a
real bubblewrap network-isolation boundary. It does not prove VM-grade
isolation. `egress: true` currently means **full outbound internet** — the
allowlisting forward proxy is deferred.

Deferred to follow-on milestones (see `docs/plan.md`):

- Dynamic post-bootstrap introduction (consent flow + grant UI).
- `app.spawn.v1` and the platform-capability surface (agent / subagent
  delegation at runtime).
- Install-from-Git and the build sandbox.
- Egress allowlist + forward proxy.
- Secret sealing via OS keychain (today secrets are plain bytes in the
  control DB — the column is named `encrypted_value` so the word "sealed"
  doesn't do work the code does not).
- macOS support (bubblewrap is Linux-only; the design's open item).

## Topology in one diagram

```
              (HTTP) :7777
                 │
                 ▼
            ┌─────────┐        control.sqlite        ┌────────────────────┐
            │platformd│◄──┬─── (objects,             │ shell UI /shell/   │
            └────┬────┘   │     capabilities,        └────────────────────┘
                 │        │     audit_events,         /app/<chat-id>/ proxy
                 │        │     secrets, packages)        │
                 ▼        │                               ▼
        ┌────────────────────────────────────────┐  ┌─────────────┐
        │     supervisor + broker (membrane)     │  │  basic-chat │
        │  · spawns app subprocesses under bwrap │  │  egress:false│
        │  · cap socket per instance             │  └──────┬──────┘
        │  · readiness-gated bootstrap handshake │         │ llm.chat.v1
        │  · caretaker per capability — logs,    │         │ caretaker
        │    severable, transitively wrapping    │         ▼
        └────────────────────────────────────────┘  ┌─────────────┐
                                                    │ llm-enforcer│
                                                    │ egress:false│
                                                    └──────┬──────┘
                                                           │ llm.chat.v1
                                                           │ caretaker
                                                           ▼
                                                    ┌─────────────┐
                                                    │  provider   │
                                                    │ egress:true │  ──HTTPS──► OpenAI
                                                    │ holds key   │
                                                    └─────────────┘
```
