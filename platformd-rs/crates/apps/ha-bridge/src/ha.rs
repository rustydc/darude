// Home Assistant REST client + the pure change-feed core.
//
// Everything here goes through the grain's egress proxy (reqwest picks
// up the supervisor-injected HTTP(S)_PROXY env vars), authenticated by
// the long-lived access token from the grain's private state. Three
// endpoints carry the whole bridge:
//
//   GET  /api/config                       -> instance metadata (also
//                                             the connection test)
//   GET  /api/states                       -> every entity's state +
//                                             attributes + timestamps
//   POST /api/services/<domain>/<service>  -> the mutating verb
//   POST /api/template                     -> renderTemplate
//
// (Registries and dashboards have no REST surface at all — they live
// in ws.rs, on HA's WebSocket API.)

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};

/// Grain-private connection config, shared between the capnp server,
/// the watch poller, and the config web UI (which mutates it).
#[derive(Default, Clone)]
pub struct Config {
    pub base_url: String,
    pub token: String,
}

impl Config {
    pub fn configured(&self) -> bool {
        !self.base_url.is_empty() && !self.token.is_empty()
    }
}

pub type SharedConfig = Rc<RefCell<Config>>;

/// Normalize a user-entered base URL: require http(s), strip any
/// trailing slash (and a trailing "/api" — a natural paste mistake,
/// since HA docs quote endpoint URLs with it).
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let s = raw.trim().trim_end_matches('/');
    let s = s.strip_suffix("/api").unwrap_or(s);
    if !(s.starts_with("http://") || s.starts_with("https://")) {
        return Err("base URL must start with http:// or https://".into());
    }
    if s.len() <= "https://".len() {
        return Err("base URL has no host".into());
    }
    Ok(s.to_string())
}

/// One entity row of GET /api/states (and of a service call's changed-
/// states response).
#[derive(Deserialize, Clone, Default)]
pub struct HaState {
    #[serde(default)]
    pub entity_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub attributes: Value,
    #[serde(default)]
    pub last_changed: String,
    #[serde(default)]
    pub last_updated: String,
}

impl HaState {
    pub fn friendly_name(&self) -> &str {
        self.attributes.get("friendly_name").and_then(Value::as_str).unwrap_or("")
    }

    pub fn last_updated_millis(&self) -> i64 {
        parse_rfc3339_millis(&self.last_updated)
    }

    pub fn last_changed_millis(&self) -> i64 {
        parse_rfc3339_millis(&self.last_changed)
    }
}

#[derive(Deserialize)]
pub struct HaInfo {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub location_name: String,
    #[serde(default)]
    pub time_zone: String,
}

/// How long a restart/stop request waits for HA's reply before taking
/// silence as "going down".
#[cfg(not(test))]
const POWER_SEND_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(test))]
const PROBE_EVERY: Duration = Duration::from_secs(3);
/// A restart that hasn't taken HA down by now didn't start.
#[cfg(not(test))]
const DOWN_WITHIN: Duration = Duration::from_secs(90);
#[cfg(not(test))]
const BACK_WITHIN: Duration = Duration::from_secs(300);
// Tests run the same waits in milliseconds.
#[cfg(test)]
const POWER_SEND_TIMEOUT: Duration = Duration::from_millis(300);
#[cfg(test)]
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(test)]
const PROBE_EVERY: Duration = Duration::from_millis(20);
#[cfg(test)]
const DOWN_WITHIN: Duration = Duration::from_millis(600);
#[cfg(test)]
const BACK_WITHIN: Duration = Duration::from_millis(1500);

pub struct HaClient {
    http: reqwest::Client,
    cfg: SharedConfig,
}

impl HaClient {
    pub fn new(cfg: SharedConfig) -> anyhow::Result<Self> {
        // Default client: honors the supervisor-injected proxy env vars,
        // which is the only way out of the netns.
        let http =
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build()?;
        Ok(Self { http, cfg })
    }

