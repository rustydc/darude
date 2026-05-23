// Integration test for cap-ref translation in the agent loop.
//
// Covers both halves of the cap-passing dance:
//   1. A tool returns a *typed* capability  →  the agent mints a
//      cap-ref string AND expands the live tool set with the
//      returned cap's methods (so the LLM can call them next turn).
//   2. A subsequent tool takes a capability param  →  the LLM passes
//      the cap-ref string from step 1; the agent resolves it back
//      to the real cap before dispatching.
//
// Setup: in-process LlmChatV1 in fake mode with a scripted response
// sequence. No platformd, no sockets — straight to the dispatch
// logic.

#include <capnp/dynamic.h>
#include <capnp/message.h>
#include <capnp/serialize.h>
#include <kj/async-io.h>
#include <kj/main.h>
#include <nlohmann/json.hpp>

#include <fstream>
#include <iostream>
#include <sstream>

#include "agent.h"
#include "hello.capnp.h"
#include "introspectable.capnp.h"
#include "llm-chat-v1.capnp.h"
#include "llm_chat_v1_impl.h"

using darude::LlmChatV1Impl;
using nlohmann::json;

namespace {

class GreeterImpl final : public Greeter::Server {
 public:
  explicit GreeterImpl(std::string name) : name_(std::move(name)) {}
  kj::Promise<void> greet(GreetContext ctx) override {
    ctx.getResults().setMessage("hello " + name_);
    return kj::READY_NOW;
  }
 private:
  std::string name_;
};

class BureauImpl final : public Bureau::Server {
 public:
  kj::Promise<void> makeGreeter(MakeGreeterContext ctx) override {
    auto name = ctx.getParams().getName();
    std::string n(name.cStr(), name.size());
    ctx.getResults().setGreeter(kj::heap<GreeterImpl>(n));
    return kj::READY_NOW;
  }
  kj::Promise<void> callGreeter(CallGreeterContext ctx) override {
    // Forwards: call greet() on the cap the LLM passed us, return
    // the message. This proves the cap-ref was resolved to a real,
    // callable cap (not just a placeholder).
    auto g = ctx.getParams().getG();
    auto req = g.greetRequest();
    return req.send().then([ctx](auto resp) mutable {
      ctx.getResults().setEchoed(resp.getMessage());
    });
  }
};

kj::Array<kj::byte> readFile(const std::string& path) {
  std::ifstream f(path, std::ios::binary);
  if (!f) { std::cerr << "FAIL: cannot open " << path << std::endl; std::exit(1); }
  std::stringstream ss; ss << f.rdbuf(); auto s = ss.str();
  auto arr = kj::heapArray<kj::byte>(s.size());
  std::memcpy(arr.begin(), s.data(), s.size());
  return arr;
}

void check(bool cond, const char* msg) {
  if (!cond) { std::cerr << "FAIL: " << msg << std::endl; std::exit(1); }
  std::cout << "PASS: " << msg << std::endl;
}

// Shape one scripted OpenAI response that triggers a single tool
// call. The args object is serialized as a string per the OpenAI
// schema (function.arguments is documented as a JSON string).
json toolCallTurn(const std::string& callId,
                  const std::string& fnName, json args) {
  return json{
      {"choices", json::array({
          {{"message", {
              {"role", "assistant"},
              {"content", ""},
              {"tool_calls", json::array({
                  {{"id", callId},
                   {"type", "function"},
                   {"function", {{"name", fnName}, {"arguments", args.dump()}}}}
              })},
          }}}
      })},
      {"usage", {{"prompt_tokens", 10}, {"completion_tokens", 5}}},
  };
}

json textTurn(const std::string& text) {
  return json{
      {"choices", json::array({
          {{"message", {{"role", "assistant"}, {"content", text}}}}
      })},
      {"usage", {{"prompt_tokens", 5}, {"completion_tokens", 3}}},
  };
}

}  // namespace

