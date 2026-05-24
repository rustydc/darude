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

#include <cctype>
#include <chrono>
#include <memory>
#include <string>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include "introspectable.capnp.h"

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

// Cap-ref strings the LLM passes back as params and receives from
// tool results. Format: "cap://<n>". Visually distinct so the model
// won't confuse them with regular Text fields.
constexpr const char* kCapRefPrefix = "cap://";

struct ToolEntry {
  DynamicCapability::Client cap;
  InterfaceSchema iface;
  InterfaceSchema::Method method;
};

struct CapEntry {
  DynamicCapability::Client cap;
  InterfaceSchema iface;
};

struct StepRecord {
  LlmChatV1::StepKind kind;
  std::string text;
  std::string toolName;
  std::string toolArgs;
  uint32_t inputTokens = 0;
  uint32_t outputTokens = 0;
};

}  // namespace

// Owning state for the agent loop. Held by shared_ptr across the
// promise chain so it outlives each .then() continuation. Mutable
// across the loop because new caps surface as tools return — every
// cap-typed return value mints a cap-ref *and* expands the tool
// set (so the model can call methods on the new cap next turn).
struct AgentState {
  AgentConfig cfg;
  SchemaLoader loader;
  // Tool name (e.g. "Wave.search") → dispatch target.
  std::unordered_map<std::string, ToolEntry> registry;
  // "cap://N" → cap + its interface. Lookup target for cap-typed
  // tool params; population target for cap-typed tool results.
  std::unordered_map<std::string, CapEntry> capRegistry;
  // Tool defs in OpenAI shape. Mutated each turn — new caps add
  // their methods here. The model sees the current snapshot on the
  // next OpenAI call.
  json tools;
  // For ensuring tool name prefixes don't collide (multiple caps of
  // the same interface need disambiguation).
  std::unordered_set<std::string> usedToolPrefixes;
  // Sequence for minting cap-refs.
  uint32_t nextCapId = 1;

  json conversation;
  std::string model;
  kj::Maybe<float> temperature;
  uint32_t maxSteps;
  std::vector<StepRecord> steps;
  std::string finalText;
  std::string errorText;

  // Optional subscriber cap. When present, each step is also pushed
  // here (via step()) right after being appended to `steps`. A null
  // client means unary mode — no per-step push.
  kj::Maybe<LlmChatV1::AgentEvents::Client> events;
};

