// Streaming variant of test_agent. Same fake-mode scenario (Hello
// cap + scripted tool_call) but invokes agentStream() with a local
// AgentEvents subscriber. Asserts:
//   1. The subscriber's step(...) was called once per step,
//      in the same order they appear in the final AgentResponse.
//   2. The final AgentResponse still carries the cumulative step
//      list + finalText, identical to the unary agent() shape.
//
// In-process capnp — no platformd, no sockets.

#include <capnp/dynamic.h>
#include <capnp/message.h>
#include <capnp/serialize.h>
#include <kj/async-io.h>
#include <nlohmann/json.hpp>

#include <fstream>
#include <iostream>
#include <sstream>
#include <vector>

#include "hello.capnp.h"
#include "llm-chat-v1.capnp.h"
#include "llm_chat_v1_impl.h"

using darude::LlmChatV1Impl;
using nlohmann::json;

namespace {

class HelloImpl final : public Hello::Server {
 public:
  kj::Promise<void> greet(GreetContext context) override {
    auto name = context.getParams().getName();
    std::string n(name.cStr(), name.size());
    context.getResults().setMessage(n.empty() ? "hello there"
                                              : ("hello " + n));
    return kj::READY_NOW;
  }
};

struct RecordedStep {
  LlmChatV1::StepKind kind;
  std::string text;
  std::string toolName;
};

class EventsImpl final : public LlmChatV1::AgentEvents::Server {
 public:
  std::vector<RecordedStep>& recorded;
  explicit EventsImpl(std::vector<RecordedStep>& r) : recorded(r) {}

  kj::Promise<void> step(StepContext context) override {
    auto s = context.getParams().getStep();
    recorded.push_back(RecordedStep{
        s.getKind(),
        std::string(s.getText().cStr(), s.getText().size()),
        std::string(s.getToolName().cStr(), s.getToolName().size()),
    });
    return kj::READY_NOW;
  }
};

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
    std::cerr << "usage: test_agent_stream <hello.schema.bin>" << std::endl;
    return 1;
  }
  auto helloSchemaBytes = readFile(argv[1]);

  auto io = kj::setupAsyncIo();
  auto& waitScope = io.waitScope;

  LlmChatV1::Client provider = kj::heap<LlmChatV1Impl>("", true);

  std::vector<RecordedStep> recorded;
  LlmChatV1::AgentEvents::Client events = kj::heap<EventsImpl>(recorded);

  auto req = provider.agentStreamRequest();
  req.setEvents(kj::mv(events));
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
  std::cout << "recorded events: " << recorded.size() << std::endl;

  check(err.empty(), "no error from agent loop");
  check(finalText == "fake-agent: done", "fake mode produced final text");

  auto steps = agentResp.getSteps();
  check(steps.size() == recorded.size(),
        "subscriber saw exactly the steps recorded in the response");

  for (uint i = 0; i < steps.size(); ++i) {
    auto s = steps[i];
    std::string sName(s.getToolName().cStr(), s.getToolName().size());
    std::string sText(s.getText().cStr(), s.getText().size());
    check(recorded[i].kind == s.getKind(),
          "subscriber step kind matches response step kind");
    check(recorded[i].toolName == sName,
          "subscriber step toolName matches response step toolName");
    check(recorded[i].text == sText,
          "subscriber step text matches response step text");
  }

  // The tool result text is the JSON dump of HelloImpl::greet's
  // reply. Validate it on the *recorded* event, not the response —
  // proves the live push carried the same payload.
  check(recorded.size() >= 2, "recorded at least modelTurn + toolResult");
  json result = json::parse(recorded[1].text, nullptr, false);
  check(result.is_object(), "recorded tool_result text parses as JSON");
  check(result.value("message", "") == "hello there",
        "recorded tool_result carries cap-returned message");

  std::cout << std::endl
            << "OK — agentStream events arrive in order and match "
               "the resolved AgentResponse step list."
            << std::endl;
  return 0;
}
