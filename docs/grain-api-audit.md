# Grain API review and object capabilities

This review covers the 40 app manifests in [apps](../apps) and [crates/apps](../platformd-rs/crates/apps), their Cap'n Proto interfaces, provider session setup, and selected authority checks. It includes runtime registrations and the platform volume interface used by Drive. It excludes test fixtures, vendor trees, upstream REST endpoints and browser routes. There are 35 static API declarations across 28 distinct names, one dynamic provider, and four apps without a public Cap'n Proto API. A shared interface can have multiple implementations.

This is a source review. The four new providers have cross-grain tests. The other rows describe the code and proposed boundaries, without claiming that every provider has been exercised against its upstream service.

## What to address next

1. **Align Grist's RPC grants with its UI.** [The bridge](../platformd-rs/crates/apps/grist-bridge/src/main.rs) constructs `GristBridge` with a principal, without the declared read, write and schema rights. It forwards the username to Grist. [The browser integration](../apps/grist/test-access.py) also uses a permissions header. Upstream user roles alone cannot represent two differently narrowed grants for one account. Gate writes and schema changes in the bridge, including mixed action batches, and test both grants under the same principal. Until then, avoid relying on a read-only API grant for an account with broader upstream access.
2. **Separate running an agent from viewing its chat.** [Basic Chat](../platformd-rs/crates/apps/basic-chat/src/main.rs) advertises view and edit. Its RPC runner receives the app context and exposes run and start, with no local distinction between those rights. Treat access to this interface as authority to run the agent with its tools. Require explicit run authority at the provider and scope continuation to a returned conversation handle. Test detached completion and the spawned subagent path too.
3. **Give consumers narrower roots.** A script that already holds the entire calendar can still call it after opening a busy reader. To isolate an automation, give the recipient only the child. Add a shell picker for that handoff, show the actual writable scope, and let users inspect and sever the grant. For CapsScript, exporting one function should be as easy as sharing the whole deployment.
4. **Make returning a durable object routine.** Apply the same contract to a whiteboard page, a Grist table and a volume directory next. Separate durable callbacks from the lifetime of the subscription control handle. Test each across a real process stop, membership loss and parent revocation. Keep credential configuration and arbitrary commands out of narrow interfaces.

## Phase 1

Each root still scopes a single grain. New methods at the end of the existing schemas return typed objects. The following examples use CapsScript labels chosen when connecting grains.

| Provider | Object entry points | What a recipient can do |
|---|---|---|
| [Relay](../platformd-rs/crates/apps/relay/relay-v1.capnp) · relay.v1 (view/edit) | `openRoom`, then `openThread` or `openMessage`. Get a `poster` from the root, room or thread. | Read one room, one thread or one message and its attachment. A poster only posts to the fixed room or thread. Each use rechecks membership as the issuing member. |
| [Projects](../platformd-rs/crates/apps/projects/projects-v1.capnp) · projects.v1 (view/edit) | `openList`, `openCard`, `cardCreator`. A card can return its `checklist`. | Page active cards in one list, read/edit or comment on one card, or work with just its steps. A creator adds to one specific list. |
| [Calendar](../platformd-rs/crates/apps/calendar/calendar-v1.capnp) · calendar.v1 (busy/view/edit) | `openEvent`, `availability`, `creator` | Read or replace/delete one event or series with version checks, list busy intervals without details, or create events with fresh IDs. Deleting and recreating the same CalDAV path invalidates old handles. |
| [Jot](../platformd-rs/crates/apps/jot/jot-v1.capnp) · jot.v1 (view/edit) | `openSection`, `openItem`, `appender` | Read a store/category, read/check/rename one item, or add to one section. An appender returns no item details and leaves matching checked items alone. Empty section ID means ungrouped. Recreating a deleted heading invalidates its old handles even if the client reuses its ID. |