    fn base_and_token(&self) -> Result<(String, String), capnp::Error> {
        let cfg = self.cfg.borrow();
        if !cfg.configured() {
            return Err(capnp::Error::failed(
                "homeassistant.v1: not configured — set the base URL and access token \
                 in the grain's web UI"
                    .into(),
            ));
        }
        Ok((cfg.base_url.clone(), cfg.token.clone()))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        self.http
            .get(format!("{base}{path}"))
            .bearer_auth(&token)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("home assistant GET {path}: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("home assistant GET {path} parse: {e}")))
    }

    pub async fn info(&self) -> Result<HaInfo, capnp::Error> {
        self.get_json("/api/config").await
    }

    pub async fn states(&self) -> Result<Vec<HaState>, capnp::Error> {
        self.get_json("/api/states").await
    }

    /// GET /api/services -> [(domain, [service, …]), …], sorted.
    pub async fn services(&self) -> Result<Vec<(String, Vec<String>)>, capnp::Error> {
        let raw: Vec<Value> = self.get_json("/api/services").await?;
        let mut out: Vec<(String, Vec<String>)> = raw
            .into_iter()
            .filter_map(|d| {
                let domain = d.get("domain")?.as_str()?.to_string();
                let mut services: Vec<String> =
                    d.get("services")?.as_object()?.keys().cloned().collect();
                services.sort();
                Some((domain, services))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// POST /api/services/<domain>/<service>. `data` is the extra JSON
    /// object (may be Null); non-empty `entity_ids` are set as the
    /// body's entity_id, overriding any in `data`.
    pub async fn call_service(
        &self,
        domain: &str,
        service: &str,
        entity_ids: &[String],
        data: Value,
    ) -> Result<Vec<HaState>, capnp::Error> {
        check_service_name(domain)?;
        check_service_name(service)?;
        let (base, token) = self.base_and_token()?;
        let mut body = match data {
            Value::Object(m) => Value::Object(m),
            Value::Null => json!({}),
            _ => return Err(capnp::Error::failed("dataJson must be a JSON object".into())),
        };
        if !entity_ids.is_empty() {
            body["entity_id"] = json!(entity_ids);
        }
        self.http
            .post(format!("{base}/api/services/{domain}/{service}"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| {
                capnp::Error::failed(format!("home assistant call {domain}.{service}: {e}"))
            })?
            .json()
            .await
            .map_err(|e| {
                capnp::Error::failed(format!(
                    "home assistant call {domain}.{service} response parse: {e}"
                ))
            })
    }

    /// One service's published signature from GET /api/services:
    /// (description, fields-as-JSON). HA nests services under their
    /// domain: `[{domain, services: {name: {description, fields, …}}}]`.
    pub async fn describe_service(
        &self,
        domain: &str,
        service: &str,
    ) -> Result<(String, String), capnp::Error> {
        check_service_name(domain)?;
        check_service_name(service)?;
        let raw: Vec<Value> = self.get_json("/api/services").await?;
        let obj = raw
            .iter()
            .find(|d| d.get("domain").and_then(Value::as_str) == Some(domain))
            .and_then(|d| d.get("services"))
            .and_then(|s| s.get(service))
            .ok_or_else(|| {
                capnp::Error::failed(format!("homeassistant.v1: no service {domain}.{service}"))
            })?;
        let description = obj.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        // `fields` is the per-argument schema (name/description/required/
        // example/selector); pass it through verbatim so the agent sees
        // exactly what HA documents.
        let fields = obj.get("fields").cloned().unwrap_or_else(|| json!({}));
        Ok((description, fields.to_string()))
    }

    /// Render a Jinja template through POST /api/template. Side-effect
    /// free (HA templates read state, they can't call services), so
    /// this stays a read.
    /// One REST call with an optional JSON body, returning the JSON reply
    /// (null for an empty one). HA's error replies carry a JSON message,
    /// kept in the error.
    pub async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        let mut req =
            self.http.request(method.clone(), format!("{base}{path}")).bearer_auth(&token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let what = format!("home assistant {method} {path}");
        let r = req.send().await.map_err(|e| capnp::Error::failed(format!("{what}: {e}")))?;
        let status = r.status();
        let text = r.text().await.map_err(|e| capnp::Error::failed(format!("{what} body: {e}")))?;
        if !status.is_success() {
            return Err(capnp::Error::failed(format!("{what}: {status}: {}", text.trim())));
        }
        if text.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| capnp::Error::failed(format!("{what} parse: {e}")))
    }

    /// Restart (or stop) Home Assistant without waiting on the reply it
    /// never sends: HA answers the service call only as it goes down,
    /// so a plain call ends in a timeout (or the proxy's 504) and
    /// nobody can tell whether it started. A restart checks the config
    /// first — HA would refuse a broken one anyway, and this says why.
    /// Then the request goes out with a short deadline; a reply, a
    /// deadline hit, a dropped connection or a gateway error all mean
    /// it's going down. Only HA refusing the call is an error.
    pub async fn power(&self, service: &str) -> Result<(), capnp::Error> {
        if service == "restart" {
            let check =
                self.request_json(Method::POST, "/api/config/core/check_config", None).await?;
            if check["result"].as_str() == Some("invalid") {
                return Err(capnp::Error::failed(format!(
                    "home assistant restart: not restarting — the configuration check failed: {}",
                    check["errors"].as_str().unwrap_or("(no detail)").trim()
                )));
            }
        }
        let (base, token) = self.base_and_token()?;
        let sent = self
            .http
            .post(format!("{base}/api/services/homeassistant/{service}"))
            .bearer_auth(&token)
            .json(&json!({}))
            .timeout(POWER_SEND_TIMEOUT)
            .send()
            .await;
        match sent {
            Err(_) => Ok(()),
            Ok(r) if r.status().is_success() || r.status().is_server_error() => Ok(()),
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                Err(capnp::Error::failed(format!(
                    "home assistant {service}: {status}: {}",
                    body.trim()
                )))
            }
        }
    }

    /// Whether HA's API answers right now.
    async fn up(&self) -> bool {
        let Ok((base, token)) = self.base_and_token() else { return false };
        matches!(
            self.http
                .get(format!("{base}/api/"))
                .bearer_auth(&token)
                .timeout(PROBE_TIMEOUT)
                .send()
                .await,
            Ok(r) if r.status().is_success()
        )
    }

    /// After `power("restart")`: wait for HA to go down, then to answer
    /// again. Returns seconds until it was back, or why it wasn't.
    pub async fn wait_back(&self) -> Result<u64, capnp::Error> {
        let start = tokio::time::Instant::now();
        // Down first, or a probe that lands before HA stops reads as
        // "back" at once.
        while self.up().await {
            if start.elapsed() > DOWN_WITHIN {
                return Err(capnp::Error::failed(format!(
                    "home assistant restart: still up after {}s — the restart may not have \
                     started (check errorLog)",
                    DOWN_WITHIN.as_secs()
                )));
            }
            tokio::time::sleep(PROBE_EVERY).await;
        }
        while !self.up().await {
            if start.elapsed() > BACK_WITHIN {
                return Err(capnp::Error::failed(format!(
                    "home assistant restart: not back after {}s — it may still be starting",
                    BACK_WITHIN.as_secs()
                )));
            }
            tokio::time::sleep(PROBE_EVERY).await;
        }
        Ok(start.elapsed().as_secs())
    }

    /// The raw core log, as text (admin token). `/api/error_log` serves
    /// the log file; on HA OS core logs to the journal instead and that
    /// 404s, so fall back to the Supervisor's copy (`/api/hassio/core/logs`,
    /// proxied by core). Terminal colour codes are stripped.
    pub async fn error_log(&self) -> Result<String, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        let mut last = String::new();
        for path in ["/api/error_log", "/api/hassio/core/logs"] {
            let r = self
                .http
                .get(format!("{base}{path}"))
                .bearer_auth(&token)
                .header("Accept", "text/plain")
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("home assistant GET {path}: {e}")))?;
            if r.status() == reqwest::StatusCode::NOT_FOUND {
                last = format!("home assistant GET {path}: 404 Not Found");
                continue;
            }
            let text = r
                .error_for_status()
                .map_err(|e| capnp::Error::failed(format!("home assistant GET {path}: {e}")))?
                .text()
                .await
                .map_err(|e| capnp::Error::failed(format!("home assistant {path} body: {e}")))?;
            return Ok(strip_ansi(&text));
        }
        Err(capnp::Error::failed(format!(
            "{last} — this HA exposes no raw log (neither a log file nor the Supervisor's)"
        )))
    }

