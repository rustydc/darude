// Lovelace dashboards: document logic + the agent-safety layer.
//
// HA's only write primitive is lovelace/config/save — replace the
// whole document. Agents are bad at replace-the-whole-document, so
// this module wraps it in three layers (docs/ha-dashboards.md §5):
//
//   1. optimistic concurrency — every read returns sha256(config);
//      every write re-reads and compares before saving, so a stale
//      agent write becomes a clean "conflict" instead of clobbering a
//      user's mid-conversation UI edit;
//   2. card-level verbs — the read-modify-write happens HERE, so the
//      wire op (and its audit row) is one card, not a 200 KB blob;
//   3. validation + a tripwire — shape checks, and a save that drops
//      more than half the existing cards needs force=true (the "model
//      emitted half a document" case).
//
// Plus the undo layer (§6): before every save the previous document
// goes into a small per-dashboard snapshot ring in the grain's state
// dir; revert() restores the newest snapshot (pushing the current doc
// first, so revert is itself revertible). Severing a cap stops future
// edits; the ring undoes past ones.
//
// Pure document ops sit at the top (tested heavily); the DashStore at
// the bottom orchestrates fetch → mutate → validate → snapshot → save
// over the WS client.

use std::path::PathBuf;
use std::rc::Rc;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ws::WsClient;

/// Snapshots kept per dashboard.
const SNAP_KEEP: usize = 10;
/// The tripwire only arms once a dashboard has at least this many
/// cards — rewriting a 2-card scratch dashboard isn't a red flag.
const TRIPWIRE_MIN_CARDS: usize = 8;

pub fn hash_config(cfg: &Value) -> String {
    hex::encode(Sha256::digest(cfg.to_string().as_bytes()))
}

// --- Card addressing ---

/// Resolve `view` (path, then case-insensitive title, then 0-based
/// index) to an index into `views`.
pub fn find_view(views: &[Value], view: &str) -> Result<usize, String> {
    if let Some(i) = views.iter().position(|v| v.get("path").and_then(Value::as_str) == Some(view))
    {
        return Ok(i);
    }
    if let Some(i) = views.iter().position(|v| {
        v.get("title").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case(view))
    }) {
        return Ok(i);
    }
    if let Ok(i) = view.parse::<usize>() {
        if i < views.len() {
            return Ok(i);
        }
    }
    let names: Vec<String> = views
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let path = v.get("path").and_then(Value::as_str).unwrap_or("");
            let title = v.get("title").and_then(Value::as_str).unwrap_or("");
            format!("{i}:{}", if path.is_empty() { title } else { path })
        })
        .collect();
    Err(format!("no view {view:?} (views: [{}])", names.join(", ")))
}

/// The mutable cards list at (view, section). section -1 is the
/// view's own `cards` (classic layout); >= 0 indexes into `sections`.
/// `create` makes a missing cards array (for inserts); a lookup on a
/// sections view with section -1 is refused with a pointer at the
/// sections, so an agent's next call can be right.
fn cards_slot<'a>(
    view: &'a mut Value,
    section: i32,
    create: bool,
) -> Result<&'a mut Vec<Value>, String> {
    if section < 0 {
        let has_sections = view.get("sections").and_then(Value::as_array).is_some();
        if view.get("cards").is_none() {
            if has_sections {
                let n = view["sections"].as_array().map(Vec::len).unwrap_or(0);
                return Err(format!(
                    "this is a sections view ({n} sections) — pass section 0..{}",
                    n.saturating_sub(1)
                ));
            }
            if !create {
                return Err("view has no cards".into());
            }
            view["cards"] = json!([]);
        }
        return view
            .get_mut("cards")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| "view.cards is not a list".into());
    }
    let sections = view
        .get_mut("sections")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "view has no sections (pass section -1)".to_string())?;
    let len = sections.len();
    let sec = sections
        .get_mut(section as usize)
        .ok_or_else(|| format!("no section {section} (view has {len})"))?;
    if sec.get("cards").is_none() {
        if !create {
            return Err(format!("section {section} has no cards"));
        }
        sec["cards"] = json!([]);
    }
    sec.get_mut("cards")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| format!("section {section}.cards is not a list"))
}

fn views_mut(cfg: &mut Value) -> Result<&mut Vec<Value>, String> {
    cfg.get_mut("views")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "dashboard has no views list (a strategy dashboard?)".into())
}

