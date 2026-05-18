# Panopticon

Capability App Runtime — MVP build. The design lives in
[`docs/plan.md`](docs/plan.md); this README is the operator's view.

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

## Quickstart

```sh
pnpm install
pnpm build

# The four de-risking membrane invariants (step 3):
#   (a) mint, (b) sever, (c) transitive delegation, (d) peer-to-peer unprotected
pnpm membrane:check

# End-to-end MVP success criterion (drives the whole chain under bwrap with
# a fake OpenAI provider, validates audit + sever):
pnpm e2e

# Run platformd for real (fake mode, no key required):
AISTORM_FAKE_OPENAI=1 pnpm platformd
# then open http://127.0.0.1:7777/shell/

# With a real OpenAI key:
OPENAI_API_KEY=sk-... pnpm platformd
```

The shell UI at `/shell/` lists instances, capabilities (with a sever
button), and the audit log. The chat UI is at `/app/<chat-instance-id>/`,
linked from the instances tab.

## How it maps to the plan

| Plan step                                    | What's here                                                                   |
| -------------------------------------------- | ----------------------------------------------------------------------------- |
| 1. control-plane SQLite migrations           | `packages/platformd/src/migrations/`                                          |
| 2. platformd HTTP server                     | `packages/platformd/src/server.ts` + `index.ts`                               |
| 3. **Cap'n Web membrane slice** (de-risking) | `broker.ts`, `caretakers.ts`, `membrane-check.ts` — all four invariants PASS  |
| 4. bubblewrap sandbox                        | `sandbox.ts` — empty netns for no-egress, full netns for egress               |
| 5. provider app                              | `apps/llm-openai-provider` (with `AISTORM_FAKE_OPENAI=1` fake mode for tests) |
| 6. enforcer app                              | `apps/llm-enforcer` — provides + consumes `llm.chat.v1`, in-memory ledger     |
| 7. chat app                                  | `apps/basic-chat` — one chat page, in-memory history, no OpenAI SDK           |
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
