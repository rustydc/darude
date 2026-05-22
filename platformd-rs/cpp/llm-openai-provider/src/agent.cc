#include "agent.h"
#include "openai_http.h"
#include "tool_schema.h"

#include <capnp/dynamic.h>
#include <capnp/schema.capnp.h>
#include <capnp/serialize.h>
#include <kj/array.h>
#include <kj/debug.h>
#include <kj/io.h>
#include <kj/string-tree.h>
#include <nlohmann/json.hpp>

#include <chrono>
#include <memory>
#include <string>
#include <unordered_map>
#include <vector>

namespace darude {

using nlohmann::json;
using capnp::DynamicCapability;
using capnp::DynamicEnum;
using capnp::DynamicList;
using capnp::DynamicStruct;
using capnp::DynamicValue;
using capnp::InterfaceSchema;
using capnp::Schema;
using capnp::SchemaLoader;
using capnp::StructSchema;
using capnp::Type;

namespace {

constexpr uint32_t kDefaultMaxSteps = 8;
constexpr const char* kDefaultModel = "gpt-4o-mini";

// -- JSON  →  DynamicStruct ----------------------------------------

void jsonToValue(const json& j, DynamicStruct::Builder dst,
                 StructSchema::Field field);

void jsonToStruct(const json& j, DynamicStruct::Builder dst) {
  if (!j.is_object()) return;
  auto schema = dst.getSchema();
  for (auto field : schema.getFields()) {
    auto name = field.getProto().getName();
    auto it = j.find(name.cStr());
    if (it == j.end()) continue;
    jsonToValue(*it, dst, field);
  }
}

void jsonToList(const json& j, DynamicList::Builder dst);

void jsonToValue(const json& j, DynamicStruct::Builder dst,
                 StructSchema::Field field) {
  using W = capnp::schema::Type::Which;
  auto t = field.getType();
  auto name = field.getProto().getName();
  switch (t.which()) {
    case W::VOID:
      // Nothing to set.
      break;
    case W::BOOL:
      if (j.is_boolean()) dst.set(name, j.get<bool>());
      break;
    case W::INT8: case W::INT16: case W::INT32: case W::INT64:
      if (j.is_number_integer()) dst.set(name, j.get<int64_t>());
      else if (j.is_number()) dst.set(name, static_cast<int64_t>(j.get<double>()));
      break;
    case W::UINT8: case W::UINT16: case W::UINT32: case W::UINT64:
      if (j.is_number_unsigned()) dst.set(name, j.get<uint64_t>());
      else if (j.is_number_integer()) dst.set(name, static_cast<uint64_t>(j.get<int64_t>()));
      else if (j.is_number()) dst.set(name, static_cast<uint64_t>(j.get<double>()));
      break;
    case W::FLOAT32: case W::FLOAT64:
      if (j.is_number()) dst.set(name, j.get<double>());
      break;
    case W::TEXT:
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(name, capnp::Text::Reader(s.c_str(), s.size()));
      }
      break;
    case W::DATA: {
      // JSON-side is treated as raw bytes for now; if the caller
      // base64-encoded, we don't decode here. (Punt — bytes-typed
      // fields aren't on the wave-bot critical path.)
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(name, capnp::Data::Reader(
            reinterpret_cast<const kj::byte*>(s.data()), s.size()));
      }
      break;
    }
    case W::ENUM:
      // capnp auto-converts a Text reader → matching enumerant.
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(name, capnp::Text::Reader(s.c_str(), s.size()));
      } else if (j.is_number_integer()) {
        auto val = static_cast<uint16_t>(j.get<int64_t>());
        dst.set(name, DynamicEnum(t.asEnum(), val));
      }
      break;
    case W::STRUCT: {
      if (j.is_object()) {
        auto sub = dst.init(name).as<DynamicStruct>();
        jsonToStruct(j, sub);
      }
      break;
    }
    case W::LIST: {
      if (j.is_array()) {
        auto list = dst.init(name, j.size()).as<DynamicList>();
        jsonToList(j, list);
      }
      break;
    }
    case W::INTERFACE:
    case W::ANY_POINTER:
      // Filtered upstream (tool_schema skips methods with these);
      // ignore here defensively.
      break;
  }
}

