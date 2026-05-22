// Lower a capnp interface schema to a list of LLM tool-use definitions.
//
// Pure function: given a parsed CodeGeneratorRequest reader + an
// interfaceId, walk that interface's methods and produce one
// OpenAI-compatible tool definition per method. The agent provider
// passes the returned JSON straight into the model's `tools` array.
//
// Tool name shape:  "<InterfaceShortName>.<methodName>"
//   - Short name comes from the last component of the interface's
//     displayName (e.g. "wave-v1.capnp:WaveV1" → "WaveV1"). Keeps
//     names readable while staying unique within an agent's tool
//     set as long as no two passed caps share an interface short
//     name. If they do, callers can disambiguate via the OpaqueCap
//     label by overriding the name (future work).
//
// Type mapping (capnp → JSON Schema):
//   Bool                            → boolean
//   Int8/16/32/64, UInt8/16/32/64   → integer
//   Float32/Float64                 → number
//   Text                            → string
//   Data                            → string (base64 — caller side
//                                     responsibility to encode/decode;
//                                     OpenAI sees opaque bytes)
//   Enum                            → string + enum [enumerant names]
//   Struct                          → object recursive lowering
//   List(T)                         → array, items: <recurse>
//   Interface / AnyPointer          → method skipped entirely
//                                     (cap-typed params/returns need
//                                     the harness-level cap-ref
//                                     plumbing; that's slice N+1)
//
// Doc strings: capnp doesn't preserve source comments in the
// CodeGeneratorRequest by default. The description field on each
// tool is currently empty; future work is to define a
// `$doc("...")` annotation in each schema and read it here so
// the LLM has a method description to reason from.

use anyhow::{anyhow, Result};
use capnp::schema_capnp::{node, type_};
use serde_json::{json, Map, Value};

use crate::schema_cache::find_node;

#[derive(Debug, Clone, Copy)]
pub enum ToolDialect {
    OpenAI,
    Anthropic,
}

/// Lower the interface identified by `iface_id` (must be present in
/// `cgr`) to a list of tool definitions in `dialect`. Returns an
/// empty list if the interface has no callable (primitive-typed)
/// methods.
pub fn lower(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    iface_id: u64,
    dialect: ToolDialect,
) -> Result<Vec<Value>> {
    let short = interface_short_name(cgr, iface_id)?;
    find_node(cgr, iface_id, |n| {
        let iface = match n.which()? {
            node::Interface(i) => i,
            _ => return Err(anyhow!("0x{iface_id:016x} is not an interface node")),
        };
        let mut tools = Vec::new();
        for m in iface.get_methods()?.iter() {
            let method_name = m.get_name()?.to_string()?;
            let param_struct_id = m.get_param_struct_type();
            let return_struct_id = m.get_result_struct_type();
            // Skip the method if either side has a capability /
            // any-pointer field; caps don't round-trip through JSON
            // and need the harness's cap-ref translation layer.
            if struct_contains_unsupported(cgr, param_struct_id)?
                || struct_contains_unsupported(cgr, return_struct_id)?
            {
                continue;
            }
            let params_schema = lower_struct(cgr, param_struct_id)?;
            tools.push(match dialect {
                ToolDialect::OpenAI => json!({
                    "type": "function",
                    "function": {
                        "name": format!("{short}.{method_name}"),
                        "description": "",
                        "parameters": params_schema,
                    },
                }),
                ToolDialect::Anthropic => json!({
                    "name": format!("{short}.{method_name}"),
                    "description": "",
                    "input_schema": params_schema,
                }),
            });
        }
        Ok(tools)
    })
}

/// The interface's short name = last component of its displayName,
/// e.g. "wave-v1.capnp:WaveV1" → "WaveV1".
fn interface_short_name(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    iface_id: u64,
) -> Result<String> {
    find_node(cgr, iface_id, |n| {
        let display = n.get_display_name()?.to_string()?;
        let prefix_len = n.get_display_name_prefix_length() as usize;
        let short = if prefix_len > 0 && prefix_len <= display.len() {
            &display[prefix_len..]
        } else {
            display
                .rsplit(':')
                .next()
                .ok_or_else(|| anyhow!("empty displayName"))?
        };
        Ok(short.to_string())
    })
}