    pub async fn render_template(&self, template: &str) -> Result<String, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        self.http
            .post(format!("{base}/api/template"))
            .bearer_auth(&token)
            .json(&json!({ "template": template }))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("home assistant render: {e}")))?
            .text()
            .await
            .map_err(|e| capnp::Error::failed(format!("home assistant render body: {e}")))
    }

    /// Read one stored config item (GET /api/config/<kind>/config/<id>)
    /// — an automation/script/scene definition as raw JSON.
    pub async fn read_config(&self, kind: &str, object_id: &str) -> Result<String, capnp::Error> {
        check_slug(kind, "config kind")?;
        check_slug(object_id, "object id")?;
        let (base, token) = self.base_and_token()?;
        self.http
            .get(format!("{base}/api/config/{kind}/config/{object_id}"))
            .bearer_auth(&token)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| {
                capnp::Error::failed(format!("home assistant read {kind}/{object_id}: {e}"))
            })?
            .text()
            .await
            .map_err(|e| {
                capnp::Error::failed(format!("home assistant read {kind}/{object_id} body: {e}"))
            })
    }

    /// Create or replace a stored config item (POST). `config_json` is
    /// the full definition object HA's editor would submit.
    pub async fn write_config(
        &self,
        kind: &str,
        object_id: &str,
        config_json: &str,
    ) -> Result<(), capnp::Error> {
        check_slug(kind, "config kind")?;
        check_slug(object_id, "object id")?;
        // Must be a JSON object — HA's config endpoint expects the
        // definition object as the body, not a bare value or array.
        let body: Value = serde_json::from_str(config_json)
            .map_err(|e| capnp::Error::failed(format!("configJson: {e}")))?;
        if !body.is_object() {
            return Err(capnp::Error::failed("configJson must be a JSON object".into()));
        }
        let (base, token) = self.base_and_token()?;
        self.http
            .post(format!("{base}/api/config/{kind}/config/{object_id}"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| {
                capnp::Error::failed(format!("home assistant write {kind}/{object_id}: {e}"))
            })?;
        Ok(())
    }

    /// Delete a stored config item (DELETE /api/config/<kind>/config/<id>).
    pub async fn delete_config(&self, kind: &str, object_id: &str) -> Result<(), capnp::Error> {
        check_slug(kind, "config kind")?;
        check_slug(object_id, "object id")?;
        let (base, token) = self.base_and_token()?;
        self.http
            .delete(format!("{base}/api/config/{kind}/config/{object_id}"))
            .bearer_auth(&token)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| {
                capnp::Error::failed(format!("home assistant delete {kind}/{object_id}: {e}"))
            })?;
        Ok(())
    }

    /// Historical timelines from GET /api/history/period. `start`/`end`
    /// are unix millis (0 = HA default start / now). Returns one
    /// (entity_id, points) series per entity.
    pub async fn history(
        &self,
        entity_ids: &[String],
        start: i64,
        end: i64,
        minimal_response: bool,
        significant_changes_only: bool,
    ) -> Result<Vec<HistorySeries>, capnp::Error> {
        let (base, token) = self.base_and_token()?;
        // Start is a path segment; omit it (HA defaults to 1h ago) when
        // unset. format_rfc3339_millis emits a 'Z' suffix, so no '+'
        // to percent-encode in the path.
        let path = if start > 0 {
            format!("/api/history/period/{}", format_rfc3339_millis(start))
        } else {
            "/api/history/period".to_string()
        };
        let mut req = self.http.get(format!("{base}{path}")).bearer_auth(&token);
        // reqwest percent-encodes query values, so the timestamp colons
        // and the comma-joined ids are escaped correctly.
        let mut query: Vec<(&str, String)> = Vec::new();
        if !entity_ids.is_empty() {
            query.push(("filter_entity_id", entity_ids.join(",")));
        }
        if end > 0 {
            query.push(("end_time", format_rfc3339_millis(end)));
        }
        // Valueless flags: HA treats presence as true.
        if minimal_response {
            query.push(("minimal_response", String::new()));
        }
        if significant_changes_only {
            query.push(("significant_changes_only", String::new()));
        }
        if !query.is_empty() {
            req = req.query(&query);
        }
        let raw: Vec<Vec<Value>> = req
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("home assistant history: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("home assistant history parse: {e}")))?;
        Ok(parse_history(raw))
    }
}

