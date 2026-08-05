# User-supplied LLM keys — grain-owned config

A provider grain (OpenAI, Anthropic) needs an API key that belongs to
the *user*, is *secret*, and must never become platform state: the key
is the grain's authority over an external account, so it lives as
private grain state end to end — never in the control plane, never in
audit.

The flow is grain-owned:

```
launch (keyless)  →  open the grain  →  its own key-entry web UI
                                        → private state file
                                          (openai_key / anthropic_key)
```

- **Launch is keyless.** Providers boot with no key and serve a clean
  "not configured" state (the router/chat above them degrade to an
  empty catalog + clear per-call errors until a key lands).
- **The grain serves its own config page.** The OpenAI provider's
  key-entry UI (`key_ui.rs`), the Anthropic provider's equivalent, and
  the github/ha bridges' connection pages are all ordinary grain HTTP
  faces, proxied like any grain route. Writes require edit/owner
  permission (the platform injects `X-Darude-Permissions`); no endpoint
  ever returns the key value.
- **The key never touches the platform.** It goes browser → grain route
  → grain state dir. `e2e-userkey-rs.sh` pins this: after configuring a
  key, the sentinel appears in the grain's private key file and nowhere
  in `control.sqlite` or the audit log.
- **Spawn-time seed (grain-to-grain).** A SPAWNING grain can seed a
  child's first run via `spawn.v1 params` — opaque JSON written to the
  child's private `init.dat` before boot. The provider/bridge
  `seed_from_init` helpers promote it into the canonical state files
  once, on first run only (a configured grain is never clobbered).
  This is the same channel basic-chat uses for subagent depth and the
  enforcer for `budgetTokens`.

## What was retired

The first-run config FORM machinery — manifest `config:` blocks,
`Factory.describe().configSchema`, `Factory.spawn().initialConfig`, the
HTTP launch `initialConfig`, and the shell's pre-launch form — is gone.
It had exactly one declared user (the OpenAI provider) and duplicated
the in-grain UI every real app had already converged on. A manifest
declaring `config:` now fails at parse with a pointer here; the capnp
`configSchema`/`initialConfig` fields remain on the wire (always
empty / never read) for numbering stability.

## Open question: agent-driven configure

An AGENT can't click a web form. Today its only configure channel is
`spawn.v1 params` at birth — there is no post-launch, capability-shaped
"configure" surface an agent can call on an existing grain (the web UI
is human-only). If agents need to provision providers/bridges — set a
key, point a bridge at a backend — that wants a deliberate design:
perhaps a `configure.v1`-style cap a grain may export (introspectable,
auditable, rights-gated like any cap), rather than resurrecting a
platform-mediated config schema. Unresolved; noted here so the deleted
form isn't re-invented by accident.
