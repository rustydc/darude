# Grist Pad

A spreadsheet you can program from outside: Grist + code-exec
packaged as one multi-grain darude package, with the code-exec
sub-grain pre-wired to the spreadsheet so scripts see `grist` as
an always-on tool.

This is the rustpad-with-code-exec pattern, applied to
structured data instead of free-form text.

## Architecture

```
       browser ──http──> http.sock ──socat──> grist:8484
                                                ▲
                                                │ X-Darude-Username
                                                │
   agent ──capnp(code.exec.v1)──> code-exec session.sock
                                       │
                                       │ grist.v1 (intra-package from: grist)
                                       ▼
                                  grist session.sock <──── grist-bridge
                                                              │
                                                              └──http──> grist:8484
```

Two grains, one package:

* **Grist Pad** (`grist` grain) — the spreadsheet. HTTP UI on
  `/`, capnp `grist.v1` on session.sock. Same binary, same
  start.sh, same `dist/` as the standalone `apps/grist` package.
* **Grist Pad (scripts)** (`code` grain) — code-exec, no UI.
  Has `grist.v1` declared as a static `requires`, so every
  session it serves starts with `grist` already bound and
  callable from Monty.

The intra-package `from: grist` wire mints a broker grant at
launch — no powerbox click required to connect the two halves.

## Two ways to use it

**Agent flow (the interesting one).** Powerbox-offer
`code.exec.v1` from "Grist Pad (scripts)" into your agent's
chat. The agent runs Monty scripts where `grist` is a typed
object:

```python
# Bulk re-label by owner
for r in grist.list_records({"table": "Tasks", "limit": 200}).resp.records:
    if r.fields["Owner"] == "alice":
        grist.update_records({
            "table": "Tasks",
            "records": [{"id": r.id, "fields": [
                {"key": "Status", "valueJson": '"reviewing"'}
            ]}]
        })

# Or just ask SQL
result = grist.sql({"query": "SELECT Owner, COUNT(*) FROM Tasks GROUP BY Owner", "args": []})
for row in result.resp.rows:
    print(row.values)
```

Per-user attribution flows through: code-exec is bound to the
agent's session principal, the `grist` cap inside is bound to
the same principal, so Grist's user-action log shows the real
user behind every row touched by the script.

**Direct flow.** Offer `grist.v1` from "Grist Pad" the same
way you'd offer the standalone grist package — read/write/sql
from any caller, no scripting layer in between. Both surfaces
are independent; you can wire one, the other, or both.

## Setup

```sh
# Bring up the grist build (used by both this package and the
# standalone apps/grist install).
./../grist/fetch.sh

# Build the rust binaries.
cd ../../platformd-rs
cargo build --release -p darude-code-exec -p darude-grist-bridge

# Install
darude install ./apps/grist-pad
```

The launch chain comes up in topological order — grist first
(provides `grist.v1`), then code-exec (requires it via `from:`).

## Difference vs. standalone

If you already have a standalone `apps/grist` instance, you
still want this package if you want the code-exec wire baked in.
The two installations are independent (each has its own grain
state, its own doc, its own session pool entries); they don't
interfere.

If you don't care about scripts and only want the spreadsheet
UI + `grist.v1`, install `apps/grist` instead — lighter (one
grain, no code-exec process), same surface.
