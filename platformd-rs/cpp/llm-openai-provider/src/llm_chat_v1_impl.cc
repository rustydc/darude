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
  AgentConfig cfg{fake_, apiKey_, fakeScript_, {}};
  return handleAgent(kj::mv(cfg), context);
}

kj::Promise<void> LlmChatV1Impl::agentStream(AgentStreamContext context) {
  // Real streaming via openaiPostStream — agent.cc's realOpenAiStep
  // checks cfg.sink and routes there when set. Per-token deltas
  // are pushed to the sink as they arrive; the AgentResponse
  // (with the full text + steps + token totals) lands in the
  // result builder when the loop terminates.
  AgentConfig cfg{fake_, apiKey_, fakeScript_, {}};
  return handleAgentStream(kj::mv(cfg), context);
}

}  // namespace darude
