// Agentic tool-using loop, ported from the Rust agent.rs but with
// the dispatch slot actually wired up via SchemaLoader +
// DynamicStruct/DynamicValue.
//
// Flow per agent() call:
//   1. Read AgentRequest: messages, tools (List<OpaqueCap>), maxSteps.
//   2. For each OpaqueCap:
//        - feed its `schema` CGR bytes into a per-call SchemaLoader
//        - lower the interface to OpenAI tool definitions
//        - record (tool_name -> {cap_hook, method_ordinal,
//          param_type, result_type})
//   3. Loop up to maxSteps:
//        - POST messages + tools to OpenAI /chat/completions
//        - If text-only response: return AgentResponse{text}
//        - Otherwise dispatch each tool_call dynamically through the
//          recorded cap. Convert JSON args → DynamicStruct (params);
//          send; convert DynamicStruct response → JSON; append as
//          "tool" role message; loop.
//   4. Bail with `error` if maxSteps exhausted.

#pragma once

#include <capnp/dynamic.h>
#include <capnp/schema-loader.h>
#include <capnp/schema.h>
#include "llm-chat-v1.capnp.h"
#include "text-writer.capnp.h"

#include <kj/async.h>
#include <nlohmann/json.hpp>
#include <string>
#include <vector>

namespace darude {

struct AgentConfig {
  bool fake;
  std::string apiKey;
  // Test-only escape hatch: if non-empty, fake mode replays this
  // sequence of pre-baked OpenAI responses in order (one per step)
  // instead of using the default "call first tool then return text"
  // behavior. The N-th entry is returned for step N+1; if the loop
  // runs past the script, the agent terminates with the final
  // "done" text. Production callers leave this empty.
  std::vector<nlohmann::json> fakeScript;
  // If set, real-OpenAI calls go through the streaming endpoint and
  // each content delta is appended to this sink as it arrives.
  // agentStream() populates this; agent() leaves it unset.
  kj::Maybe<TextWriter::Client> sink;
};

// Handle an LlmChatV1.agent call. `context` is the capnp call context;
// we read params and write into the AgentResponse builder.
kj::Promise<void> handleAgent(
    AgentConfig cfg,
    capnp::CallContext<LlmChatV1::AgentParams, LlmChatV1::AgentResults> context);

// Streaming variant. Reads sink from params and stashes it in cfg
// so realOpenAiStep routes per-token deltas through it. Final
// AgentResponse still lands in the result builder when the loop
// terminates.
kj::Promise<void> handleAgentStream(
    AgentConfig cfg,
    capnp::CallContext<LlmChatV1::AgentStreamParams,
                       LlmChatV1::AgentStreamResults> context);

}  // namespace darude
