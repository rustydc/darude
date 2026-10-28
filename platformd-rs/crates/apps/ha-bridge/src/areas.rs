// homeassistant.v1 area and floor administration: create, edit and
// delete the rooms (areas) and storeys (floors) that devices and
// entities hang off. Same shaping as the entity/device registry edits
// in admin.rs: an allowlist of fields, a revert record for every edit,
// and deletes that report what they unassigned — HA quietly clears the
// area from every device and entity in a deleted area (and the floor
// from every area on a deleted floor), and nothing else remembers
// where they were.

use serde_json::{json, Map, Value};

use crate::ws::WsClient;

/// Area fields create/update accept (create takes `name` separately).
const AREA_FIELDS: &[&str] = &[
    "name",
    "floor_id",
    "icon",
    "aliases",
    "labels",
    "picture",
    "temperature_entity_id",
    "humidity_entity_id",
];

/// Floor fields create/update accept.
const FLOOR_FIELDS: &[&str] = &["name", "icon", "level", "aliases"];

fn bad(msg: String) -> capnp::Error {
    capnp::Error::failed(format!("homeassistant.v1: {msg}"))
}

/// Parse a fields object ("" = none) and check every key is allowed.
fn parse_fields(
    json_text: &str,
    allowed: &[&str],
    what: &str,
    allow_empty: bool,
) -> Result<Map<String, Value>, capnp::Error> {
    if json_text.trim().is_empty() {
        return if allow_empty {
            Ok(Map::new())
        } else {
            Err(bad(format!("{what} is empty — nothing to change")))
        };
    }
    let v: Value =
        serde_json::from_str(json_text).map_err(|e| bad(format!("{what} is not JSON: {e}")))?;
    let Value::Object(m) = v else {
        return Err(bad(format!("{what} must be a JSON object")));
    };
    if m.is_empty() && !allow_empty {
        return Err(bad(format!("{what} is empty — nothing to change")));
    }
    if let Some(k) = m.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!("{what}: can't set {k:?}; allowed: {}", allowed.join(", "))));
    }
    Ok(m)
}

fn previous_values(before: &Value, changes: &Map<String, Value>) -> Value {
    Value::Object(changes.keys().map(|k| (k.clone(), before[k.as_str()].clone())).collect())
}

async fn list(ws: &WsClient, kind: &str) -> Result<Vec<Value>, capnp::Error> {
    let raw = ws
        .command(
            &format!("{kind} registry"),
            json!({"type": format!("config/{kind}_registry/list")}),
        )
        .await?;
    Ok(raw.as_array().cloned().unwrap_or_default())
}

fn find(rows: &[Value], key: &str, id: &str) -> Option<Value> {
    rows.iter().find(|r| r[key].as_str() == Some(id)).cloned()
}

/// A `floor_id` that names no floor is refused here: HA would store it
/// and the area would silently sit on no floor.
async fn check_floor(ws: &WsClient, fields: &Map<String, Value>) -> Result<(), capnp::Error> {
    let Some(Value::String(f)) = fields.get("floor_id") else { return Ok(()) };
    let floors = list(ws, "floor").await?;
    if find(&floors, "floor_id", f).is_none() {
        let known: Vec<&str> = floors.iter().filter_map(|r| r["floor_id"].as_str()).collect();
        return Err(bad(format!("no floor {f:?} (floors: {})", known.join(", "))));
    }
    Ok(())
}

pub async fn create_area(ws: &WsClient, name: &str, fields: &str) -> Result<Value, capnp::Error> {
    let name = name.trim();
    if name.is_empty() {
        return Err(bad("an area needs a name".into()));
    }
    let mut req = parse_fields(fields, &AREA_FIELDS[1..], "fieldsJson", true)?;
    check_floor(ws, &req).await?;
    req.insert("type".into(), json!("config/area_registry/create"));
    req.insert("name".into(), json!(name));
    ws.command(&format!("create area {name}"), Value::Object(req)).await
}

