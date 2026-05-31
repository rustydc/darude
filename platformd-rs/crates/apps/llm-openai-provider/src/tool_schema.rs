// OpenAI tool-definition wrapper over the shared schema lowering.
//
// The capnp-struct → JSON-Schema lowering now lives in
// `darude_runtime::tool_schema` (shared with the platform console). This
// file keeps only what's OpenAI-specific: wrapping a method's lowered
// param schema in a `{type:function, function:{name, description,
// parameters}}` envelope, and the model-facing method descriptions
// (script-runner / cap-forwarder hints).

use std::collections::HashSet;

use anyhow::Result;
use capnp::schema::StructSchema;
use darude_runtime::tool_schema as lower;
use serde_json::{json, Value};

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
    if lower::struct_has_unsupported(param, &mut HashSet::new())?
        || lower::struct_has_unsupported(result, &mut HashSet::new())?
    {
        return Ok(None);
    }
    let description = describe_method(prefix, method_name, param);
    Ok(Some(json!({
        "type": "function",
        "function": {
            "name": format!("{prefix}_{method_name}"),
            "description": description,
            "parameters": lower::lower_struct(param)?,
        },
    })))
}

/// Best-effort method description for the OpenAI tool surface. Two
/// shapes we handle specially because they materially affect how the
/// model has to write its arguments:
///
/// * "Script runner" — a tool whose params include a `script :Text`
///   field. code.exec.v1.run is the one example today. We tell the
///   model the script runs in Monty's Python sandbox and that cap
///   methods are called synchronously (no async/await); without
///   this hint the model has been guessing JavaScript.
///
/// * "Cap forwarder" — a tool whose params include a `tools :List`
///   field (typically List(OpaqueCap)). Same description as above
///   plus a note that cap-refs in `tools` show up as Python globals
///   in the script, named by each cap's label.
///
/// Everything else gets a short generic description naming the
/// cap.method so the model knows it's a typed capnp call.
fn describe_method(prefix: &str, method_name: &str, param: StructSchema) -> String {
    let (has_script, has_tools) = inspect_params(param);
    if has_script {
        let mut desc = "Run a Python script in a Monty sandbox.\n\
            \n\
            The sandbox is regular Python with no file/network access \
            except through caps the host injects. Cap method calls are \
            synchronous from the script's view — call them as \
            `cap.method(arg=value)`, no `await`. Each call returns a \
            dict of the method's result fields.\n"
            .to_string();
        if has_tools {
            desc.push_str(
                "\n\
                Pass cap-refs (e.g. \"cap://4\") in the `tools` parameter to \
                forward caps to the script; each appears as a Python global \
                named after the cap's label. Caps you don't forward aren't \
                visible to the script.",
            );
        }
        desc
    } else {
        format!("{prefix}.{method_name}: capnp method. Returns a dict of result fields.")
    }
}

fn inspect_params(schema: StructSchema) -> (bool, bool) {
    let Ok(fields) = schema.get_fields() else { return (false, false) };
    let mut has_script = false;
    let mut has_tools = false;
    for i in 0..fields.len() {
        let f = fields.get(i);
        let Ok(name_reader) = f.get_proto().get_name() else { continue };
        let Ok(name) = name_reader.to_str() else { continue };
        if name == "script" {
            has_script = true;
        } else if name == "tools" {
            has_tools = true;
        }
    }
    (has_script, has_tools)
}
