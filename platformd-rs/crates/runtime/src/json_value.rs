// JSON <-> neutral `Value` conversion.
//
// `value_to_json` is the easy direction: `Value` already carries every
// scalar arm, so it maps straight onto serde_json. Live caps have no
// JSON form, so they render as a "cap-ref" placeholder string — the
// console doesn't pass live caps in v1, and a returned cap is shown, not
// round-tripped.
//
// `json_to_value` is schema-directed, because JSON flattens
// int/uint/float into one `number` and we must marshal into the right
// capnp field width. We walk the param `StructSchema`, and for each
// field coerce the matching JSON node by the field's declared type —
// the same type dispatch `introspect::value_to_struct` uses on the way
// to the wire. Missing fields are simply omitted (they take capnp
// defaults); unknown JSON keys are ignored.

use anyhow::{anyhow, bail, Result};
use capnp::introspect::TypeVariant;
use capnp::schema::StructSchema;
use serde_json::{Map, Value as Json};

use crate::introspect::Value;

/// Placeholder string emitted for a live cap in `value_to_json`. Not a
/// real cap-ref (the console has no cap registry yet) — a human-readable
/// marker so a returned cap is visible rather than dropped.
const CAP_PLACEHOLDER: &str = "<cap>";

/// Convert a neutral `Value` to JSON. Caps become a placeholder string;
/// everything else maps onto the obvious JSON shape. Object field order
/// is preserved (serde_json::Map is insertion-ordered with the default
/// features).
pub fn value_to_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::Number((*i).into()),
        Value::UInt(u) => Json::Number((*u).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::Text(s) => Json::String(s.clone()),
        Value::Enum(s) => Json::String(s.clone()),
        Value::Data(d) => {
            use base64::Engine;
            Json::String(base64::engine::general_purpose::STANDARD.encode(d))
        }
        Value::List(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Struct(fields) => {
            let mut obj = Map::new();
            for (k, val) in fields {
                obj.insert(k.clone(), value_to_json(val));
            }
            Json::Object(obj)
        }
        Value::Cap(_) => Json::String(CAP_PLACEHOLDER.to_string()),
    }
}

/// Convert a JSON object into a `Value::Struct` shaped by `schema`. The
/// schema disambiguates JSON scalars (int vs uint vs float) and tells us
/// each field's element type for lists / nested structs / enums. Fields
/// absent from the JSON are omitted (capnp default applies); JSON keys
/// not in the schema are ignored.
pub fn json_to_value(json: &Json, schema: StructSchema) -> Result<Value> {
    let Json::Object(obj) = json else {
        bail!("expected a JSON object for struct, got {json}");
    };
    let fields = schema.get_fields().map_err(ce)?;
    let mut out: Vec<(String, Value)> = Vec::new();
    for i in 0..fields.len() {
        let field = fields.get(i);
        let name = field.get_proto().get_name().map_err(ce)?.to_str().map_err(ue)?;
        let Some(node) = obj.get(name) else { continue };
        if node.is_null() {
            continue;
        }
        out.push((name.to_string(), json_to_typed(node, field.get_type(), name)?));
    }
    Ok(Value::Struct(out))
}

/// Coerce one JSON node to a `Value` per a declared capnp field type.
fn json_to_typed(node: &Json, ty: capnp::introspect::Type, ctx: &str) -> Result<Value> {
    use TypeVariant::*;
    Ok(match ty.which() {
        Void => Value::Null,
        Bool => Value::Bool(node.as_bool().ok_or_else(|| mismatch(ctx, "bool", node))?),
        Int8 | Int16 | Int32 | Int64 => {
            Value::Int(as_i64(node).ok_or_else(|| mismatch(ctx, "integer", node))?)
        }
        UInt8 | UInt16 | UInt32 | UInt64 => {
            Value::UInt(as_u64(node).ok_or_else(|| mismatch(ctx, "unsigned integer", node))?)
        }
        Float32 | Float64 => {
            Value::Float(node.as_f64().ok_or_else(|| mismatch(ctx, "number", node))?)
        }
        Text => Value::Text(node.as_str().ok_or_else(|| mismatch(ctx, "string", node))?.to_string()),
        Data => {
            use base64::Engine;
            let s = node.as_str().ok_or_else(|| mismatch(ctx, "base64 string", node))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(s)
                .map_err(|e| anyhow!("field `{ctx}`: invalid base64: {e}"))?;
            Value::Data(bytes)
        }
        Enum(_) => {
            // Accept the enumerant name (string) or its ordinal (number).
            match node {
                Json::String(s) => Value::Enum(s.clone()),
                Json::Number(n) if n.as_u64().is_some() => Value::UInt(n.as_u64().unwrap()),
                _ => bail!("field `{ctx}` expects an enum name or ordinal, got {node}"),
            }
        }
        List(el) => {
            let arr = node.as_array().ok_or_else(|| mismatch(ctx, "array", node))?;
            let mut items = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                items.push(json_to_typed(item, el, &format!("{ctx}[{i}]"))?);
            }
            Value::List(items)
        }
        Struct(rbs) => {
            let s: StructSchema = rbs.into();
            json_to_value(node, s)?
        }
        // A cap-typed param can't be produced from JSON in v1 (the form
        // has no live cap to bind). Leave it unset rather than erroring,
        // so a method with an optional cap arg still dispatches.
        Capability | AnyPointer => Value::Null,
    })
}