namespace {

// -- Helpers: cap registry --------------------------------------

std::string sanitizeLabel(const std::string& s) {
  std::string out;
  out.reserve(s.size());
  for (char c : s) {
    if (std::isalnum(static_cast<unsigned char>(c)) || c == '_') {
      out += c;
    } else {
      out += '_';
    }
  }
  if (out.empty()) out = "cap";
  // First char must be a letter/underscore (tool name conventions).
  if (std::isdigit(static_cast<unsigned char>(out[0]))) out = "_" + out;
  return out;
}

std::string mintToolPrefix(AgentState& st, const std::string& preferred) {
  std::string base = sanitizeLabel(preferred);
  std::string p = base;
  int n = 2;
  while (st.usedToolPrefixes.count(p)) {
    p = base + "_" + std::to_string(n++);
  }
  st.usedToolPrefixes.insert(p);
  return p;
}

// Parse CGR bytes into the loader. Returns the interface schema for
// `interfaceId`.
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

// Register a cap with the agent state: mint a cap-ref id, lower its
// interface's methods to OpenAI tools, add each method's ToolEntry
// to the dispatch registry, and push the new tool defs onto
// st.tools. Returns the cap-ref the LLM uses to reference this cap
// later (either as a method param or to identify which tool entry
// it's calling, via the tool-name prefix that wraps it).
std::string registerCap(
    AgentState& st,
    DynamicCapability::Client cap,
    InterfaceSchema iface,
    const std::string& preferredLabel) {
  std::string capId = std::string(kCapRefPrefix) + std::to_string(st.nextCapId++);
  st.capRegistry.emplace(capId, CapEntry{cap, iface});

  std::string prefix = mintToolPrefix(
      st, preferredLabel.empty() ? interfaceShortName(iface) : preferredLabel);

  // We want one tool per method, named "<prefix>.<methodName>",
  // dispatching to `cap`. lowerToolSchema gives us JSON tool defs
  // keyed by the iface's short name; we rewrite the name to our
  // prefix and zip the methods with the result by name.
  auto perMethod = lowerToolSchema(st.loader, iface, ToolDialect::OpenAI);
  std::string ifShort = interfaceShortName(iface);
  for (auto& tool : perMethod) {
    std::string fqName = tool["function"]["name"].get<std::string>();
    // Strip the leading "<ifShort>." that lowerToolSchema produced.
    std::string methodName = fqName;
    if (fqName.size() > ifShort.size() + 1 &&
        fqName.compare(0, ifShort.size() + 1, ifShort + ".") == 0) {
      methodName = fqName.substr(ifShort.size() + 1);
    }
    std::string newName = prefix + "." + methodName;
    tool["function"]["name"] = newName;
    // Find the method object on the iface to record dispatch info.
    bool found = false;
    for (auto m : iface.getMethods()) {
      if (std::string(m.getProto().getName().cStr()) == methodName) {
        st.registry.emplace(newName, ToolEntry{cap, iface, m});
        found = true;
        break;
      }
    }
    if (found) {
      st.tools.push_back(tool);
    }
  }
  return capId;
}

// -- JSON  →  DynamicStruct ----------------------------------------

void jsonToValue(const json& j, DynamicStruct::Builder dst,
                 StructSchema::Field field, AgentState& st);

void jsonToStruct(const json& j, DynamicStruct::Builder dst, AgentState& st) {
  if (!j.is_object()) return;
  auto schema = dst.getSchema();
  for (auto field : schema.getFields()) {
    auto name = field.getProto().getName();
    auto it = j.find(name.cStr());
    if (it == j.end()) continue;
    jsonToValue(*it, dst, field, st);
  }
}

void jsonToList(const json& j, DynamicList::Builder dst, AgentState& st);

void jsonToValue(const json& j, DynamicStruct::Builder dst,
                 StructSchema::Field field, AgentState& st) {
  using W = capnp::schema::Type::Which;
  auto t = field.getType();
  auto name = field.getProto().getName();
  switch (t.which()) {
    case W::VOID:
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
      if (j.is_string()) {
        const std::string& s = j.get_ref<const json::string_t&>();
        dst.set(name, capnp::Data::Reader(
            reinterpret_cast<const kj::byte*>(s.data()), s.size()));
      }
      break;
    }
    case W::ENUM:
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
        jsonToStruct(j, sub, st);
      }
      break;
    }
    case W::LIST: {
      if (j.is_array()) {
        auto list = dst.init(name, j.size()).as<DynamicList>();
        jsonToList(j, list, st);
      }
      break;
    }
    case W::INTERFACE: {
      // Cap-typed param: the model gives us a cap-ref string; we
      // look it up in the registry and bind the cap directly.
      // capnp's set() does a schema-identity check on the cap —
      // its declared schema must match the field's exact
      // RawBrandedSchema. Rebind through Capability::Client::castAs
      // so the cap we hand in carries the field's interface schema,
      // not whatever it had at mint time.
      if (j.is_string()) {
        const std::string& id = j.get_ref<const json::string_t&>();
        auto it = st.capRegistry.find(id);
        if (it != st.capRegistry.end()) {
          capnp::Capability::Client baseCap = it->second.cap;
          auto rebound = baseCap.castAs<DynamicCapability>(t.asInterface());
          dst.set(name, rebound);
        }
        // Unknown id: silently leave field unset. The call will
        // either tolerate a null cap or fail at the receiver; either
        // way we surface a useful error via the tool result.
      }
      break;
    }
    case W::ANY_POINTER:
      break;
  }
}

void jsonToListElement(const json& j, DynamicList::Builder dst, uint i,
                       AgentState& st);

void jsonToList(const json& j, DynamicList::Builder dst, AgentState& st) {
  for (size_t i = 0; i < j.size(); ++i) {
    jsonToListElement(j[i], dst, static_cast<uint>(i), st);
  }
}

void jsonToListElement(const json& j, DynamicList::Builder dst, uint i,
                       AgentState& st) {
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
        jsonToStruct(j, sub, st);
      }
      break;
    }
    case W::LIST: {
      if (j.is_array()) {
        auto sub = dst.init(i, j.size()).as<DynamicList>();
        jsonToList(j, sub, st);
      }
      break;
    }
    case W::INTERFACE:
      // List<Cap> in params: walking by element type doesn't expose
      // per-cap bindings via dst.set easily; skip for now (rare in
      // practice; cap params usually live in struct fields).
      break;
    default:
      break;
  }
}

