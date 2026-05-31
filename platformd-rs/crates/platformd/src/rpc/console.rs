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
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use darude_broker::{Broker, CapabilityRow};
use darude_runtime::introspect::{dynamic_call, SchemaCache, Value};
use darude_runtime::json_value::{json_to_value, value_to_json};
use darude_runtime::tool_schema;
use serde_json::{json, Value as Json};

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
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
/// Wakes the grain via the session pool; the call runs under `principal`.
///
/// The dispatch goes through a `GenericCaretaker` (not the raw provided
/// hook), so it is audited and sever-checked like every other membrane
/// call. `authority_cap_id` anchors that caretaker: pass the caller's
/// access-grant cap id when they reached the grain via a share (severing
/// the share then kills console calls too), or `None` for an owner —
/// whose access is by ownership row, not a cap, so the caretaker is
/// anchored at a synthetic, never-severed id used only for audit
/// attribution.
#[allow(clippy::too_many_arguments)]
pub async fn invoke_method(
    grain_id: &str,
    interface: &str,
    method_name: &str,
    params_json: &Json,
    principal: PrincipalKey,
    rights: Vec<String>,
    authority_cap_id: Option<String>,
    broker: Arc<Broker>,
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

    // Wrap the grain's provided cap in a caretaker so the call audits +
    // sever-checks. The LazyProvider re-resolves through the session pool
    // on dispatch (waking the grain on a cache miss), so we don't open
    // the session here — mint_caretaker + dynamic_call drive it.
    let cap_row = CapabilityRow {
        id: authority_cap_id.unwrap_or_else(|| format!("console:{grain_id}")),
        subject_id: grain_id.to_string(),
        object_id: grain_id.to_string(),
        rights_json: "[]".into(),
        parent_id: None,
        logical: None,
        display_tag: Some("console".into()),
        offerer_username: None,
        created_at: 0,
        expires_at: None,
        revoked_at: None,
    };
    let lp = LazyProvider::direct(
        grain_id.to_string(),
        interface.to_string(),
        starter,
        sessions,
        principal,
        rights,
    );
    let hook = mint_caretaker(&broker, &cap_row, interface, grain_id, "console", lp)
        .ok_or_else(|| anyhow!("mint_caretaker returned None for `{interface}`"))?;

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

/// When a scheduled invocation fires. Mirrors schedule.v1's three arms.
pub enum When {
    /// Absolute wall-clock time, epoch millis.
    At(i64),
    /// Relative delay from now, millis.
    After(u64),
    /// Repeat every N millis (first fire one period out).
    Every(u64),
}

/// Record a scheduled invocation of `grain_id`'s `interface.method` with
/// `params_json`, owned by the caller. Validates the method exists and
/// the params are data-only (no live cap — a scheduled row is stored and
/// replayed long after the call, so a cap can't be marshalled), mints a
/// saved-cap token for the grain's main provided interface, serializes
/// the params, and records a `scheduled_triggers` row.
///
/// `parent_cap_id` anchors both the token and the row to the caller's
/// access grant (None for owners), so revoking access prunes the
/// schedule. Returns the row id (the cancel handle).
#[allow(clippy::too_many_arguments)]
pub fn schedule_invoke(
    grain_id: &str,
    interface: &str,
    method_name: &str,
    params_json: &Json,
    when: When,
    owner_subject: &str,
    parent_cap_id: Option<&str>,
    broker: &Broker,
    now_ms: i64,
) -> Result<String> {
    // 1. Validate the method + marshal params against its schema. This
    // both rejects a bogus (interface, method) up front and gives us the
    // param schema to coerce JSON scalars into the right capnp widths.
    let iface_id = validate_method(interface, method_name)?;
    let schema_bytes = darude_wire::schema_for_interface(interface)
        .map(|(_, s)| s)
        .ok_or_else(|| anyhow!("interface `{interface}` is not introspectable"))?;
    let cache = SchemaCache::new();
    cache.load(schema_bytes)?;
    let info = cache.interface(iface_id)?;
    let method = info.method(method_name).expect("validated above");
    let param_schema = cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{method_name}` not loaded"))?;
    let args = json_to_value(params_json, param_schema)?;
    if value_contains_cap(&args) {
        bail!(
            "scheduled params must be data-only; a live capability can't be \
             durably stored and replayed"
        );
    }
    let payload_bytes = serialize_value(&args)?;

    // 2. Mint a saved-cap token for the grain's MAIN provided interface
    // (object_id None → restore_for_fire resolves it via the session,
    // no restorable.v1 needed). Owner_subject is the target grain.
    let token = broker.mint_sturdy_ref(
        grain_id,
        interface,
        None,
        grain_id,
        parent_cap_id,
    )?;

    // 3. Record the row.
    let (fire_at, repeat_ms) = match when {
        When::At(ms) => (ms, None),
        When::After(ms) => (now_ms.saturating_add(ms as i64), None),
        When::Every(ms) => (now_ms.saturating_add(ms as i64), Some(ms as i64)),
    };
    broker.schedule_trigger(
        &token,
        Some(&payload_bytes),
        Some(method_name),
        fire_at,
        repeat_ms,
        owner_subject,
        parent_cap_id,
    )
}

/// True if a Value tree carries a live capability anywhere — scheduled
/// payloads must be data-only.
fn value_contains_cap(v: &Value) -> bool {
    match v {
        Value::Cap(_) => true,
        Value::List(items) => items.iter().any(value_contains_cap),
        Value::Struct(fields) => fields.iter().any(|(_, v)| value_contains_cap(v)),
        _ => false,
    }
}

/// Serialize a (cap-free) Value into a standalone TriggerValue message
/// for durable storage in scheduled_triggers.payload.
fn serialize_value(v: &Value) -> Result<Vec<u8>> {
    use darude_wire::trigger_v1_capnp::trigger_value;
    let mut msg = capnp::message::Builder::new_default();
    darude_runtime::trigger::build_trigger_value(msg.init_root::<trigger_value::Builder>(), v)?;
    Ok(capnp::serialize::write_message_to_words(&msg))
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
