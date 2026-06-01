# Plan: Dynamic OpaqueCap Console + Scheduled Invocations

Branch: `claude/opaquecap-form-ui`

## Goal

A platform shell tab — "Console" — that lets a logged-in user pick one of
their own grains, an interface it provides, a method, fills in a
schema-generated form for the parameters, and either **sends it now** or
**schedules it** ("every hour", "at 5pm", "in 10 minutes"). Use A
(manual API exercise) and use B (clock wiring) are the same form with two
submit actions, because a scheduled call is just a deferred OpaqueCap
invocation.

## Core principle

A scheduled call carries no authority the user doesn't already have: they
could make the call live, so deferring it is not escalation. Every live
invoke and every scheduled row is anchored to the user's existing
access-grant capability on the target grain, so the existing ownership
check gates access and a transitive sever prunes schedules for free. The
shell is trusted (in-process with the broker), so it calls broker +
dynamic dispatch directly on the LocalSet — it does not hold or need
`Saver` / `Schedule` caps (those exist for sandboxed grains).

---

## Part 1 — Shared lowering + JSON↔Value bridge (`crates/runtime`)

The schema→JSON-Schema lowering currently lives app-local in
`llm-openai-provider/src/tool_schema.rs`. Move the reusable core into
`crates/runtime/src/introspect.rs` (or a sibling `tool_schema` module in
runtime) so both the agent and platformd share one implementation:

- `lower_struct(StructSchema) -> serde_json::Value` and
  `lower_type(Type) -> serde_json::Value` — emit JSON Schema for a param
  struct (objects, scalars, enums→`{enum:[…]}`, lists→`{items}`, nested
  structs; cap/OpaqueCap fields → a `cap-ref` string; AnyPointer →
  method unsupported). The llm provider keeps its OpenAI-tool wrapper but
  calls the shared lowering underneath.

Add the missing JSON↔Value converters next to `value_to_struct` /
`struct_to_value`:

- `value_to_json(&Value) -> serde_json::Value` — straightforward; `Value`
  already has all the arms. Caps render as a `cap-ref` placeholder string
  (the console doesn't pass live caps in v1 — see Open Questions).
- `json_to_value(&serde_json::Value, StructSchema) -> Result<Value>` —
  schema-directed, because JSON flattens int/uint/float and we must
  marshal into the right capnp field width. Walk the struct schema; for
  each field, coerce the JSON node by the field's declared type.

Unit tests: round-trip `json_to_value`→`value_to_struct`→`struct_to_value`
→`value_to_json` for a representative struct (scalars incl. zero/false
defaults, nested struct, list, enum).

## Part 2 — Introspection helpers for the shell (`crates/platformd`)

Small read-only helpers (no capnp calls; pure schema work via
`darude_wire::schema_for_interface` + `SchemaCache`):

- `list_methods(interface_name) -> Vec<MethodInfo + display>` — the
  interface's methods, each with its param-struct JSON Schema (Part 1
  lowering) and result-struct shape. Used to render the method picker and
  the param form.

A grain's provided interfaces already come from the manifest (the
`/api/instances` path reads `grain.provides`). The shell intersects that
with `schema_for_interface` (only platform-known interfaces are
introspectable) so the UI offers exactly the methods it can build a form
for.

## Part 3 — Live invoke endpoint

New `SupervisorCmd::InvokeMethod` (mirrors `OfferCap`: runs on the
LocalSet, replies via oneshot), and an HTTP handler
`POST /api/grain/{id}/invoke`:

```
body: { interface: "wave.v1", method: "appendBlip", params: { … } }
→ authorize: user owns {id} (reuse owners::list_instances_for_user /
  the /api/instances ownership check)
→ on LocalSet:
    session = sessions.get_or_open(id, user_principal, rights, starter)  // wakes grain
    hook    = session.get(interface)                                     // the cap
    cache.load(schema_for_interface(interface)); info = cache.interface(id)
    args    = json_to_value(params, param_schema)                        // Part 1
    result  = dynamic_call(hook, iface_id, method, p_schema, r_schema, args)
→ value_to_json(result)  → JSON response
```

This is the same reach-into-LocalSet pattern `offer_cap` already uses; the
call audits through the normal caretaker path because we resolve via the
session (so the user's principal attributes it). Errors (grain down, bad
params, method failure) surface as a JSON error the form displays.

## Part 4 — Generalize the scheduler to any method (the Option-2 change)

Today `scheduled_triggers` stores a saved-`trigger.v1` token + payload and
the sweep calls `Trigger.trigger(payload)`. Generalize to "invoke an
arbitrary saved method":

**Migration `0014_scheduled_triggers_method`** — add columns to the
existing table:
- `method TEXT` — the method name to invoke (NULL ⇒ legacy `trigger`
  behavior, kept for back-compat with already-merged rows).