// -- DynamicStruct  →  JSON ----------------------------------------

json valueToJson(DynamicValue::Reader v, AgentState& st);
json listToJson(DynamicList::Reader l, AgentState& st);

// Detects whether `s` is an `Introspectable.OpaqueCap` struct. When
// a tool result includes one, we treat the contents specially:
// load the inline schema bytes, mint a cap-ref with the correct
// interface (not the static Capability stub), and expand the
// agent's tool surface with the new interface's methods.
bool isOpaqueCap(DynamicStruct::Reader s) {
  return s.getSchema().getProto().getId() ==
         capnp::typeId<::OpaqueCap>();
}

json opaqueCapToJson(DynamicStruct::Reader oc, AgentState& st) {
  uint64_t ifaceId = oc.get("interfaceId").as<uint64_t>();
  auto schemaBytes = oc.get("schema").as<capnp::Data>();
  auto label = oc.get("label").as<capnp::Text>();

  InterfaceSchema iface;
  try {
    if (schemaBytes.size() > 0) {
      auto byteArr = kj::arrayPtr(
          reinterpret_cast<const kj::byte*>(schemaBytes.begin()),
          schemaBytes.size());
      iface = loadSchemaAndGetInterface(st.loader, byteArr, ifaceId);
    } else {
      iface = st.loader.get(ifaceId).asInterface();
    }
  } catch (kj::Exception& e) {
    return json{{"$capError", std::string(e.getDescription().cStr())}};
  }

  // Rebind the cap from its as-declared (Capability) type to the
  // loaded iface so dispatch finds the methods.
  DynamicCapability::Client base = oc.get("cap").as<DynamicCapability>();
  capnp::Capability::Client baseCap = base;
  DynamicCapability::Client typedCap =
      baseCap.castAs<DynamicCapability>(iface);
  return registerCap(st, kj::mv(typedCap), iface,
                     std::string(label.cStr(), label.size()));
}

json structToJson(DynamicStruct::Reader s, AgentState& st) {
  // OpaqueCap struct: short-circuit to the cap-registration path so
  // the LLM gets a usable cap-ref instead of an opaque blob.
  if (isOpaqueCap(s)) {
    return opaqueCapToJson(s, st);
  }
  json out = json::object();
  for (auto field : s.getSchema().getNonUnionFields()) {
    auto name = field.getProto().getName();
    if (!s.has(field)) continue;
    out[name.cStr()] = valueToJson(s.get(field), st);
  }
  KJ_IF_MAYBE(active, s.which()) {
    auto name = active->getProto().getName();
    if (s.has(*active)) {
      out[name.cStr()] = valueToJson(s.get(*active), st);
    }
  }
  return out;
}

json valueToJson(DynamicValue::Reader v, AgentState& st) {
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
    case DT::STRUCT:      return structToJson(v.as<DynamicStruct>(), st);
    case DT::LIST:        return listToJson(v.as<DynamicList>(), st);
    case DT::CAPABILITY: {
      // A cap surfaced in a tool result. Register it and return a
      // cap-ref string. The interface schema comes from the static
      // type of the result field — capnp's dynamic API populates
      // it for us when the method's return type is typed.
      auto client = v.as<DynamicCapability>();
      InterfaceSchema iface = client.getSchema();
      return registerCap(st, kj::mv(client), iface, /*label=*/"");
    }
    case DT::ANY_POINTER:
      return json{{"x-error", "anypointer in result"}};
  }
  return nullptr;
}

json listToJson(DynamicList::Reader l, AgentState& st) {
  json out = json::array();
  for (auto v : l) out.push_back(valueToJson(v, st));
  return out;
}

// -- OpenAI step (real + fake + scripted-fake) ---------------------

