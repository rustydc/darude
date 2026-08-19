@0xf2c8b5e1d9a47306;
# nodered.v1 — capnp wrapper around the Node-RED Admin API, scoped to ONE
# Node-RED instance (grain-per-flow-workspace).
#
# Wire model: this grain is ONE Node-RED instance — one flow workspace,
# one userDir — the grist-per-doc / miniflux-per-feed-list analog for
# flow-based automation. Per-accessor real identity: the bridge stamps the
# CALLING session's handle on X-Darude-Username for every Admin API call,
# which Node-RED trusts via its native header-token auth (settings.js
# `tokens` + `tokenHeader` — NO core patch). The web editor authenticates
# the same identity through a header Passport strategy (also settings.js).
#
# Authority model: read vs write is the cap's, enforced in the bridge
# (NoderedBridge.can_write) from the grant's rights — a `read` grant can
# fetch flows/nodes/settings/context; a `write` grant can also deploy /
# create / update / delete flows and invoke flow endpoints. Severing the
# cap cuts access at the next call.
#
# Flow data is JSON (Node-RED flows are arrays of node objects, deeply
# app-defined), so it's passed through verbatim as JSON Text rather than
# modelled field-by-field — the same pragmatic choice grist makes for its
# JSON columns. Callers parse/build the JSON.
#
# Egress: Node-RED exists to talk to other systems. Its HTTP Request node
# honors http_proxy/https_proxy, so the HTTPS_PROXY the supervisor injects
# routes those calls through the darude per-grain forward proxy (allowlist
# + SSRF block + audit); the grain's empty netns blocks any non-proxied
# (raw TCP/MQTT) egress outright. `requires.net.egress: true` is the whole
# wiring — same egress-as-a-held-capability story as miniflux.

interface NoderedV1 {
  # === Flows ===

  # The entire flow workspace as a JSON array of node objects.
  getFlows @0 () -> (flowsJson :Text);

  # Replace the workspace with `flowsJson` (a JSON array of nodes) in one
  # deploy. `deploymentType` is "full" | "nodes" | "flows" (empty →
  # "full"). Mirrors POST /flows.
  deployFlows @1 (flowsJson :Text, deploymentType :Text) -> ();

  # One flow (tab) by id, as JSON. Errors "not found" if absent.
  getFlow @2 (id :Text) -> (flowJson :Text);

  # Add a new flow (tab). `flowJson` is the flow object; returns its id.
  createFlow @3 (flowJson :Text) -> (id :Text);

  # Replace one flow (tab) by id.
  updateFlow @4 (id :Text, flowJson :Text) -> ();

  # Remove one flow (tab) by id.
  deleteFlow @5 (id :Text) -> ();

  # === Runtime introspection ===

  # Installed node modules + their node sets, as JSON.
  listNodes @6 () -> (nodesJson :Text);

  # The runtime settings Node-RED exposes to the editor, as JSON.
  getSettings @7 () -> (settingsJson :Text);

  # === Context (runtime variables) ===

  # Read a context store value. `scope` is "global", or "flow:<id>" /
  # "node:<id>" for flow/node scope. `key` empty returns the whole scope.
  # Returns JSON.
  getContext @8 (scope :Text, key :Text) -> (valueJson :Text);

  # Delete a context value (the only context mutation Node-RED's API
  # exposes). Same scope/key form as getContext.
  deleteContext @9 (scope :Text, key :Text) -> ();

  # === Invoking flows ===

  # Call a flow's own HTTP-In endpoint — this is how you "trigger" a flow
  # (Node-RED core has no generic run-flow API; flows are driven by their
  # input nodes). Goes to httpNodeRoot, NOT the Admin API. The flow
  # decides what the route does.
  callEndpoint @10 (req :CallEndpointRequest) -> (resp :CallEndpointResponse);

  struct CallEndpointRequest {
    # GET | POST | PUT | DELETE | ... (empty → GET).
    method @0 :Text;
    # The http-in node's path, e.g. "/order" or "order".
    path @1 :Text;
    # Request body. Empty for GET.
    body @2 :Text;
    # Defaults to "application/json" when a body is present.
    contentType @3 :Text;
  }

  struct CallEndpointResponse {
    status @0 :UInt16;
    body @1 :Text;
  }

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # Subscribe durably to flow-workspace deploy notifications;
  # `notifyMe` fires (coalesced, with a cursor) once per (re)deploy
  # until the returned `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it once per coalesced (re)deploy, waking the
  # caller per that policy. One grain = one flow workspace, so there is
  # no cursor feed to drain: the change signal is Node-RED's own flows
  # revision — the opaque `rev` hash `GET /flows` returns under the v2
  # Admin API, new on every deploy. The fired payload's `nextCursor` is
  # the unix millis of detection, with the new `rev` carried alongside
  # as an extra field; the Sink re-reads the workspace via `getFlows`.
  # Detection is a rev poll while this grain is awake, so back-to-back
  # deploys coalesce into one fire — pair a watch with a schedule.v1
  # wake (or UI traffic) for freshness.
  watch @11 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
  }
}