Combined read/write objects default to read-only. Every writable derivation requires `writable=True` and a writable parent. Write-only factories require edit and expose a single operation. A read-only handle can still list a write method in its type, but the server refuses it. A card or item opened directly follows that object. One opened through a list or section only works while it belongs there, including after restoration. A list-derived card must also be active. These are live containment rules, so moving the same object back can restore access. Sever a grant to end access permanently.

For example, a script with both roots can read one project checklist and post its progress to a fixed Relay thread.

```python
card = await projects.openCard(id=42)
steps = await card.checklist()
dest = await relay.poster(roomId=1, threadId=73)
data = await steps.read()
total = len(data["steps"])
done = len([s for s in data["steps"] if s["checked"]])
await dest.post(text=f"{done}/{total} complete", nonce="report-42-2026-08-10")
```

Use a fresh nonce for a new post and reuse it on retries. A recipient given just `steps` and `dest` can run the last four lines. It cannot read card notes, browse the room, or choose another destination through those objects. A poster can still send arbitrary text, including mentions. Delegate it only to someone trusted to speak as the issuing principal.

### Implementation and verification

- Each returned result has `cap`, `interfaceId` and `schema`. A generated client gets the typed cap. Agent Core and CapsScript already recognize the inline schema. The wire registry also indexes directly nested interface IDs under the parent schema on registration and reload. These names support introspection and do not declare new grantable roots.
- The broker tracks the parent, forwarding and revocation. The [runtime helper](../platformd-rs/crates/runtime/src/objects.rs) authenticates the provider's recreation data with a grain-local key. It preserves the original object, permission and relevant actor across a wake. The recipient never supplies an actor for a write. Keep the key with private grain state when backing it up. Restore data is authenticated and remains readable to the platform.
- The provider exposes just the selected interface and the platform recreation hook. It validates the live target on restore and use. The app continues to own membership, edits, deduplication, storage and notifications. The broker cannot infer application-specific write semantics from a typed object. Request a read-only handle before delegation if one is needed.
- [Packaged test](../scripts/e2e-object-caps.py) uses CapsScript, Agent Chat and the local fake model. It also severs a live grant and restores an item captured by a closure in a separate script grain. With the seven images packed and a debug platformd built, run `python3 -B scripts/e2e-object-caps.py`. Set `BIN` to select another platformd. Rust tests cover private membership removal, schema lookup and tool lowering, and malformed or foreign recreation keys.

## Remaining app inventory

Paths below are app IDs. Schemas live beside the provider under [crates/apps](../platformd-rs/crates/apps) or in [shared schemas](../platformd-rs/schemas). The middle column describes today's grant and scope. The last column is a recommendation.

### Collaboration and data

| App and interface | Current boundary | Next useful object |
|---|---|---|
| whiteboard · whiteboard.v1 | View/edit, snapshot, compose, render, notes and watch. Page selection is a call argument. | One page, plus a note-only destination. |
| grist · grist.v1 | Read/write/schema declared. Tables, rows, SQL, action batches, watches and outbound formula tools. See grant finding above. | Table, bounded query, append-only row sink. Keep raw actions outside. |
| hedgedoc · hedgedoc.v1 | Read/write one note, live listener and writer, durable change callback. | Rebuildable append writer. |
| rustpad · rustpad.v1 | Read/write a pad, session cursor, selections, live writer/listener and changes. | Stable append writer. Keep the cursor session-local. |
| wave · wave.v1 | Read/mutate, search, wave and blip IDs, annotations, blip writer, listeners and watches. | Wave and blip with durable writer. |
| silverbullet · silverbullet.v1 | Read/write pages and files across the space, query and changes. | Page or path subtree with scoped changes. |
| outline · outline.v1 | Read/write across collections, documents and attachments with change feed. | Collection and document. Validate moves and attachment ancestry. |
| memos · memos.v1 | List, tags, memo and attachment CRUD, changes. Forwards session permissions to the app. | Memo, attachment reader or capture-only inbox. |
| mealie · mealie.v1 | Read/write shopping lists, items, recipe lookup/import and changes. | List, recipe reader, add-only grocery destination. |
| miniflux · miniflux.v1 | Read/write feeds, categories, entries, refresh, bookmarks and watches. | Feed reader and per-entry status control. |
| photoprism · photoprism.v1 | Read/write library search, downloads, uploads, labels and album membership. | Album viewer, thumbnail, upload-only album. |

