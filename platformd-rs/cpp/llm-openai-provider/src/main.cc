// C++ port of platformd-rs/crates/apps/llm-openai-provider/src/main.rs.
//
// Authority: { secret: OPENAI_API_KEY, egress: true, caps: [] }
//
// The trust terminus: the API key and outbound network capability live
// here and nowhere else. Compromise scope is one key and the prompts
// that transit through. The chat app and enforcer cannot see this
// process, its env, or anything in /darude/state on this instance.
//
// Why C++: agent()'s dynamic capnp dispatch needs SchemaLoader +
// DynamicCapability/DynamicStruct, which capnp-rust 0.20 doesn't
// expose. The wire is language-agnostic — this grain still connects
// to platformd's cap.sock as a normal capnp-rpc client.

#include <capnp/dynamic.h>
#include <capnp/rpc-twoparty.h>
#include <capnp/rpc.h>
#include <capnp/serialize.h>
#include <kj/async-io.h>
#include <kj/async.h>
#include <kj/debug.h>
#include <kj/main.h>
#include <kj/string.h>
#include <nlohmann/json.hpp>
#include <curl/curl.h>

#include <fcntl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <cstdlib>
#include <cstring>
#include <iostream>
#include <string>

#include "agent.h"
#include "bootstrap.capnp.h"
#include "llm-chat-v1.capnp.h"
#include "openai_http.h"

namespace {

constexpr const char* kDefaultModel = "gpt-4o-mini";

using nlohmann::json;

// LlmChatV1 server impl. Same wire signature as the Rust version;
// chat + withTag are simple ports, agent dispatches to agent.cc.
class LlmChatV1Impl final : public LlmChatV1::Server {
 public:
  LlmChatV1Impl(std::string apiKey, bool fake)
      : apiKey_(std::move(apiKey)), fake_(fake) {}

  kj::Promise<void> chat(ChatContext context) override {
    auto req = context.getParams().getReq();
    // Read into owned values so the promise body doesn't hold the
    // params reader across async boundaries (params storage may be
    // recycled after we release it).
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
      // Replicates the Rust fake echo: pick the last user message.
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

    return darude::openaiPost("https://api.openai.com/v1/chat/completions",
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

  kj::Promise<void> withTag(WithTagContext context) override {
    // The Rust grain delegates withTag to the broker via the tag-child
    // mint path. Here we don't have that integration; return a cap
    // that points back at ourselves. (The broker layer above us is
    // what actually rewrites parent_id chains for audit.)
    context.initResults().setCap(
        kj::heap<LlmChatV1Impl>(apiKey_, fake_));
    return kj::READY_NOW;
  }

  kj::Promise<void> agent(AgentContext context) override {
    darude::AgentConfig cfg{fake_, apiKey_};
    return darude::handleAgent(cfg, context);
  }

 private:
  std::string apiKey_;
  bool fake_;
};

// Connect to platformd's cap.sock (Unix domain stream socket) and
// return a non-blocking fd ready to be wrapped by kj.
kj::AutoCloseFd connectUnix(kj::StringPtr path) {
  int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
  KJ_SYSCALL(fd);
  struct sockaddr_un addr;
  ::memset(&addr, 0, sizeof(addr));
  addr.sun_family = AF_UNIX;
  KJ_ASSERT(path.size() < sizeof(addr.sun_path),
            "DARUDE_SOCKET path too long", path);
  ::memcpy(addr.sun_path, path.cStr(), path.size());
  int rc = ::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr));
  if (rc < 0 && errno != EINPROGRESS) {
    int saved = errno;
    ::close(fd);
    KJ_FAIL_SYSCALL("connect", saved, path);
  }
  return kj::AutoCloseFd(fd);
}

}  // namespace

int main(int /*argc*/, char** /*argv*/) {
  const char* sockPath = std::getenv("DARUDE_SOCKET");
  if (!sockPath || !*sockPath) {
    std::cerr << "openai-provider-cpp: DARUDE_SOCKET not set" << std::endl;
    return 1;
  }
  const char* keyEnv = std::getenv("OPENAI_API_KEY");
  std::string apiKey = keyEnv ? keyEnv : "";
  const char* fakeEnv = std::getenv("DARUDE_FAKE_OPENAI");
  bool fake = (fakeEnv && std::string(fakeEnv) == "1");

  if (apiKey.empty() && !fake) {
    std::cerr << "openai-provider-cpp: OPENAI_API_KEY not set; "
                 "provider will refuse real requests" << std::endl;
  }
  if (fake) {
    std::cout << "openai-provider-cpp: FAKE mode (no real API calls)"
              << std::endl;
  }

  curl_global_init(CURL_GLOBAL_DEFAULT);

  auto io = kj::setupAsyncIo();

  auto fd = connectUnix(sockPath);
  auto stream = io.lowLevelProvider->wrapSocketFd(
      fd.release(), kj::LowLevelAsyncIoProvider::TAKE_OWNERSHIP);

  capnp::TwoPartyClient client(*stream);
  auto bootstrap = client.bootstrap().castAs<BootstrapApi>();

  auto req = bootstrap.handshakeRequest();
  {
    auto entries = req.initProvides(1);
    auto e = entries[0];
    e.setName("llm.chat.v1");
    LlmChatV1::Client serverCap = kj::heap<LlmChatV1Impl>(apiKey, fake);
    e.setCap(kj::mv(serverCap));
  }
  // Send + wait for handshake. We don't need the `requires` set
  // (provider has no consumed caps beyond raw egress, which is
  // managed by the sandbox network policy, not a capnp cap).
  req.send().wait(io.waitScope);

  std::cout << "openai-provider-cpp: ready" << std::endl;

  // Block forever — keep the rpc system alive. onDisconnect resolves
  // when platformd closes the socket, at which point we exit cleanly.
  client.onDisconnect().wait(io.waitScope);
  std::cout << "openai-provider-cpp: platformd disconnected, exiting"
            << std::endl;
  return 0;
}