/// Walk a struct's fields, produce a JSON Schema object describing
/// the params. Required fields = all fields that aren't in a union
/// (capnp struct fields don't have nullability in the same way).
fn lower_struct(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    struct_id: u64,
) -> Result<Value> {
    find_node(cgr, struct_id, |n| {
        let s = match n.which()? {
            node::Struct(s) => s,
            _ => return Err(anyhow!("0x{struct_id:016x} is not a struct node")),
        };
        let mut properties = Map::new();
        let mut required = Vec::new();
        for f in s.get_fields()?.iter() {
            let name = f.get_name()?.to_string()?;
            let field_kind = match f.which()? {
                capnp::schema_capnp::field::Slot(slot) => slot.get_type()?,
                capnp::schema_capnp::field::Group(_) => continue, // skip groups for now
            };
            let json_type = lower_type(cgr, field_kind)?;
            properties.insert(name.clone(), json_type);
            // Capnp fields are always "present" (default-initialised),
            // so for simplicity we report them all as required —
            // primitives default to 0/""/false, optional-shape via
            // union is a separate concern handled by Group above.
            required.push(name);
        }
        Ok(json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }))
    })
}

fn lower_type(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    t: type_::Reader<'_>,
) -> Result<Value> {
    Ok(match t.which()? {
        type_::Void(_) => json!({}),
        type_::Bool(_) => json!({"type": "boolean"}),
        type_::Int8(_)
        | type_::Int16(_)
        | type_::Int32(_)
        | type_::Int64(_)
        | type_::Uint8(_)
        | type_::Uint16(_)
        | type_::Uint32(_)
        | type_::Uint64(_) => json!({"type": "integer"}),
        type_::Float32(_) | type_::Float64(_) => json!({"type": "number"}),
        type_::Text(_) => json!({"type": "string"}),
        type_::Data(_) => json!({"type": "string", "contentEncoding": "base64"}),
        type_::List(list) => {
            let inner = list.get_element_type()?;
            json!({
                "type": "array",
                "items": lower_type(cgr, inner)?,
            })
        }
        type_::Enum(e) => {
            let enum_id = e.get_type_id();
            let names = enum_member_names(cgr, enum_id)?;
            json!({
                "type": "string",
                "enum": names,
            })
        }
        type_::Struct(s) => lower_struct(cgr, s.get_type_id())?,
        // Caps + AnyPointer fall through to "unsupported"; callers
        // (struct_contains_unsupported) detect these earlier and skip
        // the whole method. If we get here, it's a bug.
        type_::Interface(_) | type_::AnyPointer(_) => {
            return Err(anyhow!(
                "interface/AnyPointer field reached lower_type; \
                 struct_contains_unsupported should have skipped this method"
            ));
        }
    })
}

fn enum_member_names(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    enum_id: u64,
) -> Result<Vec<String>> {
    find_node(cgr, enum_id, |n| {
        let e = match n.which()? {
            node::Enum(e) => e,
            _ => return Err(anyhow!("0x{enum_id:016x} is not an enum node")),
        };
        let mut out = Vec::new();
        for ent in e.get_enumerants()?.iter() {
            out.push(ent.get_name()?.to_string()?);
        }
        Ok(out)
    })
}

