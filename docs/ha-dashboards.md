# ha-bridge over WebSocket: agent-editable dashboards

> Status: **Phases 1–4 implemented** (`ws.rs`, `registry.rs`,
> `dashboards.rs`, `stats.rs` in `crates/apps/ha-bridge`), with three
> deltas from the sketch. (1) Per-dashboard ops moved *entirely* onto
> the `dashboard()` sub-cap — no duplicated top-level card verbs; the
> attenuation seam is the only API. (2) The registries landed with the
> dashboards (listAreas is registry-backed, the Jinja template hack is
> gone; listFloors/listDevices/listEntities/listLabels are new).
> (3) §7's push plumbing is *poke-shaped* rather than feed-shaped: the
> WS driver holds `state_changed` / `lovelace_updated` subscriptions
> while watches exist, and a relevant event pokes the existing poll
> loop for an immediate probe round — the lossless cursor/hash
> contract is untouched, push only collapses latency, and a dropped
> connection degrades to the old poll cadence instead of losing
> events. `watchDashboard` (content-hash probe + push) and
> `statistics` (recorder long-term aggregates) are new, as is
> `watchTemplate` (§8's streaming templates, same probe-plus-push
> shape: re-render-and-compare, poked by HA's streaming
> render_template subscription); automations now pre-flight through
> HA's validate_config before writeConfig. Every item in this sketch
> is implemented. The rest of this document is the original design
> sketch. Companion to the schema comments in
> `homeassistant-v1.capnp` and the authoring rules in
> `grain-authoring.md`.

## 1. Why WebSocket at all

The bridge today speaks three REST endpoints plus the template hack
for areas. That was the right minimal core, but it has a hard ceiling:
**Lovelace dashboards are reachable only over `/api/websocket`**.
There is no REST endpoint for reading or writing a dashboard — the HA
frontend itself does everything through WS commands. So "agents can
inspect and edit dashboards" *requires* a WS client; and once the
grain has one, several standing REST caveats fall for free:

| Today (REST)                              | With WS                                        |
| ----------------------------------------- | ---------------------------------------------- |
| No dashboard access at all                | `lovelace/*` — full read/write                 |
| Areas via Jinja-template hack             | Real registries: `config/area_registry/list`, `device_registry`, `entity_registry`, `floor_registry`, `label_registry` |
| 5s cursor-poll of `/api/states` for watch | Push: `subscribe_events` (`state_changed`) / `subscribe_entities` while awake |
| Entity removal not observable             | Removal is an explicit event                   |
| History only (raw points)                 | `recorder/statistics_during_period` — long-term hourly stats, month-scale queries for cheap |
| One-shot template render                  | `render_template` as a *subscription* (streams re-renders on state change) |

The protocol (verified against developers.home-assistant.io and the
`lovelace` component source, 2026.x): connect to
`<base_url>/api/websocket`, server sends `auth_required`, client sends
`{"type":"auth","access_token":…}` — the same long-lived token already
in the grain's private state. After `auth_ok`, every command is a JSON
object with a client-chosen monotonic `id`; the server replies
`{"id",…,"type":"result","success":…,"result":…}` or streams
`{"type":"event"}` frames tagged with the subscription's id.

## 2. Transport: the egress proxy already carries this

The one plumbing question is "can a WS connection leave the netns?" —
yes. The egress proxy's `CONNECT` path is a blind byte tunnel
(`egress.rs`), audited and host-gated per *connection*, and its tests
already exercise `CONNECT 192.168.1.10:8123` under a private-egress
grant. So:

- `wss://` (Nabu Casa, public HTTPS): tungstenite over a `CONNECT`
  tunnel, TLS end-to-end to HA. Proxy sees host:port only.
- `ws://` LAN instance: same `CONNECT` tunnel (needs the same admin
  private-egress grant the REST path already needs), plain HTTP
  upgrade inside it.

`reqwest` picks the proxy up from env vars automatically;
`tokio-tungstenite` won't, so the WS module does the `CONNECT`
handshake by hand against `HTTPS_PROXY` and hands the resulting stream
to tungstenite. Small, boring code.

**Connection lifecycle.** Lazy: no socket until the first WS-backed
call; then keep it open while the grain is awake (heartbeat `ping`,
reconnect with backoff, pending-request map keyed by `id`,
re-subscribe on reconnect). A hibernated grain holds no socket — see
§7 for what that means for watches.