fn as_i64(node: &Json) -> Option<i64> {
    node.as_i64().or_else(|| node.as_f64().map(|f| f as i64))
}
fn as_u64(node: &Json) -> Option<u64> {
    node.as_u64().or_else(|| node.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

fn mismatch(ctx: &str, want: &str, got: &Json) -> anyhow::Error {
    anyhow!("field `{ctx}` expects {want}, got {got}")
}

fn ce(e: capnp::Error) -> anyhow::Error {
    anyhow!("capnp: {e}")
}
fn ue(e: std::str::Utf8Error) -> anyhow::Error {
    anyhow!("utf8: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::introspect::{value_to_struct, struct_to_value, SchemaCache};
    use serde_json::json;

    // web.fetch.v1's FetchRequest { url :Text, maxBytes :UInt32 } is a
    // convenient real struct with a Text + an unsigned field.
    fn fetch_request_schema() -> (SchemaCache, StructSchema) {
        let (iface_id, bytes) =
            darude_wire::schema_for_interface("web.fetch.v1").expect("known interface");
        let cache = SchemaCache::new();
        cache.load(bytes).unwrap();
        let info = cache.interface(iface_id).unwrap();
        let fetch = info.method("fetch").expect("fetch method");
        // Params is fetch$Params { req :FetchRequest }; drill to the
        // FetchRequest struct via the param struct's `req` field.
        let params = cache.struct_schema(fetch.param_type_id).unwrap();
        let req_field = params.get_fields().unwrap().get(0);
        let TypeVariant::Struct(rbs) = req_field.get_type().which() else {
            panic!("req is a struct");
        };
        (cache, rbs.into())
    }

    #[test]
    fn json_to_value_coerces_by_schema() {
        let (_cache, schema) = fetch_request_schema();
        // JSON numbers are untyped; the schema makes maxBytes a UInt.
        let j = json!({ "url": "http://x", "maxBytes": 2048 });
        let v = json_to_value(&j, schema).unwrap();
        assert_eq!(v.get("url"), Some(&Value::Text("http://x".into())));
        assert_eq!(v.get("maxBytes"), Some(&Value::UInt(2048)));
    }

    #[test]
    fn json_to_value_marshals_into_capnp_struct() {
        let (_cache, schema) = fetch_request_schema();
        // maxBytes=0 exercises the zero-default surviving the coercion.
        let j = json!({ "url": "http://example.com", "maxBytes": 0 });
        let v = json_to_value(&j, schema).unwrap();
        // Marshal into the dynamic struct (the same init_dynamic path
        // dynamic_call uses) to prove the coerced Value actually fits
        // the capnp struct without erroring.
        let mut msg = capnp::message::Builder::new_default();
        let mut b = msg
            .init_root::<capnp::any_pointer::Builder>()
            .init_dynamic(schema)
            .unwrap();
        value_to_struct(&mut b, &v).expect("coerced Value fits the param struct");
        // (Reading dynamic structs back is covered by introspect's
        // dynamic_dispatch test; here we only assert the marshal path.)
    }

    #[test]
    fn value_to_json_maps_scalars_and_caps() {
        let v = Value::struct_of([
            ("n".to_string(), Value::UInt(7)),
            ("flag".to_string(), Value::Bool(false)),
            ("name".to_string(), Value::Text("x".into())),
            ("items".to_string(), Value::List(vec![Value::Int(-1), Value::Int(2)])),
        ]);
        let j = value_to_json(&v);
        assert_eq!(j.get("n").and_then(Json::as_u64), Some(7));
        assert_eq!(j.get("flag").and_then(Json::as_bool), Some(false));
        assert_eq!(j.get("name").and_then(Json::as_str), Some("x"));
        assert_eq!(j.get("items").and_then(Json::as_array).map(|a| a.len()), Some(2));
    }
}