// --- The pure mutations ---

/// Insert `card`; position < 0 or past the end appends. Returns the
/// index it landed at.
pub fn add_card(
    cfg: &mut Value,
    view: &str,
    section: i32,
    card: Value,
    position: i32,
) -> Result<usize, String> {
    check_card(&card)?;
    let views = views_mut(cfg)?;
    let vi = find_view(views, view)?;
    let cards = cards_slot(&mut views[vi], section, true)?;
    let at = if position < 0 { cards.len() } else { (position as usize).min(cards.len()) };
    cards.insert(at, card);
    Ok(at)
}

pub fn update_card(
    cfg: &mut Value,
    view: &str,
    section: i32,
    index: usize,
    card: Value,
) -> Result<(), String> {
    check_card(&card)?;
    let views = views_mut(cfg)?;
    let vi = find_view(views, view)?;
    let cards = cards_slot(&mut views[vi], section, false)?;
    let len = cards.len();
    *cards.get_mut(index).ok_or(format!("no card {index} (list has {len})"))? = card;
    Ok(())
}

pub fn remove_card(cfg: &mut Value, view: &str, section: i32, index: usize) -> Result<(), String> {
    let views = views_mut(cfg)?;
    let vi = find_view(views, view)?;
    let cards = cards_slot(&mut views[vi], section, false)?;
    if index >= cards.len() {
        return Err(format!("no card {index} (list has {})", cards.len()));
    }
    cards.remove(index);
    Ok(())
}

/// Remove from (view, section, index), insert at `position` in
/// (to_view, to_section). Same-list moves index against the
/// post-removal list; position < 0 appends.
#[allow(clippy::too_many_arguments)]
pub fn move_card(
    cfg: &mut Value,
    view: &str,
    section: i32,
    index: usize,
    to_view: &str,
    to_section: i32,
    position: i32,
) -> Result<(), String> {
    let views = views_mut(cfg)?;
    let vi = find_view(views, view)?;
    let cards = cards_slot(&mut views[vi], section, false)?;
    if index >= cards.len() {
        return Err(format!("no card {index} (list has {})", cards.len()));
    }
    let card = cards.remove(index);
    let ti = find_view(views, to_view)?;
    let dest = cards_slot(&mut views[ti], to_section, true)?;
    let at = if position < 0 { dest.len() } else { (position as usize).min(dest.len()) };
    dest.insert(at, card);
    Ok(())
}

fn check_card(card: &Value) -> Result<(), String> {
    if !card.is_object() {
        return Err("card must be a JSON object".into());
    }
    match card.get("type").and_then(Value::as_str) {
        Some(t) if !t.is_empty() => Ok(()),
        _ => Err("card needs a non-empty \"type\"".into()),
    }
}

// --- Validation + tripwire ---

pub fn count_cards(cfg: &Value) -> usize {
    let Some(views) = cfg.get("views").and_then(Value::as_array) else { return 0 };
    views
        .iter()
        .map(|v| {
            let own = v.get("cards").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
            let sectioned = v
                .get("sections")
                .and_then(Value::as_array)
                .map(|ss| {
                    ss.iter()
                        .map(|s| {
                            s.get("cards").and_then(Value::as_array).map(Vec::len).unwrap_or(0)
                        })
                        .sum::<usize>()
                })
                .unwrap_or(0);
            own + sectioned
        })
        .sum()
}