/// Does this struct (or anything it transitively references) include
/// a Capability or AnyPointer field? Used to filter out methods we
/// can't represent as JSON yet — the cap-ref translation layer comes
/// later.
fn struct_contains_unsupported(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    struct_id: u64,
) -> Result<bool> {
    let mut visited = std::collections::HashSet::new();
    fn walk(
        cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
        struct_id: u64,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<bool> {
        if !visited.insert(struct_id) {
            return Ok(false); // cycle: assume safe
        }
        find_node(cgr, struct_id, |n| {
            let s = match n.which()? {
                node::Struct(s) => s,
                _ => return Ok(false),
            };
            for f in s.get_fields()?.iter() {
                let slot = match f.which()? {
                    capnp::schema_capnp::field::Slot(slot) => slot,
                    _ => continue,
                };
                if type_has_unsupported(cgr, slot.get_type()?, visited)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
    fn type_has_unsupported(
        cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
        t: type_::Reader<'_>,
        visited: &mut std::collections::HashSet<u64>,
    ) -> Result<bool> {
        Ok(match t.which()? {
            type_::Interface(_) | type_::AnyPointer(_) => true,
            type_::List(list) => type_has_unsupported(cgr, list.get_element_type()?, visited)?,
            type_::Struct(s) => walk(cgr, s.get_type_id(), visited)?,
            _ => false,
        })
    }
    walk(cgr, struct_id, &mut visited)
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::traits::HasTypeId;

    #[test]
    fn lower_llm_chat_v1_emits_chat_tool() {
        let iface =
            <darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client as HasTypeId>::TYPE_ID;
        let cache = crate::SchemaCache::new();
        cache
            .ensure_loaded(iface, darude_wire::LLM_CHAT_V1_SCHEMA)
            .unwrap();
        let tools = cache
            .with_cgr(iface, |cgr| lower(cgr, iface, ToolDialect::OpenAI))
            .unwrap();
        // chat(req:Request) -> Response — primitive struct → tool.
        // withTag(tag:Text) -> cap:LlmChatV1 — return is a Capability,
        //   so we skip it.
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"LlmChatV1.chat"), "{names:?}");
        assert!(!names.contains(&"LlmChatV1.withTag"), "withTag has Capability return; should be skipped");
    }

    #[test]
    fn lower_wave_v1_includes_primitive_methods_skips_cap_methods() {
        let iface =
            <darude_wire::wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID;
        let cache = crate::SchemaCache::new();
        cache.ensure_loaded(iface, darude_wire::WAVE_V1_SCHEMA).unwrap();
        let tools = cache
            .with_cgr(iface, |cgr| lower(cgr, iface, ToolDialect::OpenAI))
            .unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        // Primitive-only methods → present.
        for expected in ["WaveV1.search", "WaveV1.getWave", "WaveV1.getBlip",
                         "WaveV1.createWave", "WaveV1.appendBlip"] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
        }
        // Capability-returning / capability-arg methods → skipped.
        for skipped in ["WaveV1.withParticipant", "WaveV1.subscribe",
                        "WaveV1.openBlipWriter"] {
            assert!(!names.contains(&skipped), "{skipped} should be skipped");
        }
    }

    #[test]
    fn lower_emits_object_schema_with_required_fields() {
        let iface =
            <darude_wire::wave_v1_capnp::wave_v1::Client as HasTypeId>::TYPE_ID;
        let cache = crate::SchemaCache::new();
        cache.ensure_loaded(iface, darude_wire::WAVE_V1_SCHEMA).unwrap();
        let tools = cache
            .with_cgr(iface, |cgr| lower(cgr, iface, ToolDialect::OpenAI))
            .unwrap();
        let search = tools
            .iter()
            .find(|t| t["function"]["name"] == "WaveV1.search")
            .expect("search tool");
        // capnp generates an auto-wrapper struct around method args
        // (`SearchParams { req: SearchRequest }`), so the tool's
        // top-level parameters object has one property `req` whose
        // value is the nested SearchRequest object. The dispatch
        // layer routes "WaveV1.search" + {"req": {...}} accordingly.
        let params = &search["function"]["parameters"];
        assert_eq!(params["type"], "object");
        let outer_required = params["required"].as_array().unwrap();
        assert!(outer_required.contains(&json!("req")));

        let inner = &params["properties"]["req"];
        assert_eq!(inner["type"], "object");
        let inner_props = inner["properties"].as_object().unwrap();
        assert_eq!(inner_props["query"]["type"], "string");
        assert_eq!(inner_props["offset"]["type"], "integer");
        assert_eq!(inner_props["limit"]["type"], "integer");
        let inner_required = inner["required"].as_array().unwrap();
        assert!(inner_required.contains(&json!("query")));
    }

    #[test]
    fn anthropic_dialect_has_different_envelope() {
        let iface =
            <darude_wire::llm_chat_v1_capnp::llm_chat_v1::Client as HasTypeId>::TYPE_ID;
        let cache = crate::SchemaCache::new();
        cache.ensure_loaded(iface, darude_wire::LLM_CHAT_V1_SCHEMA).unwrap();
        let tools = cache
            .with_cgr(iface, |cgr| lower(cgr, iface, ToolDialect::Anthropic))
            .unwrap();
        let chat = tools
            .iter()
            .find(|t| t["name"] == "LlmChatV1.chat")
            .expect("chat tool");
        // Anthropic uses `input_schema`, not `function.parameters`.
        assert!(chat["input_schema"].is_object());
        assert_eq!(chat["input_schema"]["type"], "object");
    }
}
