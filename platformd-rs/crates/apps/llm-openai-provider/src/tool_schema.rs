// Lower a capnp interface's methods to OpenAI tool-use JSON definitions.
//
// Pure functions over the runtime-loaded schema: given a method's
// parameter struct, walk its fields and produce the JSON Schema OpenAI
// wants under `function.parameters`. Methods whose params or results
// transitively contain an AnyPointer are skipped (no JSON-schema
// lowering for an untyped pointer). Capabilities are fine — they lower
// to a cap-ref string the model passes back (the agent loop resolves it
// to a real cap before dispatch).

use std::collections::HashSet;

use anyhow::Result;
use capnp::introspect::{Type, TypeVariant};
use capnp::schema::{EnumSchema, StructSchema};
use serde_json::{json, Map, Value};

/// Build the OpenAI tool definition for one method named
/// `<prefix>_<method_name>`, or `None` if the method can't be lowered
/// (an AnyPointer somewhere in its params/results).
///
/// The separator is `_`, not `.` — OpenAI's tool-name pattern is
/// `^[a-zA-Z0-9_-]+$`. Method names are capnp camelCase and prefixes
/// are sanitized by the agent loop, so both sides are conforming.
pub fn lower_method(
    prefix: &str,
    method_name: &str,
    param: StructSchema,
    result: StructSchema,
) -> Result<Option<Value>> {
    if struct_has_unsupported(param, &mut HashSet::new())?
        || struct_has_unsupported(result, &mut HashSet::new())?
    {
        return Ok(None);
    }
    Ok(Some(json!({
        "type": "function",
        "function": {
            "name": format!("{prefix}_{method_name}"),
            "description": "",
            "parameters": lower_struct(param)?,
        },
    })))
}

fn struct_has_unsupported(schema: StructSchema, visited: &mut HashSet<u64>) -> Result<bool> {
    let id = schema.get_proto().get_id();
    if !visited.insert(id) {
        return Ok(false); // cycle: assume safe
    }
    let fields = schema.get_fields()?;
    for i in 0..fields.len() {
        if type_has_unsupported(fields.get(i).get_type(), visited)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn type_has_unsupported(ty: Type, visited: &mut HashSet<u64>) -> Result<bool> {
    Ok(match ty.which() {
        TypeVariant::AnyPointer => true,
        TypeVariant::List(el) => type_has_unsupported(el, visited)?,
        TypeVariant::Struct(rbs) => struct_has_unsupported(rbs.into(), visited)?,
        _ => false,
    })
}

fn lower_struct(schema: StructSchema) -> Result<Value> {
    let fields = schema.get_fields()?;
    let mut properties = Map::new();
    let mut required = Vec::new();
    for i in 0..fields.len() {
        let field = fields.get(i);
        let name = field.get_proto().get_name()?.to_str()?.to_string();
        properties.insert(name.clone(), lower_type(field.get_type())?);
        required.push(Value::String(name));
    }
    Ok(json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": Value::Array(required),
    }))
}

fn lower_type(ty: Type) -> Result<Value> {
    use TypeVariant::*;
    Ok(match ty.which() {
        Void => json!({}),
        Bool => json!({ "type": "boolean" }),
        Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64 => {
            json!({ "type": "integer" })
        }
        Float32 | Float64 => json!({ "type": "number" }),
        Text => json!({ "type": "string" }),
        Data => json!({ "type": "string", "contentEncoding": "base64" }),
        List(el) => json!({ "type": "array", "items": lower_type(el)? }),
        Enum(es) => {
            let schema: EnumSchema = es.into();
            let enumerants = schema.get_enumerants()?;
            let mut names = Vec::new();
            for i in 0..enumerants.len() {
                names.push(Value::String(
                    enumerants.get(i).get_proto().get_name()?.to_str()?.to_string(),
                ));
            }
            json!({ "type": "string", "enum": Value::Array(names) })
        }
        Struct(rbs) => lower_struct(rbs.into())?,
        Capability => json!({
            "type": "string",
            "description": "Cap-ref id (e.g. 'cap://7') of a capability from a prior tool result",
        }),
        AnyPointer => json!({ "type": "null", "x-error": "anyPointer unsupported" }),
    })
}