### Agents, compute and external services

| App and interface | Current boundary | Next useful object |
|---|---|---|
| basic-chat · subagent.v1 | View/edit declared, synchronous and detached tasks, blobs, continuation IDs, durable reminder callbacks. See runner finding above. | Run, conversation and cancel handle. |
| capscript · script.&lt;key&gt;.v1 | Call a generated deployment. Already returns individual functions and captured closures. The script has the authority of its bindings. | Expose single-function sharing and captured grant provenance. |
| code-exec · code.exec.v1 | Run a script with supplied tools and blobs, returning data, caps or blobs. | Invocation with an explicit budget and bounded tool set. |
| llm-anthropic-provider, llm-openai-provider, llm-openrouter-provider, llm-fake · llm.chat.v1 | Complete, shared chat/agent/stream/model schema. Actual models and streaming behavior vary. Fake is local test infrastructure. | Model and usage budget. Keep tool consent at the caller. |
| llm-enforcer, llm-router · llm.chat.v1 | Same complete grant, forwarding to configured upstreams with policy or routing. | Per-consumer route and budget with accounting. |
| workspace, remote-host · workspace.v1 | Observe/control, terminals and sessions, commands and files. Remote Host additionally registers SFTP fs.v1 with subtree handles. | Fixed command or directory without terminal control. Test local and remote parity. |
| forgejo, github-repo · forgejo.v1 | Read/write repository, files, commits, issues, PRs, Git transport and watches. GitHub uses a configured upstream repository and token. | Issue commenter, branch writer and independent merge authority. |
| home-assistant · homeassistant.v1 | Read/write/admin, state, service calls, registry and management. Already returns one dashboard with its own methods. | Durable dashboard, entity reader and specific service/target pair. |
| [skylight-bridge](../platformd-rs/crates/apps/skylight-bridge/skylight-v1.capnp) · skylight.v1 | One fixed frame and optional list. Separate rights for reading and changing lists, calendar events, chores and meals, plus photo sending. Only the owner can configure credentials and pair Jot. | Add-only list handle and single chore occurrence. |
| rms · rms.v1 | Read/write/announce over a music server. Raw request is owner-only. | Player-bound announcement and queue controls. |
| nodered · nodered.v1 | Read/write flows, context, endpoint calls and deployment. Endpoint invocation requires write. | One endpoint with fixed method and path, independent of deployment. |
| web-fetch · web.fetch.v1 | Fetch through the configured network grant. | Fixed origin, method and response budget. |
| web-search · web.search.v1 | Search via the configured backend. | Query budget and provider policy. |

### Consumers and infrastructure

| App | Current boundary | Recommendation |
|---|---|---|
| drive | View/edit browser frontend over held fs.v1 volumes. No Drive RPC root. | Use fs.v1 directly. Platform volumes already offer openDir, ranged reads, offset-checked appends and watches. Verify durable subtree recreation separately. |
| static-site | Serves files from a read-only fs.v1 binding. | Bind the published directory alone. |
| workspace-monitor | Discovers connections through self.v1. No public RPC root. | Prefer observe-only workspace handles. |
| egress-tailscale | Supplies a CONNECT proxy over a Unix socket. The platform routes egress to it. | Keep network routing separate from agent tools. |
| cap-echo · cap_echo.v1 | Echo, pass-through, shelf and powerbox exercises, plus a session trigger source. | Retain as an integration fixture. |
| observer-probe · observer.v1 | Receives observation callbacks, no declared app rights. | Retain as an audit fixture. |

Platform-issued services such as self, spawn, shelf, delegate, schedule, publish and notification capabilities are platform dependencies. The two manifests under `scripts/fixtures` exercise readiness and spawning and are outside the 40-app count.
