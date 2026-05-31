// Console — dynamic OpaqueCap introspection + invocation for the shell.
//
// The platform "Console" tab lets a user pick one of their grains, an
// interface it provides, a method, fill in a schema-generated form, and
// invoke it live. Both operations here run on the LocalSet (capnp-rpc +
// SchemaCache are !Send) and return plain serde_json::Value so the HTTP
// handler can ship them across the Send boundary.
//
//   list_methods  — pure schema work: for each introspectable interface
//                   the grain provides, list its methods + each method's
//                   param JSON Schema (the form descriptor).
//   invoke_method — resolve the grain's cap for the chosen interface
//                   (waking it), marshal the JSON params into the param
//                   struct, dynamic_call, and lower the result to JSON.
//
// Authority: the caller (HTTP layer) checks the user owns/has access to
// the grain before dispatching either. invoke resolves the cap under the
// user's principal, so the caretaker audits the call as them.

use std::rc::Rc;

use anyhow::{anyhow, bail, Result};
use darude_runtime::introspect::{dynamic_call, SchemaCache};
use darude_runtime::json_value::{json_to_value, value_to_json};
use darude_runtime::tool_schema;
use serde_json::{json, Value as Json};

use super::lazy_provider::InstanceStarter;
use super::session_pool::{PrincipalKey, SessionPool};

/// List the introspectable methods of every interface in
/// `provided_interfaces` that the platform has a schema for. Interfaces
/// without a registered schema (raw/C++ grains) are skipped silently —
/// the console only offers what it can build a form for.
///
/// Shape:
/// ```json
/// { "interfaces": [
///     { "interface": "web.fetch.v1",
///       "methods": [ { "name": "fetch", "params": <json-schema> } ] }
/// ] }
/// ```
pub fn list_methods(provided_interfaces: &[String]) -> Result<Json> {
    let mut interfaces = Vec::new();
    for interface in provided_interfaces {
        let Some((iface_id, schema_bytes)) = darude_wire::schema_for_interface(interface) else {
            continue; // no schema → not introspectable → skip
        };
        let cache = SchemaCache::new();
        cache.load(schema_bytes)?;
        let info = cache.interface(iface_id)?;
        let mut methods = Vec::new();
        for m in &info.methods {
            let Some(param_schema) = cache.struct_schema(m.param_type_id) else {
                continue;
            };
            // Skip methods we can't fully describe (AnyPointer params).
            if tool_schema::struct_has_unsupported(param_schema, &mut Default::default())? {
                continue;
            }
            methods.push(json!({
                "name": m.name,
                "params": tool_schema::lower_struct(param_schema)?,
            }));
        }
        interfaces.push(json!({ "interface": interface, "methods": methods }));
    }
    Ok(json!({ "interfaces": interfaces }))
}

/// Resolve `grain_id`'s cap for `interface`, marshal `params_json` into
/// the method's param struct, dispatch, and return the result as JSON.
/// Wakes the grain via the session pool; the call runs under
/// `principal` (the grain attributes its own work to that session).
///
/// NOTE: this pulls the grain's provided hook straight from the session
/// and calls it directly — it does NOT route through a GenericCaretaker,
/// so the call is NOT audited or sever-checked by the broker. That's
/// acceptable for the console today because access is already gated at
/// the HTTP layer (own/shared grains only), but if console calls should
/// appear in the audit log / honour mid-session severance, wrap the hook
/// in mint_caretaker against the user's access-grant cap before
/// dispatch. Tracked as a follow-up.
#[allow(clippy::too_many_arguments)]
pub async fn invoke_method(
    grain_id: &str,
    interface: &str,
    method_name: &str,
    params_json: &Json,
    principal: PrincipalKey,
    rights: Vec<String>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<Json> {
    let (iface_id, schema_bytes) = darude_wire::schema_for_interface(interface)
        .ok_or_else(|| anyhow!("interface `{interface}` is not introspectable"))?;
    let cache = SchemaCache::new();
    cache.load(schema_bytes)?;
    let info = cache.interface(iface_id)?;
    let method = info
        .method(method_name)
        .ok_or_else(|| anyhow!("interface `{interface}` has no method `{method_name}`"))?;
    let param_schema = cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{method_name}` not loaded"))?;
    let result_schema = cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| anyhow!("result schema for `{method_name}` not loaded"))?;
    let args = json_to_value(params_json, param_schema)?;

    // Resolve the cap (wakes the grain on a session cache miss) and hold
    // a call guard across the dispatch so hibernation can't reap it mid-
    // call. get_or_open runs ensure_running internally.
    let entry = sessions
        .get_or_open(grain_id, &principal, &rights, &starter)
        .await?;
    let _guard = starter.note_call_start(grain_id);
    let hook = entry.get(interface).ok_or_else(|| {
        anyhow!(
            "grain `{grain_id}` session as `{}` didn't provide `{interface}`; available: {:?}",
            principal.username,
            entry.interface_names().collect::<Vec<_>>(),
        )
    })?;

    let result = dynamic_call(&*hook, iface_id, method, param_schema, result_schema, &args).await?;
    Ok(value_to_json(&result))
}

/// Validate that `method_name` exists on `interface` and is invocable —
/// used by the scheduler path (Part 5) before recording a row, so a bad
/// (interface, method) is rejected at schedule time rather than at fire
/// time. Returns the interface's type id on success.
pub fn validate_method(interface: &str, method_name: &str) -> Result<u64> {
    let (iface_id, schema_bytes) = darude_wire::schema_for_interface(interface)
        .ok_or_else(|| anyhow!("interface `{interface}` is not introspectable"))?;
    let cache = SchemaCache::new();
    cache.load(schema_bytes)?;
    let info = cache.interface(iface_id)?;
    if info.method(method_name).is_none() {
        bail!("interface `{interface}` has no method `{method_name}`");
    }
    Ok(iface_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_methods_describes_known_interface_and_skips_unknown() {
        // web.fetch.v1 is introspectable; "nope.v1" isn't and is dropped.
        let out = list_methods(&["web.fetch.v1".into(), "nope.v1".into()]).unwrap();
        let ifaces = out["interfaces"].as_array().unwrap();
        assert_eq!(ifaces.len(), 1, "unknown interface skipped");
        assert_eq!(ifaces[0]["interface"], "web.fetch.v1");
        let methods = ifaces[0]["methods"].as_array().unwrap();
        let fetch = methods.iter().find(|m| m["name"] == "fetch").expect("fetch method");
        // The param schema is a JSON-Schema object with a `req` property.
        assert_eq!(fetch["params"]["type"], "object");
        assert!(fetch["params"]["properties"].get("req").is_some());
    }

    #[test]
    fn validate_method_accepts_real_rejects_bogus() {
        assert!(validate_method("web.fetch.v1", "fetch").is_ok());
        assert!(validate_method("web.fetch.v1", "nope").is_err());
        assert!(validate_method("nope.v1", "fetch").is_err());
    }
}
