# SilverBullet grain

[SilverBullet](https://silverbullet.md) packaged as a darude grain.

## What it is

SilverBullet is a markdown-based personal knowledge platform — a
hackable wiki with wiki-links, queries, and Space Lua scripting, whose
entire state is a folder of plain markdown files ("a space"). This
grain runs the upstream server binary **unmodified** alongside a Rust
bridge (`silverbullet-bridge`) that exposes a `silverbullet.v1` capnp
interface for other grains (and the agent) to read and write pages.

## Architecture

```
   browser ──http──> http.sock ──ingress bridge──> silverbullet:3000
                                                       │
   agent / other grain ──capnp──> platformd ──platform.sock──> silverbullet-bridge
                                                       │ (HTTP /.fs)
                                                       └──> silverbullet:3000
```

* **silverbullet** — upstream release binary, listens on
  `127.0.0.1:3000`, space at `/darude/state/space`.
* **silverbullet-bridge** — capnp ↔ the `/.fs` HTTP file API. Registers
  `silverbullet.v1` over the grain's `platform.sock` (dial-out;
  registration = readiness). Mutations are gated by the
  session's rights, frozen at handshake: `write` (or `owner`) unlocks
  them, so a `read` grant is a genuinely read-only view of the space.

## Single-user model (and why there are no patches)

Every other note port needed identity surgery to be multi-user inside
one grain (memos' trust-header patch, hedgedoc's six patches, outline's
forward-auth). SilverBullet is single-user per space **by design** —
which is exactly the platform's per-user grain model. So:

* one grain = one space = one user's notebook;
* sharing = delegating the grain capability (the platform's normal
  sharing story), not an in-app user system;
* auth stays **off** (no `SB_USER`): the platform proxy is the gate, as
  for every grain, and the grain is unreachable without a session;
* the server-side shell backend is disabled (`SB_SHELL_BACKEND=off`)
  and egress stays false — plug installation from the network is
  deliberately unavailable; the bundled standard library ships inside
  the space.

## Why it's in the catalog: agent memory on plain markdown

The space is plain markdown files behind a trivial HTTP API, which
makes `silverbullet.v1` the simplest agent-facing notebook surface in
the catalog: an agent writes pages, the user reads (and queries, and
scripts over) the same pages in a full PKM UI. `changesSince` + `watch`
(durable, hibernation-correct — `docs/durable-held-caps.md`) let an
agent react when the user edits.

## Setup

```sh
# fetch the upstream release binary, build the bridge, pack the image
./fetch.sh

# install in your darude (from the shell or CLI):
darude install ./apps/silverbullet
```

## Schema

See `platformd-rs/crates/apps/silverbullet-bridge/silverbullet-v1.capnp`.
Methods:

* `listPages()` / `readPage(name)` / `writePage(name, text)` /
  `deletePage(name)` — markdown pages, named without `.md`
  (`journal/2026-07-13`).
* `listFiles()` / `readFile(path)` / `writeFile(path, data)` /
  `deleteFile(path)` — raw files (attachments, Lua scripts, anything).
* `queryPages(req)` — structured reads without the runtime API (below):
  filter pages by tag, frontmatter attributes (equality, ANDed, dotted
  paths for nesting, contains-semantics on list values), and/or a
  content regex — all filters ANDed, so "pages tagged #meeting
  mentioning postgres" is one call. Matching lines come back per page
  (1-based, capped, long lines truncated). The regex engine is
  linear-time (no backtracking) with a bounded compile, so caller
  patterns can't wedge the bridge. The bridge parses YAML frontmatter
  + inline `#tags` itself, per call — O(pages read), fine at
  personal-space scale. Deliberately smaller than Space Lua queries:
  pages only, no tasks/items/paragraphs.
* `changesSince(req)` — idempotent drain: file events after a cursor
  (created/lastModified millis), oldest-first. Deletes are not
  observable (the bridge polls the listing; a deleted file just stops
  appearing).
* `watch(req)` — durable change notification: pass a persistable
  Trigger; the bridge `save()`s it and fires it (with a cursor) on each
  coalesced change, waking a hibernated Sink per its wakeup policy.
  `Watch.stop()` ends it.

## Known limitation: the object index lives in clients

SilverBullet v2 runs all Space Lua, plugs, and the object index in the
*client* — the server is a file store. Two consequences:

* Agents can't use SilverBullet's own query engine. `queryPages` is
  the bridge-side answer for structured reads (tags + frontmatter);
  anything richer means parsing pages agent-side.
* Space Lua automations only fire while a client is connected — an
  agent write with no browser open sits inert until the user next
  opens the space. Agent-side reactions should use `watch`, not Lua.

Upstream's full fix is the **runtime API** (`/.runtime/lua`,
`/.runtime/objects/{tag}`): the server drives a headless Chromium
running the real client, giving HTTP access to the live index and Lua.
Adopting it here is a deliberate non-goal for now — it means packing
Chromium into the grain image (~700MB, ~200MB RAM per grain) and
proving Chrome runs under the gVisor tier. If that spike ever happens,
gate Lua eval behind `write` in the bridge: `/.runtime/lua` can mutate
the space, and a `read` cap must not launder writes through it.

## Offline note

The SilverBullet client is an offline-capable PWA (service worker +
IndexedDB sync). Grain subdomain dispatch serves it at the root path,
so the service worker scope works normally; background sync rides the
grain session cookie, so a long-expired session degrades to read-only
cache until the user revisits through the shell.
