#include "llm_chat_v1_impl.h"

#include <kj/string.h>
#include <kj/debug.h>
#include <nlohmann/json.hpp>

#include <chrono>
#include <cmath>

#include "agent.h"
#include "openai_http.h"

namespace darude {

using nlohmann::json;

namespace {
constexpr const char* kDefaultModel = "gpt-4o-mini";
}

kj::Promise<void> LlmChatV1Impl::chat(ChatContext context) {
  auto req = context.getParams().getReq();
  json messages = json::array();
  for (auto m : req.getMessages()) {
    const char* role = "user";
    switch (m.getRole()) {
      case LlmChatV1::Role::SYSTEM:    role = "system"; break;
      case LlmChatV1::Role::USER:      role = "user"; break;
      case LlmChatV1::Role::ASSISTANT: role = "assistant"; break;
    }
    messages.push_back(json{
        {"role", role},
        {"content", std::string(m.getContent().cStr())},
    });
  }
  std::string modelIn = req.getModel().cStr();
  std::string model = modelIn.empty() ? kDefaultModel : modelIn;
  float tempIn = req.getTemperature();
  kj::Maybe<float> temperature;
  if (!std::isnan(tempIn)) temperature = tempIn;
  uint32_t maxOut = req.getMaxOutputTokens();

  if (fake_) {
    std::string lastUser;
    for (auto it = messages.rbegin(); it != messages.rend(); ++it) {
      if ((*it).value("role", "") == "user") {
        lastUser = (*it).value("content", "");
        break;
      }
    }
    auto resp = context.initResults().initResp();
    std::string out = "fake-echo: " + lastUser;
    resp.setText(out);
    resp.setModel(model + "-fake");
    resp.setInputTokens(static_cast<uint32_t>(lastUser.size()));
    resp.setOutputTokens(static_cast<uint32_t>(lastUser.size() + 11));
    uint64_t nowMs = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::system_clock::now().time_since_epoch()).count();
    resp.setProviderResponseId("fake-" + std::to_string(nowMs));
    return kj::READY_NOW;
  }

  json body = {{"model", model}, {"messages", messages}};
  KJ_IF_MAYBE(t, temperature) body["temperature"] = *t;
  if (maxOut != 0) body["max_tokens"] = maxOut;

  return openaiPost("https://api.openai.com/v1/chat/completions",
                    apiKey_, body.dump())
      .then([context](std::string respText) mutable {
        json j = json::parse(respText, nullptr, false);
        auto resp = context.initResults().initResp();
        std::string text = j.value("/choices/0/message/content"_json_pointer,
                                   std::string());
        resp.setText(text);
        resp.setModel(j.value("model", std::string()));
        if (j.contains("usage")) {
          resp.setInputTokens(j["usage"].value("prompt_tokens", 0));
          resp.setOutputTokens(j["usage"].value("completion_tokens", 0));
        }
        resp.setProviderResponseId(j.value("id", std::string()));
      });
}

kj::Promise<void> LlmChatV1Impl::withTag(WithTagContext context) {
  // Without broker integration, return a cap pointing back at
  // ourselves. The broker (in platformd) is what actually rewrites
  // parent_id chains for audit when this is called through it.
  context.initResults().setCap(
      kj::heap<LlmChatV1Impl>(apiKey_, fake_));
  return kj::READY_NOW;
}

kj::Promise<void> LlmChatV1Impl::agent(AgentContext context) {
  AgentConfig cfg{fake_, apiKey_, fakeScript_};
  return handleAgent(cfg, context);
}

kj::Promise<void> LlmChatV1Impl::agentStream(AgentStreamContext context) {
  // Degraded streaming for v1: run the regular agent loop to
  // completion, then call sink.append once with the full text so
  // the wire shape is symmetric with llm-fake's real chunking.
  // Real OpenAI SSE-streaming requires libcurl integration with
  // kj's event loop + cross-thread sink dispatch — separate slice.
  //
  // We can't reuse handleAgent directly because its CallContext
  // type is AgentContext (different params struct). Inline the
  // essentials: read req + sink from agentStream's params, run
  // the agent loop into an in-memory AgentResponse builder, copy
  // it into the agentStream result, fire one sink.append at the
  // end with the final text.
  auto sink = context.getParams().getSink();
  // The agent loop builds its result into an AgentResults
  // (init_resp), but agentStream's results struct has the same
  // resp field. We allocate a scratch MallocMessageBuilder for
  // the AgentResponse, drive handleAgent against it via a small
  // adapter context, then copy the result over.
  //
  // Simpler: just synthesize an AgentRequest from the streaming
  // params and pipe through the existing agent loop with the same
  // CallContextHook shape... actually too entangled. Easiest:
  // dispatch through the local cap by sending an `agent()` call
  // to ourselves.
  auto self =
      capnp::Capability::Client(kj::heap<LlmChatV1Impl>(apiKey_, fake_))
          .castAs<LlmChatV1>();
  auto inner = self.agentRequest();
  inner.setReq(context.getParams().getReq());
  return inner.send().then(
      [sink = kj::mv(sink),
       context = kj::mv(context)](capnp::Response<LlmChatV1::AgentResults> resp) mutable
          -> kj::Promise<void> {
        auto r = resp.getResp();
        std::string text = r.getText().cStr();
        context.getResults().setResp(r);
        // One-shot append. We allow a tail of degraded "we got
        // here in one chunk" behaviour; clients that want
        // per-token streaming get it once the SSE-curl integration
        // lands. llm-fake already exercises the chunked path so
        // the chat-app's SSE pipeline is tested end-to-end.
        if (text.empty()) {
          return kj::READY_NOW;
        }
        auto req = sink.appendRequest();
        req.setText(text);
        return req.send().ignoreResult();
      });
}

}  // namespace darude