void jsonToListElement(const json& j, DynamicList::Builder dst, uint i);

void jsonToList(const json& j, DynamicList::Builder dst) {
  for (size_t i = 0; i < j.size(); ++i) {
    jsonToListElement(j[i], dst, static_cast<uint>(i));
  }
}

void jsonToListElement(const json& j, DynamicList::Builder dst, uint i) {
  using W = capnp::schema::Type::Which;
  auto et = dst.getSchema().getElementType();
  switch (et.which()) {
    case W::BOOL:
      if (j.is_boolean()) dst.set(i, j.get<bool>());
      break;
    case W::INT8: case W::INT16: case W::INT32: case W::INT64:
      if (j.is_number()) dst.set(i, j.get<int64_t>());
      break;
    case W::UINT8: case W::UINT16: case W::UINT32: case W::UINT64:
      if (j.is_number()) dst.set(i, j.get<uint64_t>());
      break;
    case W::FLOAT32: case W::FLOAT64:
      if (j.is_number()) dst.set(i, j.get<double>());
      break;
    case W::TEXT:
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(i, capnp::Text::Reader(s.c_str(), s.size()));
      }
      break;
    case W::ENUM:
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(i, capnp::Text::Reader(s.c_str(), s.size()));
      }
      break;
    case W::STRUCT: {
      if (j.is_object()) {
        auto sub = dst[i].as<DynamicStruct>();
        jsonToStruct(j, sub);
      }
      break;
    }
    case W::LIST: {
      if (j.is_array()) {
        auto sub = dst.init(i, j.size()).as<DynamicList>();
        jsonToList(j, sub);
      }
      break;
    }
    default:
      break;
  }
}

// -- DynamicStruct  →  JSON ----------------------------------------

json valueToJson(DynamicValue::Reader v);
json listToJson(DynamicList::Reader l);

json structToJson(DynamicStruct::Reader s) {
  json out = json::object();
  for (auto field : s.getSchema().getNonUnionFields()) {
    auto name = field.getProto().getName();
    if (!s.has(field)) continue;
    out[name.cStr()] = valueToJson(s.get(field));
  }
  KJ_IF_MAYBE(active, s.which()) {
    auto name = active->getProto().getName();
    if (s.has(*active)) {
      out[name.cStr()] = valueToJson(s.get(*active));
    }
  }
  return out;
}

json valueToJson(DynamicValue::Reader v) {
  using DT = DynamicValue::Type;
  switch (v.getType()) {
    case DT::UNKNOWN:     return nullptr;
    case DT::VOID:        return nullptr;
    case DT::BOOL:        return v.as<bool>();
    case DT::INT:         return v.as<int64_t>();
    case DT::UINT:        return v.as<uint64_t>();
    case DT::FLOAT:       return v.as<double>();
    case DT::TEXT:        return std::string(v.as<capnp::Text>().cStr());
    case DT::DATA: {
      auto d = v.as<capnp::Data>();
      return std::string(reinterpret_cast<const char*>(d.begin()), d.size());
    }
    case DT::ENUM: {
      auto e = v.as<DynamicEnum>();
      KJ_IF_MAYBE(enumerant, e.getEnumerant()) {
        return std::string(enumerant->getProto().getName().cStr());
      }
      return static_cast<int64_t>(e.getRaw());
    }
    case DT::STRUCT:      return structToJson(v.as<DynamicStruct>());
    case DT::LIST:        return listToJson(v.as<DynamicList>());
    case DT::CAPABILITY:
    case DT::ANY_POINTER:
      return json{{"x-error", "cap/anypointer in result"}};
  }
  return nullptr;
}

