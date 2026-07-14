@0xca4b7d7de2f0c74a;
# homeassistant.v1 — capnp bridge to a REMOTE Home Assistant instance.
#
# Unlike the catalog's other bridges this grain bundles no upstream
# binary: Home Assistant's reason to exist is ambient LAN authority
# (mDNS/SSDP discovery, UDP, USB radios) that a darude sandbox is built
# to deny, so HA itself stays on the user's own box/HA-OS and this
# grain is the trust terminus for reaching it — the base URL + a
# long-lived access token live in this grain's private state and
# nowhere else, and every outbound call rides the per-grain egress
# proxy (audited, host-restricted). The provider-grain pattern
# (llm-openai-provider), pointed at the user's house.
#
# Wire model: what a cap can do is frozen from the session's rights at
# handshake. Reads (states, areas, service catalog + signatures,
# history, template render, stored-config reads, change drains/watches)
# need `read`; the mutations — `callService` (device/entity actions)
# and the config writes (`writeConfig`/`deleteConfig`, which author
# HA's stored automations/scripts/scenes) — need `write` (or `owner`).
# A `read` grant is a genuinely look-don't-touch view of the house.
#
# Transport: HA's REST API only. Events are cursor-polled from
# /api/states (each entity carries last_updated), the same lossless
# drain model as silverbullet.v1 — no WebSocket, no server push, and
# entity *removal* is not observable (the row just stops appearing).
# Area info comes from HA's template API (areas()/area_name()/
# area_entities()), REST's only registry surface.

interface HomeassistantV1 {
  # === Reads ===

  # Instance metadata (GET /api/config) — doubles as a liveness/auth
  # probe: errors if the grain is unconfigured or HA is unreachable.
  info @0 () -> (info :Info);

  # The area registry with entity assignments, via the template API.
  # Areas are HA's room model; entities inherit their device's area
  # unless overridden.
  listAreas @1 () -> (areas :List(Area));

  # Service catalog (GET /api/services): every callable domain/service
  # pair, e.g. ("light", "turn_on"). The discovery surface for
  # callService — names only, so pair it with describeService before
  # calling anything whose data payload you don't already know.
  listServices @2 () -> (domains :List(ServiceDomain));

  # One service's full signature: its description plus the field schema
  # HA publishes (name, description, required, example, selector), as
  # raw JSON. This is what lets an agent build a correct callService
  # data payload instead of guessing key names — fetch the one service
  # it's about to call, right-sized for the model's context, rather
  # than dragging every service's schema through listServices. Errors
  # "not found" for an unknown domain/service.
  describeService @7 (domain :Text, service :Text)
    -> (description :Text, fieldsJson :Text);

  # Entity states with attributes, optionally filtered. All filters
  # are ANDed; an empty query returns everything (capped).
  getStates @3 (req :StateQuery) -> (resp :StateList);

  # Historical state timeline (GET /api/history/period) — the
  # diagnostic read: "when did the door last open?", "why is the
  # hallway cold?", "summarize overnight". Read-gated. Specify
  # entityIds — an unfiltered house-wide history is enormous.
  history @8 (req :HistoryQuery) -> (resp :HistoryResponse);

  # Idempotent drain: entities updated since a cursor (last_updated
  # millis), oldest-first. The Sink calls this after a `watch`
  # notification to learn WHAT changed (the notification carries only
  # the cursor).
  changesSince @4 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably (docs/durable-held-caps.md). `notifyMe` is a
  # persistable Trigger the CALLER owns; the bridge `save()`s it once
  # and fires it (with a cursor) on each coalesced change, waking a
  # hibernated Sink per its wakeup policy. The optional domain /
  # entityIds filter is frozen into the subscription — an agent can
  # watch just the motion sensors without being woken by every
  # thermostat tick. Returns a `Watch` to stop.
  watch @5 (req :WatchRequest) -> (watch :Watch);

