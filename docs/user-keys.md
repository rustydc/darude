# User-supplied LLM keys — first-run config

The provider grain holds the API key, and only the provider grain. What
was missing was a way for the *launcher* to supply that key at spawn
time instead of hand-editing the grain's state or using its web UI.
First-run config closes that: a package declares config fields, the
shell prompts for them at launch, and the answers ride into the grain's
private state before it boots. The key is grain-private end to end — it
never touches the control plane or the audit log.

## The path

```
manifest config:  →  Factory.describe().configSchema  →  shell form
                                                             │
                     Factory.spawn().initialConfig  ◄────────┘
                     (also POST /api/apps/:id/launch initialConfig)
                                │
                     init.dat (JSON, default grain's private state dir)
                                │  written before boot
                     grain seeds its canonical key file on first start
```

A manifest declares the fields:

```yaml
config:
  - key: key
    label: OpenAI API key
    secret: true
  - key: model
    label: Default model (optional)
```

`Factory.describe()` reports these as `configSchema` (and `/api/apps`
mirrors them for the shell). The launch dialog renders a field per
entry — `secret: true` becomes a password input. The answers travel as
`Factory.spawn().initialConfig` (capnp) or `initialConfig` on the HTTP
launch — both converge on `shelf::spawn_from_package`, which writes them
as JSON to the default grain's `init.dat` *before* the supervisor starts
the process. The grain reads `init.dat` on first boot and promotes the
values into its own canonical private files.

## Why it's safe

- **The key is never a platform secret.** It arrives as
  `initialConfig`, is written straight to the grain's private state
  dir, and is read only by the grain. There is no `secrets` table
  (dropped in migration 0019), no env injection, no control-plane row.
  The `e2e-userkey-rs.sh` asserts the key is absent from
  `control.sqlite` and `/api/audit` after a launch.
- **`init.dat` is first-run only.** The provider's `seed_from_init`
  (`llm-openai-provider/src/key_ui.rs`) no-ops once a key file exists,
  so it seeds a fresh grain but never clobbers a configured one; and
  each instance has its own state dir, so a keyless launch stays
  keyless.
- **The web UI still works.** For the OpenAI provider, first-run config
  and the existing key-entry web UI write the *same* canonical file —
  config is a convenience seed, the UI is how you rotate the key later.

## What this unlocks

`llm-openai-provider` is now a normal installable factory: launch it,
paste your key in the first-run form, and wire its `llm.chat.v1` into a
chat via the powerbox — no bundled `agent` package required, no
platform-held key. The provider stops being a building block you can
only reach through the `agent` bundle.

## Pieces

| Piece | Where |
| --- | --- |
| `config:` manifest block + parse | `crates/platformd/src/manifest.rs` (`ConfigField`) |
| `Factory.describe().configSchema` | `crates/platformd/src/rpc/shelf.rs` |
| `/api/apps` config + launch `initialConfig` | `crates/platformd/src/http.rs` |
| init.dat write (before boot) | `shelf::spawn_from_package` |
| First-run seed in the provider | `llm-openai-provider/src/key_ui.rs` (`seed_from_init`) |
| Shell first-run form | `shell/app/main.js` (`LaunchDialog`) |
| End-to-end proof | `scripts/e2e-userkey-rs.sh` |

## Deferred

- **At-rest encryption of grain state.** The key sits as plaintext in
  the grain's private state dir — mount isolation, not crypto. Sealing
  (TPM/KMS or an operator passphrase) is a separate milestone
  (README's honest-residuals list).
- **anthropic provider first-run config.** `llm-anthropic-provider`
  reads its key from a state file too but has no `config:` block yet;
  adding one is a one-line manifest change once its `main.rs` gains the
  same `seed_from_init` call.