/// Shape-check a document about to be saved. `previous` (the live
/// config, when there is one) arms the tripwire: without `force`, a
/// save may not drop more than half of >= TRIPWIRE_MIN_CARDS cards.
pub fn validate_config(cfg: &Value, previous: Option<&Value>, force: bool) -> Result<(), String> {
    if !cfg.is_object() {
        return Err("config must be a JSON object".into());
    }
    let has_strategy = cfg.get("strategy").map(Value::is_object).unwrap_or(false);
    let views = match cfg.get("views") {
        Some(Value::Array(v)) => Some(v),
        Some(_) => return Err("\"views\" must be a list".into()),
        None if has_strategy => None, // strategy-only config is valid
        None => return Err("config needs a \"views\" list (or a \"strategy\")".into()),
    };
    if let Some(views) = views {
        for (i, view) in views.iter().enumerate() {
            if !view.is_object() {
                return Err(format!("views[{i}] is not an object"));
            }
            for key in ["cards", "sections", "badges"] {
                if let Some(v) = view.get(key) {
                    if !v.is_array() {
                        return Err(format!("views[{i}].{key} must be a list"));
                    }
                }
            }
            let check_cards = |cards: &[Value], where_: String| -> Result<(), String> {
                for (j, c) in cards.iter().enumerate() {
                    check_card(c).map_err(|e| format!("{where_}[{j}]: {e}"))?;
                }
                Ok(())
            };
            if let Some(cards) = view.get("cards").and_then(Value::as_array) {
                check_cards(cards, format!("views[{i}].cards"))?;
            }
            if let Some(sections) = view.get("sections").and_then(Value::as_array) {
                for (k, sec) in sections.iter().enumerate() {
                    if !sec.is_object() {
                        return Err(format!("views[{i}].sections[{k}] is not an object"));
                    }
                    if let Some(cards) = sec.get("cards").and_then(Value::as_array) {
                        check_cards(cards, format!("views[{i}].sections[{k}].cards"))?;
                    }
                }
            }
        }
    }
    if let Some(prev) = previous {
        let (old, new) = (count_cards(prev), count_cards(cfg));
        if !force && old >= TRIPWIRE_MIN_CARDS && new * 2 < old {
            return Err(format!(
                "this save drops {} of {old} cards — if that's intended, pass force=true",
                old - new
            ));
        }
    }
    Ok(())
}

// --- Summary (the context-lean read) ---

/// Collect entity ids referenced by a card: `entity`, and `entities`
/// entries (bare strings or {entity: …} rows).
fn card_entities(card: &Value, out: &mut Vec<String>) {
    if let Some(e) = card.get("entity").and_then(Value::as_str) {
        out.push(e.to_string());
    }
    if let Some(list) = card.get("entities").and_then(Value::as_array) {
        for item in list {
            match item {
                Value::String(s) => out.push(s.clone()),
                Value::Object(_) => {
                    if let Some(e) = item.get("entity").and_then(Value::as_str) {
                        out.push(e.to_string());
                    }
                }
                _ => {}
            }
        }
    }
}

fn cards_digest(cards: &[Value]) -> (usize, Vec<String>, Vec<String>) {
    let mut types: Vec<String> = Vec::new();
    let mut entities: Vec<String> = Vec::new();
    for c in cards {
        if let Some(t) = c.get("type").and_then(Value::as_str) {
            if !types.iter().any(|x| x == t) {
                types.push(t.to_string());
            }
        }
        card_entities(c, &mut entities);
    }
    entities.dedup();
    (cards.len(), types, entities)
}

/// The skeleton get(summary=true) returns: enough to aim a card verb,
/// none of the card bodies.
pub fn summarize(cfg: &Value) -> Value {
    let mut out = json!({});
    if let Some(strategy) = cfg.get("strategy").and_then(|s| s.get("type")) {
        out["strategy"] = strategy.clone();
    }
    let Some(views) = cfg.get("views").and_then(Value::as_array) else {
        out["views"] = json!([]);
        return out;
    };
    let mut view_rows = Vec::with_capacity(views.len());
    for (i, view) in views.iter().enumerate() {
        let mut row = json!({ "index": i });
        for key in ["title", "path", "type", "icon"] {
            if let Some(v) = view.get(key).and_then(Value::as_str) {
                row[key] = json!(v);
            }
        }
        if let Some(badges) = view.get("badges").and_then(Value::as_array) {
            row["badgeCount"] = json!(badges.len());
        }
        if let Some(cards) = view.get("cards").and_then(Value::as_array) {
            let (n, types, entities) = cards_digest(cards);
            row["cardCount"] = json!(n);
            row["cardTypes"] = json!(types);
            row["entities"] = json!(entities);
        }
        if let Some(sections) = view.get("sections").and_then(Value::as_array) {
            let rows: Vec<Value> = sections
                .iter()
                .enumerate()
                .map(|(k, sec)| {
                    let cards =
                        sec.get("cards").and_then(Value::as_array).cloned().unwrap_or_default();
                    let (n, types, entities) = cards_digest(&cards);
                    let mut s = json!({ "index": k, "cardCount": n,
                                        "cardTypes": types, "entities": entities });
                    if let Some(t) = sec.get("title").and_then(Value::as_str) {
                        s["title"] = json!(t);
                    }
                    s
                })
                .collect();
            row["sections"] = json!(rows);
        }
        view_rows.push(row);
    }
    out["views"] = json!(view_rows);
    out
}