/// One entity's history timeline.
pub struct HistorySeries {
    pub entity_id: String,
    pub points: Vec<HistoryPoint>,
}

pub struct HistoryPoint {
    pub state: String,
    pub at: i64,
    /// Attributes JSON; "{}" for HA's trimmed points (minimal_response
    /// emits attributes only on the first point + attribute changes).
    pub attributes_json: String,
}

/// Pure core of `history`: HA returns a list of per-entity lists; each
/// element is a state snapshot. The first element of each list carries
/// `entity_id` + full attributes; trimmed elements (minimal_response)
/// carry only `state` + `last_changed`. Deletes/empties are dropped.
pub fn parse_history(raw: Vec<Vec<Value>>) -> Vec<HistorySeries> {
    raw.into_iter()
        .filter_map(|series| {
            let entity_id = series
                .iter()
                .find_map(|p| p.get("entity_id").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            if entity_id.is_empty() {
                return None;
            }
            let points = series
                .into_iter()
                .map(|p| {
                    let state = p.get("state").and_then(Value::as_str).unwrap_or("").to_string();
                    // HA uses last_changed on history points; fall back
                    // to last_updated if a build differs.
                    let at = p
                        .get("last_changed")
                        .or_else(|| p.get("last_updated"))
                        .and_then(Value::as_str)
                        .map(parse_rfc3339_millis)
                        .unwrap_or(0);
                    let attributes_json = match p.get("attributes") {
                        Some(a) if !a.is_null() => a.to_string(),
                        _ => "{}".to_string(),
                    };
                    HistoryPoint { state, at, attributes_json }
                })
                .collect();
            Some(HistorySeries { entity_id, points })
        })
        .collect()
}

/// HA identifiers embedded in a request path (service/domain names,
/// config kinds, object ids) are slugs — lowercase, digits, underscore.
/// Refusing anything else keeps a capnp caller from steering the path
/// ("light/../..", "automation/config/../secrets").
fn check_slug(s: &str, what: &str) -> Result<(), capnp::Error> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(capnp::Error::failed(format!("homeassistant.v1: invalid {what} {s:?}")));
    }
    Ok(())
}

fn check_service_name(s: &str) -> Result<(), capnp::Error> {
    check_slug(s, "service name")
}

// --- Filters + the /api/states -> change feed core ---

