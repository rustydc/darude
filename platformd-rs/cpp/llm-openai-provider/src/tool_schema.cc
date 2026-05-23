#include "tool_schema.h"

#include <capnp/schema.capnp.h>
#include <kj/string.h>

#include <unordered_set>

namespace darude {

using nlohmann::json;

std::string interfaceShortName(capnp::InterfaceSchema iface) {
  auto proto = iface.getProto();
  std::string display = proto.getDisplayName().cStr();
  uint prefixLen = proto.getDisplayNamePrefixLength();
  if (prefixLen > 0 && prefixLen <= display.size()) {
    return display.substr(prefixLen);
  }
  auto colon = display.rfind(':');
  if (colon != std::string::npos) return display.substr(colon + 1);
  return display;
}

namespace {

bool typeHasUnsupported(capnp::Type t, std::unordered_set<uint64_t>& visited);

bool structHasUnsupported(capnp::StructSchema s,
                          std::unordered_set<uint64_t>& visited) {
  uint64_t id = s.getProto().getId();
  if (!visited.insert(id).second) return false;  // cycle: assume safe
  for (auto field : s.getFields()) {
    if (typeHasUnsupported(field.getType(), visited)) return true;
  }
  return false;
}

bool typeHasUnsupported(capnp::Type t,
                        std::unordered_set<uint64_t>& visited) {
  using W = capnp::schema::Type::Which;
  switch (t.which()) {
    case W::ANY_POINTER:
      // AnyPointer is still unsupported — no schema to lower. Caps
      // are fine now via cap-ref translation (see lowerType).
      return true;
    case W::LIST:
      return typeHasUnsupported(t.asList().getElementType(), visited);
    case W::STRUCT:
      return structHasUnsupported(t.asStruct(), visited);
    default:
      return false;
  }
}

json lowerType(capnp::Type t);

json lowerStruct(capnp::StructSchema s) {
  json properties = json::object();
  json required = json::array();
  for (auto field : s.getFields()) {
    auto proto = field.getProto();
    // For groups, field.getType() returns the group's struct type;
    // lowerType handles that the same way it handles a struct field.
    properties[proto.getName().cStr()] = lowerType(field.getType());
    required.push_back(proto.getName().cStr());
  }
  return json{
      {"type", "object"},
      {"properties", properties},
      {"required", required},
  };
}

json lowerType(capnp::Type t) {
  using W = capnp::schema::Type::Which;
  switch (t.which()) {
    case W::VOID:    return json::object();
    case W::BOOL:    return json{{"type", "boolean"}};
    case W::INT8:    case W::INT16:  case W::INT32:  case W::INT64:
    case W::UINT8:   case W::UINT16: case W::UINT32: case W::UINT64:
                     return json{{"type", "integer"}};
    case W::FLOAT32: case W::FLOAT64:
                     return json{{"type", "number"}};
    case W::TEXT:    return json{{"type", "string"}};
    case W::DATA:    return json{{"type", "string"}, {"contentEncoding", "base64"}};
    case W::LIST: {
      return json{
          {"type", "array"},
          {"items", lowerType(t.asList().getElementType())},
      };
    }
    case W::ENUM: {
      json names = json::array();
      for (auto e : t.asEnum().getEnumerants()) {
        names.push_back(e.getProto().getName().cStr());
      }
      return json{{"type", "string"}, {"enum", names}};
    }
    case W::STRUCT:
      return lowerStruct(t.asStruct());
    case W::INTERFACE: {
      // Cap-typed field. The LLM passes a cap-ref id string (e.g.
      // "cap://7") that it received from a prior tool result. The
      // agent loop's cap registry resolves the id to a real
      // DynamicCapability::Client before dispatching.
      std::string ifaceName = interfaceShortName(t.asInterface());
      std::string desc = ifaceName.empty() || ifaceName == "Capability"
          ? "Cap-ref id (e.g. 'cap://7') of a capability from a prior tool result"
          : "Cap-ref id (e.g. 'cap://7') of a " + ifaceName +
            " capability from a prior tool result";
      return json{{"type", "string"}, {"description", desc}};
    }
    case W::ANY_POINTER:
      // Should have been filtered by structHasUnsupported; if we get
      // here it's a bug. Return a placeholder.
      return json{{"type", "null"}, {"x-error", "anyPointer unsupported"}};
  }
  return json::object();
}

}  // namespace

std::vector<json> lowerToolSchema(
    capnp::SchemaLoader& loader,
    capnp::InterfaceSchema iface,
    ToolDialect dialect) {
  std::string shortName = interfaceShortName(iface);
  std::vector<json> tools;
  for (auto method : iface.getMethods()) {
    auto paramSchema = method.getParamType();
    auto resultSchema = method.getResultType();
    std::unordered_set<uint64_t> visited;
    if (structHasUnsupported(paramSchema, visited)) continue;
    visited.clear();
    if (structHasUnsupported(resultSchema, visited)) continue;
    std::string methodName = method.getProto().getName().cStr();
    std::string fqName = shortName + "." + methodName;
    json params = lowerStruct(paramSchema);
    switch (dialect) {
      case ToolDialect::OpenAI:
        tools.push_back(json{
            {"type", "function"},
            {"function", {
                {"name", fqName},
                {"description", ""},
                {"parameters", params},
            }},
        });
        break;
      case ToolDialect::Anthropic:
        tools.push_back(json{
            {"name", fqName},
            {"description", ""},
            {"input_schema", params},
        });
        break;
    }
  }
  return tools;
}

}  // namespace darude
