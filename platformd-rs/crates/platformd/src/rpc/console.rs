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

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use capnp::private::capability::ClientHook;
use darude_broker::{Broker, CapabilityRow, Db};
use darude_runtime::call_shape;
use darude_runtime::introspect::{dynamic_call, CapRef, SchemaCache, Value};
use darude_runtime::json_value::{json_to_value, value_to_json};
use darude_runtime::tool_schema;
use serde_json::{json, Value as Json};

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};

// -- Returned-cap stash ----------------------------------------------
//
// A live invoke can RETURN a capability. A live cap has no JSON form and
// can't be re-derived, so we stash it here (on the LocalSet, where all
// console work runs) under a fresh `cap-stash://<token>` ref. The result
// JSON shows that ref instead of dropping the cap, and the ref can be fed
// back into a later call's cap-typed param (the resolver below accepts
// it). Bounded so a long session can't leak unboundedly — oldest evicted.

const STASH_PREFIX: &str = "cap-stash://";
const STASH_MAX: usize = 256;

struct StashedCap {
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    /// The compiled schema (CGR bytes) of the file that defines
    /// `interface_id`, so a later call *targeting* this stashed cap can
    /// introspect its interface by id without a name lookup — a returned
    /// cap (e.g. workspace.v1 `Process`) is often a nested interface the
    /// registry has no top-level name for.
    schema_bytes: &'static [u8],
}

thread_local! {
    // token -> stashed cap, plus an insertion-order ring for eviction.
    static CAP_STASH: RefCell<HashMap<String, StashedCap>> = RefCell::new(HashMap::new());
    static STASH_ORDER: RefCell<std::collections::VecDeque<String>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}

/// Stash a returned cap, returning its `cap-stash://<token>` ref.
/// `schema_bytes` is the CGR of the file defining the cap's interface,
/// carried so a later call targeting the stashed cap can introspect it.
fn stash_cap(cap: &CapRef, schema_bytes: &'static [u8]) -> String {
    let refstr = format!("{STASH_PREFIX}{}", uuid::Uuid::new_v4());
    CAP_STASH.with(|s| {
        s.borrow_mut().insert(
            refstr.clone(),
            StashedCap { hook: cap.add_ref(), interface_id: cap.interface_id(), schema_bytes },
        );
    });
    STASH_ORDER.with(|o| {
        let mut o = o.borrow_mut();
        o.push_back(refstr.clone());
        while o.len() > STASH_MAX {
            if let Some(old) = o.pop_front() {
                CAP_STASH.with(|s| {
                    s.borrow_mut().remove(&old);
                });
            }
        }
    });
    refstr
}

/// Look up a stashed cap by ref, returning a fresh `CapRef` (live hook +
/// its interface id) for re-binding into a call. None if evicted/unknown.
fn lookup_stashed(refstr: &str) -> Option<CapRef> {
    CAP_STASH
        .with(|s| s.borrow().get(refstr).map(|c| CapRef::new(c.hook.add_ref(), c.interface_id)))
}

/// Look up a stashed cap's schema (CGR bytes for its interface's file),
/// so a call *targeting* it can introspect the interface by id.
fn lookup_stashed_schema(refstr: &str) -> Option<&'static [u8]> {
    CAP_STASH.with(|s| s.borrow().get(refstr).map(|c| c.schema_bytes))
}

/// Walk a result `Value`, replacing every `Value::Cap` with a stashed
/// `cap-stash://` ref string and collecting `(ref, interface_name)` so
/// the response can tell the form what's now re-usable. Returns the
/// rewritten JSON plus the list of stashed caps.
fn lower_result_with_caps(v: &Value, schema_bytes: &'static [u8]) -> (Json, Vec<Json>) {
    let mut caps = Vec::new();
    let json = lower_walk(v, &mut caps, schema_bytes);
    (json, caps)
}