/// The domain/entityIds filter shared by getStates, changesSince, and
/// watch scopes. Empty fields mean "no filter"; both ANDed.
/// `state_changes_only` additionally drops attribute-only change
/// events (meaningful to changesSince/watch; getStates ignores it) —
/// serde-defaulted so watch scopes persisted before the field existed
/// reload as "all events", their original behavior.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub struct EntityFilter {
    pub domain: String,
    pub entity_ids: Vec<String>,
    #[serde(default)]
    pub state_changes_only: bool,
}

impl EntityFilter {
    pub fn matches(&self, s: &HaState) -> bool {
        self.matches_id(&s.entity_id)
    }

    /// The id-level half of the filter (domain + entity ids) — enough
    /// to test a push event's relevance without a full HaState.
    pub fn matches_id(&self, entity_id: &str) -> bool {
        (self.domain.is_empty() || entity_id.split('.').next() == Some(self.domain.as_str()))
            && (self.entity_ids.is_empty() || self.entity_ids.iter().any(|id| id == entity_id))
    }
}

/// A change ready to write into the capnp `ChangeEvent` struct.
pub struct ChangeData {
    /// True: the state value changed. False: attributes-only update.
    pub state_changed: bool,
    pub at: i64,
    pub state: HaState,
}

/// Pure core of changesSince: keep filtered entities updated after
/// `since`, oldest-first (capped at `limit`), and compute the next
/// cursor (max last_updated kept, or `since` when nothing is newer).
/// The value-vs-attributes distinction falls out of HA's timestamps:
/// last_changed advances only when the state VALUE does. With
/// `state_changes_only`, attribute-only events are dropped — they
/// don't advance the cursor, so they're re-examined (and re-skipped)
/// next drain, which stays lossless for the events that matter.
pub fn parse_changes(
    states: Vec<HaState>,
    since: i64,
    limit: u32,
    filter: &EntityFilter,
) -> (Vec<ChangeData>, i64) {
    let mut kept: Vec<ChangeData> = states
        .into_iter()
        .filter(|s| filter.matches(s))
        .filter_map(|s| {
            let at = s.last_updated_millis();
            if at <= since {
                return None;
            }
            let state_changed = s.last_changed_millis() >= at;
            if filter.state_changes_only && !state_changed {
                return None;
            }
            Some(ChangeData { state_changed, at, state: s })
        })
        .collect();
    kept.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.state.entity_id.cmp(&b.state.entity_id)));
    kept.truncate(limit as usize);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// Unix millis -> RFC3339 UTC ("2026-07-14T01:23:45Z"), for the history
/// window bounds HA expects in the request URL. The 'Z' suffix keeps
/// the string free of the '+' that would need percent-encoding in a
/// path segment. Sub-second precision is dropped — a history window
/// boundary doesn't need it. Inverse of parse_rfc3339_millis.
pub fn format_rfc3339_millis(millis: i64) -> String {
    let mut days = millis.div_euclid(86_400_000);
    let secs_of_day = millis.rem_euclid(86_400_000) / 1000;
    let (hour, min, sec) = (secs_of_day / 3600, (secs_of_day % 3600) / 60, secs_of_day % 60);
    // civil_from_days (Howard Hinnant), the inverse of the days-from-
    // civil used in parsing.
    days += 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = days - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = year + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// RFC3339 -> unix millis, zero on garbage. HA timestamps carry
/// microseconds ("2026-07-14T01:23:45.678901+00:00"); unlike the memos
/// bridge's second-granularity original, the fraction is kept to the
/// millisecond — many entities update within one second, and a cursor
/// coarser than the data loses events. The UTC offset is honored.
pub fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
    };
    let year = parse(0, 4).unwrap_or(0);
    let month = parse(5, 7).unwrap_or(0);
    let day = parse(8, 10).unwrap_or(0);
    let hour = parse(11, 13).unwrap_or(0);
    let min = parse(14, 16).unwrap_or(0);
    let sec = parse(17, 19).unwrap_or(0);
    // Days-from-civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let mut millis = (days * 86400 + hour * 3600 + min * 60 + sec) * 1000;

    // Fractional seconds: take the first three digits after '.'.
    let mut i = 19;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let mut frac = 0i64;
        let mut digits = 0;
        while let Some(d) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
            if digits < 3 {
                frac = frac * 10 + (d - b'0') as i64;
                digits += 1;
            }
            i += 1;
        }
        for _ in digits..3 {
            frac *= 10;
        }
        millis += frac;
    }
    // Offset: 'Z' or ±HH:MM (subtract to get UTC).
    match bytes.get(i) {
        Some(&b'+') | Some(&b'-') if bytes.len() >= i + 6 => {
            let sign = if bytes[i] == b'+' { 1 } else { -1 };
            let oh = parse(i + 1, i + 3).unwrap_or(0);
            let om = parse(i + 4, i + 6).unwrap_or(0);
            millis -= sign * (oh * 60 + om) * 60_000;
        }
        _ => {} // 'Z', nothing, or junk — treat as UTC
    }
    millis
}

