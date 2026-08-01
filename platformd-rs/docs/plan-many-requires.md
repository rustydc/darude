# Plan: Multi-binding typed requires (`many:`)

Branch: `claude/sweet-sagan-w09jc8`

Status: **implemented** on this branch (all five slices, plus the agent
package rewired to chat → enforcer → router → { openai, anthropic } and
`scripts/e2e-slot-rs.sh` covering the flow end to end). Two deltas from
the sketch below: the handshake's `Required` entry gained a `label`
field (a `many:` slot's bindings share one logical name, so the offer
label / providing sibling's grain id travels per entry — the router
groups and routes by it), and bare `offer_to:` pins the accept channel
explicitly (`slot: ""`) rather than auto-routing, so adding a slot to a
target later can't silently reroute an existing manifest's auto-offer.

## Problem

A grain today has exactly two ways to receive a capability, and they're
asymmetric in a way that misclassifies LLM providers:

1. **Typed singular require** — `requires.<logical>: { interface, rights }`,
   bound once (install-time `from:`, or `requiresBindings`), delivered as
   one cap per logical name in the session handshake
   (`SessionRequires::take`).
2. **The opaque offer channel** — `accept_cap.v1`, where *every* offered
   cap lands, unconditionally, as an OpaqueCap. The agent chat stashes all
   of them as tools (`basic-chat/src/main.rs`, `AcceptCapImpl::accept`)
   and agent-core lowers each one's methods into model-callable tool defs.

There is no "0..N caps of a known interface, typed, arriving at runtime"
quadrant. So when the Anthropic provider's `llm.chat.v1` cap is offered
into the chat (powerbox, or a manifest `offer_to:`), it falls into the
tool stash and the model is handed `anthropic_chat` / `anthropic_agent` /
`anthropic_listModels` as tools — the provider becomes a tool instead of
a backend. (Bonus hazard: an agent-capable `llm.chat.v1` offered as a
tool lets the model recurse into a second agent loop.)

The router has the same wart in static form: `llm-router/darude.app.yaml`
hardcodes `openai:` and `anthropic:` as separate singular logical names,
so adding a provider is a manifest edit.

## Core idea

Extend `requires` with a multi-binding form:

```yaml
requires:
  providers:
    interface: llm.chat.v1
    rights: [complete]
    many: true            # 0..N bindings; the set can grow/shrink at runtime
    from: [openai, anthropic]   # optional intra-package wiring, now a list
```

and make the **offer point** route on it: an offer whose interface
matches an open `many:` require binds into that logical name (typed,
delivered via the requires handshake) instead of falling through to
`accept_cap.v1` as an opaque tool. The broker row *is* the binding;
the handshake re-derives the current set on every session open, which
makes durability and revocation fall out of machinery that already
exists.

No new wire schemas: the session handshake's `requires` field is already
a list of `(name, cap)` (`session.capnp`); repeated names are wire-legal
today and only collapsed by the grain-side `HashMap`. `accept-cap.capnp`
is untouched. The broker's `capabilities.logical` column already
expresses "this grant satisfies logical name X" — a `many:` require is
just N unrevoked rows sharing `(subject_id, logical)`.

---

## Part 1 — Manifest (`crates/platformd/src/manifest.rs`)

- `Requirement::Interface` gains `many: bool` (default false) and `from`
  becomes `Vec<String>` (decode a bare string as a one-element list so
  every existing manifest parses unchanged).
- `decode_requires` validation:
  - `from` with >1 entry requires `many: true`.
  - `many: true` on `spawn.v1`/`schedule.v1`/`saver.v1` (the
    platform-synthesized interfaces) is rejected — they're singletons by
    construction.
- Install-time wiring (`install.rs`, step "2. Sibling wiring"): iterate
  the `from` list, minting one `cluster-wire` grant per sibling, same
  `logical` on each row. `parent_grain_of` keeps using the first `from`
  entry for tree shape.
- `grant_bindings` (ad-hoc `requiresBindings`): allow repeat bindings for
  a `many:` logical instead of treating the name as one slot.

## Part 2 — Delivery (`crates/runtime/src/sessions.rs`, resolver)