json fakeOpenAiStep(const AgentConfig& cfg,
                    const json& conversation, const json& tools,
                    uint32_t step) {
  // Scripted fake (test-only): replay the next entry.
  if (!cfg.fakeScript.empty()) {
    if (step <= cfg.fakeScript.size()) {
      return cfg.fakeScript[step - 1];
    }
    return json{
        {"choices", json::array({
            {{"message", {{"role", "assistant"},
                          {"content", "fake-agent: script done"}}}}
        })},
        {"usage", {{"prompt_tokens", 1}, {"completion_tokens", 1}}},
    };
  }
  // Default fake: step 1 calls first tool; step 2 returns text.
  bool sawTool = false;
  for (auto& m : conversation) {
    if (m.value("role", "") == "tool") { sawTool = true; break; }
  }
  if (step == 1 && !tools.empty() && !sawTool) {
    const auto& first = tools[0];
    std::string fnName = first.value("/function/name"_json_pointer,
                                     std::string("unknown"));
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
        return json::parse(respText, nullptr, false);
      });
}

kj::Promise<json> openAiStep(const AgentConfig& cfg,
                             const std::string& model,
                             kj::Maybe<float> temperature,
                             const json& conversation,
                             const json& tools,
                             uint32_t step) {
  if (cfg.fake) {
    return kj::Promise<json>(fakeOpenAiStep(cfg, conversation, tools, step));
  }
  return realOpenAiStep(cfg, model, temperature, conversation, tools);
}

// Dispatch one tool_call. Marshals JSON args → DynamicStruct via
// the cap registry (resolving cap-refs), sends, marshals the
// response back — capturing any new caps that surfaced.
kj::Promise<json> dispatchOne(std::shared_ptr<AgentState> st,
                              ToolEntry tool, json args) {
  auto req = tool.cap.newRequest(tool.method);
  jsonToStruct(args, req, *st);
  return req.send()
      .then([st](capnp::Response<DynamicStruct> resp) -> json {
        return structToJson(resp, *st);
      });
}

kj::Promise<void> runLoop(std::shared_ptr<AgentState> st, uint32_t step);

// Append a step to the cumulative list AND, in streaming mode, push
// it to the caller's events cap. We await the push so a slow consumer
// applies backpressure to the loop and so an aborted subscriber
// stops the agent on its next emission instead of running on
// uselessly. Failure of the events call writes errorText and resolves
// normally; runLoop's errorText check then short-circuits the loop.
kj::Promise<void> emitStep(std::shared_ptr<AgentState> st, StepRecord rec) {
  st->steps.push_back(rec);
  KJ_IF_MAYBE(events, st->events) {
    auto req = events->stepRequest();
    auto stepB = req.initStep();
    stepB.setKind(rec.kind);
    stepB.setText(rec.text);
    stepB.setToolName(rec.toolName);
    stepB.setToolArgs(rec.toolArgs);
    stepB.setInputTokens(rec.inputTokens);
    stepB.setOutputTokens(rec.outputTokens);
    return req.send().ignoreResult().catch_(
        [st](kj::Exception&& e) {
          st->errorText = std::string("agent events: ") +
                          e.getDescription().cStr();
        });
  }
  return kj::READY_NOW;
}