  # Render a Home Assistant Jinja template (POST /api/template) and
  # return the text result. Read-gated: HA templates are side-effect
  # free (they read states/attributes, they can't call services), so
  # this is a pure read that pushes aggregation to HA — "how many
  # windows are open" comes back as one token instead of 200 states.
  # A read cap can already see every state, so this widens context
  # economy, not authority.
  renderTemplate @9 (template :Text) -> (result :Text);

  # === Writes ===

  # Call a Home Assistant service (POST /api/services/<domain>/<service>)
  # — turn_on, set_temperature, activate a scene, run a script. HA's
  # one mutating primitive for device/entity actions.
  # Returns the states HA reports changed by the call.
  callService @6 (req :ServiceCall) -> (resp :ServiceResult);

  # === Stored config (automations / scripts / scenes / helpers) ===
  #
  # HA's UI-editable config objects don't go through callService — they
  # live behind the config REST API (/api/config/<kind>/config/<id>),
  # the surface the automation editor uses. `kind` is the HA config
  # platform slug ("automation", "script", "scene", "input_boolean",
  # …); `objectId` the item's id. Only storage-mode (UI) objects are
  # reachable — automations hand-written in YAML aren't editable here.

  # Read one stored config item as raw JSON — the automation/script/
  # scene definition the editor sees. Read-gated (needed for read-
  # modify-write). Errors "not found" for an unknown id/kind.
  readConfig @10 (kind :Text, objectId :Text) -> (configJson :Text);

  # Create or replace a stored config item. `configJson` is the full
  # definition object the editor would submit ({alias, trigger,
  # condition, action} for an automation). Write-gated; HA reloads the
  # platform so it takes effect immediately. Severing this cap stops
  # FURTHER edits — it does not roll back an automation already written
  # (same as a revoked notebook cap doesn't un-write its prior edits);
  # the agent can delete what it made while it still holds the cap.
  writeConfig @11 (kind :Text, objectId :Text, configJson :Text) -> ();

  # Delete a stored config item. Write-gated. Errors if absent.
  deleteConfig @12 (kind :Text, objectId :Text) -> ();

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  # === Types ===

  struct Info {
    version @0 :Text;       # HA core version, e.g. "2026.6.1"
    locationName @1 :Text;  # the instance's friendly name
    timeZone @2 :Text;
  }

  struct Area {
    id @0 :Text;             # area id ("living_room")
    name @1 :Text;           # display name ("Living Room")
    entityIds @2 :List(Text);
  }

  struct ServiceDomain {
    domain @0 :Text;         # "light"
    services @1 :List(Text); # ["turn_on", "turn_off", "toggle", …]
  }

  struct StateQuery {
    # Restrict to one domain ("light", "sensor"). Empty = all.
    domain @0 :Text;
    # Exact entity ids ("light.kitchen"). Empty = no id filter.
    entityIds @1 :List(Text);
    # Area id or display name; resolved via the area registry. Empty =
    # no area filter.
    area @2 :Text;
    # Max states returned. 0 = bridge default (500), capped at 2000.
    limit @3 :UInt32;
    # Drop attributesJson (return "{}"): entity attributes are
    # unbounded — media artwork, whole weather forecasts — and a
    # full-house survey floods the model's context. Set this for the
    # cheap "what exists / what's its state" pass, then getStates the
    # handful you care about with attributes.
    omitAttributes @4 :Bool;
  }

  struct EntityState {
    entityId @0 :Text;
    state @1 :Text;              # "on", "22.5", "home", …
    friendlyName @2 :Text;       # attributes.friendly_name, "" if unset
    # Full attributes object as raw JSON — attribute shapes are
    # per-integration and unbounded, so they cross the wire opaque.
    attributesJson @3 :Text;
    lastChangedMillis @4 :Int64; # state VALUE last changed (unix millis)
    lastUpdatedMillis @5 :Int64; # state or attributes last updated
  }

  struct StateList {
    states @0 :List(EntityState);
    # True when `limit` cut the result off (more matches exist).
    truncated @1 :Bool;
  }