**Audit granularity caveat, stated up front:** REST gives the egress
ledger one audited proxied request per API call; a long-lived WS is
one audited `CONNECT` carrying many commands. The cap-level audit is
unchanged (every capnp invocation still logs through its caretaker —
that's the audit surface that names the *principal*), but the
network-level ledger gets coarser. Worth a sentence in the grain's
config UI, nothing more: the caretaker log is the one that matters.

## 3. The dashboard model, as the agent will meet it

A storage-mode dashboard is one JSON document:

```jsonc
{ "views": [
    { "title": "Kitchen", "path": "kitchen", "type": "sections",
      "sections": [ { "type": "grid", "cards": [
          { "type": "light", "entity": "light.kitchen" }, … ] } ],
      "badges": [ … ] },
    { "title": "Energy", "cards": [ … ] }   // classic (masonry) view
] }
```

Cards are open-world: `type` plus per-card-type fields, including
custom cards (`custom:mushroom-light-card`) registered as frontend
*resources*. The WS commands (exact strings, from
`lovelace/websocket.py` + the dashboards `StorageCollectionWebsocket`):

- `lovelace/dashboards/list` → `[{id, url_path, title, icon, mode,
  require_admin, show_in_sidebar}]`; plus `…/create`, `…/update`,
  `…/delete` (admin).
- `lovelace/config` `{url_path, force}` → the document above.
  `url_path: null` is the default dashboard. Errors `config_not_found`
  when the dashboard is auto-generated (strategy mode, no stored
  config yet).
- `lovelace/config/save` `{url_path, config}` (admin) — whole-document
  replace. This is HA's *only* write primitive: there is no card-level
  API upstream.
- `lovelace/config/delete` `{url_path}` (admin) — revert the default
  dashboard to auto-generated.
- `lovelace/resources` → registered custom-card modules.
- Event `lovelace_updated` `{url_path, mode}` fires on every save —
  the natural watch hook (§7).

Three sharp edges to design around:

1. **Whole-document save.** One truncated model output and the family
   dashboard is gone. The grain must not pass this footgun through
   raw (§5).
2. **Mode matters.** `mode: "yaml"` dashboards are read-only (save is
   rejected; and YAML mode is deprecated upstream, removal slated
   2026.8). Saving over an auto-generated default dashboard converts
   it to storage mode — a one-way door the user may not expect.
3. **Admin-only writes.** `require_admin` on the save commands means
   the long-lived token must belong to an admin HA user. A
   non-admin-token grain gets a clean "read-only at the HA side"
   error, and the config UI should say so.

## 4. Proposed cap surface (schema additions)

capnp lets us append methods and structs without breaking existing
clients, so this stays `homeassistant.v1` — same grain, same grants.
Read-gated:

```capnp
# All storage/yaml dashboards + the default. mode tells the agent
# what's editable before it tries.
listDashboards @13 () -> (dashboards :List(Dashboard));
# struct Dashboard { id, urlPath ("" = default), title, icon,
#                    mode (storage|yaml|autoGenerated), requireAdmin,
#                    showInSidebar }

# Full document, plus a content hash for the save guard (§5). The
# summary flag is the context-economy read: view skeletons (title/
# path/type/icon), per-view card counts, card types, and referenced
# entity_ids — not the card bodies. omitAttributes, for dashboards.
getDashboard @14 (urlPath :Text, summary :Bool)
  -> (configJson :Text, hash :Text, mode :Text);

# Which card types exist beyond the builtins — so the agent proposes
# cards the frontend can actually render.
listResources @15 () -> (resources :List(Resource));
```

Write-gated:

```capnp
# Whole-document save, guarded: expectedHash must match the live
# config (grain re-reads before writing; "" skips the check for
# create-from-scratch). takeControl must be true to overwrite an
# auto-generated dashboard — the one-way door is opt-in.
saveDashboard @16 (urlPath :Text, configJson :Text,
                   expectedHash :Text, takeControl :Bool);

# Card-level verbs — the agent-shaped edits (§5). Addressing: view by
# path-or-index, then section index (sections views), then card index.
addCard    @17 (loc :CardLoc, cardJson :Text) -> (hash :Text);
updateCard @18 (loc :CardLoc, cardJson :Text, expectedHash :Text) -> (hash :Text);
removeCard @19 (loc :CardLoc, expectedHash :Text) -> (hash :Text);
moveCard   @20 (from :CardLoc, to :CardLoc, expectedHash :Text) -> (hash :Text);

# Restore the pre-save snapshot the grain keeps (§6).
revertDashboard @21 (urlPath :Text);
```

Dashboard CRUD (`createDashboard` / `updateDashboardMeta` /
`deleteDashboard`) rides too, but gated `owner` rather than `write`:
"restyle the kitchen tablet view" and "delete a dashboard" are
different amounts of house.

### Per-dashboard attenuation — the darude move

The grant story shouldn't stop at read/write on the whole instance.
Add:

```capnp
dashboard @22 (urlPath :Text) -> (dash :DashboardCap);
# interface DashboardCap { get / save / addCard / … — this urlPath
# frozen in, severable independently }
```

Holding a `DashboardCap` *is* holding "may edit that one dashboard".
An owner mints it and hands it to an agent: the agent can iterate on
the wall-tablet layout all afternoon and structurally cannot touch
the default dashboard, the alarm view, or `callService`. That's the
same shape as the membrane everywhere else — attenuate by
sub-capability, not by prompt.

## 5. Making whole-document-save agent-safe

Upstream gives us replace-the-document; agents are bad at
replace-the-document. Three layers, cheapest first:

1. **Optimistic concurrency.** `getDashboard` returns
   `hash = sha256(canonical(config))`; every write takes
   `expectedHash` and the grain re-reads + compares immediately
   before `lovelace/config/save`. A user editing in the HA UI mid-
   conversation turns the agent's stale write into a clean "conflict,
   re-read" error instead of a silent clobber. (HA has no native
   compare-and-swap; last-writer-wins is upstream behavior — the
   grain adds the guard.)

