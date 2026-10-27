// The HA registries (WebSocket `config/*_registry/list` commands) and
// the joins the capnp surface publishes.
//
// The registries are HA's structural model of the house — what
// exists, not what it currently reads: entities belong to devices,
// devices (and entities, by per-entity override) belong to areas,
// areas to floors, labels tag anything. REST has none of this;
// /api/states shows only live entities and hides the metadata
// (disabled/hidden flags, categories, device links) that makes an
// honest "all lights in the kitchen" possible.
//
// Everything here is a thin fetch + a pure parse/join (tested below);
// the capnp marshaling stays in main.rs.

use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{json, Value};

use crate::ws::WsClient;

#[derive(Clone, Default)]
pub struct Area {
    pub id: String,
    pub name: String,
    pub floor_id: String,
    pub entity_ids: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Floor {
    pub id: String,
    pub name: String,
    pub level: i32,
}

#[derive(Clone, Default)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub area_id: String,
    /// Config entry ids of the integrations that own it.
    pub config_entries: Vec<String>,
    /// "domain:value" per identifier pair.
    pub identifiers: Vec<String>,
    /// Registry entities attached (disabled included); filled by
    /// fetch_devices.
    pub entity_count: u32,
}

#[derive(Clone, Default)]
pub struct EntityEntry {
    pub entity_id: String,
    pub name: String,
    pub device_id: String,
    /// Resolved: the entity's own override, else its device's area.
    pub area_id: String,
    pub disabled: bool,
    pub hidden: bool,
    pub category: String,
    pub labels: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Label {
    pub id: String,
    pub name: String,
}

/// The filter behind listEntities. `area` matches id or display name
/// (resolved against the area registry by the caller).
#[derive(Default)]
pub struct EntityQuery {
    pub domain: String,
    pub area: String,
    pub include_disabled: bool,
}

fn s(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn parse_floors(raw: &Value) -> Vec<Floor> {
    raw.as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| Floor {
                    id: s(r, "floor_id"),
                    name: s(r, "name"),
                    level: r.get("level").and_then(Value::as_i64).unwrap_or(0) as i32,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_labels(raw: &Value) -> Vec<Label> {
    raw.as_array()
        .map(|rows| {
            rows.iter().map(|r| Label { id: s(r, "label_id"), name: s(r, "name") }).collect()
        })
        .unwrap_or_default()
}

pub fn parse_devices(raw: &Value) -> Vec<Device> {
    raw.as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| Device {
                    id: s(r, "id"),
                    // name_by_user is the user's rename; fall back to
                    // the integration-supplied name.
                    name: match s(r, "name_by_user") {
                        n if !n.is_empty() => n,
                        _ => s(r, "name"),
                    },
                    manufacturer: s(r, "manufacturer"),
                    model: s(r, "model"),
                    area_id: s(r, "area_id"),
                    config_entries: r["config_entries"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                        .unwrap_or_default(),
                    identifiers: r["identifiers"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| {
                                    let p = p.as_array()?;
                                    Some(format!(
                                        "{}:{}",
                                        p.first()?.as_str()?,
                                        p.get(1)?.as_str()?
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    entity_count: 0,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parse the entity registry, resolving each row's area through the
/// device registry (an entity's own area_id overrides its device's).
pub fn parse_entities(raw: &Value, devices: &[Device]) -> Vec<EntityEntry> {
    let device_area: HashMap<&str, &str> =
        devices.iter().map(|d| (d.id.as_str(), d.area_id.as_str())).collect();
    raw.as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    let device_id = s(r, "device_id");
                    let own_area = s(r, "area_id");
                    let area_id = if !own_area.is_empty() {
                        own_area
                    } else {
                        device_area.get(device_id.as_str()).unwrap_or(&"").to_string()
                    };
                    EntityEntry {
                        entity_id: s(r, "entity_id"),
                        name: match s(r, "name") {
                            n if !n.is_empty() => n,
                            _ => s(r, "original_name"),
                        },
                        device_id,
                        area_id,
                        disabled: r.get("disabled_by").map(|v| !v.is_null()).unwrap_or(false),
                        hidden: r.get("hidden_by").map(|v| !v.is_null()).unwrap_or(false),
                        category: s(r, "entity_category"),
                        labels: r
                            .get("labels")
                            .and_then(Value::as_array)
                            .map(|l| l.iter().filter_map(Value::as_str).map(String::from).collect())
                            .unwrap_or_default(),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The area list with its entity join: each area carries the resolved,
/// non-disabled entities in it. (Disabled entities have no live state,
/// so listing them under a room only misleads; listEntities exposes
/// them explicitly when asked.)
pub fn join_areas(areas_raw: &Value, entities: &[EntityEntry]) -> Vec<Area> {
    let mut areas: Vec<Area> = areas_raw
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| Area {
                    id: s(r, "area_id"),
                    name: s(r, "name"),
                    floor_id: s(r, "floor_id"),
                    entity_ids: Vec::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let by_id: HashMap<String, usize> =
        areas.iter().enumerate().map(|(i, a)| (a.id.clone(), i)).collect();
    for e in entities {
        if e.disabled || e.area_id.is_empty() {
            continue;
        }
        if let Some(&i) = by_id.get(&e.area_id) {
            areas[i].entity_ids.push(e.entity_id.clone());
        }
    }
    for a in &mut areas {
        a.entity_ids.sort();
    }
    areas
}

/// Apply an EntityQuery. `area` matches the resolved area id, or an
/// area's display name (case-insensitive) via `areas`.
pub fn filter_entities(
    mut entities: Vec<EntityEntry>,
    q: &EntityQuery,
    areas: &[Area],
) -> Result<Vec<EntityEntry>, String> {
    if !q.include_disabled {
        entities.retain(|e| !e.disabled);
    }
    if !q.domain.is_empty() {
        entities.retain(|e| e.entity_id.split('.').next() == Some(q.domain.as_str()));
    }
    if !q.area.is_empty() {
        let hit = areas
            .iter()
            .find(|a| a.id == q.area || a.name.eq_ignore_ascii_case(&q.area))
            .ok_or_else(|| format!("no area {:?}", q.area))?;
        entities.retain(|e| e.area_id == hit.id);
    }
    entities.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
    Ok(entities)
}

// --- Fetch wrappers (one WS command each) ---

pub async fn fetch_floors(ws: &Rc<WsClient>) -> Result<Vec<Floor>, capnp::Error> {
    let raw = ws.command("floor registry", json!({"type": "config/floor_registry/list"})).await?;
    let mut floors = parse_floors(&raw);
    floors.sort_by_key(|f| f.level);
    Ok(floors)
}

pub async fn fetch_labels(ws: &Rc<WsClient>) -> Result<Vec<Label>, capnp::Error> {
    let raw = ws.command("label registry", json!({"type": "config/label_registry/list"})).await?;
    let mut labels = parse_labels(&raw);
    labels.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(labels)
}

/// Every device (with its entity count), optionally only those one
/// integration owns and/or only those with no entities.
pub async fn fetch_devices(
    ws: &WsClient,
    config_entry: &str,
    only_empty: bool,
) -> Result<Vec<Device>, capnp::Error> {
    let raw = ws.command("device registry", json!({"type": "config/device_registry/list"})).await?;
    let ents =
        ws.command("entity registry", json!({"type": "config/entity_registry/list"})).await?;
    let mut devices = with_entity_counts(parse_devices(&raw), &ents);
    devices.retain(|d| {
        (config_entry.is_empty() || d.config_entries.iter().any(|c| c == config_entry))
            && (!only_empty || d.entity_count == 0)
    });
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(devices)
}

/// Fill each device's entity_count from the entity registry rows.
pub fn with_entity_counts(mut devices: Vec<Device>, entities: &Value) -> Vec<Device> {
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for e in entities.as_array().map(|a| a.as_slice()).unwrap_or_default() {
        if let Some(d) = e["device_id"].as_str() {
            *counts.entry(d).or_default() += 1;
        }
    }
    for d in &mut devices {
        d.entity_count = counts.get(d.id.as_str()).copied().unwrap_or(0);
    }
    devices
}

pub async fn fetch_entities(ws: &Rc<WsClient>) -> Result<Vec<EntityEntry>, capnp::Error> {
    let devices_raw =
        ws.command("device registry", json!({"type": "config/device_registry/list"})).await?;
    let raw = ws.command("entity registry", json!({"type": "config/entity_registry/list"})).await?;
    Ok(parse_entities(&raw, &parse_devices(&devices_raw)))
}

pub async fn fetch_areas(ws: &Rc<WsClient>) -> Result<Vec<Area>, capnp::Error> {
    let areas_raw =
        ws.command("area registry", json!({"type": "config/area_registry/list"})).await?;
    let entities = fetch_entities(ws).await?;
    let mut areas = join_areas(&areas_raw, &entities);
    areas.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(areas)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Value, Value, Value) {
        let areas = json!([
            {"area_id": "kitchen", "name": "Kitchen", "floor_id": "ground"},
            {"area_id": "attic", "name": "Attic", "floor_id": null},
        ]);
        let devices = json!([
            {"id": "dev1", "name": "Hue Bridge Light", "name_by_user": "Counter Light",
             "manufacturer": "Signify", "model": "LCT001", "area_id": "kitchen"},
            {"id": "dev2", "name": "Motion Sensor", "name_by_user": null,
             "manufacturer": "Aqara", "model": "P1", "area_id": null},
        ]);
        let entities = json!([
            // Inherits the device's area.
            {"entity_id": "light.counter", "name": null, "original_name": "Counter",
             "device_id": "dev1", "area_id": null, "disabled_by": null,
             "hidden_by": null, "entity_category": null, "labels": ["holiday"]},
            // Own-area override beats the device's (none here).
            {"entity_id": "binary_sensor.motion", "name": "Attic Motion",
             "original_name": "Motion", "device_id": "dev2", "area_id": "attic",
             "disabled_by": null, "hidden_by": "user", "entity_category": null,
             "labels": []},
            // Disabled diagnostic row.
            {"entity_id": "sensor.counter_signal", "name": null,
             "original_name": "Signal", "device_id": "dev1", "area_id": null,
             "disabled_by": "integration", "hidden_by": null,
             "entity_category": "diagnostic", "labels": []},
        ]);
        (areas, devices, entities)
    }

    #[test]
    fn entities_resolve_area_through_device_and_flags() {
        let (_, devices, entities) = fixture();
        let devs = parse_devices(&devices);
        let rows = parse_entities(&entities, &devs);
        assert_eq!(rows.len(), 3);
        let light = &rows[0];
        assert_eq!(light.entity_id, "light.counter");
        assert_eq!(light.name, "Counter"); // original_name fallback
        assert_eq!(light.area_id, "kitchen"); // via device
        assert!(!light.disabled && !light.hidden);
        assert_eq!(light.labels, ["holiday"]);
        let motion = &rows[1];
        assert_eq!(motion.area_id, "attic"); // own override
        assert_eq!(motion.name, "Attic Motion"); // user name wins
        assert!(motion.hidden);
        let diag = &rows[2];
        assert!(diag.disabled);
        assert_eq!(diag.category, "diagnostic");
        assert_eq!(diag.area_id, "kitchen"); // resolved even when disabled
    }

    #[test]
    fn device_name_prefers_user_rename() {
        let (_, devices, _) = fixture();
        let devs = parse_devices(&devices);
        assert_eq!(devs[0].name, "Counter Light");
        assert_eq!(devs[1].name, "Motion Sensor");
    }

    #[test]
    fn area_join_excludes_disabled_and_keeps_floor() {
        let (areas, devices, entities) = fixture();
        let rows = parse_entities(&entities, &parse_devices(&devices));
        let joined = join_areas(&areas, &rows);
        let kitchen = joined.iter().find(|a| a.id == "kitchen").unwrap();
        // The disabled signal sensor is left out; the light is in.
        assert_eq!(kitchen.entity_ids, ["light.counter"]);
        assert_eq!(kitchen.floor_id, "ground");
        let attic = joined.iter().find(|a| a.id == "attic").unwrap();
        assert_eq!(attic.entity_ids, ["binary_sensor.motion"]);
        assert_eq!(attic.floor_id, "");
    }

    #[test]
    fn entity_query_filters_domain_area_and_disabled() {
        let (areas, devices, entities) = fixture();
        let rows = parse_entities(&entities, &parse_devices(&devices));
        let joined = join_areas(&areas, &rows);

        // Default: disabled rows are dropped.
        let all = filter_entities(rows.clone(), &EntityQuery::default(), &joined).unwrap();
        assert_eq!(all.len(), 2);

        // includeDisabled brings the diagnostic row back.
        let q = EntityQuery { include_disabled: true, ..Default::default() };
        assert_eq!(filter_entities(rows.clone(), &q, &joined).unwrap().len(), 3);

        // Domain filter.
        let q = EntityQuery { domain: "light".into(), ..Default::default() };
        let lights = filter_entities(rows.clone(), &q, &joined).unwrap();
        assert_eq!(lights.len(), 1);
        assert_eq!(lights[0].entity_id, "light.counter");

        // Area by display name, case-insensitive.
        let q = EntityQuery { area: "kitchen".into(), ..Default::default() };
        assert_eq!(filter_entities(rows.clone(), &q, &joined).unwrap().len(), 1);
        let q = EntityQuery { area: "ATTIC".into(), ..Default::default() };
        assert_eq!(filter_entities(rows.clone(), &q, &joined).unwrap().len(), 1);

        // Unknown area is an error, not an empty list.
        let q = EntityQuery { area: "garage".into(), ..Default::default() };
        assert!(filter_entities(rows, &q, &joined).is_err());
    }

    #[test]
    fn parsers_tolerate_garbage() {
        assert!(parse_floors(&json!("nope")).is_empty());
        assert!(parse_devices(&json!(null)).is_empty());
        // Ownership, identifiers and entity counts.
        let devs = with_entity_counts(
            parse_devices(&json!([{
                "id": "d1", "name": "phone", "config_entries": ["unifi1", "mobile1"],
                "identifiers": [["unifi", "aa:bb"], ["mobile_app", "x"]]
            }, {"id": "d2", "name": "tv"}])),
            &json!([{"entity_id": "sensor.a", "device_id": "d1"},
                    {"entity_id": "sensor.b", "device_id": "d1"},
                    {"entity_id": "sun.sun", "device_id": null}]),
        );
        assert_eq!(devs[0].config_entries, ["unifi1", "mobile1"]);
        assert_eq!(devs[0].identifiers, ["unifi:aa:bb", "mobile_app:x"]);
        assert_eq!((devs[0].entity_count, devs[1].entity_count), (2, 0));
        assert!(devs[1].config_entries.is_empty());
        assert!(parse_entities(&json!({}), &[]).is_empty());
        assert!(join_areas(&json!(17), &[]).is_empty());
        assert!(parse_labels(&json!([])).is_empty());
    }

    #[test]
    fn floors_parse_level() {
        let f = parse_floors(&json!([
            {"floor_id": "up", "name": "Upstairs", "level": 1},
            {"floor_id": "down", "name": "Basement", "level": -1},
            {"floor_id": "g", "name": "Ground", "level": null},
        ]));
        assert_eq!(f[0].level, 1);
        assert_eq!(f[1].level, -1);
        assert_eq!(f[2].level, 0);
    }
}