  struct ChangesSinceRequest {
    sinceMillis @0 :Int64;   # exclusive cursor; 0 = from the beginning
    limit @1 :UInt32;        # 0 = bridge default
    # Optional filter, same semantics as StateQuery (no area — the
    # cursor drain stays a single /api/states read).
    domain @2 :Text;
    entityIds @3 :List(Text);
    # Drop attributesChanged events: HA entities are internally chatty
    # (a media_player's position, a sensor's signal strength), and most
    # consumers care that the door OPENED, not that its attributes
    # wobbled. Skipped events don't advance the cursor and are simply
    # re-skipped on the next drain — still lossless for what's kept.
    stateChangesOnly @4 :Bool;
  }

  struct ChangesSinceResponse {
    changes @0 :List(ChangeEvent);
    # Pass back as the next `sinceMillis` (max last_updated kept, or
    # the request cursor when nothing changed) — lossless polling.
    nextCursor @1 :Int64;
  }

  struct ChangeEvent {
    kind @0 :EventKind;
    state @1 :EntityState;
  }

  enum EventKind {
    stateChanged @0;       # the state value changed (last_changed == last_updated)
    attributesChanged @1;  # attributes-only update
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this
    # schema needs no imports; the bridge casts it).
    notifyMe @0 :Capability;
    sinceMillis @1 :Int64;  # starting cursor; 0 = changes from now
    # Frozen filter: fire only for entities matching these (both
    # optional, ANDed — same semantics as ChangesSinceRequest).
    domain @2 :Text;
    entityIds @3 :List(Text);
    # Frozen too: fire only on state-VALUE changes, sleeping through
    # attribute-only churn on the watched entities ("wake me when the
    # door opens, not when its signal strength wobbles"). Pass the same
    # flag to changesSince when draining, or the drain will show the
    # attribute events the notification deliberately slept through.
    stateChangesOnly @4 :Bool;
  }

  struct ServiceCall {
    domain @0 :Text;          # "light"
    service @1 :Text;         # "turn_on"
    # Target entities, sent as the call's entity_id. Empty is allowed —
    # some services take no target (script.reload) or target via
    # dataJson (area_id, device_id).
    entityIds @2 :List(Text);
    # Extra service data as a raw JSON object ("" = none), merged in as
    # the request body ({"brightness": 128, "area_id": "kitchen"}).
    # entityIds wins over any entity_id key in here.
    dataJson @3 :Text;
  }

  struct ServiceResult {
    # States HA reports were changed by the call. Empty doesn't mean
    # "no effect" — some services report nothing.
    changed @0 :List(EntityState);
  }

  struct HistoryQuery {
    # Entities to fetch. Empty = every entity — allowed by HA but
    # enormous; specify unless you truly want the whole house.
    entityIds @0 :List(Text);
    # Window bounds (unix millis). 0 start = HA's default (1 hour ago);
    # 0 end = now.
    startMillis @1 :Int64;
    endMillis @2 :Int64;
    # HA `minimal_response`: after each entity's first point, emit only
    # state + timestamp (no attributes) for unchanged-attribute points.
    # The context-lean default for "when did X change" questions.
    minimalResponse @3 :Bool;
    # HA `significant_changes_only`: collapse runs of insignificant
    # updates (per HA's own per-domain heuristic). Fewer points, still
    # the meaningful transitions.
    significantChangesOnly @4 :Bool;
  }

  struct HistoryResponse {
    # One timeline per entity, in the order HA returned them.
    series @0 :List(EntityHistory);
  }

  struct EntityHistory {
    entityId @0 :Text;
    points @1 :List(HistoryPoint);
  }

  struct HistoryPoint {
    state @0 :Text;
    atMillis @1 :Int64;       # last_changed (unix millis)
    # Attributes at this point, raw JSON. "{}" for the trimmed points
    # under minimalResponse (HA sends attributes only on changes).
    attributesJson @2 :Text;
  }
}
