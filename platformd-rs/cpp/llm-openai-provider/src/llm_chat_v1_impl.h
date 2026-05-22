// LlmChatV1 server implementation, factored out of main.cc so tests
// can construct one in-process via capnp's local-cap path.

#pragma once

#include <kj/async.h>
#include <string>

#include "llm-chat-v1.capnp.h"

namespace darude {

class LlmChatV1Impl final : public LlmChatV1::Server {
 public:
  LlmChatV1Impl(std::string apiKey, bool fake)
      : apiKey_(std::move(apiKey)), fake_(fake) {}

  kj::Promise<void> chat(ChatContext context) override;
  kj::Promise<void> withTag(WithTagContext context) override;
  kj::Promise<void> agent(AgentContext context) override;

 private:
  std::string apiKey_;
  bool fake_;
};

}  // namespace darude
