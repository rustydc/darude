// homeassistant.v1 administration: integrations (config entries),
// their options flows, and the entity/device registries. The calls are
// thin — HA does the work — so what lives here is the shaping: which
// registry fields an agent may change, the revert record each change
// returns, and the flow-result reduction the schema exposes.

use reqwest::Method;
use serde_json::{json, Map, Value};

use crate::ha::HaClient;
use crate::ws::WsClient;

/// Registry fields updateEntity accepts. Anything else is refused rather
/// than passed through: the set is what the schema documents.
const ENTITY_FIELDS: &[&str] =
    &["name", "icon", "area_id", "disabled_by", "hidden_by", "new_entity_id", "labels", "aliases"];

/// Registry fields updateDevice accepts.
const DEVICE_FIELDS: &[&str] = &["name_by_user", "area_id", "disabled_by", "labels"];

fn bad(msg: String) -> capnp::Error {
    capnp::Error::failed(format!("homeassistant.v1: {msg}"))
}

#[derive(Debug, PartialEq)]
pub struct Integration {
    pub entry_id: String,
    pub domain: String,
    pub title: String,
    pub state: String,
    pub reason: String,
    pub disabled_by: String,
    pub supports_options: bool,
    pub source: String,
}

pub async fn list_integrations(
    ws: &WsClient,
    domain: &str,
) -> Result<Vec<Integration>, capnp::Error> {
    let mut req = json!({"type": "config_entries/get"});
    if !domain.trim().is_empty() {
        req["domain"] = json!(domain.trim());
    }
    Ok(parse_integrations(&ws.command("config entries", req).await?))
}

fn parse_integrations(raw: &Value) -> Vec<Integration> {
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut out: Vec<Integration> = raw
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|e| Integration {
            entry_id: text(&e["entry_id"]),
            domain: text(&e["domain"]),
            title: text(&e["title"]),
            state: text(&e["state"]),
            reason: text(&e["reason"]),
            disabled_by: text(&e["disabled_by"]),
            supports_options: e["supports_options"].as_bool().unwrap_or(false),
            source: text(&e["source"]),
        })
        .collect();
    out.sort_by(|a, b| (&a.domain, &a.title).cmp(&(&b.domain, &b.title)));
    out
}

pub async fn get_entity(ws: &WsClient, entity_id: &str) -> Result<Value, capnp::Error> {
    ws.command(
        &format!("entity registry {entity_id}"),
        json!({"type": "config/entity_registry/get", "entity_id": entity_id}),
    )
    .await
}

async fn get_device(ws: &WsClient, device_id: &str) -> Result<Value, capnp::Error> {
    let all = ws.command("device registry", json!({"type": "config/device_registry/list"})).await?;
    all.as_array()
        .and_then(|a| a.iter().find(|d| d["id"].as_str() == Some(device_id)))
        .cloned()
        .ok_or_else(|| bad(format!("no device {device_id:?}")))
}

/// Parse a changes object and check every key is in `allowed`.
fn parse_changes(changes_json: &str, allowed: &[&str]) -> Result<Map<String, Value>, capnp::Error> {
    let v: Value = serde_json::from_str(changes_json)
        .map_err(|e| bad(format!("changesJson is not JSON: {e}")))?;
    let Value::Object(m) = v else {
        return Err(bad("changesJson must be a JSON object".into()));
    };
    if m.is_empty() {
        return Err(bad("changesJson is empty — nothing to change".into()));
    }
    if let Some(k) = m.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!("can't change {k:?}; allowed: {}", allowed.join(", "))));
    }
    Ok(m)
}

/// The revert record: each changed key's value before the change. A
/// rename (`new_entity_id`) reverts by renaming back from the new id.
fn previous_values(before: &Value, changes: &Map<String, Value>) -> Value {
    let mut prev = Map::new();
    for k in changes.keys() {
        let v = if k == "new_entity_id" { &before["entity_id"] } else { &before[k.as_str()] };
        prev.insert(k.clone(), v.clone());
    }
    Value::Object(prev)
}

