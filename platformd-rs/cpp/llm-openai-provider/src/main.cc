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

#include "bootstrap.capnp.h"
#include "llm-chat-v1.capnp.h"
#include "llm_chat_v1_impl.h"

using darude::LlmChatV1Impl;

namespace {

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
  // No DARUDE_FAKE_OPENAI here anymore — the test surface lives in
  // llm-fake (a separate grain). The C++ provider always runs
  // against real OpenAI; if OPENAI_API_KEY isn't set, calls will
  // fail at the network layer with a useful error.
  if (apiKey.empty()) {
    std::cerr << "openai-provider-cpp: OPENAI_API_KEY not set; "
                 "calls to OpenAI will fail" << std::endl;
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
    // Binary always runs the real-OpenAI path; tests construct
    // LlmChatV1Impl with fake=true directly (see test_agent.cc /
    // test_cap_ref.cc) without going through main().
    LlmChatV1::Client serverCap =
        kj::heap<LlmChatV1Impl>(apiKey, /*fake=*/false);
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
