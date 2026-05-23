// End-to-end test for the agent-dispatch path. Proves that:
//   1. an OpaqueCap carrying CGR bytes for an arbitrary interface
//      can be passed in,
//   2. SchemaLoader loads that schema at runtime,
//   3. lowerToolSchema produces an LLM tool definition,
//   4. fake-mode "decides" to call the first tool,
//   5. dispatchOne marshals JSON args → DynamicStruct, sends the
//      call to the cap, marshals the response back to JSON, and
//   6. the step trace records the tool_call → tool_result hop.
//
// Setup uses purely in-process capnp — no platformd, no sockets.
// We build the Hello server cap, hand it to the agent loop wrapped
// in an OpaqueCap, and inspect the resulting AgentResponse.

#include <capnp/dynamic.h>
#include <capnp/message.h>
#include <capnp/schema-parser.h>
#include <capnp/serialize.h>
#include <kj/async-io.h>
#include <kj/main.h>
#include <nlohmann/json.hpp>

#include <fstream>
#include <iostream>
#include <sstream>

#include "hello.capnp.h"
#include "introspectable.capnp.h"
#include "llm-chat-v1.capnp.h"
#include "llm_chat_v1_impl.h"

using darude::LlmChatV1Impl;
using nlohmann::json;

namespace {

// Hello server. greet(name) returns "hello <name>" — or "hello there"
// if name is empty (fake-mode sends "{}" so name will be empty).
class HelloImpl final : public Hello::Server {
 public:
  kj::Promise<void> greet(GreetContext context) override {
    auto name = context.getParams().getName();
    std::string n(name.cStr(), name.size());
    std::string out =
        n.empty() ? "hello there" : ("hello " + n);
    context.getResults().setMessage(out);
    return kj::READY_NOW;
  }
};

// Read a file into a kj::Array<byte>. Used to load the .schema.bin
// payload produced at build time by `capnp compile -o-`.
kj::Array<kj::byte> readFile(const std::string& path) {
  std::ifstream f(path, std::ios::binary);
  if (!f) {
    std::cerr << "FAIL: cannot open " << path << std::endl;
    std::exit(1);
  }
  std::stringstream ss;
  ss << f.rdbuf();
  auto s = ss.str();
  auto arr = kj::heapArray<kj::byte>(s.size());
  std::memcpy(arr.begin(), s.data(), s.size());
  return arr;
}

void check(bool cond, const char* msg) {
  if (!cond) {
    std::cerr << "FAIL: " << msg << std::endl;
    std::exit(1);
  }
  std::cout << "PASS: " << msg << std::endl;
}

}  // namespace

int main(int argc, char** argv) {
  if (argc < 2) {
    std::cerr << "usage: test_agent <hello.schema.bin>" << std::endl;
    return 1;
  }
  auto helloSchemaBytes = readFile(argv[1]);

  auto io = kj::setupAsyncIo();
  auto& waitScope = io.waitScope;

  // Build the provider impl in fake mode (no network).
  LlmChatV1::Client provider = kj::heap<LlmChatV1Impl>("", true);

  // Construct AgentRequest with one tool: the Hello cap + its CGR.
  auto req = provider.agentRequest();
  auto agentReq = req.initReq();
  {
    auto msgs = agentReq.initMessages(1);
    msgs[0].setRole(LlmChatV1::Role::USER);
    msgs[0].setContent("please greet someone");
  }
  agentReq.setMaxSteps(4);
  agentReq.setTemperature(NAN);
  {
    auto tools = agentReq.initTools(1);
    auto oc = tools[0];
    oc.setInterfaceId(capnp::typeId<Hello>());
    oc.setLabel("hello");
    oc.setSchema(helloSchemaBytes.asPtr());
    Hello::Client helloCap = kj::heap<HelloImpl>();
    oc.setCap(kj::mv(helloCap));
  }

  auto resp = req.send().wait(waitScope);
  auto agentResp = resp.getResp();

  std::string finalText = agentResp.getText().cStr();
  std::string err = agentResp.getError().cStr();
  std::cout << "finalText: '" << finalText << "'" << std::endl;
  std::cout << "error:     '" << err << "'" << std::endl;

  check(err.empty(), "no error from agent loop");
  check(finalText == "fake-agent: done", "fake mode produced final text");

  auto steps = agentResp.getSteps();
  std::cout << "step count: " << steps.size() << std::endl;
  for (uint i = 0; i < steps.size(); ++i) {
    auto s = steps[i];
    std::cout << "  step[" << i << "] kind=" << (int)s.getKind()
              << " toolName='" << s.getToolName().cStr() << "'"
              << " text='" << s.getText().cStr() << "'" << std::endl;
  }

  check(steps.size() >= 3, "got at least three steps");
  check(steps[0].getKind() == LlmChatV1::StepKind::MODEL_TURN,
        "step[0] is modelTurn (the tool_call decision)");
  check(steps[1].getKind() == LlmChatV1::StepKind::TOOL_RESULT,
        "step[1] is toolResult");
  // The provider's registerCap uses the OpaqueCap label as the
  // tool-name prefix when it's non-empty (so two caps of the same
  // interface don't collide). We passed label="hello", so the
  // method shows up as "hello.greet".
  check(std::string(steps[1].getToolName().cStr()) == "hello.greet",
        "step[1].toolName == hello.greet (label-prefixed)");

  // The proof: structToJson should have packaged HelloImpl::greet's
  // reply ("hello there", since fake mode sent empty args) into the
  // tool_result text as {"message":"hello there"}.
  json result = json::parse(std::string(steps[1].getText().cStr()), nullptr, false);
  std::cout << "tool result JSON: " << result.dump() << std::endl;
  check(result.is_object(), "tool result parses as JSON object");
  check(result.value("message", "") == "hello there",
        "tool result has the cap-returned message field");

  std::cout << std::endl
            << "OK — dynamic capnp dispatch works end-to-end "
               "(JSON args → DynamicStruct → cap call → "
               "DynamicStruct → JSON result)."
            << std::endl;
  return 0;
}