fn lower_walk(v: &Value, caps: &mut Vec<Json>, schema_bytes: &'static [u8]) -> Json {
    match v {
        Value::Cap(c) => {
            let refstr = stash_cap(c, schema_bytes);
            let iface = darude_wire::interface_name_for_id(c.interface_id());
            caps.push(json!({ "ref": refstr, "interface": iface }));
            Json::String(refstr)
        }
        Value::List(items) => {
            Json::Array(items.iter().map(|x| lower_walk(x, caps, schema_bytes)).collect())
        }
        Value::Struct(fields) => {
            // The platform-shared Blob (schemas/blob.capnp), matched by
            // shape like the agent loop does: wrap it as `{"$blob": …}`
            // so the console can render a preview / download instead of
            // a wall of base64.
            if let Some(b) = blob_json(fields) {
                return b;
            }
            let mut obj = serde_json::Map::new();
            for (k, val) in fields {
                obj.insert(k.clone(), lower_walk(val, caps, schema_bytes));
            }
            Json::Object(obj)
        }
        // Scalars: defer to value_to_json (no caps inside).
        other => value_to_json(other),
    }
}

/// If `fields` is exactly the Blob shape (mimeType/fileName/data), lower
/// it to `{"$blob": {mimeType, fileName, data: <base64>}}` — or `null`
/// for an unset Blob field (all-empty struct).
fn blob_json(fields: &[(String, Value)]) -> Option<Json> {
    if fields.len() != 3 {
        return None;
    }
    let mut mime = None;
    let mut name = None;
    let mut data = None;
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("mimeType", Value::Text(s)) => mime = Some(s.clone()),
            ("fileName", Value::Text(s)) => name = Some(s.clone()),
            ("data", Value::Data(d)) => data = Some(d),
            _ => return None,
        }
    }
    let (mime, name, data) = (mime?, name?, data?);
    if data.is_empty() {
        return Some(Json::Null);
    }
    use base64::Engine;
    Some(json!({ "$blob": {
        "mimeType": mime,
        "fileName": name,
        "data": base64::engine::general_purpose::STANDARD.encode(data),
    }}))
}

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
            // Docs ride the schema bytes (sourceInfo, injected at
            // build): the method's own comment plus per-param
            // descriptions inside the lowered JSON schema. The console
            // UI renders both.
            // The shared calling convention (call_shape): a human fills
            // the same flat fields an agent or script passes — a
            // `m (req :T)` method's form is T's fields, no `req` wrapper.
            methods.push(json!({
                "name": m.name,
                "doc": m.doc,
                "signature": call_shape::signature(m, &cache),
                "params": tool_schema::lower_struct(
                    call_shape::visible_params(param_schema),
                    Some(&cache),
                )?,
            }));
        }
        interfaces.push(json!({
            "interface": interface,
            "doc": info.doc,
            "methods": methods,
        }));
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
    user_id: &str,
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<Json> {
    // Resolve the call target + the schema to introspect it against.
    // Two target kinds:
    //   - a grain: schema from the registry, target is a fresh caretaker
    //     over the grain's provided cap (waking it on dispatch), audited
    //     and sever-checked like every membrane call;
    //   - a stashed cap (`grain_id` is a `cap-stash://…` ref): a
    //     capability RETURNED by a prior console call, held live on this
    //     LocalSet. Dispatch straight to it — it already crossed the
    //     membrane through a caretaker when it was returned, so there's
    //     no grain/session resolution, no re-wrap, and no further
    //     authorization (the caller already obtained it through an
    //     access-gated call — same rule as a `cap-stash://` param).
    let (iface_id, schema_bytes, target_hook): (u64, &'static [u8], Box<dyn ClientHook>) =
        if grain_id.starts_with(STASH_PREFIX) {
            let cap = lookup_stashed(grain_id).ok_or_else(|| {
                anyhow!("stashed cap `{grain_id}` not found (evicted or never returned)")
            })?;
            let schema = lookup_stashed_schema(grain_id)
                .ok_or_else(|| anyhow!("stashed cap `{grain_id}` has no schema"))?;
            (cap.interface_id(), schema, cap.add_ref())
        } else {
            let (id, bytes) = darude_wire::schema_for_interface(interface)
                .ok_or_else(|| anyhow!("interface `{interface}` is not introspectable"))?;
            // Wrap the grain's provided cap in a caretaker so the call
            // audits + sever-checks. The LazyProvider re-resolves through
            // the session pool on dispatch (waking the grain on a cache
            // miss), so we don't open the session here.
            let cap_row = CapabilityRow {
                id: authority_cap_id.unwrap_or_else(|| format!("console:{grain_id}")),
                subject_id: grain_id.to_string(),
                object_id: grain_id.to_string(),
                rights_json: "[]".into(),
                parent_id: None,
                logical: None,
                display_tag: Some("console".into()),
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
                created_at: 0,
                expires_at: None,
                restore_key: None,
                revoked_at: None,
            };
            let lp = LazyProvider::direct(
                grain_id.to_string(),
                interface.to_string(),
                starter.clone(),
                sessions.clone(),
                principal.clone(),
                rights,
            );
            let hook = mint_caretaker(&broker, &cap_row, interface, grain_id, "console", lp)
                .ok_or_else(|| anyhow!("mint_caretaker returned None for `{interface}`"))?;
            (id, bytes, hook)
        };
    let cache = SchemaCache::new();
    cache.load(schema_bytes)?;
    let info = cache.interface(iface_id)?;
    let method = info
        .method(method_name)
        .ok_or_else(|| anyhow!("interface has no method `{method_name}`"))?;
    let param_schema = cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{method_name}` not loaded"))?;
    let result_schema = cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| anyhow!("result schema for `{method_name}` not loaded"))?;

    // Resolve any cap-typed params. A reference is "grain://<id>/<iface>"
    // naming a cap the USER must hold — filling a cap param is delegation
    // (handing this grain a live cap to another), so it's gated exactly
    // like the powerbox: the user needs access to the target grain, and
    // the bound cap is a caretaker (audited + severable), never a raw
    // hook. Resolution is synchronous: mint_caretaker over a
    // LazyProvider::direct binds lazily, no RPC here.
    let res_db = db.clone();
    let res_broker = broker.clone();
    let res_sessions = sessions.clone();
    let res_starter = starter.clone();
    let res_principal = principal.clone();
    let mut resolver = move |refstr: &str,
                             want_iface_id: u64|
          -> Result<darude_runtime::introspect::CapRef> {
        // A `cap-stash://` ref is a cap returned by a PRIOR console call,
        // held live on this LocalSet. Re-bind it directly (no grain
        // lookup); it's already a cap the user obtained through an
        // access-gated call, so no further authorization is needed here.
        if let Some(stashed) = lookup_stashed(refstr) {
            if want_iface_id != 0
                && stashed.interface_id() != 0
                && stashed.interface_id() != want_iface_id
            {
                bail!(
                    "stashed cap is interface {:#x} but the param wants {:#x}",
                    stashed.interface_id(),
                    want_iface_id
                );
            }
            return Ok(stashed);
        }
        let (tgt_grain, tgt_iface) = parse_cap_ref(refstr)?;
        // The field declares which interface it wants; reject a mismatch
        // up front so a wave cap can't be dropped into an llm slot.
        if want_iface_id != 0 {
            let want_name = darude_wire::interface_name_for_id(want_iface_id);
            if want_name.as_deref() != Some(tgt_iface.as_str()) {
                bail!(
                    "cap param wants interface {:?} but reference names `{tgt_iface}`",
                    want_name.as_deref().unwrap_or("<unknown>")
                );
            }
        }
        // Authorization: the user must have access to the target grain.
        let access =
            crate::owners::check_app_access_full(&res_broker, &res_db, user_id, &tgt_grain)
                .ok()
                .flatten();
        let Some(access) = access else {
            bail!("no access to cap target grain `{tgt_grain}`");
        };
        // Bind a caretaker over the target's provided interface, anchored
        // to the user's access grant (None for owners → a synthetic
        // never-severed id used for attribution).
        let cap_row = CapabilityRow {
            id: access.cap_id.clone().unwrap_or_else(|| format!("console-cap:{tgt_grain}")),
            subject_id: grain_id.to_string(),
            object_id: tgt_grain.clone(),
            rights_json: "[]".into(),
            parent_id: access.cap_id.clone(),
            logical: None,
            display_tag: Some("console-cap".into()),
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
            created_at: 0,
            expires_at: None,
            restore_key: None,
            revoked_at: None,
        };
        let tgt_rights: Vec<String> = serde_json::from_str(&access.rights_json).unwrap_or_default();
        let lp = LazyProvider::direct(
            tgt_grain.clone(),
            tgt_iface.clone(),
            res_starter.clone(),
            res_sessions.clone(),
            res_principal.clone(),
            tgt_rights,
        );
        let hook = mint_caretaker(&res_broker, &cap_row, &tgt_iface, grain_id, "console-cap", lp)
            .ok_or_else(|| anyhow!("mint_caretaker returned None for `{tgt_iface}`"))?;
        let id = want_iface_id
            .max(darude_wire::schema_for_interface(&tgt_iface).map(|(tid, _)| tid).unwrap_or(0));
        Ok(darude_runtime::introspect::CapRef::new(hook, id))
    };
    let mut resolver_opt: Option<darude_runtime::json_value::CapResolver> = Some(&mut resolver);
    call_shape::check_arg_names(method, &cache, params_json).map_err(|e| anyhow!(e))?;
    let args = call_shape::wrap_args(
        param_schema,
        darude_runtime::json_value::json_to_value_with(
            params_json,
            call_shape::visible_params(param_schema),
            &mut resolver_opt,
        )?,
    );

    let result = call_shape::unwrap_result(
        result_schema,
        dynamic_call(&*target_hook, iface_id, method, param_schema, result_schema, &args).await?,
    );
    // Stash any returned caps and surface them as re-usable refs — carry
    // this call's schema so a follow-up call can target them (a returned
    // cap's interface, e.g. workspace.v1 `Process`, is defined in the
    // same file).
    let (result_json, stashed) = lower_result_with_caps(&result, schema_bytes);
    Ok(json!({ "result": result_json, "caps": stashed }))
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
    call_shape::check_arg_names(method, &cache, params_json).map_err(|e| anyhow!(e))?;
    let args = call_shape::wrap_args(
        param_schema,
        json_to_value(params_json, call_shape::visible_params(param_schema))?,
    );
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
    let token = broker.mint_sturdy_ref(grain_id, interface, None, grain_id, parent_cap_id)?;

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

/// Parse a console cap reference "grain://<instance_id>/<interface>"
/// into its parts. The form emits these for cap-typed params.
fn parse_cap_ref(refstr: &str) -> Result<(String, String)> {
    let rest = refstr
        .strip_prefix("grain://")
        .ok_or_else(|| anyhow!("cap reference must be grain://<id>/<interface>, got `{refstr}`"))?;
    let (grain, iface) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("cap reference missing interface: `{refstr}`"))?;
    if grain.is_empty() || iface.is_empty() {
        bail!("cap reference has empty grain or interface: `{refstr}`");
    }
    Ok((grain.to_string(), iface.to_string()))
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
        // The param schema is the flat shared call shape: fetch(req :
        // FetchRequest)'s form is FetchRequest's fields, and the signature
        // says so.
        assert_eq!(fetch["params"]["type"], "object");
        assert!(fetch["params"]["properties"].get("req").is_none());
        assert!(fetch["params"]["properties"].get("url").is_some(), "{}", fetch["params"]);
        assert!(
            fetch["signature"].as_str().is_some_and(|s| s.starts_with("fetch(url: str")),
            "{}",
            fetch["signature"]
        );
        // Docs from the schema bytes reach the payload: fetch's method
        // doc, and llm.chat.v1's interface doc + agent()'s method doc.
        assert!(
            fetch["doc"].as_str().is_some_and(|d| !d.is_empty()),
            "fetch doc: {:?}",
            fetch["doc"]
        );
        let out = list_methods(&["llm.chat.v1".into()]).unwrap();
        let iface = &out["interfaces"].as_array().unwrap()[0];
        assert!(iface["doc"].as_str().is_some_and(|d| !d.is_empty()), "iface doc");
        let agent = iface["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "agent")
            .expect("agent");
        assert!(
            agent["doc"].as_str().is_some_and(|d| d.contains("Agentic")),
            "agent doc: {:?}",
            agent["doc"]
        );
    }

    #[test]
    fn validate_method_accepts_real_rejects_bogus() {
        assert!(validate_method("web.fetch.v1", "fetch").is_ok());
        assert!(validate_method("web.fetch.v1", "nope").is_err());
        assert!(validate_method("nope.v1", "fetch").is_err());
    }

    #[test]
    fn list_methods_annotates_typed_cap_param_with_interface() {
        // wave.v1.listen(listener :ChangeListener) is a real method with
        // a typed-cap param; the lowering should mark it x-cap-ref and
        // name the wanted interface so the form can offer matching grains.
        //
        // cap_echo.v1 is a platform-internal interface (still compiled into
        // darude_wire) whose `echo(llm :Llm.LlmChatV1, …)` method takes a typed
        // cap param — the exact shape this test exercises. App interfaces moved
        // out of darude_wire, so we use this in-crate one. Register it (and
        // llm.chat.v1) into the runtime registry the way a handshake would.
        let (id, bytes) =
            darude_wire::compiled_schema_for_interface("cap_echo.v1").expect("compiled");
        darude_wire::register_schema("cap_echo.v1", id, bytes.to_vec());
        let (llm_id, llm_bytes) =
            darude_wire::compiled_schema_for_interface("llm.chat.v1").unwrap();
        darude_wire::register_schema("llm.chat.v1", llm_id, llm_bytes.to_vec());
        let out = list_methods(&["cap_echo.v1".into()]).unwrap();
        let methods = out["interfaces"][0]["methods"].as_array().unwrap();
        let echo = methods.iter().find(|m| m["name"] == "echo").expect("echo method");
        let llm = &echo["params"]["properties"]["llm"];
        assert_eq!(llm["x-cap-ref"], true);
        assert_eq!(llm["x-cap-interface"], "llm.chat.v1");
    }

    #[test]
    fn blob_shaped_results_lower_to_dollar_blob() {
        // A Blob-shaped struct (schemas/blob.capnp) wraps as {"$blob": …}
        // with base64 data, so the console can preview/download it.
        let v = Value::struct_of([
            ("mimeType".to_string(), Value::Text("image/png".into())),
            ("fileName".to_string(), Value::Text("a.png".into())),
            ("data".to_string(), Value::Data(vec![1, 2, 3])),
        ]);
        let (json, caps) = lower_result_with_caps(&v, &[]);
        assert!(caps.is_empty());
        assert_eq!(json["$blob"]["mimeType"], "image/png");
        assert_eq!(json["$blob"]["fileName"], "a.png");
        assert_eq!(json["$blob"]["data"], "AQID"); // base64 of [1,2,3]

        // An unset Blob field lowers to null, not an empty base64 wall.
        let unset = Value::struct_of([
            ("mimeType".to_string(), Value::Text(String::new())),
            ("fileName".to_string(), Value::Text(String::new())),
            ("data".to_string(), Value::Data(Vec::new())),
        ]);
        let (json, _) = lower_result_with_caps(&unset, &[]);
        assert!(json.is_null());

        // Non-Blob structs keep their plain object shape.
        let other = Value::struct_of([
            ("data".to_string(), Value::Data(vec![1])),
            ("x".to_string(), Value::UInt(1)),
        ]);
        let (json, _) = lower_result_with_caps(&other, &[]);
        assert!(json.is_object());
    }

    #[test]
    fn parse_cap_ref_parses_and_rejects() {
        assert_eq!(
            parse_cap_ref("grain://abc-123/wave.v1").unwrap(),
            ("abc-123".to_string(), "wave.v1".to_string())
        );
        assert!(parse_cap_ref("abc-123/wave.v1").is_err()); // no scheme
        assert!(parse_cap_ref("grain://abc-123").is_err()); // no interface
        assert!(parse_cap_ref("grain:///wave.v1").is_err()); // empty grain
    }
}