/// (the updated entry, the revert record).
pub async fn update_entity(
    ws: &WsClient,
    entity_id: &str,
    changes_json: &str,
) -> Result<(Value, Value), capnp::Error> {
    let changes = parse_changes(changes_json, ENTITY_FIELDS)?;
    let before = get_entity(ws, entity_id).await?;
    let previous = previous_values(&before, &changes);
    let mut req = changes.clone();
    req.insert("type".into(), json!("config/entity_registry/update"));
    req.insert("entity_id".into(), json!(entity_id));
    let res =
        ws.command(&format!("entity registry update {entity_id}"), Value::Object(req)).await?;
    // HA answers {entity_entry, require_restart?, reload_delay?}.
    let entry = res.get("entity_entry").cloned().unwrap_or(res);
    Ok((entry, previous))
}

/// (the updated device, the revert record).
pub async fn update_device(
    ws: &WsClient,
    device_id: &str,
    changes_json: &str,
) -> Result<(Value, Value), capnp::Error> {
    let changes = parse_changes(changes_json, DEVICE_FIELDS)?;
    let before = get_device(ws, device_id).await?;
    let previous = previous_values(&before, &changes);
    let mut req = changes;
    req.insert("type".into(), json!("config/device_registry/update"));
    req.insert("device_id".into(), json!(device_id));
    let res =
        ws.command(&format!("device registry update {device_id}"), Value::Object(req)).await?;
    Ok((res, previous))
}

/// Most entities one removeEntities call takes.
pub const MAX_REMOVE: usize = 1000;

/// The registry's disabled state per entity id (None = not in the
/// registry), fetched once per batch.
async fn disabled_by_id(
    ws: &WsClient,
) -> Result<std::collections::HashMap<String, bool>, capnp::Error> {
    let all = ws.command("entity registry", json!({"type": "config/entity_registry/list"})).await?;
    Ok(all
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| Some((e["entity_id"].as_str()?.to_string(), !e["disabled_by"].is_null())))
        .collect())
}

/// Why `id` must not be removed under this policy, if anything.
fn remove_refusal(disabled: Option<bool>, include_enabled: bool) -> Option<&'static str> {
    match disabled {
        None => Some("not in the entity registry"),
        Some(false) if !include_enabled => {
            Some("entity is enabled — disable it first, or pass includeEnabled")
        }
        _ => None,
    }
}

/// (removed, [(id, reason)]).
pub async fn remove_entities(
    ws: &WsClient,
    ids: &[String],
    include_enabled: bool,
) -> Result<(Vec<String>, Vec<(String, String)>), capnp::Error> {
    if ids.len() > MAX_REMOVE {
        return Err(bad(format!(
            "{} entities in one call — at most {MAX_REMOVE}; split the list",
            ids.len()
        )));
    }
    let known = disabled_by_id(ws).await?;
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for id in ids {
        if let Some(why) = remove_refusal(known.get(id).copied(), include_enabled) {
            failed.push((id.clone(), why.to_string()));
            continue;
        }
        match ws
            .command(
                &format!("entity registry remove {id}"),
                json!({"type": "config/entity_registry/remove", "entity_id": id}),
            )
            .await
        {
            Ok(_) => removed.push(id.clone()),
            Err(e) => failed.push((id.clone(), e.to_string())),
        }
    }
    Ok((removed, failed))
}

/// Why `device` must not be detached from `config_entry`, if anything.
fn device_refusal(
    device: Option<&crate::registry::Device>,
    config_entry: &str,
    include_with_entities: bool,
) -> Option<String> {
    let Some(d) = device else { return Some("not in the device registry".into()) };
    if !d.config_entries.iter().any(|c| c == config_entry) {
        return Some(format!("not owned by integration {config_entry}"));
    }
    if d.entity_count > 0 && !include_with_entities {
        return Some(format!(
            "has {} entities — remove them first, or pass includeWithEntities",
            d.entity_count
        ));
    }
    None
}

/// (removed, [(id, reason)]).
pub async fn remove_devices(
    ws: &WsClient,
    ids: &[String],
    config_entry: &str,
    include_with_entities: bool,
) -> Result<(Vec<String>, Vec<(String, String)>), capnp::Error> {
    if config_entry.trim().is_empty() {
        return Err(bad("configEntryId is required (see listIntegrations)".into()));
    }
    if ids.len() > MAX_REMOVE {
        return Err(bad(format!(
            "{} devices in one call — at most {MAX_REMOVE}; split the list",
            ids.len()
        )));
    }
    let devices = crate::registry::fetch_devices(ws, "", false).await?;
    let by_id: std::collections::HashMap<&str, &crate::registry::Device> =
        devices.iter().map(|d| (d.id.as_str(), d)).collect();
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for id in ids {
        if let Some(why) =
            device_refusal(by_id.get(id.as_str()).copied(), config_entry, include_with_entities)
        {
            failed.push((id.clone(), why));
            continue;
        }
        match ws
            .command(
                &format!("device registry remove {id}"),
                json!({
                    "type": "config/device_registry/remove_config_entry",
                    "device_id": id,
                    "config_entry_id": config_entry,
                }),
            )
            .await
        {
            Ok(_) => removed.push(id.clone()),
            Err(e) => failed.push((id.clone(), e.to_string())),
        }
    }
    Ok((removed, failed))
}

