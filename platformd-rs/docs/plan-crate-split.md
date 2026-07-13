# Plan: splitting `darude-platformd` to speed up compilation

## Problem

`crates/platformd` is **~25,400 lines of Rust in a single crate**. Cargo's
unit of type-checking, codegen, and linking is the crate, so *any* source edit
re-checks and re-codegens the crate and always re-links it. Measured on a clean
container:

| Scenario                              | Release | Debug |
|---------------------------------------|--------:|------:|
| Edit one source file, rebuild         |   ~37s  |  ~4s  |
| `cargo check` (type-check only)       |    —    |  ~2s  |

`http.rs` (4,751 lines) and the `rpc/` subtree (~7,000 lines, of which
`generic_caretaker.rs` is 2,253) are the largest and most actively edited
areas, and every touch pays for the whole crate.

The fix is to split the crate along real dependency seams so an edit only
rebuilds the changed crate plus its reverse-dependencies, and independent
crates compile in parallel.

## The graph is not a tree

The internal `crate::<module>` graph has genuine cycles, and Rust crates cannot
be circular — so a split can only follow the acyclic seams:

```
http    ↔ events, http ↔ grain_log, http ↔ backup     (via 5 shared http helpers)
state   ↔ supervisor ↔ snapshot ↔ events ↔ rpc         (AppState hub — a true SCC)
powerbox ↔ rpc                                          (one predicate: is_platform_synth)
install ↔ rpc, shelf ↔ rpc                              (via AppState back-references)
```

The middle — `state, supervisor, snapshot, events, rpc, powerbox, install,
shelf` (~14k lines) — is one strongly-connected cluster held together by
`AppState` (defined in `state.rs`, 12 fields wiring `snapshot`/`events`/
`supervisor_tx` together). It cannot be sliced without inverting those
dependencies.

Three seams *are* clean and worth cutting.

## Foundation (clean leaves)

These depend only downward, no cycles:

```
auth        → (none)
manifest    → (none)
egress      → (none)
users       → auth
owners      → users
handoff     → auth
share_links → auth
```

Everything else in the crate depends *into* this set, nothing here depends back
out. ~4,000 lines, mechanical to extract.

## Status

- **Stage 1 — done.** `darude-platformd-foundation` extracted (auth, users,
  owners, manifest, egress, handoff, share_links), re-exported via the facade.
- **Stage 2 — done.** Request-context helpers hoisted to `core::reqctx`, then
  `http` + the `platformd` bin extracted into `darude-platformd-http`. Editing
  `http.rs` now rebuilds ~1s (debug) instead of the whole monolith.
- **Stage 3 — not started** (split `rpc/`; optional, see below).

## Staged plan (ROI-ordered)

### Stage 1 — `darude-platformd-foundation`  (low risk, mechanical) — DONE

Extract `auth, users, owners, manifest, egress, handoff, share_links` (~4,000
lines) into a new crate. Removes 4k lines from the monolith's compile unit and
lets it build in parallel. No cycles to break.

### Stage 2 — extract `http` as a top crate  (**highest ROI**) — DONE

`http.rs` sits at the *top* of the graph — only `main` depends on it — and is
the most-edited file. The only thing entangling it downward is five helper
functions that lower modules import back out of it:

```
json, err                        — trivial Response builders
session_user, require_instance_manager, instances_payload
                                 — take &AppState, touch db + owners only
```

`events.rs`, `grain_log.rs`, and `backup.rs` each `use crate::http::{…}` of
these. The helpers depend only on `AppState` + `db` + `owners` — i.e. they
belong *below* http, not in it. Move them into a `reqctx` module in the core
crate, repoint the three importers, and then **nothing depends on `http`
except the bin**. Editing `http.rs` recompiles the http crate + a thin bin
instead of all 25k lines. This is the single biggest day-to-day win.

### Stage 3 — split `rpc/` out of the core SCC  (higher value, real work)

`rpc/` is ~7,000 lines and actively developed. It is stuck in the core SCC via:

- `powerbox → rpc` (a single `crate::rpc::is_platform_synth(interface)` call), and
- `rpc → state/install/shelf` back-references through `AppState`.

Invert those few edges — move `is_platform_synth` down (or into `powerbox`),
and pass state into rpc via a handle/trait rather than importing `state`
directly — and `rpc` becomes its own crate that depends on core but is not
depended-on by it. Editing `rpc/*` then rebuilds only rpc + http + bin. Needs
design work on the `AppState` hub; do it only if Stages 1–2 don't relieve
enough pain.

### Stays in the core crate

`state, supervisor, snapshot, events, install, shelf, powerbox, grain,
state_templates, backup`. `AppState` is the hub of the SCC; fully untangling it
is a separate, larger effort with diminishing returns.

## Keeping it non-disruptive

The `tests/` integration suite imports `darude_platformd_lib::supervisor`,
`::http`, `::auth`, etc., and `main.rs` builds on the same lib. Keep
`darude_platformd_lib` as a **thin facade** that re-exports each new crate's
modules at the same paths:

```rust
pub use darude_platformd_foundation::{auth, users, owners, manifest, egress,
                                      handoff, share_links};
pub use darude_platformd_http as http;
// …core modules stay declared here…
```

The foundation re-export works exactly this way. `http` is the exception:
re-exporting it from core would re-create the cycle (core → http → core), so
instead the two http-driven integration tests (`grain_handoff`, `ws_proxy`)
and the `platformd` bin moved up into the `darude-platformd-http` crate, and
they import `darude_platformd_http::http` directly. Everything else — the
remaining `tests/` and `main`'s core imports — resolves through the facade
unchanged. All bins still emit to `target/{debug,release}/` flat, so
`target/debug/platformd` is unchanged and `dev-setup.sh` / the `e2e-*.sh`
scripts need no edits.

## Expected payoff

- After **Stage 2**: editing `http.rs` stops recompiling the monolith — just
  the http crate + bin.
- After **Stages 1 + 3**: foundation and rpc become independent compile units
  that build in parallel and don't invalidate each other on unrelated edits.

## Sequencing

Each stage is a self-contained PR:

1. Stage 1 — foundation crate + facade re-exports. Verify: `cargo build`, e2e.
2. Stage 2 — move the 5 helpers to `reqctx`, extract `http` crate. Verify: e2e.
3. Stage 3 — invert rpc back-edges, extract `rpc` crate. Verify: e2e + the
   rpc-heavy scripts (subagent, trigger, schedule).