The token already names `(provider grain, interface, object_id)` via the
sturdy_ref; adding `method` + the existing `payload` (now "params for that
method") is all that's missing. `payload` stays a serialized, data-only
`TriggerValue` — still no live caps in a stored row.

**Generalize the fire path** in `rpc/triggers.rs`:
- `restore_for_fire` is unchanged (token → caretaker-wrapped cap).
- Replace the hardcoded `deliver`'s `Trigger.trigger` with
  `invoke_saved(token, interface, method, params)` using `dynamic_call`
  (same machinery as Part 3). When `method` is NULL, keep calling
  `trigger()` so existing rows still work.

**Sweep** (`supervisor::schedule_sweep_once`): unchanged in structure —
decode params, fire via the generalized invoke, prune dead/severed,
re-arm repeats. It already treats fire failure as prune.

## Part 5 — Schedule/list/cancel endpoints (shell-direct)

The shell mints the sturdy-ref and schedules the row directly on the
broker — no grain-held Saver/Schedule cap:

`POST /api/grain/{id}/schedule`:
```
body: { interface, method, params, schedule: {every|at|after: ms} }
→ authorize: user owns {id}; find the user's access-grant cap on {id}
  (their broker capability row) to use as parent_cap_id
→ token = broker.mint_sturdy_ref(provider={id}, interface,
            object_id=None /* main cap */, owner_subject={id},
            parent=user_access_cap)
→ payload_bytes = serialize(json_to_value(params, param_schema))   // data-only; reject caps
→ id = broker.schedule_trigger(token, payload_bytes, method, fire_at,
            repeat_ms, owner_subject={id}, parent=user_access_cap)
```

`GET /api/grain/{id}/schedules` and `POST .../schedule/{sched_id}/cancel`
— list/cancel the user's scheduled rows for that grain (broker gains a
`list_scheduled_triggers_for_owner` reader; cancel reuses the existing
owner-scoped `delete_scheduled_trigger`).

Note on `object_id`: for a main provided interface the token resolves via
`LazyProvider::direct` (object_id=None), which `restore_for_fire` already
handles — so the user can schedule against a grain's main cap without the
grain implementing `restorable.v1`. Sub-object targets stay a later
extension.

## Part 6 — Shell UI: the "Console" tab

Vanilla JS in the existing SPA (no build step; matches the current shell):

1. **Grain picker** — `GET /api/instances` (own grains), filtered to
   those with introspectable provided interfaces.
2. **Interface + method picker** — `GET /api/grain/{id}/methods` (Part 2).
3. **Param form** — a small recursive JSON-Schema → form renderer:
   object→fieldset, scalar→input (number/text/checkbox), enum→select,
   list→repeatable rows, nested struct→nested fieldset. ~150 lines of
   vanilla JS, no deps.
4. **Two actions** — "Send now" → `/invoke` (show the JSON result);
   "Schedule…" → a small schedule picker (every N / at time / after
   delay) → `/schedule`.
5. **Scheduled view** — list/cancel rows for the grain.

---

## Build order

1. Part 1 (shared lowering + JSON↔Value bridge) — pure, fully unit-
   testable, unblocks everything. Refactor llm provider onto it.
2. Part 3 (live invoke endpoint) — proves the dynamic-call-from-HTTP path
   end to end; immediately useful for use A.
3. Part 6 form renderer against invoke — use A is shippable here.
4. Part 4 (scheduler generalization) + Part 5 (schedule endpoints).
5. Part 6 schedule UI — use B.

Each step builds + tests green before the next; commits pushed to PR.

## Authorization summary

- **Read/introspect**: any logged-in user (schema is not secret).
- **Invoke / schedule**: user must own the target grain (same check as
  `/api/instances`); the call resolves under the user's principal so the
  caretaker audits it as them.
- **Parent cap**: every sturdy-ref + scheduled row is parented to the
  user's access-grant on the grain ⇒ revoking access transitively prunes.
- **Stored payloads**: data-only (cap arm rejected at schedule time, as
  the merged `ScheduleImpl` already does).

## Open questions / deferred

1. **Cap-typed params in the live invoke.** v1 forbids them (form can't
   produce a live cap; OpaqueCap fields render as a disabled "cap-ref"
   note). A later pass could let the user pick another grain's cap from a
   dropdown and resolve it server-side before `dynamic_call`.
2. **Result caps.** If a live invoke returns a cap, v1 renders it as an
   opaque note (we don't stash it). Stashing returned caps into something
   the user can re-invoke is a bigger feature (a shell-side cap registry).
3. **Non-introspectable interfaces** (C++/raw grains with no schema in
   `schema_for_interface`) simply don't appear in the console.
4. **`every` drift / missed fires while platformd was down** — current
   sweep fires once on next wake and re-arms from scheduled time; good
   enough, documented.