2. **Card-level verbs.** The read-modify-write happens *in the
   grain*: `updateCard` fetches the live doc, splices one card,
   validates, saves. The wire op is small and the caretaker audit row
   is legible — "updateCard kitchen[2]/0" instead of an opaque 200 KB
   blob. It also composes with attenuation (§4) and keeps the model's
   context small: summary read → one `getDashboard` of the target
   view if needed → one verb. (Considered and rejected: RFC 6902
   JSON-Patch as the wire format — generic, but models fumble
   pointers into deeply-nested arrays, and the audit rows are no
   better than the blob. The verbs *are* the patch language, sized to
   the actual edit vocabulary of a dashboard.)

3. **Validation before save.** Parse; require an object with a
   `views` list; every card an object with a `type`. Check card types
   against builtins + `lovelace/resources` and *warn* (don't block —
   the resource list can lag). Reject saves that would drop >N% of
   the document's cards unless the call says it means it
   (`takeControl`-style flag) — the "model emitted half a document"
   tripwire.

## 6. Undo, and how it composes with severance

Severing a cap stops *future* edits; it doesn't roll back a bad save
(same rule as writeConfig, documented there). Dashboards deserve
better than that, and it's cheap: before every save, the grain writes
the previous document into private state — a small per-dashboard ring
(say 10 snapshots with timestamps + which cap wrote). `revertDashboard`
restores the newest snapshot; the config web UI lists the ring so the
*owner* can roll back from the browser even after the agent's cap is
severed. The grain is the trust terminus for the house's config; it
can afford to be the safety net too.

## 7. Watching dashboards (and everything else) — push, finally

`subscribe_events` with `event_type: lovelace_updated` is a tiny,
low-volume stream that names the changed `url_path`. Feed it into the
existing `WatchSet`/durable-Trigger machinery: `watchDashboards`
wakes an agent when the *user* edits a dashboard — enabling
"agent maintains the dashboard, user tweaks it, agent reconciles"
loops, and making the §5 conflict error actionable.

Same pattern generalizes to the state feed: while the grain is awake,
`subscribe_events` (`state_changed`) or `subscribe_entities` replaces
the 5-second poll as the *source* feeding the existing cursor/drain
model — `changesSince` keeps its exact semantics (the WS feed just
populates the same last-updated cursor space), watch latency drops to
sub-second, and entity *removal* becomes observable at last. The
poller survives as the fallback when the socket is down and as the
hibernation story: a sleeping grain holds no socket, so wake-from-
hibernate does one poll to catch up, then rides the stream. No schema
change; strictly better plumbing under the published contract.

## 8. What else falls out (cheap follow-ons, same WS client)

- **Real registries.** `config/{area,device,entity,floor,label}_registry/list`
  replaces the `AREAS_TEMPLATE` Jinja hack and adds what REST can't
  see: entity→device→area, disabled/hidden entities, labels, floors.
  Directly feeds dashboard work — "all lights in the kitchen" is a
  registry join, and a generated view can group by area honestly.
- **Long-term statistics.** `recorder/statistics_during_period` for
  hourly min/max/mean — "graph last month's energy" without dragging
  raw history through the model.
- **Streaming templates.** `render_template` over WS re-renders on
  state change; a `watchTemplate` cap is the aggregation-push
  counterpart to the existing one-shot `renderTemplate`.
- **`validate_config`** before `writeConfig` of automations — catch
  bad triggers/conditions/actions grain-side instead of at reload.

None of these are dashboard-blocking; they're the argument that the
WS client pays for itself beyond the headline feature.

## 9. Phasing

1. **WS core + inspect.** `ws.rs` (CONNECT-through-proxy, auth,
   id-correlated request/response, reconnect), `listDashboards`,
   `getDashboard` (+summary), `listResources`. Read-gated; zero risk.
2. **Guarded writes.** `saveDashboard` with hash guard + snapshot
   ring + `revertDashboard` + validation tripwires. `takeControl`
   for auto-generated. Config-UI note about admin tokens.
3. **Card verbs + attenuation.** `addCard`/`updateCard`/`removeCard`/
   `moveCard`, `dashboard()` sub-cap, `owner`-gated dashboard CRUD.
4. **Push plumbing.** `lovelace_updated` watch; WS state feed behind
   the existing changesSince/watch contract; registries replace the
   template hack; statistics.

Each phase ships independently; the REST client keeps every job it
already does well.