json listToJson(DynamicList::Reader l) {
  json out = json::array();
  for (auto v : l) out.push_back(valueToJson(v));
  return out;
}

// -- Per-tool registry & loop --------------------------------------

struct ToolEntry {
  DynamicCapability::Client cap;
  InterfaceSchema iface;
  InterfaceSchema::Method method;
};

struct StepRecord {
  LlmChatV1::StepKind kind;
  std::string text;
  std::string toolName;
  std::string toolArgs;
  uint32_t inputTokens = 0;
  uint32_t outputTokens = 0;
};

// Parse the OpaqueCap.schema CGR bytes into the loader. Returns the
// interface schema for `interfaceId`.
InterfaceSchema loadSchemaAndGetInterface(
    SchemaLoader& loader,
    kj::ArrayPtr<const kj::byte> schemaBytes,
    uint64_t interfaceId) {
  kj::ArrayInputStream stream(schemaBytes);
  capnp::InputStreamMessageReader reader(stream);
  auto cgr = reader.getRoot<capnp::schema::CodeGeneratorRequest>();
  for (auto node : cgr.getNodes()) {
    loader.loadOnce(node);
  }
  return loader.get(interfaceId).asInterface();
}

// Fake OpenAI: first call → tool_call to first tool, second → text.
json fakeOpenAiStep(const json& conversation, const json& tools, uint32_t step) {
  bool sawTool = false;
  for (auto& m : conversation) {
    if (m.value("role", "") == "tool") { sawTool = true; break; }
  }
  if (step == 1 && !tools.empty() && !sawTool) {
    const auto& first = tools[0];
    std::string fnName = first.value("/function/name"_json_pointer, std::string("unknown"));
    return json{
        {"choices", json::array({
            {{"message", {
                {"role", "assistant"},
                {"content", ""},
                {"tool_calls", json::array({
                    {{"id", "call_fake_1"},
                     {"type", "function"},
                     {"function", {{"name", fnName}, {"arguments", "{}"}}}}
                })},
            }}}
        })},
        {"usage", {{"prompt_tokens", 10}, {"completion_tokens", 5}}},
    };
  }
  return json{
      {"choices", json::array({
          {{"message", {{"role", "assistant"}, {"content", "fake-agent: done"}}}}
      })},
      {"usage", {{"prompt_tokens", 15}, {"completion_tokens", 4}}},
  };
}

kj::Promise<json> realOpenAiStep(const AgentConfig& cfg,
                                 const std::string& model,
                                 kj::Maybe<float> temperature,
                                 const json& conversation,
                                 const json& tools) {
  json body = {
      {"model", model},
      {"messages", conversation},
  };
  if (!tools.empty()) {
    body["tools"] = tools;
    body["tool_choice"] = "auto";
  }
  KJ_IF_MAYBE(t, temperature) body["temperature"] = *t;
  return openaiPost("https://api.openai.com/v1/chat/completions",
                    cfg.apiKey, body.dump())
      .then([](std::string respText) -> json {
        return json::parse(respText, /*cb=*/nullptr, /*allow_exceptions=*/false);
      });
}

kj::Promise<json> openAiStep(const AgentConfig& cfg,
                             const std::string& model,
                             kj::Maybe<float> temperature,
                             const json& conversation,
                             const json& tools,
                             uint32_t step) {
  if (cfg.fake) {
    return kj::Promise<json>(fakeOpenAiStep(conversation, tools, step));
  }
  return realOpenAiStep(cfg, model, temperature, conversation, tools);
}

// Dispatch one tool_call. Returns a promise for the JSON result.
kj::Promise<json> dispatchOne(ToolEntry tool, json args) {
  auto req = tool.cap.newRequest(tool.method);
  // capnp wraps method args in an auto-generated struct (e.g.
  // `search(req :SearchRequest)` becomes params `{req: SearchRequest}`).
  // We point jsonToStruct at the param struct directly; the outer
  // shape of `args` must match.
  jsonToStruct(args, req);
  return req.send()
      .then([](capnp::Response<DynamicStruct> resp) -> json {
        return structToJson(resp);
      });
}

}  // namespace

