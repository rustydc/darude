// LlmChatV1 server implementation, factored out of main.cc so tests
// can construct one in-process via capnp's local-cap path.

#pragma once

#include <kj/async.h>
#include <nlohmann/json.hpp>
#include <string>
#include <vector>

#include "llm-chat-v1.capnp.h"

namespace darude {

class LlmChatV1Impl final : public LlmChatV1::Server {
 public:
  LlmChatV1Impl(std::string apiKey, bool fake)
      : apiKey_(std::move(apiKey)), fake_(fake) {}

  // Test-only: hand in a sequence of pre-baked OpenAI responses to
  // replay (one per agent-loop step) instead of the default fake
  // behavior. Has no effect when fake_ is false.
  void setFakeScript(std::vector<nlohmann::json> script) {
    fakeScript_ = std::move(script);
  }

  kj::Promise<void> chat(ChatContext context) override;
  // withTag removed from llm.chat.v1 — delegation tagging is now the
  // generic Taggable interface, handled entirely by the platform
  // caretaker. Providers never see it.
  kj::Promise<void> agent(AgentContext context) override;
  kj::Promise<void> agentStream(AgentStreamContext context) override;

 private:
  std::string apiKey_;
  bool fake_;
  std::vector<nlohmann::json> fakeScript_;
};

}  // namespace darude