/// Drop ANSI escape sequences (`ESC [ … letter`), which the Supervisor's
/// journal-backed log keeps.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' && it.peek() == Some(&'[') {
            it.next();
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// What the fake HA does with one request.
    enum Reply {
        Json(u16, &'static str),
        /// Accept and never answer (HA mid-shutdown).
        Hang,
        /// Close without a response (HA gone).
        Drop,
    }

    /// A one-request-per-connection HTTP fake: `route(path, nth call to
    /// that path)` picks the reply; every path requested is recorded.
    async fn fake_http<F>(route: F) -> (HaClient, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, usize) -> Reply + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let (seen2, route) = (seen.clone(), Arc::new(route));
        let counts = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (seen, route, counts) = (seen2.clone(), route.clone(), counts.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    seen.lock().unwrap().push(path.clone());
                    let nth = {
                        let mut c = counts.lock().unwrap();
                        let e = c.entry(path.clone()).or_default();
                        *e += 1;
                        *e
                    };
                    match route(&path, nth) {
                        Reply::Json(code, body) => {
                            let resp = format!(
                                "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\n\
                                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                        Reply::Hang => tokio::time::sleep(Duration::from_secs(30)).await,
                        Reply::Drop => {}
                    }
                });
            }
        });
        let cfg =
            Rc::new(RefCell::new(Config { base_url: format!("http://{addr}"), token: "t".into() }));
        (HaClient::new(cfg).unwrap(), seen)
    }

    const VALID: Reply = Reply::Json(200, r#"{"result":"valid","errors":null}"#);

    #[tokio::test]
    async fn restart_returns_once_ha_goes_quiet() {
        for going_down in [|| Reply::Hang, || Reply::Drop, || Reply::Json(504, "{}")] {
            let (ha, seen) = fake_http(move |p, _| match p {
                "/api/config/core/check_config" => VALID,
                _ => going_down(),
            })
            .await;
            ha.power("restart").await.unwrap();
            let seen = seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                ["/api/config/core/check_config", "/api/services/homeassistant/restart"]
            );
        }
    }

    #[tokio::test]
    async fn restart_refuses_a_broken_config_and_ha_refusals() {
        let (ha, seen) = fake_http(|p, _| match p {
            "/api/config/core/check_config" => {
                Reply::Json(200, r#"{"result":"invalid","errors":"bad yaml at line 3"}"#)
            }
            _ => Reply::Json(200, "[]"),
        })
        .await;
        let e = ha.power("restart").await.unwrap_err().to_string();
        assert!(e.contains("bad yaml at line 3"), "{e}");
        assert_eq!(seen.lock().unwrap().len(), 1, "no restart sent");

        let (ha, _) = fake_http(|p, _| match p {
            "/api/config/core/check_config" => VALID,
            _ => Reply::Json(401, r#"{"message":"Unauthorized"}"#),
        })
        .await;
        let e = ha.power("restart").await.unwrap_err().to_string();
        assert!(e.contains("401"), "{e}");
    }

    #[tokio::test]
    async fn wait_back_needs_down_then_up() {
        // Up twice, down three probes, then up again.
        let (ha, _) = fake_http(|_, nth| match nth {
            1 | 2 => Reply::Json(200, r#"{"message":"API running."}"#),
            3..=5 => Reply::Drop,
            _ => Reply::Json(200, r#"{"message":"API running."}"#),
        })
        .await;
        ha.wait_back().await.unwrap();

        // Never went down: the restart didn't happen.
        let (ha, _) = fake_http(|_, _| Reply::Json(200, "{}")).await;
        let e = ha.wait_back().await.unwrap_err().to_string();
        assert!(e.contains("still up"), "{e}");

        // Went down and stayed down.
        let probes = Arc::new(AtomicUsize::new(0));
        let p2 = probes.clone();
        let (ha, _) = fake_http(move |_, _| {
            p2.fetch_add(1, Ordering::SeqCst);
            Reply::Json(502, "{}")
        })
        .await;
        let e = ha.wait_back().await.unwrap_err().to_string();
        assert!(e.contains("not back"), "{e}");
        assert!(probes.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn strip_ansi_drops_colour_codes_only() {
        let s = "\u{1b}[31m2026-10-25 04:00:01.002 ERROR (MainThread) [x] boom\u{1b}[0m\nplain";
        assert_eq!(strip_ansi(s), "2026-10-25 04:00:01.002 ERROR (MainThread) [x] boom\nplain");
    }

    fn st(entity_id: &str, changed: &str, updated: &str) -> HaState {
        HaState {
            entity_id: entity_id.into(),
            state: "on".into(),
            attributes: serde_json::json!({}),
            last_changed: changed.into(),
            last_updated: updated.into(),
        }
    }

    #[test]
    fn rfc3339_keeps_millis_and_offset() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00+00:00"), 0);
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:01.5Z"), 1_500);
        // HA's usual shape: microseconds + explicit UTC offset.
        assert_eq!(parse_rfc3339_millis("1970-01-02T00:00:00.123456+00:00"), 86_400_000 + 123);
        // Non-UTC offset normalizes to UTC.
        assert_eq!(parse_rfc3339_millis("1970-01-01T02:00:00+02:00"), 0);
        assert_eq!(parse_rfc3339_millis("1969-12-31T22:00:00-02:00"), 0);
        // Garbage -> 0, never a panic.
        assert_eq!(parse_rfc3339_millis(""), 0);
        assert_eq!(parse_rfc3339_millis("not a date"), 0);
        // Sub-second cursor separation — the reason this parser exists.
        let a = parse_rfc3339_millis("2026-07-14T10:00:00.250+00:00");
        let b = parse_rfc3339_millis("2026-07-14T10:00:00.750+00:00");
        assert!(b > a);
    }

    #[test]
    fn format_rfc3339_round_trips() {
        // Second-granular: format then parse is identity at the second.
        for s in [
            "1970-01-01T00:00:00Z",
            "2026-07-14T10:00:00Z",
            "2000-02-29T23:59:59Z", // leap day
            "2026-12-31T00:00:00Z",
        ] {
            let millis = parse_rfc3339_millis(s);
            assert_eq!(format_rfc3339_millis(millis), s, "round-trip {s}");
        }
        // Sub-second input is truncated (window bounds don't need it).
        assert_eq!(
            format_rfc3339_millis(parse_rfc3339_millis("2026-07-14T10:00:00.750Z")),
            "2026-07-14T10:00:00Z"
        );
        // The URL form carries no '+' to percent-encode in a path.
        assert!(!format_rfc3339_millis(1_800_000_000_000).contains('+'));
    }

    #[test]
    fn parse_history_extracts_series_and_trims() {
        // HA shape: a list per entity; first point has entity_id +
        // attributes, trimmed points (minimal_response) carry only
        // state + last_changed.
        let raw = serde_json::from_str::<Vec<Vec<serde_json::Value>>>(
            r#"[
              [
                {"entity_id":"binary_sensor.door","state":"off",
                 "last_changed":"2026-07-14T09:00:00Z",
                 "attributes":{"friendly_name":"Front Door"}},
                {"state":"on","last_changed":"2026-07-14T09:05:00Z"}
              ],
              [
                {"entity_id":"sensor.temp","state":"21.0",
                 "last_changed":"2026-07-14T09:00:00Z","attributes":{}}
              ],
              []
            ]"#,
        )
        .unwrap();
        let series = parse_history(raw);
        // Empty inner list dropped; two series kept.
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].entity_id, "binary_sensor.door");
        assert_eq!(series[0].points.len(), 2);
        assert_eq!(series[0].points[0].state, "off");
        assert_eq!(series[0].points[0].at, parse_rfc3339_millis("2026-07-14T09:00:00Z"));
        // First point keeps attributes…
        assert!(series[0].points[0].attributes_json.contains("Front Door"));
        // …trimmed point has none.
        assert_eq!(series[0].points[1].state, "on");
        assert_eq!(series[0].points[1].attributes_json, "{}");
        assert_eq!(series[1].entity_id, "sensor.temp");
    }

    #[test]
    fn parse_changes_filters_orders_and_classifies() {
        let t1 = "2026-07-14T10:00:01+00:00";
        let t2 = "2026-07-14T10:00:02+00:00";
        let t3 = "2026-07-14T10:00:03+00:00";
        let states = vec![
            // attributes-only: value changed at t1, updated again at t3
            st("light.kitchen", t1, t3),
            // value change at t2
            st("sensor.door", t2, t2),
            // too old
            st("sensor.old", t1, t1),
        ];
        let since = parse_rfc3339_millis(t1);
        let (changes, next) = parse_changes(states, since, 100, &EntityFilter::default());
        let ids: Vec<&str> = changes.iter().map(|c| c.state.entity_id.as_str()).collect();
        assert_eq!(ids, ["sensor.door", "light.kitchen"]);
        assert!(changes[0].state_changed);
        assert!(!changes[1].state_changed);
        assert_eq!(next, parse_rfc3339_millis(t3));
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(vec![], next, 100, &EntityFilter::default());
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    #[test]
    fn parse_changes_truncates_at_limit_and_advances_cursor_to_kept_max() {
        let states = vec![
            st("a.x", "2026-01-01T00:00:01Z", "2026-01-01T00:00:01Z"),
            st("b.x", "2026-01-01T00:00:02Z", "2026-01-01T00:00:02Z"),
            st("c.x", "2026-01-01T00:00:03Z", "2026-01-01T00:00:03Z"),
        ];
        let (changes, next) = parse_changes(states, 0, 2, &EntityFilter::default());
        // Oldest-first, capped at 2; the cursor stops at the last KEPT
        // event so the next drain picks up c.x — no lost changes.
        let ids: Vec<&str> = changes.iter().map(|c| c.state.entity_id.as_str()).collect();
        assert_eq!(ids, ["a.x", "b.x"]);
        assert_eq!(next, parse_rfc3339_millis("2026-01-01T00:00:02Z"));
    }

    #[test]
    fn state_changes_only_drops_attribute_churn() {
        let t1 = "2026-07-14T10:00:01+00:00";
        let t2 = "2026-07-14T10:00:02+00:00";
        let t3 = "2026-07-14T10:00:03+00:00";
        let states = vec![
            // attribute-only churn: value changed at t1, attrs at t3
            st("media_player.tv", t1, t3),
            // a real state change at t2
            st("binary_sensor.door", t2, t2),
        ];
        let filter = EntityFilter { state_changes_only: true, ..Default::default() };
        let (changes, next) = parse_changes(states.clone(), 0, 100, &filter);
        let ids: Vec<&str> = changes.iter().map(|c| c.state.entity_id.as_str()).collect();
        assert_eq!(ids, ["binary_sensor.door"]);
        // The cursor stops at the kept event, NOT the skipped attribute
        // event — the churn is re-examined (and re-skipped) next drain.
        assert_eq!(next, parse_rfc3339_millis(t2));
        // Pure attribute churn past the cursor: no events, cursor holds
        // (this is what keeps a stateChangesOnly watch from firing).
        let (none, held) = parse_changes(states, next, 100, &filter);
        assert!(none.is_empty());
        assert_eq!(held, next);
    }

    #[test]
    fn entity_filter_scope_reloads_without_the_new_field() {
        // Watch scopes persisted before stateChangesOnly existed must
        // reload as "all events" (their original behavior).
        let old: EntityFilter =
            serde_json::from_str(r#"{"domain":"light","entity_ids":[]}"#).unwrap();
        assert!(!old.state_changes_only);
    }

    #[test]
    fn entity_filter_domain_and_ids_are_anded() {
        let s = st("light.kitchen", "2026-01-01T00:00:01Z", "2026-01-01T00:00:01Z");
        let all = EntityFilter::default();
        assert!(all.matches(&s));
        let dom = EntityFilter { domain: "light".into(), ..Default::default() };
        assert!(dom.matches(&s));
        let wrong_dom = EntityFilter { domain: "sensor".into(), ..Default::default() };
        assert!(!wrong_dom.matches(&s));
        let ids = EntityFilter { entity_ids: vec!["light.kitchen".into()], ..Default::default() };
        assert!(ids.matches(&s));
        let both_wrong_id = EntityFilter {
            domain: "light".into(),
            entity_ids: vec!["light.hall".into()],
            ..Default::default()
        };
        assert!(!both_wrong_id.matches(&s));
    }

    #[test]
    fn service_names_are_slugs_only() {
        assert!(check_service_name("turn_on").is_ok());
        assert!(check_service_name("light").is_ok());
        assert!(check_service_name("set_hvac_mode2").is_ok());
        assert!(check_service_name("").is_err());
        assert!(check_service_name("Turn_On").is_err());
        assert!(check_service_name("../admin").is_err());
        assert!(check_service_name("turn on").is_err());
    }

    #[test]
    fn config_slugs_reject_path_steering() {
        // The kinds/ids that go into /api/config/<kind>/config/<id>.
        assert!(check_slug("automation", "config kind").is_ok());
        assert!(check_slug("input_boolean", "config kind").is_ok());
        // Numeric automation ids (HA's timestamp ids) are valid slugs.
        assert!(check_slug("1689345600123", "object id").is_ok());
        assert!(check_slug("my_morning_routine", "object id").is_ok());
        // Traversal / separators / case can't steer the path.
        assert!(check_slug("../secrets", "object id").is_err());
        assert!(check_slug("a/b", "object id").is_err());
        assert!(check_slug("Automation", "config kind").is_err());
        assert!(check_slug("", "config kind").is_err());
    }

    #[test]
    fn base_url_normalizes() {
        assert_eq!(
            normalize_base_url("http://192.168.1.10:8123/").unwrap(),
            "http://192.168.1.10:8123"
        );
        assert_eq!(normalize_base_url("https://x.ui.nabu.casa").unwrap(), "https://x.ui.nabu.casa");
        assert_eq!(normalize_base_url("http://ha.lan:8123/api/").unwrap(), "http://ha.lan:8123");
        assert!(normalize_base_url("192.168.1.10:8123").is_err());
        assert!(normalize_base_url("ftp://x").is_err());
        assert!(normalize_base_url("https://").is_err());
    }
}
