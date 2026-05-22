// Lower a capnp interface schema to LLM tool-use JSON definitions.
//
// Pure function: given a capnp::SchemaLoader that knows the interface
// and its transitive struct deps, walk the interface's methods and
// produce one tool definition per callable method.
//
// Methods with Capability or AnyPointer params/returns are skipped
// (cap-ref translation is a separate layer). Tool name shape:
//   "<InterfaceShortName>.<methodName>".

#pragma once

#include <capnp/schema-loader.h>
#include <capnp/schema.h>
#include <nlohmann/json.hpp>
#include <string>
#include <vector>

namespace darude {

enum class ToolDialect { OpenAI, Anthropic };

// Lower `iface` to a vector of tool JSON objects. Throws KJ exception
// on schema lookup failure.
std::vector<nlohmann::json> lowerToolSchema(
    capnp::SchemaLoader& loader,
    capnp::InterfaceSchema iface,
    ToolDialect dialect);

// Extract the short name from an InterfaceSchema's displayName, e.g.
// "wave-v1.capnp:WaveV1" -> "WaveV1".
std::string interfaceShortName(capnp::InterfaceSchema iface);

}  // namespace darude