/// (the updated area, the revert record).
pub async fn update_area(
    ws: &WsClient,
    area_id: &str,
    changes: &str,
) -> Result<(Value, Value), capnp::Error> {
    let changes = parse_fields(changes, AREA_FIELDS, "changesJson", false)?;
    let before = find(&list(ws, "area").await?, "area_id", area_id)
        .ok_or_else(|| bad(format!("no area {area_id:?}")))?;
    check_floor(ws, &changes).await?;
    let previous = previous_values(&before, &changes);
    let mut req = changes;
    req.insert("type".into(), json!("config/area_registry/update"));
    req.insert("area_id".into(), json!(area_id));
    let after = ws.command(&format!("update area {area_id}"), Value::Object(req)).await?;
    Ok((after, previous))
}

/// What a deleted area held, so it can be rebuilt: the devices assigned
/// to it and the entities that override their device's area with it
/// (entities that merely inherit it come back with their device).
#[derive(Debug, PartialEq)]
pub struct DeletedArea {
    pub area: Value,
    pub device_ids: Vec<String>,
    pub entity_ids: Vec<String>,
}

fn ids_in(rows: &[Value], area_id: &str, id_key: &str) -> Vec<String> {
    let mut ids: Vec<String> = rows
        .iter()
        .filter(|r| r["area_id"].as_str() == Some(area_id))
        .filter_map(|r| r[id_key].as_str().map(str::to_string))
        .collect();
    ids.sort();
    ids
}

pub async fn delete_area(ws: &WsClient, area_id: &str) -> Result<DeletedArea, capnp::Error> {
    let area = find(&list(ws, "area").await?, "area_id", area_id)
        .ok_or_else(|| bad(format!("no area {area_id:?}")))?;
    let device_ids = ids_in(&list(ws, "device").await?, area_id, "id");
    let entity_ids = ids_in(&list(ws, "entity").await?, area_id, "entity_id");
    ws.command(
        &format!("delete area {area_id}"),
        json!({"type": "config/area_registry/delete", "area_id": area_id}),
    )
    .await?;
    Ok(DeletedArea { area, device_ids, entity_ids })
}

pub async fn create_floor(ws: &WsClient, name: &str, fields: &str) -> Result<Value, capnp::Error> {
    let name = name.trim();
    if name.is_empty() {
        return Err(bad("a floor needs a name".into()));
    }
    let mut req = parse_fields(fields, &FLOOR_FIELDS[1..], "fieldsJson", true)?;
    req.insert("type".into(), json!("config/floor_registry/create"));
    req.insert("name".into(), json!(name));
    ws.command(&format!("create floor {name}"), Value::Object(req)).await
}

/// (the updated floor, the revert record).
pub async fn update_floor(
    ws: &WsClient,
    floor_id: &str,
    changes: &str,
) -> Result<(Value, Value), capnp::Error> {
    let changes = parse_fields(changes, FLOOR_FIELDS, "changesJson", false)?;
    let before = find(&list(ws, "floor").await?, "floor_id", floor_id)
        .ok_or_else(|| bad(format!("no floor {floor_id:?}")))?;
    let previous = previous_values(&before, &changes);
    let mut req = changes;
    req.insert("type".into(), json!("config/floor_registry/update"));
    req.insert("floor_id".into(), json!(floor_id));
    let after = ws.command(&format!("update floor {floor_id}"), Value::Object(req)).await?;
    Ok((after, previous))
}