kj::Promise<void> runTurn(std::shared_ptr<AgentState> st, uint32_t step) {
  return openAiStep(st->cfg, st->model, st->temperature,
                    st->conversation, st->tools, step)
      .then([st, step](json resp) -> kj::Promise<void> {
        std::string assistantContent =
            resp.value("/choices/0/message/content"_json_pointer, std::string());
        uint32_t inT = resp.value("/usage/prompt_tokens"_json_pointer, 0);
        uint32_t outT = resp.value("/usage/completion_tokens"_json_pointer, 0);
        json toolCalls = resp.value(
            "/choices/0/message/tool_calls"_json_pointer, json(nullptr));
        json assistantMsg = resp.value(
            "/choices/0/message"_json_pointer,
            json{{"role", "assistant"}, {"content", ""}});
        st->conversation.push_back(assistantMsg);

        return emitStep(st, StepRecord{
            LlmChatV1::StepKind::MODEL_TURN, assistantContent, "", "", inT, outT,
        }).then([st, step, assistantContent = std::move(assistantContent),
                 toolCalls = std::move(toolCalls)]() mutable -> kj::Promise<void> {
          if (!st->errorText.empty()) return kj::READY_NOW;
          if (!toolCalls.is_array() || toolCalls.empty()) {
            st->finalText = assistantContent;
            return kj::READY_NOW;
          }
          kj::Promise<void> chain = kj::READY_NOW;
          for (auto& call : toolCalls) {
            std::string id   = call.value("/id"_json_pointer, std::string());
            std::string name = call.value("/function/name"_json_pointer, std::string());
            std::string argsStr = call.value("/function/arguments"_json_pointer,
                                             std::string("{}"));
            json args = json::parse(argsStr, nullptr, false);
            if (args.is_discarded()) args = json::object();
            chain = chain.then(
                [st, id, name, argsStr = std::move(argsStr),
                 args = std::move(args)]() mutable -> kj::Promise<void> {
                  auto it = st->registry.find(name);
                  kj::Promise<json> result = kj::Promise<json>(json::object());
                  if (it == st->registry.end()) {
                    result = kj::Promise<json>(json{{"error", "no such tool: " + name}});
                  } else {
                    result = dispatchOne(st, it->second, args)
                        .catch_([](kj::Exception&& e) -> json {
                          return json{{"error", std::string(e.getDescription().cStr())}};
                        });
                  }
                  return result.then([st, id, name, argsStr](json r) -> kj::Promise<void> {
                    std::string body = r.dump();
                    st->conversation.push_back(json{
                        {"role", "tool"},
                        {"tool_call_id", id},
                        {"content", body},
                    });
                    return emitStep(st, StepRecord{
                        LlmChatV1::StepKind::TOOL_RESULT,
                        body, name, argsStr, 0u, 0u,
                    });
                  });
                });
          }
          return chain.then([st, step]() {
            return runLoop(st, step + 1);
          });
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
  // Subscriber went away or refused a step push — no point continuing.
  if (!st->errorText.empty()) return kj::READY_NOW;
  if (!st->finalText.empty()) return kj::READY_NOW;
  return runTurn(st, step);
}

// Build AgentState from the common AgentRequest fields: maxSteps,
// tools list (OpaqueCaps), seed messages, model, temperature.
// Returns nullptr (and writes errorText into a fresh state) on schema
// load failure so the caller can emit a clean error response without
// running the loop.
std::shared_ptr<AgentState> buildAgentState(
    const AgentConfig& cfg, LlmChatV1::AgentRequest::Reader req) {
  auto st = std::make_shared<AgentState>();
  st->cfg = cfg;
  st->maxSteps = req.getMaxSteps() > 0 ? req.getMaxSteps() : kDefaultMaxSteps;

  for (auto oc : req.getTools()) {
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
      return st;
    }
    auto capClient = oc.getCap().castAs<DynamicCapability>(iface);
    std::string label(oc.getLabel().cStr(), oc.getLabel().size());
    registerCap(*st, kj::mv(capClient), iface, label);
  }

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
  return st;
}

void writeAgentResponse(LlmChatV1::AgentResponse::Builder resp,
                        const AgentState& st) {
  resp.setText(st.finalText);
  resp.setError(st.errorText);
  auto stepsB = resp.initSteps(st.steps.size());
  for (size_t i = 0; i < st.steps.size(); ++i) {
    const auto& s = st.steps[i];
    auto e = stepsB[i];
    e.setKind(s.kind);
    e.setText(s.text);
    e.setToolName(s.toolName);
    e.setToolArgs(s.toolArgs);
    e.setInputTokens(s.inputTokens);
    e.setOutputTokens(s.outputTokens);
  }
}

}  // namespace

kj::Promise<void> handleAgent(
    const AgentConfig& cfg,
    capnp::CallContext<LlmChatV1::AgentParams, LlmChatV1::AgentResults> context) {
  auto st = buildAgentState(cfg, context.getParams().getReq());
  if (!st->errorText.empty()) {
    writeAgentResponse(context.initResults().initResp(), *st);
    return kj::READY_NOW;
  }
  return runLoop(st, 1).then([st, context]() mutable {
    writeAgentResponse(context.initResults().initResp(), *st);
  });
}

kj::Promise<void> handleAgentStream(
    const AgentConfig& cfg,
    capnp::CallContext<LlmChatV1::AgentStreamParams,
                       LlmChatV1::AgentStreamResults> context) {
  auto params = context.getParams();
  auto st = buildAgentState(cfg, params.getReq());
  st->events = params.getEvents();
  if (!st->errorText.empty()) {
    writeAgentResponse(context.initResults().initResp(), *st);
    return kj::READY_NOW;
  }
  return runLoop(st, 1).then([st, context]() mutable {
    writeAgentResponse(context.initResults().initResp(), *st);
  });
}

}  // namespace darude