// Owning state for the agent loop. Held by shared_ptr across the
// promise chain so it outlives each .then() continuation. Holds:
//  - SchemaLoader (interface schemas live inside it)
//  - tool registry (DynamicCapability::Client owns ClientHook ref;
//    keeping the entry keeps the cap alive across the loop)
//  - conversation, tools_json, steps, etc.
struct AgentState {
  AgentConfig cfg;
  SchemaLoader loader;
  std::unordered_map<std::string, ToolEntry> registry;
  json tools;
  json conversation;
  std::string model;
  kj::Maybe<float> temperature;
  uint32_t maxSteps;
  std::vector<StepRecord> steps;
  std::string finalText;
  std::string errorText;
};

namespace {

kj::Promise<void> runLoop(std::shared_ptr<AgentState> st, uint32_t step);

kj::Promise<void> runTurn(std::shared_ptr<AgentState> st, uint32_t step) {
  return openAiStep(st->cfg, st->model, st->temperature,
                    st->conversation, st->tools, step)
      .then([st, step](json resp) -> kj::Promise<void> {
        std::string assistantContent =
            resp.value("/choices/0/message/content"_json_pointer, std::string());
        uint32_t inT = resp.value("/usage/prompt_tokens"_json_pointer, 0);
        uint32_t outT = resp.value("/usage/completion_tokens"_json_pointer, 0);
        st->steps.push_back({
            LlmChatV1::StepKind::MODEL_TURN, assistantContent, "", "", inT, outT,
        });
        json toolCalls = resp.value(
            "/choices/0/message/tool_calls"_json_pointer, json(nullptr));
        json assistantMsg = resp.value(
            "/choices/0/message"_json_pointer,
            json{{"role", "assistant"}, {"content", ""}});
        st->conversation.push_back(assistantMsg);
        if (!toolCalls.is_array() || toolCalls.empty()) {
          st->finalText = assistantContent;
          return kj::READY_NOW;
        }
        // Sequentially dispatch each tool_call so the conversation
        // record is deterministic. (OpenAI may emit several in a
        // single turn; we run them one after another.)
        kj::Promise<void> chain = kj::READY_NOW;
        for (auto& call : toolCalls) {
          std::string id   = call.value("/id"_json_pointer, std::string());
          std::string name = call.value("/function/name"_json_pointer, std::string());
          std::string argsStr = call.value("/function/arguments"_json_pointer,
                                           std::string("{}"));
          json args = json::parse(argsStr, nullptr, false);
          if (args.is_discarded()) args = json::object();
          chain = chain.then(
              [st, id, name, argsStr = std::move(argsStr), args = std::move(args)]() mutable
                  -> kj::Promise<void> {
                auto it = st->registry.find(name);
                kj::Promise<json> result = kj::Promise<json>(json::object());
                if (it == st->registry.end()) {
                  result = kj::Promise<json>(json{{"error", "no such tool: " + name}});
                } else {
                  result = dispatchOne(it->second, args)
                      .catch_([](kj::Exception&& e) -> json {
                        return json{{"error", std::string(e.getDescription().cStr())}};
                      });
                }
                return result.then([st, id, name, argsStr](json r) {
                  st->steps.push_back({
                      LlmChatV1::StepKind::TOOL_RESULT,
                      r.dump(), name, argsStr, 0u, 0u,
                  });
                  st->conversation.push_back(json{
                      {"role", "tool"},
                      {"tool_call_id", id},
                      {"content", r.dump()},
                  });
                });
              });
        }
        return chain.then([st, step]() {
          return runLoop(st, step + 1);
        });
      });
}

kj::Promise<void> runLoop(std::shared_ptr<AgentState> st, uint32_t step) {
  if (step > st->maxSteps) {
    if (st->finalText.empty() && st->errorText.empty()) {
      st->errorText = "exceeded maxSteps (" + std::to_string(st->maxSteps) + ")";
    }
    return kj::READY_NOW;
  }
  if (!st->finalText.empty()) return kj::READY_NOW;
  return runTurn(st, step);
}

}  // namespace