// --- Snapshot ring ---

/// A dashboard's url_path as a state-dir file stem. url_paths are
/// HA-validated slugs (lowercase, digits, hyphens); "" (the default
/// dashboard) becomes "_default". Anything else is refused — the
/// stem must never steer the path.
pub fn snapshot_stem(url_path: &str) -> Result<String, String> {
    if url_path.is_empty() {
        return Ok("_default".into());
    }
    if url_path.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        Ok(url_path.to_string())
    } else {
        Err(format!("invalid dashboard url path {url_path:?}"))
    }
}

pub struct SnapshotStore {
    dir: PathBuf,
}

impl SnapshotStore {
    pub fn new(state_dir: &std::path::Path) -> Self {
        Self { dir: state_dir.join("dashboard_snapshots") }
    }

    fn file(&self, url_path: &str) -> Result<PathBuf, String> {
        Ok(self.dir.join(format!("{}.json", snapshot_stem(url_path)?)))
    }

    fn load(&self, url_path: &str) -> Result<Vec<Value>, String> {
        let path = self.file(url_path)?;
        let Ok(bytes) = std::fs::read(&path) else { return Ok(Vec::new()) };
        serde_json::from_slice(&bytes).map_err(|e| format!("snapshot ring parse: {e}"))
    }

    /// Push `config` as the newest snapshot (ring capped at SNAP_KEEP).
    pub fn push(&self, url_path: &str, config: &Value, at_millis: i64) -> Result<(), String> {
        let mut ring = self.load(url_path)?;
        ring.insert(0, json!({ "atMillis": at_millis, "config": config }));
        ring.truncate(SNAP_KEEP);
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("snapshot dir: {e}"))?;
        let path = self.file(url_path)?;
        std::fs::write(&path, serde_json::to_vec(&ring).map_err(|e| e.to_string())?)
            .map_err(|e| format!("snapshot write: {e}"))
    }

    /// Pop the newest snapshot's config (removing it from the ring).
    pub fn pop(&self, url_path: &str) -> Result<Option<Value>, String> {
        let mut ring = self.load(url_path)?;
        if ring.is_empty() {
            return Ok(None);
        }
        let top = ring.remove(0);
        let path = self.file(url_path)?;
        std::fs::write(&path, serde_json::to_vec(&ring).map_err(|e| e.to_string())?)
            .map_err(|e| format!("snapshot write: {e}"))?;
        Ok(top.get("config").cloned())
    }
}

// --- Orchestration over the WS client ---

fn efail(what: &str, e: String) -> capnp::Error {
    capnp::Error::failed(format!("homeassistant.v1: {what}: {e}"))
}

/// url_path as the lovelace/* commands want it: JSON null selects the
/// default dashboard.
fn wire_path(url_path: &str) -> Value {
    if url_path.is_empty() {
        Value::Null
    } else {
        Value::String(url_path.to_string())
    }
}

pub struct DashboardListing {
    pub url_path: String,
    pub title: String,
    pub icon: String,
    /// "storage" | "yaml" | "auto"
    pub mode: String,
    pub require_admin: bool,
    pub show_in_sidebar: bool,
}

pub struct DashStore {
    ws: Rc<WsClient>,
    pub snapshots: SnapshotStore,
}

impl DashStore {
    pub fn new(ws: Rc<WsClient>, state_dir: &std::path::Path) -> Rc<Self> {
        Rc::new(Self { ws, snapshots: SnapshotStore::new(state_dir) })
    }