int main(int argc, char** argv) {
  if (argc < 2) {
    std::cerr << "usage: test_cap_ref <hello.schema.bin>" << std::endl;
    return 1;
  }
  auto helloSchemaBytes = readFile(argv[1]);

  auto io = kj::setupAsyncIo();
  auto& waitScope = io.waitScope;

  // Provider with a scripted fake. Three steps:
  // Cap-ref minting is monotonic: cap://1 is the initial Bureau cap
  // we pass in tools. The Greeter that makeGreeter returns becomes
  // cap://2.
  //
  //   step 1: Bureau.makeGreeter({name: "world"})
  //           → returns cap-ref "cap://2" + adds Greeter.greet tool
  //   step 2: Greeter.greet({}) on the freshly-introduced cap
  //           → "hello world" (proves new tools dispatch correctly)
  //   step 3: bureau.callGreeter({g: "cap://2"})
  //           → bureau resolves the cap-ref, calls greet on it,
  //             returns "hello world" (proves cap-as-param works)
  //   step 4: final text
  std::vector<json> script = {
      toolCallTurn("c1", "bureau.makeGreeter", {{"name", "world"}}),
      toolCallTurn("c2", "Greeter.greet", json::object()),
      toolCallTurn("c3", "bureau.callGreeter", {{"g", "cap://2"}}),
      textTurn("all done"),
  };
  auto provider = kj::heap<LlmChatV1Impl>("", true);
  provider->setFakeScript(script);
  LlmChatV1::Client providerClient = kj::mv(provider);

  // Send agent() with bureau as the only initial tool.
  auto req = providerClient.agentRequest();
  auto agentReq = req.initReq();
  {
    auto msgs = agentReq.initMessages(1);
    msgs[0].setRole(LlmChatV1::Role::USER);
    msgs[0].setContent("greet someone, then echo it");
  }
  agentReq.setMaxSteps(8);
  agentReq.setTemperature(NAN);
  {
    auto tools = agentReq.initTools(1);
    auto oc = tools[0];
    oc.setInterfaceId(capnp::typeId<Bureau>());
    oc.setLabel("bureau");
    oc.setSchema(helloSchemaBytes.asPtr());
    Bureau::Client bureauCap = kj::heap<BureauImpl>();
    oc.setCap(kj::mv(bureauCap));
  }

  auto resp = req.send().wait(waitScope);
  auto agentResp = resp.getResp();

  std::cout << "finalText: '" << agentResp.getText().cStr() << "'" << std::endl;
  std::cout << "error:     '" << agentResp.getError().cStr() << "'" << std::endl;
  auto steps = agentResp.getSteps();
  std::cout << "step count: " << steps.size() << std::endl;
  for (uint i = 0; i < steps.size(); ++i) {
    auto s = steps[i];
    std::cout << "  step[" << i << "] kind=" << (int)s.getKind()
              << " toolName='" << s.getToolName().cStr() << "'"
              << " text='" << s.getText().cStr() << "'" << std::endl;
  }

  check(std::string(agentResp.getError().cStr()).empty(),
        "no error from agent loop");
  check(std::string(agentResp.getText().cStr()) == "all done",
        "final text from script");

  // Three tool_result steps interleaved with four modelTurn steps.
  // Walk the trace to pluck each tool_result by name.
  std::map<std::string, std::string> resultsByTool;
  for (uint i = 0; i < steps.size(); ++i) {
    auto s = steps[i];
    if (s.getKind() == LlmChatV1::StepKind::TOOL_RESULT) {
      resultsByTool[std::string(s.getToolName().cStr())] =
          std::string(s.getText().cStr());
    }
  }
  check(resultsByTool.count("bureau.makeGreeter") == 1,
        "bureau.makeGreeter was called");
  check(resultsByTool.count("Greeter.greet") == 1,
        "Greeter.greet (the newly-introduced tool) was called");
  check(resultsByTool.count("bureau.callGreeter") == 1,
        "bureau.callGreeter was called");

  // 1. makeGreeter result should be {"greeter": "cap://1"} — the
  //    typed Greeter return became a cap-ref string.
  json mg = json::parse(resultsByTool["bureau.makeGreeter"]);
  check(mg.is_object() && mg.contains("greeter"),
        "makeGreeter result has 'greeter' field");
  check(mg["greeter"].is_string() &&
        mg["greeter"].get<std::string>().rfind("cap://", 0) == 0,
        "makeGreeter.greeter is a cap-ref string");

  // 2. Greeter.greet (called directly on the new cap) returns
  //    "hello world" — proves the cap was correctly registered
  //    with its loaded interface schema and method dispatch works.
  json gr = json::parse(resultsByTool["Greeter.greet"]);
  check(gr.is_object() && gr.value("message", "") == "hello world",
        "Greeter.greet returned 'hello world' (new-tool dispatch)");

  // 3. callGreeter took {"g": "cap://1"}. Inside bureau, we
  //    forwarded greet() on the resolved cap. If the cap-ref had
  //    failed to resolve, the bureau would have called .greet()
  //    on a null cap, which would throw. Reaching the success
  //    branch with "hello world" proves param-side resolution.
  json cg = json::parse(resultsByTool["bureau.callGreeter"]);
  check(cg.is_object() && cg.value("echoed", "") == "hello world",
        "bureau.callGreeter forwarded through the resolved cap-ref");

  std::cout << std::endl
            << "OK — cap-ref translation works end-to-end "
               "(typed-cap return → new tools; cap-ref param → real cap "
               "at the receiver)." << std::endl;
  return 0;
}