- `SupervisorRequiresResolver::resolve_for` (`supervisor/resolvers.rs`) already
  walks every grant row for the subject and emits `(logical, hook)`
  pairs — it produces N entries for N rows with no change. The only
  addition: skip rows whose granted rights don't cover the require's
  declared rights (don't silently hand the grain a downgraded provider).
- Grain side, `SessionRequires`:
  - `inner: HashMap<String, Vec<Box<dyn ClientHook>>>`.
  - `take_all::<T>(logical) -> Vec<T>` for `many:` consumers.
  - `take` / `get` keep their signatures (first entry; `tracing::warn`
    if a singular take finds >1 — that's a manifest/wiring bug).
- Caps arriving this way are **typed**: the consumer compiled the
  interface, so no schema bytes / OpaqueCap envelope are needed. That's
  the "non-opaque" half of the feature.

### Liveness — bindings made after launch

The handshake is a one-shot snapshot, so a new binding must reach
already-open sessions:

- After minting (or severing) a slot grant, call
  `SessionPool::evict_grain(target)` — it already exists for grain
  restarts (`session_pool.rs`) — then immediately re-open the owner
  session so the grain's `SessionFactory` re-runs with the grown/shrunk
  list. Caretakers held by other grains re-resolve through
  `get_or_open` on their next call, so eviction is already a tolerated
  event in this system.
- Consumer contract: the factory treats each handshake's `take_all` as
  the **complete current set** (replace, don't append) — the same
  replace-not-append rule the accept-side dedup comment already
  documents for replayed offers.
- Sever: hook the same evict+reopen into grant revocation so a revoked
  provider disappears on the next handshake rather than at next restart.

## Part 3 — Offer routing (`rpc/offer.rs`, powerbox, `offer_to:`)

In `offer_cap`, after `primary_iface` and `effective_rights` are known,
read the **target's** manifest and collect its `many:` requires where:

- the required interface name == `primary_iface`, and
- `effective_rights ⊇ require.rights`.

Then route:

| target state | behavior |
|---|---|
| no matching slot | today's path: caretaker → `accept_cap.v1`, `display_tag = powerbox:<source>`, `logical = NULL` |
| matching slot, no `accept_cap.v1` | **bind**: mint the grant with `logical = Some(slot)`, `display_tag = "powerbox-slot:<source>"`, skip the accept call, evict+reopen target sessions |
| matching slot AND `accept_cap.v1` | ambiguous — the **user picks** (below); interface match only sets the default |

Mechanics:

- `OfferParams` / `PowerboxOfferPayload` gain `slot: Option<String>`
  (`None` = auto-route per the table; explicit slot name = bind there;
  explicit sentinel `"tools"` = force the accept channel). Routing by
  interface-id guesswork alone would silently misfile dual-use
  interfaces; offers are user-driven, so intent should live with the
  user, not the matcher.
- Rights mismatch against an explicitly-requested slot is a hard error
  with a message naming the missing rights — never a silent fallback to
  the tool path.
- `replay_auto_offers_for_target` filters on `display_tag` starting with
  `powerbox:`; slot rows use the distinct `powerbox-slot:` tag so they
  are **not** replayed into `accept_cap.v1`. They need no replay at all —
  `resolve_for` re-reads them on every handshake, so they're durable by
  construction.
- `offer_to:` in manifests grows an object form:
  `offer_to: { grain: chat, slot: providers }`; the bare-string form
  keeps meaning "into accept_cap.v1". The launch-time auto-offer loop in
  `http.rs` threads the slot through unchanged.

### Shell / powerbox UI

- New read endpoint (or a field on the existing grain-info response):
  the target grain's open slots — `(logical, interface, rights, current
  binding count)` — derived from manifest + broker rows. The offer
  dialog uses it to render the choice ("Use as model provider" /
  "Add as a tool for the agent") when both routes are possible, and to
  preselect the slot when only one matches.
- The audit/grants UI groups `powerbox-slot:` rows under the slot name;
  sever works per-edge as it already does.

## Part 4 — Consumers

- **llm-router**: replace the hardcoded `openai:` / `anthropic:`
  requires with `providers: { interface: llm.chat.v1, rights: [complete],
  many: true }`. `take_all` the providers, aggregate `listModels` across
  them, group by each catalog entry's own `provider` field (falling back
  to the offer label). `DARUDE_ROUTER_DEFAULT` matches against labels;
  absent, first provider alphabetically. Adding a provider stops being a
  manifest edit: launch the provider grain, powerbox-offer it into the
  router's `providers` slot.
- **agent package**: unchanged topology (chat → enforcer → router via
  `from:`); the router carries the `many:` slot. The chat's model picker
  already groups by provider via `listModels`.
- **basic-chat guard** (independent of all the above, can ship first):
  `AcceptCapImpl::accept` recognizes `llm.chat.v1` by interface id and
  rejects it with an error the powerbox surfaces ("this app takes model
  providers via its provider slot, not as a tool") instead of silently
  minting a recursion-capable tool.

## Compatibility

- `many:` absent → byte-for-byte today's behavior; existing broker rows,
  wire schemas, and manifests are untouched.
- The only persistent-format change is a new `display_tag` convention
  (`powerbox-slot:`); no migration needed.

## Slices

1. Manifest: `many` + `from`-as-list decode, validation, tests.
2. `SessionRequires::take_all` + resolver rights filter + install-time
   multi-`from` wiring. (Static wiring now works end-to-end — enough to
   collapse the router.)
3. Router collapse to `providers: many` + chat-side `llm.chat.v1` accept
   guard.
4. Offer routing: slot matching in `offer_cap`, `slot` param,
   `powerbox-slot:` tag + replay filter, evict+reopen liveness, sever
   hook.
5. Shell: open-slots endpoint + offer-dialog slot picker; `offer_to:`
   object form.

## Test plan

- Manifest decode: bare-string `from`, list `from`, `many` validation
  errors.
- Resolver: N rows on one logical → N handshake entries; a row with
  insufficient rights is skipped.
- `SessionRequires`: `take_all` order/types; `take` warns on >1.
- Offer e2e: provider offered to router-with-slot → grant row has
  `logical='providers'`, no accept call, router's next `listModels`
  includes the new catalog; provider offered to chat → rejected by the
  guard with the redirect message; sever a slot grant → provider gone
  after evict+reopen.
- Replay: `powerbox-slot:` rows are not redelivered into accept_cap on
  Ready.
