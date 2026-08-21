# Stable tools & cap-refs — prompt caching for the agent loop

An agent conversation re-sends its whole context on every model step
and every user turn. Prompt caching (both vendors) is a strict prefix
match: anything that mutates early context — a renumbered cap-ref, a
tool array that grows or shrinks, a regenerated inventory message —
invalidates everything after it and re-bills the full prompt. This doc
describes how the agent stack keeps that prefix byte-stable.

## The three rules

1. **Cap-refs are names, not counters.** A cap's ref is
   `cap://<handle>` — the same label-derived handle its tools are
   prefixed with (`HandleAllocator`, shared with Monty/Grist). The
   same grant set produces the same refs on every turn, so refs quoted
   in earlier assistant turns stay meaningful, and nothing renumbers
   when a grant is added. A ref is a *name*, never authority: dispatch
   re-validates the underlying grant (liveness, rights) on every call,
   so a stale ref to a severed cap fails cleanly.

2. **Tool definitions are append-only; availability is positional.**
   agent-core splits the old flat tool array in two:
   - `tools` (inline): just the loop builtins (`blob_view`,
     `blob_create`, `blob_forget`, `expand`). Small and stable.
   - `deferred`: every cap-derived def, declared once in registration
     order and only ever appended to.
   Which deferred tools are *active* is expressed by
   `Turn::ToolsAdded { text, tools }` entries in the conversation —
   the grant block just before the newest user message, an `expand`
   call mid-loop, a capability that surfaced in a tool result. Tools
   enter the model's context at the point they became available;
   nothing earlier is rewritten.

3. **Expansion is conversation-durable.** basic-chat harvests
   successful `expand` calls from each turn's step trace into the
   conversation row (`conversations.expanded`) and replays them as
   `AgentRequest.expandedHandles`; agent-core pre-activates those
   handles at loop start. A tool set the model expanded stays expanded
   for the conversation's lifetime instead of re-collapsing behind
   `expand` every turn.

The old "Cap-refs you currently hold" system message near the top of
the context — regenerated per turn, a prefix-invalidator by
construction — is gone; its content now rides the grant block's
`ToolsAdded` text at the tail of history.

## Vendor rendering

Both vendors now have native mechanisms for exactly this shape; each
adapter renders `ToolsAdded` with its own.

**OpenAI (Responses API).** The top-level `tools` param carries only
the inline builtins. Each `ToolsAdded` renders as a system item (the
announcement text) followed by an `additional_tools` input item
(`{"type": "additional_tools", "role": "developer", "tools": [full
schemas]}`) at that position in `input` — per OpenAI's docs, "tools in
an `additional_tools` item become available only after that item
appears in the input". Appending items never disturbs the prefix, so
the cache (automatic, ≥1024 tokens) stays warm as tools activate.

**Anthropic (Messages API).** On models that support the
`mid-conversation-tool-changes-2026-07-01` beta (Claude Opus 5 /
Fable / Mythos onward — see `supports_tool_stream`), every deferred
def is declared in `tools[]` with `defer_loading: true` — deferred
entries are *excluded from the rendered prompt entirely*, so the array
can grow without touching the cache — and each `ToolsAdded` renders as
a `{"role": "system"}` message carrying the announcement text plus one
`tool_addition` block (`{"tool": {"type": "tool_reference", "name":
...}}`) per def. On older models (the haiku default included) the
adapter falls back to the legacy rendering: active defs inlined flat
in `tools[]`, announcement text folded into the system prompt — the
pre-beta behavior, correct but not cache-stable under tool growth.

The Anthropic adapter also now sets `cache_control` breakpoints
(previously it set none, so nothing cached at all): one on the system
block — caching the tool array + system prompt — and one that moves
forward to the newest user message each step, so every loop step and
conversation turn re-reads the prior context from cache and writes
only the new suffix.

## What's still not cache-stable (accepted)

- **Summarization.** When basic-chat folds history into a summary, the
  early context genuinely changes. Inherent to compaction; the miss is
  paid once per fold.
- **The grant block itself.** It re-renders per turn just before the
  newest user message; when the stash changes, that tail changes. It
  sits after all history, so only the last few hundred tokens miss.
- **Result caps across turns.** A cap returned mid-loop (e.g.
  `notifyMe`'s Trigger) lives only for that invocation — its hook dies
  with the provider connection. Its ref stays *textually* stable
  (interface-derived), but a later turn referencing it gets a clean
  unknown-ref error unless the cap was re-granted through the stash.

## Cache accounting

Cache traffic is tracked end to end as `Step.cacheReadTokens` /
`cacheWriteTokens`, with ONE vendor-normalized meaning (the adapters
translate): `inputTokens` is the total prompt the model processed,
cache hits included; `cacheReadTokens` is the portion served from
cache and `cacheWriteTokens` the portion newly written — so
`cacheRead + cacheWrite ≤ inputTokens` holds everywhere,
`inputTokens − cacheRead` is the full-price input on any vendor, and
`cacheRead / inputTokens` is the turn's hit rate. OpenAI natively
reports this shape (`input_tokens_details.cached_tokens`; writes
unreported, so 0); Anthropic reports cache traffic *outside*
`usage.input_tokens`, so its adapter folds reads+writes back in.
basic-chat persists both per step (`steps.cache_read_tokens` /
`cache_write_tokens`) and serves them through the diagnostics step
APIs.

The enforcer charges billed-cost-shaped units with one uniform
formula (`sum_step_tokens`): `(input − read) + read/10` — uncached
input and cache writes at full weight, reads at a 1/10 discount.
Anthropic's 1.25× write premium is deliberately ignored to keep the
units simple.

## Verifying against the live APIs

The e2e battery runs on llm-fake, which exercises the neutral layer
but not the vendor wire shapes. When touching the adapters, watch the
step traces' `cacheReadTokens`: it should stay high across (a) loop
steps after the first, (b) a turn where a tool was expanded, and (c) a
turn where a new cap surfaced in a result. If (b)/(c) regress on
Anthropic, check the deferred-exclusion assumption (the "Tool Search
Tool doesn't break prompt caching because deferred tools are excluded
from the initial prompt entirely" statement in Anthropic's
advanced-tool-use engineering post) still holds for
`tool_addition`-referenced tools.
