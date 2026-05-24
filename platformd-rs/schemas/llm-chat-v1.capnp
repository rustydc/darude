@0xc8a7f43e1b2d4a02;
# llm.chat.v1 — direct port of packages/runtime/src/interfaces/llm-chat-v1.ts.
#
# Wire signature only. Constraint schema (model allowlist, budget,
# rate limits) is private to whichever component enforces them.

using Intro = import "introspectable.capnp";

interface LlmChatV1 {
  chat @0 (req :Request) -> (resp :Response);

  # Attach a delegation tag and return a child caretaker. Calls
  # through the returned cap audit with the tag — useful for
  # per-user attribution ("alice") and per-share attribution
  # ("alice [agent]"). The child cap descends from this one via
  # parent_id, so severing the parent transitively severs the
  # child. The broker caches by (parent, tag), so per-user
  # tagging doesn't spam the capability table.
  withTag @1 (tag :Text) -> (cap :LlmChatV1);

  # Agentic call: a prompt + a bag of capabilities the model may
  # use as tools. The provider resolves each OpaqueCap's schema
  # (either inline or from the per-connection SchemaCache), lowers
  # each interface to a tool-use definition (capnp interface
  # methods → OpenAI/Anthropic tool list), passes them to the
  # model, dispatches every tool_call dynamically through the
  # corresponding cap, and loops until the model returns a final
  # text response (or hits `maxSteps`).
  #
  # Identity for cap calls: the agent runs UNDER the caller's cap
  # — i.e. the LLM never sees the user, but every dispatched
  # tool_call reaches the underlying caretaker tagged with whatever
  # display_tag the agent cap was minted under. So an agent cap
  # minted as `withTag("alice [agent]")` and given a wave cap
  # tagged `withParticipant("alice@local.net")` produces audit
  # rows attributing the writes to alice [agent].
  agent @2 (req :AgentRequest) -> (resp :AgentResponse);

  # Streaming variant of agent(). Identical semantics, but events
  # fire as the loop progresses: the caller's `events.step(step)`
  # is invoked once per step (model turn or tool result) in event
  # order, before the final AgentResponse resolves. Same shape as
  # wave.v1's subscribe(): the events cap IS the subscription — drop
  # it (or have the broker sever it) and the next step push fails,
  # which the provider treats as a request to abort the loop.
  #
  # The resolved AgentResponse still carries the full step list +
  # final text, so a caller can use both: live updates via the
  # subscriber, and a complete transcript on resolution.
  agentStream @3 (req :AgentRequest, events :AgentEvents)
              -> (resp :AgentResponse);

  interface AgentEvents {
    # Called once per step. Fields mirror the Step struct. Provider
    # makes the call after appending the step to the cumulative list
    # — so a successful return doesn't imply the caller has stored
    # the step, only that it's been told. Errors from this call
    # abort the loop with that error text.
    step @0 (step :Step) -> ();
  }

  struct Message {
    role    @0 :Role;
    content @1 :Text;
  }

  enum Role {
    system    @0;
    user      @1;
    assistant @2;
  }

  struct Request {
    messages        @0 :List(Message);
    model           @1 :Text;     # empty = caller has no preference
    temperature     @2 :Float32;  # NaN = unset
    maxOutputTokens @3 :UInt32;   # 0 = unset
  }

  struct Response {
    text               @0 :Text;
    model              @1 :Text;
    inputTokens        @2 :UInt32;  # 0 if provider didn't report
    outputTokens       @3 :UInt32;
    providerResponseId @4 :Text;
  }

  struct AgentRequest {
    messages @0 :List(Message);
    # Each tool is an OpaqueCap. The provider walks each cap's
    # schema, lowers to a tool definition, calls model.tools=[...].
    # Caps come and go per-request — the agent doesn't accumulate
    # state across calls. To share state (e.g. an open BlipWriter
    # the agent should keep appending to), pass that cap on every
    # turn.
    tools    @1 :List(Intro.OpaqueCap);
    # Maximum tool-call iterations before the loop must terminate
    # with text or an error. 0 = provider default (probably 8 —
    # enough for "search → getWave → append" but bounded).
    maxSteps @2 :UInt32;
    # Optional model + temperature, same shape as Request.
    model           @3 :Text;
    temperature     @4 :Float32;
  }

  struct AgentResponse {
    # Final text returned by the model after all tool calls. Empty
    # if the model hit maxSteps or errored.
    text   @0 :Text;
    # Per-step accounting. Useful for cost analysis / debugging.
    steps  @1 :List(Step);
    # Set on early termination (model error, exceeded budget,
    # cap-dispatch error). Empty on clean text response.
    error  @2 :Text;
  }

  struct Step {
    # Either a model turn (text content, possibly with tool_calls)
    # or a tool result (one per dispatched tool_call). Recorded in
    # the order events happened.
    kind         @0 :StepKind;
    # For kind=modelTurn, the text emitted that turn (often empty
    # when the turn is purely tool_calls). For kind=toolResult,
    # the JSON-serialized return value the tool produced (or the
    # error message).
    text         @1 :Text;
    # For kind=toolResult, the tool name (e.g. "WaveV1.search").
    # Empty otherwise.
    toolName     @2 :Text;
    # For kind=toolResult, the JSON-serialized arguments the model
    # passed. Empty otherwise.
    toolArgs     @3 :Text;
    inputTokens  @4 :UInt32;
    outputTokens @5 :UInt32;
  }

  enum StepKind {
    modelTurn  @0;
    toolResult @1;
  }
}