pub async fn set_integration_disabled(
    ws: &WsClient,
    entry_id: &str,
    disabled: bool,
) -> Result<bool, capnp::Error> {
    let res = ws
        .command(
            &format!("disable integration {entry_id}"),
            json!({
                "type": "config_entries/disable",
                "entry_id": entry_id,
                "disabled_by": if disabled { json!("user") } else { Value::Null },
            }),
        )
        .await?;
    Ok(res["require_restart"].as_bool().unwrap_or(false))
}

pub async fn reload_integration(http: &HaClient, entry_id: &str) -> Result<bool, capnp::Error> {
    let path = format!("/api/config/config_entries/entry/{}/reload", seg(entry_id)?);
    let res = http.request_json(Method::POST, &path, None).await?;
    Ok(res["require_restart"].as_bool().unwrap_or(false))
}

#[derive(Debug, PartialEq)]
pub struct FlowStep {
    pub flow_id: String,
    pub kind: String,
    pub step_id: String,
    pub schema_json: String,
    pub errors_json: String,
    pub menu_options: Vec<String>,
    pub reason: String,
    pub raw_json: String,
}

pub async fn start_options_flow(http: &HaClient, entry_id: &str) -> Result<FlowStep, capnp::Error> {
    let body = json!({"handler": entry_id, "show_advanced_options": true});
    let res = http
        .request_json(Method::POST, "/api/config/config_entries/options/flow", Some(&body))
        .await?;
    Ok(flow_step(&res))
}

pub async fn submit_options_step(
    http: &HaClient,
    flow_id: &str,
    input_json: &str,
) -> Result<FlowStep, capnp::Error> {
    let input: Value =
        serde_json::from_str(if input_json.trim().is_empty() { "{}" } else { input_json })
            .map_err(|e| bad(format!("inputJson is not JSON: {e}")))?;
    if !input.is_object() {
        return Err(bad("inputJson must be a JSON object".into()));
    }
    let path = format!("/api/config/config_entries/options/flow/{}", seg(flow_id)?);
    Ok(flow_step(&http.request_json(Method::POST, &path, Some(&input)).await?))
}

pub async fn abort_flow(http: &HaClient, flow_id: &str) -> Result<(), capnp::Error> {
    let path = format!("/api/config/config_entries/options/flow/{}", seg(flow_id)?);
    http.request_json(Method::DELETE, &path, None).await.map(|_| ())
}

/// An id going into a URL path: HA's are hex/ULID; refuse anything that
/// could step outside the segment.
fn seg(id: &str) -> Result<&str, capnp::Error> {
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        Ok(id)
    } else {
        Err(bad(format!("bad id {id:?}")))
    }
}