kj::Promise<void> handleAgent(
    const AgentConfig& cfg,
    capnp::CallContext<LlmChatV1::AgentParams, LlmChatV1::AgentResults> context) {
  auto st = std::make_shared<AgentState>();
  st->cfg = cfg;
  auto req = context.getParams().getReq();
  st->maxSteps = req.getMaxSteps() > 0 ? req.getMaxSteps() : kDefaultMaxSteps;

  // 1+2. Build SchemaLoader + tool registry from OpaqueCaps.
  auto tools = req.getTools();
  for (auto oc : tools) {
    uint64_t ifaceId = oc.getInterfaceId();
    auto schemaBytes = oc.getSchema();
    auto bytePtr = kj::arrayPtr(
        reinterpret_cast<const kj::byte*>(schemaBytes.begin()),
        schemaBytes.size());
    InterfaceSchema iface;
    try {
      iface = loadSchemaAndGetInterface(st->loader, bytePtr, ifaceId);
    } catch (kj::Exception& e) {
      st->errorText = std::string("load schema failed: ") +
                      e.getDescription().cStr();
      auto resp = context.initResults().initResp();
      resp.setText("");
      resp.setError(st->errorText);
      return kj::READY_NOW;
    }
    auto capClient = oc.getCap().castAs<DynamicCapability>(iface);
    auto these = lowerToolSchema(st->loader, iface, ToolDialect::OpenAI);
    std::string shortName = interfaceShortName(iface);
    for (auto& toolJson : these) {
      std::string fqName = toolJson["function"]["name"].get<std::string>();
      std::string methodName = fqName.substr(shortName.size() + 1);
      // Find the method by name in the InterfaceSchema.
      kj::Maybe<InterfaceSchema::Method> found;
      for (auto m : iface.getMethods()) {
        if (m.getProto().getName() == methodName.c_str()) {
          found = m;
          break;
        }
      }
      KJ_IF_MAYBE(m, found) {
        st->registry.emplace(fqName, ToolEntry{capClient, iface, *m});
        st->tools.push_back(toolJson);
      }
    }
  }

  // Seed conversation.
  for (auto m : req.getMessages()) {
    const char* role = "user";
    switch (m.getRole()) {
      case LlmChatV1::Role::SYSTEM:    role = "system"; break;
      case LlmChatV1::Role::USER:      role = "user"; break;
      case LlmChatV1::Role::ASSISTANT: role = "assistant"; break;
    }
    st->conversation.push_back(json{
        {"role", role},
        {"content", std::string(m.getContent().cStr())},
    });
  }
  {
    auto m = req.getModel();
    st->model = m.size() ? std::string(m.cStr()) : kDefaultModel;
  }
  {
    float t = req.getTemperature();
    if (!std::isnan(t)) st->temperature = t;
  }

  // 3. Loop.
  return runLoop(st, 1).then([st, context]() mutable {
    // 4. Write AgentResponse.
    auto resp = context.initResults().initResp();
    resp.setText(st->finalText);
    resp.setError(st->errorText);
    auto stepsB = resp.initSteps(st->steps.size());
    for (size_t i = 0; i < st->steps.size(); ++i) {
      auto& s = st->steps[i];
      auto e = stepsB[i];
      e.setKind(s.kind);
      e.setText(s.text);
      e.setToolName(s.toolName);
      e.setToolArgs(s.toolArgs);
      e.setInputTokens(s.inputTokens);
      e.setOutputTokens(s.outputTokens);
    }
  });
}

}  // namespace darude