    /// The live stored config, or Ok(None) for an auto-generated
    /// (strategy-rendered) dashboard with no stored config yet.
    pub async fn fetch(&self, url_path: &str) -> Result<Option<Value>, capnp::Error> {
        let req = json!({ "type": "lovelace/config", "url_path": wire_path(url_path),
                          "force": false });
        match self.ws.command(&format!("lovelace/config {url_path}"), req).await {
            Ok(v) => Ok(Some(v)),
            Err(e) if WsClient::is_config_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn fetch_required(&self, url_path: &str) -> Result<Value, capnp::Error> {
        self.fetch(url_path).await?.ok_or_else(|| {
            capnp::Error::failed(format!(
                "homeassistant.v1: dashboard {:?} is auto-generated (no stored config); \
                 save with force=true to take control of it",
                display_path(url_path)
            ))
        })
    }

    /// Everything listDashboards needs: the dashboards collection plus
    /// a synthesized row for the default dashboard, whose mode comes
    /// from probing its stored config.
    pub async fn list(&self) -> Result<Vec<DashboardListing>, capnp::Error> {
        let raw = self
            .ws
            .command("lovelace/dashboards/list", json!({"type": "lovelace/dashboards/list"}))
            .await?;
        let default_mode =
            if self.fetch("").await?.is_some() { "storage" } else { "auto" }.to_string();
        let mut out = vec![DashboardListing {
            url_path: "".into(),
            title: "Overview".into(),
            icon: "".into(),
            mode: default_mode,
            require_admin: false,
            show_in_sidebar: true,
        }];
        if let Some(rows) = raw.as_array() {
            for r in rows {
                let get = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                out.push(DashboardListing {
                    url_path: get("url_path"),
                    title: get("title"),
                    icon: get("icon"),
                    mode: get("mode"),
                    require_admin: r.get("require_admin").and_then(Value::as_bool).unwrap_or(false),
                    show_in_sidebar: r
                        .get("show_in_sidebar")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                });
            }
        }
        Ok(out)
    }

    /// The guard every mutation runs first: re-fetch the live config
    /// and compare against the caller's expectedHash ("" skips).
    /// Returns the live config (None = auto-generated, nothing stored).
    async fn guard(
        &self,
        url_path: &str,
        expected_hash: &str,
    ) -> Result<Option<Value>, capnp::Error> {
        let live = self.fetch(url_path).await?;
        if !expected_hash.is_empty() {
            let live_hash = live.as_ref().map(hash_config).unwrap_or_default();
            if live_hash != expected_hash {
                return Err(capnp::Error::failed(format!(
                    "homeassistant.v1: dashboard {:?} changed since you read it \
                     (hash mismatch) — re-read and retry",
                    display_path(url_path)
                )));
            }
        }
        Ok(live)
    }

    /// Snapshot `previous` (if any) and save `config` as the new
    /// document. The caller has already validated.
    async fn save_raw(
        &self,
        url_path: &str,
        previous: Option<&Value>,
        config: &Value,
    ) -> Result<String, capnp::Error> {
        if let Some(prev) = previous {
            self.snapshots
                .push(url_path, prev, darude_runtime::watch::now_millis())
                .map_err(|e| efail("snapshot", e))?;
        }
        let req = json!({ "type": "lovelace/config/save",
                          "url_path": wire_path(url_path), "config": config });
        self.ws.command(&format!("lovelace/config/save {url_path}"), req).await?;
        Ok(hash_config(config))
    }

    pub async fn save(
        &self,
        url_path: &str,
        config_json: &str,
        expected_hash: &str,
        force: bool,
    ) -> Result<String, capnp::Error> {
        let config: Value = serde_json::from_str(config_json)
            .map_err(|e| efail("configJson", e.to_string()))?;
        let live = self.guard(url_path, expected_hash).await?;
        if live.is_none() && !force {
            return Err(capnp::Error::failed(format!(
                "homeassistant.v1: dashboard {:?} is auto-generated; saving takes \
                 permanent control of it — pass force=true if that's intended",
                display_path(url_path)
            )));
        }
        validate_config(&config, live.as_ref(), force).map_err(|e| efail("save", e))?;
        self.save_raw(url_path, live.as_ref(), &config).await
    }

    /// Shared fetch → pure-mutate → save shape of the card verbs.
    pub async fn mutate(
        &self,
        url_path: &str,
        what: &str,
        expected_hash: &str,
        op: impl FnOnce(&mut Value) -> Result<(), String>,
    ) -> Result<String, capnp::Error> {
        let live = self.guard(url_path, expected_hash).await?;
        let mut config = live.clone().ok_or_else(|| {
            capnp::Error::failed(format!(
                "homeassistant.v1: dashboard {:?} is auto-generated (no stored config); \
                 card edits need a stored config — save one first (force=true)",
                display_path(url_path)
            ))
        })?;
        op(&mut config).map_err(|e| efail(what, e))?;
        // The verbs edit one card, so the tripwire can't fire; still
        // run the shape check — the caller's card JSON is arbitrary.
        validate_config(&config, live.as_ref(), true).map_err(|e| efail(what, e))?;
        self.save_raw(url_path, live.as_ref(), &config).await
    }

    pub async fn revert(&self, url_path: &str) -> Result<String, capnp::Error> {
        let snapshot = self
            .snapshots
            .pop(url_path)
            .map_err(|e| efail("revert", e))?
            .ok_or_else(|| efail("revert", "no snapshots for this dashboard".into()))?;
        let live = self.fetch(url_path).await?;
        self.save_raw(url_path, live.as_ref(), &snapshot).await
    }
}

fn display_path(url_path: &str) -> &str {
    if url_path.is_empty() {
        "(default)"
    } else {
        url_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classic() -> Value {
        json!({ "views": [
            { "title": "Home", "path": "home", "cards": [
                { "type": "light", "entity": "light.kitchen" },
                { "type": "entities", "entities": [
                    "sensor.temp", { "entity": "sensor.hum", "name": "Humidity" } ] },
            ]},
            { "title": "Energy", "cards": [ { "type": "energy-distribution" } ] },
        ]})
    }

    fn sectioned() -> Value {
        json!({ "views": [
            { "title": "Kitchen", "path": "kitchen", "type": "sections", "sections": [
                { "type": "grid", "cards": [
                    { "type": "light", "entity": "light.counter" },
                    { "type": "sensor", "entity": "sensor.kitchen_temp" } ] },
                { "type": "grid", "title": "Extras", "cards": [] },
            ], "badges": [ { "type": "entity", "entity": "person.rusty" } ] },
        ]})
    }

    #[test]
    fn hash_is_stable_and_content_sensitive() {
        let a = hash_config(&classic());
        assert_eq!(a, hash_config(&classic()));
        assert_ne!(a, hash_config(&sectioned()));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn find_view_matches_path_title_then_index() {
        let cfg = classic();
        let views = cfg["views"].as_array().unwrap();
        assert_eq!(find_view(views, "home").unwrap(), 0);
        assert_eq!(find_view(views, "ENERGY").unwrap(), 1); // title, any case
        assert_eq!(find_view(views, "1").unwrap(), 1); // index
        let err = find_view(views, "garage").unwrap_err();
        assert!(err.contains("0:home"), "{err}"); // names the options
    }

    #[test]
    fn add_update_remove_in_classic_view() {
        let mut cfg = classic();
        let at = add_card(&mut cfg, "home", -1, json!({"type": "button"}), -1).unwrap();
        assert_eq!(at, 2);
        let at = add_card(&mut cfg, "home", -1, json!({"type": "markdown"}), 0).unwrap();
        assert_eq!(at, 0);
        assert_eq!(count_cards(&cfg), 5);
        update_card(&mut cfg, "home", -1, 0, json!({"type": "markdown", "content": "hi"}))
            .unwrap();
        assert_eq!(cfg["views"][0]["cards"][0]["content"], "hi");
        remove_card(&mut cfg, "home", -1, 0).unwrap();
        assert_eq!(count_cards(&cfg), 4);
        // Out-of-range and bad cards are named errors.
        assert!(update_card(&mut cfg, "home", -1, 99, json!({"type": "x"}))
            .unwrap_err()
            .contains("no card 99"));
        assert!(add_card(&mut cfg, "home", -1, json!({"no": "type"}), -1)
            .unwrap_err()
            .contains("type"));
        assert!(add_card(&mut cfg, "home", -1, json!("not an object"), -1).is_err());
    }

    #[test]
    fn sections_view_addressing() {
        let mut cfg = sectioned();
        // section -1 on a sections view is refused with guidance.
        let err = add_card(&mut cfg, "kitchen", -1, json!({"type": "button"}), -1).unwrap_err();
        assert!(err.contains("sections view"), "{err}");
        // Into the empty second section.
        let at = add_card(&mut cfg, "kitchen", 1, json!({"type": "button"}), -1).unwrap();
        assert_eq!(at, 0);
        assert_eq!(count_cards(&cfg), 3);
        // Bad section index names the range.
        assert!(add_card(&mut cfg, "kitchen", 7, json!({"type": "x"}), -1)
            .unwrap_err()
            .contains("no section 7"));
        remove_card(&mut cfg, "kitchen", 0, 1).unwrap();
        assert_eq!(count_cards(&cfg), 2);
    }

    #[test]
    fn move_card_within_and_across_views() {
        let mut cfg = classic();
        // home[1] -> energy, appended.
        move_card(&mut cfg, "home", -1, 1, "energy", -1, -1).unwrap();
        assert_eq!(cfg["views"][0]["cards"].as_array().unwrap().len(), 1);
        let energy = cfg["views"][1]["cards"].as_array().unwrap();
        assert_eq!(energy.len(), 2);
        assert_eq!(energy[1]["type"], "entities");
        // Same-list move: [a,b] -> remove 0, insert at end -> [b,a].
        let mut cfg2 = json!({ "views": [ { "title": "V", "cards": [
            {"type": "a"}, {"type": "b"} ] } ] });
        move_card(&mut cfg2, "0", -1, 0, "0", -1, -1).unwrap();
        let cards = cfg2["views"][0]["cards"].as_array().unwrap();
        assert_eq!(cards[0]["type"], "b");
        assert_eq!(cards[1]["type"], "a");
    }

    #[test]
    fn validate_accepts_real_shapes_and_rejects_junk() {
        assert!(validate_config(&classic(), None, false).is_ok());
        assert!(validate_config(&sectioned(), None, false).is_ok());
        // Strategy-only config (a UI strategy dashboard) is valid.
        assert!(validate_config(
            &json!({"strategy": {"type": "original-states"}}),
            None,
            false
        )
        .is_ok());
        assert!(validate_config(&json!([]), None, false).is_err());
        assert!(validate_config(&json!({}), None, false).is_err());
        assert!(validate_config(&json!({"views": "x"}), None, false).is_err());
        assert!(validate_config(&json!({"views": ["x"]}), None, false).is_err());
        let err = validate_config(
            &json!({"views": [{"cards": [{"entity": "light.x"}]}]}),
            None,
            false,
        )
        .unwrap_err();
        assert!(err.contains("views[0].cards[0]"), "{err}");
    }

    #[test]
    fn tripwire_needs_force_to_drop_most_cards() {
        let mut old = json!({"views": [{"cards": []}]});
        let cards = old["views"][0]["cards"].as_array_mut().unwrap();
        for _ in 0..10 {
            cards.push(json!({"type": "button"}));
        }
        let small = json!({"views": [{"cards": [{"type": "button"}]}]});
        let err = validate_config(&small, Some(&old), false).unwrap_err();
        assert!(err.contains("drops 9 of 10"), "{err}");
        assert!(validate_config(&small, Some(&old), true).is_ok());
        // Below the arming threshold nothing trips.
        let tiny_old = json!({"views": [{"cards": [
            {"type": "a"}, {"type": "b"}, {"type": "c"} ]}]});
        assert!(validate_config(&small, Some(&tiny_old), false).is_ok());
        // Growth never trips.
        assert!(validate_config(&old, Some(&small), false).is_ok());
    }

    #[test]
    fn summary_is_a_skeleton_with_entities() {
        let s = summarize(&classic());
        let views = s["views"].as_array().unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0]["title"], "Home");
        assert_eq!(views[0]["path"], "home");
        assert_eq!(views[0]["cardCount"], 2);
        assert_eq!(views[0]["cardTypes"], json!(["light", "entities"]));
        assert_eq!(
            views[0]["entities"],
            json!(["light.kitchen", "sensor.temp", "sensor.hum"])
        );
        // No card bodies anywhere in the summary.
        assert!(!s.to_string().contains("Humidity"));

        let s = summarize(&sectioned());
        let v = &s["views"].as_array().unwrap()[0];
        assert_eq!(v["type"], "sections");
        assert_eq!(v["badgeCount"], 1);
        let secs = v["sections"].as_array().unwrap();
        assert_eq!(secs[0]["cardCount"], 2);
        assert_eq!(secs[1]["title"], "Extras");
        assert_eq!(secs[1]["cardCount"], 0);

        // Strategy marker survives.
        let s = summarize(&json!({"strategy": {"type": "original-states"}}));
        assert_eq!(s["strategy"], "original-states");
    }

    #[test]
    fn snapshot_ring_pushes_pops_and_caps() {
        let dir = std::env::temp_dir().join(format!("ha-snap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SnapshotStore::new(&dir);
        assert_eq!(store.pop("wall-tablet").unwrap(), None);
        for i in 0..12 {
            store.push("wall-tablet", &json!({"views": [], "rev": i}), i).unwrap();
        }
        // Newest first, capped at SNAP_KEEP.
        let top = store.pop("wall-tablet").unwrap().unwrap();
        assert_eq!(top["rev"], 11);
        let ring = store.load("wall-tablet").unwrap();
        assert_eq!(ring.len(), SNAP_KEEP - 1);
        // The default dashboard gets its own stem.
        store.push("", &json!({"views": []}), 1).unwrap();
        assert!(dir.join("dashboard_snapshots/_default.json").exists());
        // A path-steering url_path is refused.
        assert!(store.push("../evil", &json!({}), 1).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_stem_rules() {
        assert_eq!(snapshot_stem("").unwrap(), "_default");
        assert_eq!(snapshot_stem("wall-tablet").unwrap(), "wall-tablet");
        assert!(snapshot_stem("Wall").is_err());
        assert!(snapshot_stem("a/b").is_err());
        assert!(snapshot_stem("..").is_err());
    }

    /// End-to-end over a stateful fake HA: the auto-generated flow,
    /// the hash guard, a card verb's read-modify-write, and revert.
    #[tokio::test]
    async fn dash_store_guards_saves_and_reverts() {
        use crate::ws::testutil::{fake_ha, ha_err, ok, shared, with_local};
        use crate::ws::WsClient;
        use std::sync::{Arc, Mutex};

        // One dashboard's stored config, None = auto-generated.
        let stored: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let stored2 = stored.clone();
        let (base, _conns) = fake_ha(move |req| {
            let mut doc = stored2.lock().unwrap();
            match req.get("type").and_then(Value::as_str) {
                Some("lovelace/config") => match doc.as_ref() {
                    Some(cfg) => ok(cfg.clone()),
                    None => ha_err("config_not_found", "Config not found"),
                },
                Some("lovelace/config/save") => {
                    *doc = Some(req["config"].clone());
                    ok(Value::Null)
                }
                other => ha_err("unknown_command", other.unwrap_or("?")),
            }
        })
        .await;

        let dir = std::env::temp_dir().join(format!("ha-dash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        with_local(async {
            let ws = WsClient::new(shared(base), None);
            let store = DashStore::new(ws, &dir);

            // Auto-generated: fetch says None, save needs force.
            assert!(store.fetch("wall-tablet").await.unwrap().is_none());
            let err = store.fetch_required("wall-tablet").await.unwrap_err();
            assert!(err.extra.contains("auto-generated"), "{}", err.extra);
            let doc = json!({"views": [{"title": "Main", "cards": []}]}).to_string();
            let err = store.save("wall-tablet", &doc, "", false).await.unwrap_err();
            assert!(err.extra.contains("force=true"), "{}", err.extra);
            let hash = store.save("wall-tablet", &doc, "", true).await.unwrap();

            // Card verb with a stale hash: clean conflict, no write.
            let err = store
                .mutate("wall-tablet", "addCard", "stale", |cfg| {
                    add_card(cfg, "Main", -1, json!({"type": "button"}), -1).map(|_| ())
                })
                .await
                .unwrap_err();
            assert!(err.extra.contains("changed since you read it"), "{}", err.extra);
            assert_eq!(count_cards(stored.lock().unwrap().as_ref().unwrap()), 0);

            // With the right hash it lands, and the previous doc is
            // snapshotted.
            let hash2 = store
                .mutate("wall-tablet", "addCard", &hash, |cfg| {
                    add_card(cfg, "Main", -1, json!({"type": "button"}), -1).map(|_| ())
                })
                .await
                .unwrap();
            assert_ne!(hash, hash2);
            assert_eq!(count_cards(stored.lock().unwrap().as_ref().unwrap()), 1);

            // Revert restores the pre-card doc; the reverted-away doc
            // is itself on the ring, so a second revert re-adds it.
            let hash3 = store.revert("wall-tablet").await.unwrap();
            assert_eq!(hash3, hash);
            assert_eq!(count_cards(stored.lock().unwrap().as_ref().unwrap()), 0);
            let hash4 = store.revert("wall-tablet").await.unwrap();
            assert_eq!(hash4, hash2);
            assert_eq!(count_cards(stored.lock().unwrap().as_ref().unwrap()), 1);

            // A bad card never reaches HA: mutate validates post-op.
            let err = store
                .mutate("wall-tablet", "updateCard", "", |cfg| {
                    update_card(cfg, "Main", -1, 0, json!({"type": "x"}))?;
                    cfg["views"][0]["cards"][0] = json!("garbage");
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(err.extra.contains("cards[0]"), "{}", err.extra);
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