/// Reduce HA's FlowResult to the schema's FlowStep.
fn flow_step(res: &Value) -> FlowStep {
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let kind = match res["type"].as_str().unwrap_or("") {
        "create_entry" => "createEntry".to_string(),
        other => other.to_string(),
    };
    let menu_options = match &res["menu_options"] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
        Value::Object(m) => m.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let reason = if kind == "abort" { text(&res["reason"]) } else { text(&res["title"]) };
    FlowStep {
        flow_id: text(&res["flow_id"]),
        kind,
        step_id: text(&res["step_id"]),
        schema_json: res
            .get("data_schema")
            .filter(|v| !v.is_null())
            .unwrap_or(&json!([]))
            .to_string(),
        errors_json: res.get("errors").filter(|v| !v.is_null()).unwrap_or(&json!({})).to_string(),
        menu_options,
        reason,
        raw_json: res.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrations_parse_and_sort() {
        let raw = json!([
            {"entry_id": "b2", "domain": "unifi", "title": "UCG Max", "state": "setup_retry",
             "reason": "timeout", "disabled_by": null, "supports_options": true, "source": "user"},
            {"entry_id": "a1", "domain": "met", "title": "Home", "state": "loaded",
             "disabled_by": "user", "supports_options": false, "source": "onboarding"}
        ]);
        let got = parse_integrations(&raw);
        assert_eq!(got[0].domain, "met", "sorted by domain");
        assert_eq!(got[0].disabled_by, "user");
        let unifi = &got[1];
        assert_eq!(
            (unifi.entry_id.as_str(), unifi.state.as_str(), unifi.reason.as_str()),
            ("b2", "setup_retry", "timeout")
        );
        assert!(unifi.supports_options && unifi.disabled_by.is_empty());
    }

    #[test]
    fn changes_are_whitelisted_and_revert_records_the_old_values() {
        assert!(parse_changes(r#"{"platform": "x"}"#, ENTITY_FIELDS).is_err());
        assert!(parse_changes("[]", ENTITY_FIELDS).is_err());
        assert!(parse_changes("{}", ENTITY_FIELDS).is_err());
        assert!(
            parse_changes(r#"{"name_by_user": "x"}"#, ENTITY_FIELDS).is_err(),
            "device-only key"
        );

        let changes = parse_changes(
            r#"{"disabled_by": "user", "new_entity_id": "sensor.b", "name": "B"}"#,
            ENTITY_FIELDS,
        )
        .unwrap();
        let before =
            json!({"entity_id": "sensor.a", "disabled_by": null, "name": null, "area_id": "den"});
        let prev = previous_values(&before, &changes);
        assert_eq!(prev, json!({"disabled_by": null, "new_entity_id": "sensor.a", "name": null}));
    }

    #[test]
    fn flow_results_reduce_to_steps() {
        let form = json!({
            "type": "form", "flow_id": "f1", "handler": "b2", "step_id": "device_tracker",
            "data_schema": [{"name": "track_clients", "type": "boolean", "default": true}],
            "errors": null, "last_step": false
        });
        let s = flow_step(&form);
        assert_eq!(
            (s.kind.as_str(), s.flow_id.as_str(), s.step_id.as_str()),
            ("form", "f1", "device_tracker")
        );
        assert!(s.schema_json.contains("track_clients"));
        assert_eq!(s.errors_json, "{}");

        let menu = json!({"type": "menu", "flow_id": "f1", "step_id": "init",
                          "menu_options": ["device_tracker", "client_control"]});
        assert_eq!(flow_step(&menu).menu_options, ["device_tracker", "client_control"]);

        let done = json!({"type": "create_entry", "flow_id": "f1", "title": "", "version": 1});
        assert_eq!(flow_step(&done).kind, "createEntry");
        let aborted = json!({"type": "abort", "flow_id": "f1", "reason": "already_in_progress"});
        assert_eq!(flow_step(&aborted).reason, "already_in_progress");
    }

    #[test]
    fn removal_refuses_unknown_and_enabled_entities_by_default() {
        assert_eq!(remove_refusal(None, true), Some("not in the entity registry"));
        assert!(remove_refusal(Some(false), false).unwrap().contains("enabled"));
        assert_eq!(remove_refusal(Some(false), true), None);
        assert_eq!(remove_refusal(Some(true), false), None);
    }

    #[test]
    fn device_removal_refuses_unknown_foreign_and_populated_devices() {
        let dev = |entries: &[&str], n: u32| crate::registry::Device {
            id: "d1".into(),
            config_entries: entries.iter().map(|s| s.to_string()).collect(),
            entity_count: n,
            ..Default::default()
        };
        assert!(device_refusal(None, "unifi1", false).unwrap().contains("not in the device"));
        assert!(device_refusal(Some(&dev(&["hue1"], 0)), "unifi1", false)
            .unwrap()
            .contains("not owned"));
        assert!(device_refusal(Some(&dev(&["unifi1"], 3)), "unifi1", false)
            .unwrap()
            .contains("has 3 entities"));
        assert_eq!(device_refusal(Some(&dev(&["unifi1"], 3)), "unifi1", true), None);
        assert_eq!(device_refusal(Some(&dev(&["unifi1", "hue1"], 0)), "unifi1", false), None);
    }

    #[test]
    fn path_ids_cannot_escape_their_segment() {
        assert!(seg("01JABCDEF0123456789").is_ok());
        assert!(seg("../states").is_err());
        assert!(seg("a/b").is_err());
        assert!(seg("").is_err());
    }
}