/// (the deleted floor, the areas that were on it).
pub async fn delete_floor(
    ws: &WsClient,
    floor_id: &str,
) -> Result<(Value, Vec<String>), capnp::Error> {
    let floor = find(&list(ws, "floor").await?, "floor_id", floor_id)
        .ok_or_else(|| bad(format!("no floor {floor_id:?}")))?;
    let mut area_ids: Vec<String> = list(ws, "area")
        .await?
        .iter()
        .filter(|a| a["floor_id"].as_str() == Some(floor_id))
        .filter_map(|a| a["area_id"].as_str().map(str::to_string))
        .collect();
    area_ids.sort();
    ws.command(
        &format!("delete floor {floor_id}"),
        json!({"type": "config/floor_registry/delete", "floor_id": floor_id}),
    )
    .await?;
    Ok((floor, area_ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::testutil::*;
    use std::sync::{Arc, Mutex};

    async fn fake_registry() -> (std::rc::Rc<WsClient>, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (base, _) = fake_ha(move |req| {
            seen2.lock().unwrap().push(req.clone());
            match req["type"].as_str().unwrap_or("") {
                "config/floor_registry/list" => ok(json!([
                    {"floor_id": "upstairs", "name": "Upstairs", "level": 1},
                ])),
                "config/area_registry/list" => ok(json!([
                    {"area_id": "den", "name": "Den", "floor_id": "upstairs", "icon": null},
                    {"area_id": "attic", "name": "Attic", "floor_id": "upstairs"},
                    {"area_id": "yard", "name": "Yard", "floor_id": null},
                ])),
                "config/device_registry/list" => ok(json!([
                    {"id": "d2", "area_id": "den"}, {"id": "d1", "area_id": "den"},
                    {"id": "d3", "area_id": "yard"},
                ])),
                "config/entity_registry/list" => ok(json!([
                    {"entity_id": "light.lamp", "area_id": "den"},
                    {"entity_id": "sensor.t", "area_id": null},
                ])),
                "config/area_registry/create" | "config/area_registry/update" => {
                    let mut a = req.clone();
                    a.as_object_mut().unwrap().remove("type");
                    a.as_object_mut().unwrap().remove("id");
                    ok(a)
                }
                "config/area_registry/delete" | "config/floor_registry/delete" => ok(json!(null)),
                _ => ha_err("unknown_command", "?"),
            }
        })
        .await;
        (WsClient::new(shared(base), None), seen)
    }

    fn sent(seen: &Arc<Mutex<Vec<Value>>>, ty: &str) -> Option<Value> {
        seen.lock().unwrap().iter().find(|r| r["type"] == ty).cloned()
    }

    #[tokio::test]
    async fn create_checks_fields_and_floor() {
        with_local(async {
            let (ws, seen) = fake_registry().await;
            let a = create_area(&ws, " Office ", r#"{"floor_id":"upstairs","icon":"mdi:desk"}"#)
                .await
                .unwrap();
            assert_eq!(a["name"], "Office");
            let req = sent(&seen, "config/area_registry/create").unwrap();
            assert_eq!(req["floor_id"], "upstairs");

            let e = create_area(&ws, "Office", r#"{"floor_id":"basement"}"#).await.unwrap_err();
            assert!(e.to_string().contains("no floor \"basement\" (floors: upstairs)"), "{e}");
            let e = create_area(&ws, "Office", r#"{"area_id":"x"}"#).await.unwrap_err();
            assert!(e.to_string().contains("can't set \"area_id\""), "{e}");
            let e = create_area(&ws, "  ", "").await.unwrap_err();
            assert!(e.to_string().contains("needs a name"), "{e}");
        })
        .await;
    }

    #[tokio::test]
    async fn update_returns_what_it_replaced() {
        with_local(async {
            let (ws, _) = fake_registry().await;
            let (after, prev) =
                update_area(&ws, "den", r#"{"name":"Study","floor_id":null}"#).await.unwrap();
            assert_eq!(after["name"], "Study");
            assert_eq!(prev, json!({"name": "Den", "floor_id": "upstairs"}));
            let e = update_area(&ws, "nope", r#"{"name":"x"}"#).await.unwrap_err();
            assert!(e.to_string().contains("no area \"nope\""), "{e}");
            let e = update_area(&ws, "den", "{}").await.unwrap_err();
            assert!(e.to_string().contains("nothing to change"), "{e}");
        })
        .await;
    }

    #[tokio::test]
    async fn deletes_report_what_they_unassigned() {
        with_local(async {
            let (ws, seen) = fake_registry().await;
            let d = delete_area(&ws, "den").await.unwrap();
            assert_eq!(d.area["name"], "Den");
            assert_eq!(d.device_ids, ["d1", "d2"]);
            assert_eq!(d.entity_ids, ["light.lamp"]);
            assert_eq!(sent(&seen, "config/area_registry/delete").unwrap()["area_id"], "den");

            let (floor, areas) = delete_floor(&ws, "upstairs").await.unwrap();
            assert_eq!(floor["name"], "Upstairs");
            assert_eq!(areas, ["attic", "den"]);
        })
        .await;
    }
}
