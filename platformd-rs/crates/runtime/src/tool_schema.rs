// Lower a capnp param/result struct to JSON Schema.
//
// Pure functions over a runtime-loaded `StructSchema`: walk the fields
// and emit the JSON Schema that describes them. Two consumers share this:
// the LLM provider (which wraps the result in an OpenAI tool definition)
// and the platform console (which renders an HTML form from it). Keeping
// the lowering here means both agree on how each capnp type maps to JSON.
//
// Type mapping: scalars → boolean/integer/number/string; Data → a
// base64 string; Enum → a string with an `enum` list; List(T) →
// array+items; nested Struct → recursive object. Capabilities and
// `OpaqueCap` (matched by struct type id) lower to a "cap-ref" string —
// a placeholder the caller resolves to a real cap. A method whose params
// or results transitively contain an AnyPointer can't be lowered (no
// JSON shape for an untyped pointer); `struct_has_unsupported` detects
// that so callers can skip the method.

use std::collections::HashSet;

use anyhow::Result;
use capnp::introspect::{Type, TypeVariant};
use capnp::schema::{EnumSchema, StructSchema};
use serde_json::{json, Map, Value};

use crate::opaque_cap;

/// Schema id of `introspectable.OpaqueCap`. Anywhere this struct appears
/// in a param/result, it lowers to a cap-ref string rather than its wire
/// fields. (Structs implement HasTypeId on Reader/Builder, not Owned, so
/// we go through Reader with an arbitrary 'static lifetime.)
pub fn opaque_cap_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <opaque_cap::Reader<'static> as HasTypeId>::TYPE_ID
}

/// JSON Schema for a struct: an object with one property per field, all
/// listed as required (capnp has no "optional field" concept at this
/// layer — absent fields take their defaults).
pub fn lower_struct(schema: StructSchema) -> Result<Value> {
    let fields = schema.get_fields()?;
    let mut properties = Map::new();
    let mut required = Vec::new();
    for i in 0..fields.len() {
        let field = fields.get(i);
        let name = field.get_proto().get_name()?.to_str()?.to_string();
        let mut lowered = lower_type(field.get_type())?;
        // A typed-cap field knows which interface it wants (the id lives
        // on the field's slot, not the Type), so annotate the cap-ref
        // with the interface name — the console form uses it to offer
        // only grains that provide that interface.
        if matches!(field.get_type().which(), TypeVariant::Capability) {
            if let Some(iface) = cap_field_interface_name(field) {
                if let Value::Object(m) = &mut lowered {
                    m.insert("x-cap-interface".into(), Value::String(iface.into()));
                }
            }
        }
        properties.insert(name.clone(), lowered);
        required.push(Value::String(name));
    }
    Ok(json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": Value::Array(required),
    }))
}

/// The platform-known interface name a typed-cap field wants, or None
/// for a bare `:Capability` (no declared interface) or an unknown one.
fn cap_field_interface_name(field: capnp::schema::Field) -> Option<&'static str> {
    use capnp::schema_capnp::{field as f, type_};
    let f::Slot(slot) = field.get_proto().which().ok()? else {
        return None;
    };
    if let type_::Interface(i) = slot.get_type().ok()?.which().ok()? {
        let id = i.get_type_id();
        if id != 0 {
            return darude_wire::interface_name_for_id(id);
        }
    }
    None
}

/// JSON Schema for one field type.
pub fn lower_type(ty: Type) -> Result<Value> {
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
        Struct(rbs) => {
            let s: StructSchema = rbs.into();
            // OpaqueCap lowers as a cap-ref string by struct id, so
            // `List(OpaqueCap)` naturally becomes an array of strings.
            if s.get_proto().get_id() == opaque_cap_type_id() {
                cap_ref_schema("a cap the caller holds")
            } else {
                lower_struct(s)?
            }
        }
        Capability => cap_ref_schema("a capability from a prior result"),
        AnyPointer => json!({ "type": "null", "x-error": "anyPointer unsupported" }),
    })
}

fn cap_ref_schema(what: &str) -> Value {
    json!({
        "type": "string",
        "x-cap-ref": true,
        "description": format!("Cap-ref id (e.g. 'cap://7') of {what}"),
    })
}

/// True if a struct transitively contains an AnyPointer field — i.e. it
/// can't be fully lowered to JSON Schema. `OpaqueCap` is exempt (its
/// bare-Capability field is an AnyPointer at the wire level, but it
/// lowers to a cap-ref string, so the pointer is irrelevant here).
pub fn struct_has_unsupported(schema: StructSchema, visited: &mut HashSet<u64>) -> Result<bool> {
    let id = schema.get_proto().get_id();
    if id == opaque_cap_type_id() {
        return Ok(false);
    }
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
        TypeVariant::Struct(rbs) => {
            let s: StructSchema = rbs.into();
            struct_has_unsupported(s, visited)?
        }
        _ => false,
    })
}
