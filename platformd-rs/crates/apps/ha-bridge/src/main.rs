// ha-bridge — capnp homeassistant.v1 <-> a remote Home Assistant.
//
// Home Assistant itself does not run here (and can't usefully: its job
// is ambient LAN authority — multicast discovery, UDP, USB radios —
// which the empty-netns sandbox exists to deny). The user's HA-OS box
// stays where the devices are; this grain is the trust terminus for
// reaching it, on the LLM-provider pattern: the base URL + long-lived
// access token are entered through the grain's own web UI, live only
// in this grain's private state, and every outbound call rides the
// per-grain egress proxy (audited; host-restricted by the manifest).
//
// Two jobs:
//
//   serve capnp homeassistant.v1 grain sessions, translating calls
//   to HA's REST API (states/services/history/stored-config) and its
//   WebSocket API (registries + Lovelace dashboards — surfaces REST
//   simply doesn't have; see ws.rs); and gate mutations by the
//   session's rights, frozen at handshake (`write` unlocks
//   callService and dashboard edits; `admin` — which `write` doesn't
//   imply — unlocks what can break the house: dashboard create/delete,
//   integration and registry administration, HACS, restarting HA), so
//   a `read` grant is a genuinely look-don't-touch view of the house.
//
// Events are cursor-polled from /api/states (every entity carries
// last_updated), the silverbullet drain model: changesSince is an
// idempotent drain, watch is the durable-Trigger machinery from
// darude_runtime::watch. While the grain is awake, WS push
// subscriptions (state_changed / lovelace_updated) poke the pollers
// for near-instant fires — acceleration only; the poll contract is
// the source of truth. Entity removal is not observable through
// changesSince (the row just stops appearing) — same caveat as the
// listing-poll bridges.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod homeassistant_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/homeassistant_v1_capnp.rs"));
}
use homeassistant_v1_capnp::homeassistant_v1;
const HOMEASSISTANT_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/homeassistant-v1.schema.bin"));
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

mod admin;
mod areas;
mod config_ui;
mod dashboards;
mod ha;
mod hacs;
mod logs;
mod registry;
mod stats;
mod ws;

use dashboards::DashStore;
use ha::{EntityFilter, HaClient, HaState};
use ws::WsClient;

/// How often the durable-watch poller probes /api/states while the
/// grain is awake. The push subscription (state_changed events) cuts
/// typical latency to near-zero; this is the lossless fallback.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How often the dashboard watcher re-hashes watched dashboards. Same
/// split: lovelace_updated pushes make it instant; the poll catches
/// what a dropped connection (or the grain being asleep) missed.
const DASH_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How often the subscription manager reconciles push subscriptions
/// against the live watch sets.
const SUBS_SYNC_INTERVAL: Duration = Duration::from_secs(3);
/// Min gap between event-driven pokes of the state poller — a chatty
/// house can't turn the push feed into a REST drain storm; anything
/// throttled here is caught by the POLL_INTERVAL fallback anyway.
const POKE_THROTTLE_MILLIS: i64 = 1000;
/// Max change events returned per changesSince / fired watch poll.
const CHANGES_LIMIT: u32 = 200;
/// getStates result cap: default when the request says 0, and hard max.
const DEFAULT_STATES_LIMIT: u32 = 500;
const HARD_STATES_LIMIT: u32 = 2000;

/// Durable subscriptions: the scope is the frozen entity filter, so a
/// watch on `binary_sensor` isn't woken by every thermostat tick.
type Watches = WatchSet<EntityFilter>;

/// Durable dashboard watches. The scope carries the last seen content
/// hash — the probe re-fetches and compares, so change detection
/// survives restarts and missed events (the hash IS the cursor, in
/// spirit; the i64 cursor is just the fire timestamp).
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct DashWatchScope {
    url_path: String,
    hash: String,
}

type DashWatches = WatchSet<DashWatchScope>;

/// Durable template watches, same shape: the scope carries the last
/// rendered result; the probe re-renders (REST) and compares.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct TemplateWatchScope {
    template: String,
    last: String,
}

type TemplateWatches = WatchSet<TemplateWatchScope>;

/// One homeassistant.v1 capability. `can_write`/`is_admin` are frozen
/// from the grant's rights at session-handshake time.
struct HaBridge {
    client: Rc<HaClient>,
    ws: Rc<WsClient>,
    dash: Rc<DashStore>,
    can_write: bool,
    /// `admin` (or owner): anything that can break the house —
    /// integration options, enable/disable/reload, registry edits,
    /// HACS installs, restarting HA, creating/deleting dashboards. Not
    /// implied by `write`.
    is_admin: bool,
    watches: Watches,
    dash_watches: DashWatches,
    template_watches: TemplateWatches,
}

impl HaBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        require_write(self.can_write)
    }

    fn require_admin(&self) -> Result<(), capnp::Error> {
        if self.is_admin {
            Ok(())
        } else {
            Err(capnp::Error::failed(
                "homeassistant.v1: this needs the `admin` right (not implied by `write`)".into(),
            ))
        }
    }
}

fn set_text_list(mut list: capnp::text_list::Builder<'_>, items: &[String]) {
    for (i, s) in items.iter().enumerate() {
        list.set(i as u32, s);
    }
}

/// Services that take Home Assistant or its host down.
fn is_power_service(domain: &str, service: &str) -> bool {
    matches!(
        (domain, service),
        ("homeassistant", "restart" | "stop") | ("hassio", "host_reboot" | "host_shutdown")
    )
}

fn require_write(can_write: bool) -> Result<(), capnp::Error> {
    if can_write {
        Ok(())
    } else {
        Err(capnp::Error::failed(
            "homeassistant.v1: this cap is read-only (grant lacks `write`)".into(),
        ))
    }
}

fn write_state(
    src: &HaState,
    omit_attributes: bool,
    mut dest: homeassistant_v1::entity_state::Builder,
) {
    dest.set_entity_id(&src.entity_id);
    dest.set_state(&src.state);
    dest.set_friendly_name(src.friendly_name());
    // friendlyName is lifted out separately, so omitting attributes
    // still leaves the human label — only the unbounded blob is dropped.
    let attrs = if omit_attributes { "{}".to_string() } else { src.attributes.to_string() };
    dest.set_attributes_json(&attrs);
    dest.set_last_changed_millis(src.last_changed_millis());
    dest.set_last_updated_millis(src.last_updated_millis());
}

fn read_filter(
    domain: capnp::text::Reader<'_>,
    ids: capnp::text_list::Reader<'_>,
    state_changes_only: bool,
) -> Result<EntityFilter, capnp::Error> {
    let domain = domain.to_str()?.to_string();
    let mut entity_ids = Vec::with_capacity(ids.len() as usize);
    for id in ids.iter() {
        entity_ids.push(id?.to_str()?.to_string());
    }
    Ok(EntityFilter { domain, entity_ids, state_changes_only })
}

impl homeassistant_v1::Server for HaBridge {
    fn info(
        &mut self,
        _params: homeassistant_v1::InfoParams,
        mut results: homeassistant_v1::InfoResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let info = client.info().await?;
            let mut out = results.get().init_info();
            out.set_version(&info.version);
            out.set_location_name(&info.location_name);
            out.set_time_zone(&info.time_zone);
            Ok(())
        })
    }

    fn list_areas(
        &mut self,
        _params: homeassistant_v1::ListAreasParams,
        mut results: homeassistant_v1::ListAreasResults,
    ) -> Promise<(), capnp::Error> {
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let areas = registry::fetch_areas(&ws).await?;
            let mut out = results.get().init_areas(areas.len() as u32);
            for (i, a) in areas.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&a.id);
                b.set_name(&a.name);
                b.set_floor_id(&a.floor_id);
                let mut ids = b.init_entity_ids(a.entity_ids.len() as u32);
                for (j, e) in a.entity_ids.iter().enumerate() {
                    ids.set(j as u32, e.as_str());
                }
            }
            Ok(())
        })
    }

    fn list_floors(
        &mut self,
        _params: homeassistant_v1::ListFloorsParams,
        mut results: homeassistant_v1::ListFloorsResults,
    ) -> Promise<(), capnp::Error> {
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let floors = registry::fetch_floors(&ws).await?;
            let mut out = results.get().init_floors(floors.len() as u32);
            for (i, f) in floors.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&f.id);
                b.set_name(&f.name);
                b.set_level(f.level);
            }
            Ok(())
        })
    }

    fn list_devices(
        &mut self,
        params: homeassistant_v1::ListDevicesParams,
        mut results: homeassistant_v1::ListDevicesResults,
    ) -> Promise<(), capnp::Error> {
        let (entry, only_empty) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_config_entry_id()?.to_str()?.to_string(),
                p.get_only_empty(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let devices = registry::fetch_devices(&ws, &entry, only_empty).await?;
            let mut out = results.get().init_devices(devices.len() as u32);
            for (i, d) in devices.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&d.id);
                b.set_name(&d.name);
                b.set_manufacturer(&d.manufacturer);
                b.set_model(&d.model);
                b.set_area_id(&d.area_id);
                b.set_entity_count(d.entity_count);
                let mut ce = b.reborrow().init_config_entries(d.config_entries.len() as u32);
                for (j, c) in d.config_entries.iter().enumerate() {
                    ce.set(j as u32, c);
                }
                let mut ids = b.init_identifiers(d.identifiers.len() as u32);
                for (j, c) in d.identifiers.iter().enumerate() {
                    ids.set(j as u32, c);
                }
            }
            Ok(())
        })
    }

    fn list_entities(
        &mut self,
        params: homeassistant_v1::ListEntitiesParams,
        mut results: homeassistant_v1::ListEntitiesResults,
    ) -> Promise<(), capnp::Error> {
        let query = pry!((|| {
            let req = params.get()?.get_req()?;
            Ok::<_, capnp::Error>(registry::EntityQuery {
                domain: req.get_domain()?.to_str()?.to_string(),
                area: req.get_area()?.to_str()?.to_string(),
                include_disabled: req.get_include_disabled(),
            })
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let entities = registry::fetch_entities(&ws).await?;
            // The area-name resolution needs the area registry — only
            // pay for it when the query filters by area.
            let areas =
                if query.area.is_empty() { Vec::new() } else { registry::fetch_areas(&ws).await? };
            let entries = registry::filter_entities(entities, &query, &areas)
                .map_err(|e| capnp::Error::failed(format!("homeassistant.v1: {e}")))?;
            let mut out = results.get().init_entries(entries.len() as u32);
            for (i, e) in entries.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_entity_id(&e.entity_id);
                b.set_name(&e.name);
                b.set_device_id(&e.device_id);
                b.set_area_id(&e.area_id);
                b.set_disabled(e.disabled);
                b.set_hidden(e.hidden);
                b.set_category(&e.category);
                let mut labels = b.init_labels(e.labels.len() as u32);
                for (j, l) in e.labels.iter().enumerate() {
                    labels.set(j as u32, l.as_str());
                }
            }
            Ok(())
        })
    }

    fn list_labels(
        &mut self,
        _params: homeassistant_v1::ListLabelsParams,
        mut results: homeassistant_v1::ListLabelsResults,
    ) -> Promise<(), capnp::Error> {
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let labels = registry::fetch_labels(&ws).await?;
            let mut out = results.get().init_labels(labels.len() as u32);
            for (i, l) in labels.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&l.id);
                b.set_name(&l.name);
            }
            Ok(())
        })
    }

    fn list_services(
        &mut self,
        _params: homeassistant_v1::ListServicesParams,
        mut results: homeassistant_v1::ListServicesResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let domains = client.services().await?;
            let mut out = results.get().init_domains(domains.len() as u32);
            for (i, (domain, services)) in domains.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_domain(domain);
                let mut list = b.init_services(services.len() as u32);
                for (j, s) in services.iter().enumerate() {
                    list.set(j as u32, s.as_str());
                }
            }
            Ok(())
        })
    }

    fn get_states(
        &mut self,
        params: homeassistant_v1::GetStatesParams,
        mut results: homeassistant_v1::GetStatesResults,
    ) -> Promise<(), capnp::Error> {
        let (filter, area, limit, omit_attrs) = pry!((|| {
            let req = params.get()?.get_req()?;
            let filter = read_filter(req.get_domain()?, req.get_entity_ids()?, false)?;
            let area = req.get_area()?.to_str()?.to_string();
            let limit = match req.get_limit() {
                0 => DEFAULT_STATES_LIMIT,
                n => n.min(HARD_STATES_LIMIT),
            };
            Ok::<_, capnp::Error>((filter, area, limit, req.get_omit_attributes()))
        })());
        let client = self.client.clone();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let mut states = client.states().await?;
            states.retain(|s| filter.matches(s));
            // The area filter needs the registry (WebSocket calls) —
            // only pay for it when asked.
            if !area.is_empty() {
                let areas = registry::fetch_areas(&ws).await?;
                let hit = areas
                    .iter()
                    .find(|a| a.id == area || a.name.eq_ignore_ascii_case(&area))
                    .ok_or_else(|| {
                        capnp::Error::failed(format!("homeassistant.v1: no area {area:?}"))
                    })?;
                // entity_ids comes back sorted from the registry join.
                states.retain(|s| hit.entity_ids.binary_search(&s.entity_id).is_ok());
            }
            states.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
            let truncated = states.len() > limit as usize;
            states.truncate(limit as usize);
            let mut out = results.get().init_resp();
            out.set_truncated(truncated);
            let mut list = out.init_states(states.len() as u32);
            for (i, s) in states.iter().enumerate() {
                write_state(s, omit_attrs, list.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn changes_since(
        &mut self,
        params: homeassistant_v1::ChangesSinceParams,
        mut results: homeassistant_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let (since, limit, filter) = pry!((|| {
            let req = params.get()?.get_req()?;
            let filter = read_filter(
                req.get_domain()?,
                req.get_entity_ids()?,
                req.get_state_changes_only(),
            )?;
            let limit = match req.get_limit() {
                0 => CHANGES_LIMIT,
                n => n.min(CHANGES_LIMIT),
            };
            Ok::<_, capnp::Error>((req.get_since_millis(), limit, filter))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let states = client.states().await?;
            let (changes, next) = ha::parse_changes(states, since, limit, &filter);
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut b = list.reborrow().get(i as u32);
                    b.set_kind(if c.state_changed {
                        homeassistant_v1::EventKind::StateChanged
                    } else {
                        homeassistant_v1::EventKind::AttributesChanged
                    });
                    write_state(&c.state, false, b.init_state());
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: homeassistant_v1::WatchParams,
        mut results: homeassistant_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, filter, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let filter = read_filter(
                req.get_domain()?,
                req.get_entity_ids()?,
                req.get_state_changes_only(),
            )?;
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((req.get_since_millis(), filter, hook))
        })());
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token
            // (the caretaker forwards save() to the Sink, which returns
            // its wakeup policy), persists the row, and keeps the live
            // wrapper firing until the next handshake upgrades it to
            // the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, filter, cursor).await?;
            let watch_cap: homeassistant_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }

    fn call_service(
        &mut self,
        params: homeassistant_v1::CallServiceParams,
        mut results: homeassistant_v1::CallServiceResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (domain, service, entity_ids, data) = pry!((|| {
            let req = params.get()?.get_req()?;
            let domain = req.get_domain()?.to_str()?.to_string();
            let service = req.get_service()?.to_str()?.to_string();
            let ids = req.get_entity_ids()?;
            let mut entity_ids = Vec::with_capacity(ids.len() as usize);
            for id in ids.iter() {
                entity_ids.push(id?.to_str()?.to_string());
            }
            let data_src = req.get_data_json()?.to_str()?;
            let data = if data_src.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(data_src)
                    .map_err(|e| capnp::Error::failed(format!("dataJson: {e}")))?
            };
            Ok::<_, capnp::Error>((domain, service, entity_ids, data))
        })());
        // Taking HA (or its host) down needs `admin`, like everything
        // else that can break the house.
        if is_power_service(&domain, &service) {
            pry!(self.require_admin());
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            // HA answers these only as it goes down; see HaClient::power.
            if domain == "homeassistant" && matches!(service.as_str(), "restart" | "stop") {
                client.power(&service).await?;
                results.get().init_resp().init_changed(0);
                return Ok(());
            }
            let changed = client.call_service(&domain, &service, &entity_ids, data).await?;
            let mut out = results.get().init_resp().init_changed(changed.len() as u32);
            for (i, s) in changed.iter().enumerate() {
                write_state(s, false, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn describe_service(
        &mut self,
        params: homeassistant_v1::DescribeServiceParams,
        mut results: homeassistant_v1::DescribeServiceResults,
    ) -> Promise<(), capnp::Error> {
        let (domain, service) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_domain()?.to_str()?.to_string(),
                p.get_service()?.to_str()?.to_string(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let (description, fields_json) = client.describe_service(&domain, &service).await?;
            let mut out = results.get();
            out.set_description(&description);
            out.set_fields_json(&fields_json);
            Ok(())
        })
    }

    fn history(
        &mut self,
        params: homeassistant_v1::HistoryParams,
        mut results: homeassistant_v1::HistoryResults,
    ) -> Promise<(), capnp::Error> {
        let (entity_ids, start, end, minimal, significant) = pry!((|| {
            let req = params.get()?.get_req()?;
            let ids = req.get_entity_ids()?;
            let mut entity_ids = Vec::with_capacity(ids.len() as usize);
            for id in ids.iter() {
                entity_ids.push(id?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((
                entity_ids,
                req.get_start_millis(),
                req.get_end_millis(),
                req.get_minimal_response(),
                req.get_significant_changes_only(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let series = client.history(&entity_ids, start, end, minimal, significant).await?;
            let mut list = results.get().init_resp().init_series(series.len() as u32);
            for (i, s) in series.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_entity_id(&s.entity_id);
                let mut points = b.init_points(s.points.len() as u32);
                for (j, p) in s.points.iter().enumerate() {
                    let mut pb = points.reborrow().get(j as u32);
                    pb.set_state(&p.state);
                    pb.set_at_millis(p.at);
                    pb.set_attributes_json(&p.attributes_json);
                }
            }
            Ok(())
        })
    }

    fn render_template(
        &mut self,
        params: homeassistant_v1::RenderTemplateParams,
        mut results: homeassistant_v1::RenderTemplateResults,
    ) -> Promise<(), capnp::Error> {
        let template = pry!(pry!(pry!(params.get()).get_template()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move {
            let result = client.render_template(&template).await?;
            results.get().set_result(&result);
            Ok(())
        })
    }

    fn read_config(
        &mut self,
        params: homeassistant_v1::ReadConfigParams,
        mut results: homeassistant_v1::ReadConfigResults,
    ) -> Promise<(), capnp::Error> {
        let (kind, object_id) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_kind()?.to_str()?.to_string(),
                p.get_object_id()?.to_str()?.to_string(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let config_json = client.read_config(&kind, &object_id).await?;
            results.get().set_config_json(&config_json);
            Ok(())
        })
    }

    fn write_config(
        &mut self,
        params: homeassistant_v1::WriteConfigParams,
        _results: homeassistant_v1::WriteConfigResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (kind, object_id, config_json) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_kind()?.to_str()?.to_string(),
                p.get_object_id()?.to_str()?.to_string(),
                p.get_config_json()?.to_str()?.to_string(),
            ))
        })());
        let client = self.client.clone();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            // Automations get a pre-flight through HA's own validator
            // (WebSocket validate_config) — a bad trigger fails here
            // with HA's error message instead of at platform reload.
            // Best-effort: an unreachable WS never blocks the write.
            if kind == "automation" {
                validate_automation(&ws, &config_json).await?;
            }
            client.write_config(&kind, &object_id, &config_json).await
        })
    }

    fn delete_config(
        &mut self,
        params: homeassistant_v1::DeleteConfigParams,
        _results: homeassistant_v1::DeleteConfigResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (kind, object_id) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_kind()?.to_str()?.to_string(),
                p.get_object_id()?.to_str()?.to_string(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move { client.delete_config(&kind, &object_id).await })
    }

    fn list_dashboards(
        &mut self,
        _params: homeassistant_v1::ListDashboardsParams,
        mut results: homeassistant_v1::ListDashboardsResults,
    ) -> Promise<(), capnp::Error> {
        let dash = self.dash.clone();
        Promise::from_future(async move {
            let rows = dash.list().await?;
            let mut out = results.get().init_dashboards(rows.len() as u32);
            for (i, d) in rows.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_url_path(&d.url_path);
                b.set_title(&d.title);
                b.set_icon(&d.icon);
                b.set_mode(match d.mode.as_str() {
                    "yaml" => homeassistant_v1::DashboardMode::Yaml,
                    "auto" => homeassistant_v1::DashboardMode::AutoGenerated,
                    _ => homeassistant_v1::DashboardMode::Storage,
                });
                b.set_require_admin(d.require_admin);
                b.set_show_in_sidebar(d.show_in_sidebar);
            }
            Ok(())
        })
    }

    fn list_resources(
        &mut self,
        _params: homeassistant_v1::ListResourcesParams,
        mut results: homeassistant_v1::ListResourcesResults,
    ) -> Promise<(), capnp::Error> {
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let raw = ws
                .command("lovelace/resources", serde_json::json!({"type": "lovelace/resources"}))
                .await?;
            let rows = raw.as_array().cloned().unwrap_or_default();
            let mut out = results.get().init_resources(rows.len() as u32);
            for (i, r) in rows.iter().enumerate() {
                let get = |k: &str| r.get(k).and_then(serde_json::Value::as_str).unwrap_or("");
                let mut b = out.reborrow().get(i as u32);
                b.set_url(get("url"));
                b.set_kind(get("type"));
            }
            Ok(())
        })
    }

    fn dashboard(
        &mut self,
        params: homeassistant_v1::DashboardParams,
        mut results: homeassistant_v1::DashboardResults,
    ) -> Promise<(), capnp::Error> {
        let url_path = pry!(pry!(pry!(params.get()).get_url_path()).to_str()).to_string();
        // The stem check doubles as the url-path validity check.
        pry!(dashboards::snapshot_stem(&url_path)
            .map_err(|e| capnp::Error::failed(format!("homeassistant.v1: {e}"))));
        let cap: homeassistant_v1::dashboard::Client = capnp_rpc::new_client(DashboardImpl {
            dash: self.dash.clone(),
            ws: self.ws.clone(),
            url_path,
            can_write: self.can_write,
        });
        results.get().set_dashboard(cap);
        Promise::ok(())
    }

    fn create_dashboard(
        &mut self,
        params: homeassistant_v1::CreateDashboardParams,
        _results: homeassistant_v1::CreateDashboardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (url_path, title, icon, require_admin, show_in_sidebar) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_url_path()?.to_str()?.to_string(),
                p.get_title()?.to_str()?.to_string(),
                p.get_icon()?.to_str()?.to_string(),
                p.get_require_admin(),
                p.get_show_in_sidebar(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let mut req = serde_json::json!({
                "type": "lovelace/dashboards/create",
                "url_path": url_path,
                "title": title,
                "mode": "storage",
                "require_admin": require_admin,
                "show_in_sidebar": show_in_sidebar,
            });
            if !icon.is_empty() {
                req["icon"] = serde_json::json!(icon);
            }
            ws.command("lovelace/dashboards/create", req).await?;
            Ok(())
        })
    }

    fn delete_dashboard(
        &mut self,
        params: homeassistant_v1::DeleteDashboardParams,
        _results: homeassistant_v1::DeleteDashboardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let url_path = pry!(pry!(pry!(params.get()).get_url_path()).to_str()).to_string();
        if url_path.is_empty() {
            return Promise::err(capnp::Error::failed(
                "homeassistant.v1: the default dashboard cannot be deleted".into(),
            ));
        }
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let id = dashboard_id(&ws, &url_path).await?;
            ws.command(
                "lovelace/dashboards/delete",
                serde_json::json!({ "type": "lovelace/dashboards/delete", "dashboard_id": id }),
            )
            .await?;
            Ok(())
        })
    }

    fn statistics(
        &mut self,
        params: homeassistant_v1::StatisticsParams,
        mut results: homeassistant_v1::StatisticsResults,
    ) -> Promise<(), capnp::Error> {
        let (ids, start, end, period) = pry!((|| {
            let req = params.get()?.get_req()?;
            let raw_ids = req.get_statistic_ids()?;
            let mut ids = Vec::with_capacity(raw_ids.len() as usize);
            for id in raw_ids.iter() {
                ids.push(id?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((
                ids,
                req.get_start_millis(),
                req.get_end_millis(),
                req.get_period()?.to_str()?.to_string(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let series = stats::fetch_statistics(&ws, &ids, start, end, &period).await?;
            let mut out = results.get().init_resp().init_series(series.len() as u32);
            for (i, s) in series.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_statistic_id(&s.statistic_id);
                let mut points = b.init_points(s.points.len() as u32);
                for (j, p) in s.points.iter().enumerate() {
                    let mut pb = points.reborrow().get(j as u32);
                    pb.set_start_millis(p.start_millis);
                    pb.set_end_millis(p.end_millis);
                    pb.set_stats_json(&p.stats_json);
                }
            }
            Ok(())
        })
    }

    fn watch_dashboard(
        &mut self,
        params: homeassistant_v1::WatchDashboardParams,
        mut results: homeassistant_v1::WatchDashboardResults,
    ) -> Promise<(), capnp::Error> {
        let (url_path, notify_hook) = pry!((|| {
            let p = params.get()?;
            let url_path = p.get_url_path()?.to_str()?.to_string();
            dashboards::snapshot_stem(&url_path)
                .map_err(|e| capnp::Error::failed(format!("homeassistant.v1: {e}")))?;
            let hook = p
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((url_path, hook))
        })());
        let dash = self.dash.clone();
        let dash_watches = self.dash_watches.clone();
        Promise::from_future(async move {
            // Baseline hash NOW: the watch fires on the next change,
            // not on what the dashboard already is. "" = no stored
            // config (auto-generated) — taking control fires too.
            let hash = dash
                .fetch(&url_path)
                .await?
                .as_ref()
                .map(dashboards::hash_config)
                .unwrap_or_default();
            let scope = DashWatchScope { url_path, hash };
            let tok = dash_watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: homeassistant_v1::watch::Client =
                capnp_rpc::new_client(DashWatchImpl { token: tok, watches: dash_watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }

    fn error_log(
        &mut self,
        params: homeassistant_v1::ErrorLogParams,
        mut results: homeassistant_v1::ErrorLogResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (q, raw) = pry!((|| {
            let req = params.get()?.get_req()?;
            let q = logs::Query::new(
                req.get_min_level()?.to_str()?,
                req.get_contains()?.to_str()?,
                req.get_limit(),
            )?;
            Ok::<_, capnp::Error>((q, req.get_raw()))
        })());
        let (client, ws) = (self.client.clone(), self.ws.clone());
        Promise::from_future(async move {
            if raw {
                let (matched, recs) = logs::raw_records(&client.error_log().await?, &q);
                let mut resp = results.get().init_resp();
                resp.set_matched(matched as u32);
                let mut out = resp.init_raw_records(recs.len() as u32);
                for (i, r) in recs.iter().enumerate() {
                    out.set(i as u32, r);
                }
                return Ok(());
            }
            let (matched, entries) = logs::system_log(&ws, &q).await?;
            let mut resp = results.get().init_resp();
            resp.set_matched(matched as u32);
            let mut out = resp.init_entries(entries.len() as u32);
            for (i, e) in entries.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_level(&e.level);
                b.set_logger(&e.logger);
                b.set_source(&e.source);
                b.set_count(e.count);
                b.set_first_millis(e.first_millis);
                b.set_last_millis(e.last_millis);
                b.set_exception(&e.exception);
                let mut msgs = b.init_messages(e.messages.len() as u32);
                for (j, m) in e.messages.iter().enumerate() {
                    msgs.set(j as u32, m);
                }
            }
            Ok(())
        })
    }

    fn create_area(
        &mut self,
        params: homeassistant_v1::CreateAreaParams,
        mut results: homeassistant_v1::CreateAreaResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (name, fields) = pry!(params.get().and_then(|p| -> capnp::Result<(String, String)> {
            Ok((p.get_name()?.to_str()?.to_string(), p.get_fields_json()?.to_str()?.to_string()))
        }));
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let area = areas::create_area(&ws, &name, &fields).await?;
            results.get().set_area_json(area.to_string());
            Ok(())
        })
    }

    fn update_area(
        &mut self,
        params: homeassistant_v1::UpdateAreaParams,
        mut results: homeassistant_v1::UpdateAreaResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (id, changes) = pry!(params.get().and_then(|p| -> capnp::Result<(String, String)> {
            Ok((
                p.get_area_id()?.to_str()?.to_string(),
                p.get_changes_json()?.to_str()?.to_string(),
            ))
        }));
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (area, previous) = areas::update_area(&ws, &id, &changes).await?;
            let mut r = results.get();
            r.set_area_json(area.to_string());
            r.set_previous_json(previous.to_string());
            Ok(())
        })
    }

    fn delete_area(
        &mut self,
        params: homeassistant_v1::DeleteAreaParams,
        mut results: homeassistant_v1::DeleteAreaResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_area_id()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let d = areas::delete_area(&ws, &id).await?;
            let mut r = results.get();
            r.set_area_json(d.area.to_string());
            set_text_list(r.reborrow().init_device_ids(d.device_ids.len() as u32), &d.device_ids);
            set_text_list(r.init_entity_ids(d.entity_ids.len() as u32), &d.entity_ids);
            Ok(())
        })
    }

    fn create_floor(
        &mut self,
        params: homeassistant_v1::CreateFloorParams,
        mut results: homeassistant_v1::CreateFloorResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (name, fields) = pry!(params.get().and_then(|p| -> capnp::Result<(String, String)> {
            Ok((p.get_name()?.to_str()?.to_string(), p.get_fields_json()?.to_str()?.to_string()))
        }));
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let floor = areas::create_floor(&ws, &name, &fields).await?;
            results.get().set_floor_json(floor.to_string());
            Ok(())
        })
    }

    fn update_floor(
        &mut self,
        params: homeassistant_v1::UpdateFloorParams,
        mut results: homeassistant_v1::UpdateFloorResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (id, changes) = pry!(params.get().and_then(|p| -> capnp::Result<(String, String)> {
            Ok((
                p.get_floor_id()?.to_str()?.to_string(),
                p.get_changes_json()?.to_str()?.to_string(),
            ))
        }));
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (floor, previous) = areas::update_floor(&ws, &id, &changes).await?;
            let mut r = results.get();
            r.set_floor_json(floor.to_string());
            r.set_previous_json(previous.to_string());
            Ok(())
        })
    }

    fn delete_floor(
        &mut self,
        params: homeassistant_v1::DeleteFloorParams,
        mut results: homeassistant_v1::DeleteFloorResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_floor_id()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (floor, area_ids) = areas::delete_floor(&ws, &id).await?;
            let mut r = results.get();
            r.set_floor_json(floor.to_string());
            set_text_list(r.init_area_ids(area_ids.len() as u32), &area_ids);
            Ok(())
        })
    }

    fn restart_home_assistant(
        &mut self,
        params: homeassistant_v1::RestartHomeAssistantParams,
        mut results: homeassistant_v1::RestartHomeAssistantResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let wait = pry!(params.get()).get_wait_until_back();
        let client = self.client.clone();
        Promise::from_future(async move {
            client.power("restart").await?;
            let status = if wait {
                let secs = client.wait_back().await?;
                format!("restarted — Home Assistant answered again after {secs}s")
            } else {
                "restarting — Home Assistant is going down; it's usually back within a minute \
                 or two (pass waitUntilBack to wait for it)"
                    .to_string()
            };
            results.get().set_status(&status);
            Ok(())
        })
    }

    fn hacs_list(
        &mut self,
        params: homeassistant_v1::HacsListParams,
        mut results: homeassistant_v1::HacsListResults,
    ) -> Promise<(), capnp::Error> {
        let (category, installed_only, query, limit) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_category()?.to_str()?.to_string(),
                p.get_installed_only(),
                p.get_query()?.to_str()?.to_string(),
                p.get_limit() as usize,
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (repos, total) = hacs::list(&ws, &category, installed_only, &query, limit).await?;
            let mut r = results.get();
            r.set_total(total as u32);
            let mut out = r.init_repositories(repos.len() as u32);
            for (i, repo) in repos.iter().enumerate() {
                set_hacs_repo(out.reborrow().get(i as u32), repo);
            }
            Ok(())
        })
    }

    fn hacs_repository(
        &mut self,
        params: homeassistant_v1::HacsRepositoryParams,
        mut results: homeassistant_v1::HacsRepositoryResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_repository_id()).to_str()).to_string();
        let refresh = p.get_refresh();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (repo, releases) = hacs::repository(&ws, &id, refresh).await?;
            let mut r = results.get();
            set_hacs_repo(r.reborrow().init_repository(), &repo);
            let mut out = r.init_releases(releases.len() as u32);
            for (i, rel) in releases.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_tag(&rel.tag);
                b.set_name(&rel.name);
                b.set_published_at(&rel.published_at);
                b.set_prerelease(rel.prerelease);
            }
            Ok(())
        })
    }

    fn hacs_install(
        &mut self,
        params: homeassistant_v1::HacsInstallParams,
        mut results: homeassistant_v1::HacsInstallResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (id, version) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_repository_id()?.to_str()?.to_string(),
                p.get_version()?.to_str()?.to_string(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (repo, f) = hacs::install(&ws, &id, &version).await?;
            let mut r = results.get();
            set_hacs_repo(r.reborrow().init_repository(), &repo);
            r.set_restart_required(f.restart_required);
            r.set_note(&f.note);
            Ok(())
        })
    }

    fn hacs_uninstall(
        &mut self,
        params: homeassistant_v1::HacsUninstallParams,
        mut results: homeassistant_v1::HacsUninstallResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_repository_id()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (repo, f) = hacs::uninstall(&ws, &id).await?;
            let mut r = results.get();
            set_hacs_repo(r.reborrow().init_repository(), &repo);
            r.set_restart_required(f.restart_required);
            r.set_note(&f.note);
            Ok(())
        })
    }

    fn hacs_add_repository(
        &mut self,
        params: homeassistant_v1::HacsAddRepositoryParams,
        mut results: homeassistant_v1::HacsAddRepositoryResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (url, category) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_url()?.to_str()?.to_string(),
                p.get_category()?.to_str()?.to_string(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let repo = hacs::add_repository(&ws, &url, &category).await?;
            set_hacs_repo(results.get().init_repository(), &repo);
            Ok(())
        })
    }

    fn hacs_remove_repository(
        &mut self,
        params: homeassistant_v1::HacsRemoveRepositoryParams,
        _results: homeassistant_v1::HacsRemoveRepositoryResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_repository_id()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move { hacs::remove_repository(&ws, &id).await })
    }

    fn list_integrations(
        &mut self,
        params: homeassistant_v1::ListIntegrationsParams,
        mut results: homeassistant_v1::ListIntegrationsResults,
    ) -> Promise<(), capnp::Error> {
        let domain = pry!(pry!(pry!(params.get()).get_domain()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let list = admin::list_integrations(&ws, &domain).await?;
            let mut out = results.get().init_integrations(list.len() as u32);
            for (i, e) in list.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_entry_id(&e.entry_id);
                b.set_domain(&e.domain);
                b.set_title(&e.title);
                b.set_state(&e.state);
                b.set_reason(&e.reason);
                b.set_disabled_by(&e.disabled_by);
                b.set_supports_options(e.supports_options);
                b.set_source(&e.source);
            }
            Ok(())
        })
    }

    fn get_entity(
        &mut self,
        params: homeassistant_v1::GetEntityParams,
        mut results: homeassistant_v1::GetEntityResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_entity_id()).to_str()).to_string();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let entry = admin::get_entity(&ws, &id).await?;
            results.get().set_entry_json(entry.to_string());
            Ok(())
        })
    }

    fn start_options_flow(
        &mut self,
        params: homeassistant_v1::StartOptionsFlowParams,
        mut results: homeassistant_v1::StartOptionsFlowResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_entry_id()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move {
            let step = admin::start_options_flow(&client, &id).await?;
            write_flow_step(results.get().init_step(), &step);
            Ok(())
        })
    }

    fn submit_options_step(
        &mut self,
        params: homeassistant_v1::SubmitOptionsStepParams,
        mut results: homeassistant_v1::SubmitOptionsStepResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (flow_id, input) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_flow_id()?.to_str()?.to_string(),
                p.get_input_json()?.to_str()?.to_string(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let step = admin::submit_options_step(&client, &flow_id, &input).await?;
            write_flow_step(results.get().init_step(), &step);
            Ok(())
        })
    }

    fn abort_flow(
        &mut self,
        params: homeassistant_v1::AbortFlowParams,
        _results: homeassistant_v1::AbortFlowResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let flow_id = pry!(pry!(pry!(params.get()).get_flow_id()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move { admin::abort_flow(&client, &flow_id).await })
    }

    fn set_integration_disabled(
        &mut self,
        params: homeassistant_v1::SetIntegrationDisabledParams,
        mut results: homeassistant_v1::SetIntegrationDisabledResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_entry_id()).to_str()).to_string();
        let disabled = p.get_disabled();
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let restart = admin::set_integration_disabled(&ws, &id, disabled).await?;
            results.get().set_require_restart(restart);
            Ok(())
        })
    }

    fn reload_integration(
        &mut self,
        params: homeassistant_v1::ReloadIntegrationParams,
        mut results: homeassistant_v1::ReloadIntegrationResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let id = pry!(pry!(pry!(params.get()).get_entry_id()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move {
            let restart = admin::reload_integration(&client, &id).await?;
            results.get().set_require_restart(restart);
            Ok(())
        })
    }

    fn update_entity(
        &mut self,
        params: homeassistant_v1::UpdateEntityParams,
        mut results: homeassistant_v1::UpdateEntityResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (id, changes) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_entity_id()?.to_str()?.to_string(),
                p.get_changes_json()?.to_str()?.to_string(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (entry, previous) = admin::update_entity(&ws, &id, &changes).await?;
            let mut r = results.get();
            r.set_entry_json(entry.to_string());
            r.set_previous_json(previous.to_string());
            Ok(())
        })
    }

    fn remove_devices(
        &mut self,
        params: homeassistant_v1::RemoveDevicesParams,
        mut results: homeassistant_v1::RemoveDevicesResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (ids, entry, include) = pry!((|| {
            let p = params.get()?;
            let mut ids = Vec::new();
            for id in p.get_device_ids()?.iter() {
                ids.push(id?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((
                ids,
                p.get_config_entry_id()?.to_str()?.to_string(),
                p.get_include_with_entities(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (removed, failed) = admin::remove_devices(&ws, &ids, &entry, include).await?;
            tracing::info!(
                removed = removed.len(),
                failed = failed.len(),
                "homeassistant: removeDevices"
            );
            let mut r = results.get();
            set_text_list(r.reborrow().init_removed(removed.len() as u32), &removed);
            let mut out = r.init_failed(failed.len() as u32);
            for (i, (id, why)) in failed.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_device_id(id);
                b.set_reason(why);
            }
            Ok(())
        })
    }

    fn remove_entities(
        &mut self,
        params: homeassistant_v1::RemoveEntitiesParams,
        mut results: homeassistant_v1::RemoveEntitiesResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (ids, include_enabled) = pry!((|| {
            let p = params.get()?;
            let mut ids = Vec::new();
            for id in p.get_entity_ids()?.iter() {
                ids.push(id?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((ids, p.get_include_enabled()))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (removed, failed) = admin::remove_entities(&ws, &ids, include_enabled).await?;
            tracing::info!(
                removed = removed.len(),
                failed = failed.len(),
                "homeassistant: removeEntities"
            );
            let mut r = results.get();
            set_text_list(r.reborrow().init_removed(removed.len() as u32), &removed);
            let mut out = r.init_failed(failed.len() as u32);
            for (i, (id, why)) in failed.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_entity_id(id);
                b.set_reason(why);
            }
            Ok(())
        })
    }

    fn update_device(
        &mut self,
        params: homeassistant_v1::UpdateDeviceParams,
        mut results: homeassistant_v1::UpdateDeviceResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_admin());
        let (id, changes) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_device_id()?.to_str()?.to_string(),
                p.get_changes_json()?.to_str()?.to_string(),
            ))
        })());
        let ws = self.ws.clone();
        Promise::from_future(async move {
            let (device, previous) = admin::update_device(&ws, &id, &changes).await?;
            let mut r = results.get();
            r.set_device_json(device.to_string());
            r.set_previous_json(previous.to_string());
            Ok(())
        })
    }

    fn watch_template(
        &mut self,
        params: homeassistant_v1::WatchTemplateParams,
        mut results: homeassistant_v1::WatchTemplateResults,
    ) -> Promise<(), capnp::Error> {
        let (template, notify_hook) = pry!((|| {
            let p = params.get()?;
            let template = p.get_template()?.to_str()?.to_string();
            if template.is_empty() {
                return Err(capnp::Error::failed(
                    "homeassistant.v1: watchTemplate needs a template".into(),
                ));
            }
            let hook = p
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((template, hook))
        })());
        let client = self.client.clone();
        let template_watches = self.template_watches.clone();
        Promise::from_future(async move {
            // Baseline render NOW — a template that doesn't render
            // fails registration with HA's error, not a warn-loop
            // later.
            let last = client.render_template(&template).await?;
            let scope = TemplateWatchScope { template, last };
            let tok = template_watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: homeassistant_v1::watch::Client =
                capnp_rpc::new_client(TemplateWatchImpl { token: tok, watches: template_watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// Pre-flight an automation definition through HA's validate_config.
/// Accepts both the classic singular keys (trigger/condition/action)
/// and the 2024.10+ plural spelling. Fails the write only when HA
/// says a part is invalid; a broken/unavailable WS fails open — the
/// REST write is the actual operation, validation is a courtesy.
async fn validate_automation(ws: &Rc<WsClient>, config_json: &str) -> Result<(), capnp::Error> {
    // Unparseable JSON is write_config's error to report, not ours.
    let Ok(body) = serde_json::from_str::<serde_json::Value>(config_json) else {
        return Ok(());
    };
    let mut req = serde_json::json!({ "type": "validate_config" });
    let mut any = false;
    for (singular, plural) in
        [("trigger", "triggers"), ("condition", "conditions"), ("action", "actions")]
    {
        if let Some(v) = body.get(singular).or_else(|| body.get(plural)) {
            req[singular] = v.clone();
            any = true;
        }
    }
    if !any {
        return Ok(());
    }
    let result = match ws.command("validate_config", req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("ha-bridge: validate_config skipped: {}", e.extra);
            return Ok(());
        }
    };
    let problems = invalid_parts(&result);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(capnp::Error::failed(format!(
            "homeassistant.v1: automation failed HA validation — {}",
            problems.join("; ")
        )))
    }
}

/// Pure core of validate_automation: HA answers per-part
/// `{trigger: {valid, error}, …}`; collect the invalid ones.
fn invalid_parts(result: &serde_json::Value) -> Vec<String> {
    ["trigger", "condition", "action"]
        .iter()
        .filter_map(|key| {
            let part = result.get(key)?;
            if part.get("valid").and_then(serde_json::Value::as_bool) == Some(false) {
                let msg =
                    part.get("error").and_then(serde_json::Value::as_str).unwrap_or("invalid");
                Some(format!("{key}: {msg}"))
            } else {
                None
            }
        })
        .collect()
}

/// Resolve a url_path to its dashboards-collection id (the delete/
/// update commands address by id, not path).
async fn dashboard_id(ws: &Rc<WsClient>, url_path: &str) -> Result<String, capnp::Error> {
    let raw = ws
        .command(
            "lovelace/dashboards/list",
            serde_json::json!({"type": "lovelace/dashboards/list"}),
        )
        .await?;
    raw.as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r.get("url_path").and_then(serde_json::Value::as_str) == Some(url_path))
        })
        .and_then(|r| r.get("id").and_then(serde_json::Value::as_str))
        .map(String::from)
        .ok_or_else(|| capnp::Error::failed(format!("homeassistant.v1: no dashboard {url_path:?}")))
}

/// One dashboard, held as a capability — the attenuation seam: this
/// cap can touch its own urlPath and nothing else. Write rights are
/// inherited from the minting session.
struct DashboardImpl {
    dash: Rc<DashStore>,
    ws: Rc<WsClient>,
    url_path: String,
    can_write: bool,
}

impl homeassistant_v1::dashboard::Server for DashboardImpl {
    fn get(
        &mut self,
        params: homeassistant_v1::dashboard::GetParams,
        mut results: homeassistant_v1::dashboard::GetResults,
    ) -> Promise<(), capnp::Error> {
        let summary = pry!(params.get()).get_summary();
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let config = dash.fetch_required(&url_path).await?;
            let mut out = results.get();
            out.set_hash(dashboards::hash_config(&config));
            let body = if summary { dashboards::summarize(&config) } else { config };
            out.set_config_json(body.to_string());
            Ok(())
        })
    }

    fn save(
        &mut self,
        params: homeassistant_v1::dashboard::SaveParams,
        mut results: homeassistant_v1::dashboard::SaveResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let (config_json, expected_hash, force) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_config_json()?.to_str()?.to_string(),
                p.get_expected_hash()?.to_str()?.to_string(),
                p.get_force(),
            ))
        })());
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let hash = dash.save(&url_path, &config_json, &expected_hash, force).await?;
            results.get().set_hash(&hash);
            Ok(())
        })
    }

    fn add_card(
        &mut self,
        params: homeassistant_v1::dashboard::AddCardParams,
        mut results: homeassistant_v1::dashboard::AddCardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let (view, section, card, position, expected_hash) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_view()?.to_str()?.to_string(),
                p.get_section(),
                parse_card(p.get_card_json()?.to_str()?)?,
                p.get_position(),
                p.get_expected_hash()?.to_str()?.to_string(),
            ))
        })());
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let landed = Rc::new(std::cell::Cell::new(0u32));
            let landed2 = landed.clone();
            let hash = dash
                .mutate(&url_path, "addCard", &expected_hash, move |cfg| {
                    let at = dashboards::add_card(cfg, &view, section, card, position)?;
                    landed2.set(at as u32);
                    Ok(())
                })
                .await?;
            let mut out = results.get();
            out.set_hash(&hash);
            out.set_index(landed.get());
            Ok(())
        })
    }

    fn update_card(
        &mut self,
        params: homeassistant_v1::dashboard::UpdateCardParams,
        mut results: homeassistant_v1::dashboard::UpdateCardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let (view, section, card_index, card, expected_hash) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_view()?.to_str()?.to_string(),
                p.get_section(),
                p.get_card(),
                parse_card(p.get_card_json()?.to_str()?)?,
                p.get_expected_hash()?.to_str()?.to_string(),
            ))
        })());
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let hash = dash
                .mutate(&url_path, "updateCard", &expected_hash, move |cfg| {
                    dashboards::update_card(cfg, &view, section, card_index as usize, card)
                })
                .await?;
            results.get().set_hash(&hash);
            Ok(())
        })
    }

    fn remove_card(
        &mut self,
        params: homeassistant_v1::dashboard::RemoveCardParams,
        mut results: homeassistant_v1::dashboard::RemoveCardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let (view, section, card_index, expected_hash) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_view()?.to_str()?.to_string(),
                p.get_section(),
                p.get_card(),
                p.get_expected_hash()?.to_str()?.to_string(),
            ))
        })());
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let hash = dash
                .mutate(&url_path, "removeCard", &expected_hash, move |cfg| {
                    dashboards::remove_card(cfg, &view, section, card_index as usize)
                })
                .await?;
            results.get().set_hash(&hash);
            Ok(())
        })
    }

    fn move_card(
        &mut self,
        params: homeassistant_v1::dashboard::MoveCardParams,
        mut results: homeassistant_v1::dashboard::MoveCardResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let (view, section, card_index, to_view, to_section, position, expected_hash) =
            pry!((|| {
                let p = params.get()?;
                Ok::<_, capnp::Error>((
                    p.get_view()?.to_str()?.to_string(),
                    p.get_section(),
                    p.get_card(),
                    p.get_to_view()?.to_str()?.to_string(),
                    p.get_to_section(),
                    p.get_position(),
                    p.get_expected_hash()?.to_str()?.to_string(),
                ))
            })());
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let hash = dash
                .mutate(&url_path, "moveCard", &expected_hash, move |cfg| {
                    dashboards::move_card(
                        cfg,
                        &view,
                        section,
                        card_index as usize,
                        &to_view,
                        to_section,
                        position,
                    )
                })
                .await?;
            results.get().set_hash(&hash);
            Ok(())
        })
    }

    fn revert(
        &mut self,
        _params: homeassistant_v1::dashboard::RevertParams,
        mut results: homeassistant_v1::dashboard::RevertResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        let dash = self.dash.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let hash = dash.revert(&url_path).await?;
            results.get().set_hash(&hash);
            Ok(())
        })
    }

    fn set_meta(
        &mut self,
        params: homeassistant_v1::dashboard::SetMetaParams,
        _results: homeassistant_v1::dashboard::SetMetaResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require_write(self.can_write));
        if self.url_path.is_empty() {
            return Promise::err(capnp::Error::failed(
                "homeassistant.v1: the default dashboard has no sidebar entry to edit".into(),
            ));
        }
        let (title, icon, require_admin, show_in_sidebar) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                p.get_title()?.to_str()?.to_string(),
                p.get_icon()?.to_str()?.to_string(),
                p.get_require_admin(),
                p.get_show_in_sidebar(),
            ))
        })());
        let ws = self.ws.clone();
        let url_path = self.url_path.clone();
        Promise::from_future(async move {
            let id = dashboard_id(&ws, &url_path).await?;
            let mut req = serde_json::json!({
                "type": "lovelace/dashboards/update",
                "dashboard_id": id,
                "title": title,
                "require_admin": require_admin,
                "show_in_sidebar": show_in_sidebar,
            });
            if !icon.is_empty() {
                req["icon"] = serde_json::json!(icon);
            }
            ws.command("lovelace/dashboards/update", req).await?;
            Ok(())
        })
    }
}

fn parse_card(card_json: &str) -> Result<serde_json::Value, capnp::Error> {
    serde_json::from_str(card_json)
        .map_err(|e| capnp::Error::failed(format!("homeassistant.v1: cardJson: {e}")))
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved
/// Trigger and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl homeassistant_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: homeassistant_v1::watch::StopParams,
        _results: homeassistant_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Same, for `watchDashboard` rows.
struct DashWatchImpl {
    token: String,
    watches: DashWatches,
}

impl homeassistant_v1::watch::Server for DashWatchImpl {
    fn stop(
        &mut self,
        _params: homeassistant_v1::watch::StopParams,
        _results: homeassistant_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Same, for `watchTemplate` rows.
struct TemplateWatchImpl {
    token: String,
    watches: TemplateWatches,
}

impl homeassistant_v1::watch::Server for TemplateWatchImpl {
    fn stop(
        &mut self,
        _params: homeassistant_v1::watch::StopParams,
        _results: homeassistant_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

// --- The push-event pump ---
//
// Push never replaces the polls — it pokes them. The two pure
// predicates below decide whether an incoming event is relevant to
// any live watch (so unrelated chatter costs nothing), and the
// manager task keeps the WS subscriptions in step with whether any
// watches exist at all (so an idle grain holds no event stream).

/// Does a state_changed event (its `event` object) warrant poking the
/// state poller? Any watch whose filter matches the entity — honoring
/// stateChangesOnly against the event's old/new state values.
fn state_event_pokes(scopes: &[EntityFilter], ev: &serde_json::Value) -> bool {
    let Some(data) = ev.get("data") else { return false };
    let Some(entity_id) = data.get("entity_id").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let state_of = |key: &str| {
        data.get(key)
            .and_then(|s| s.get("state"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    // An entity appearing or disappearing counts as a value change.
    let value_changed = match (state_of("old_state"), state_of("new_state")) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    };
    scopes.iter().any(|s| s.matches_id(entity_id) && (!s.state_changes_only || value_changed))
}

/// Does a lovelace_updated event name a watched dashboard? The event's
/// url_path is null for the default dashboard — our "" spelling.
fn dash_event_pokes(scopes: &[DashWatchScope], ev: &serde_json::Value) -> bool {
    let url = ev
        .get("data")
        .and_then(|d| d.get("url_path"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    scopes.iter().any(|s| s.url_path == url)
}

/// Keep the WS event subscriptions in step with the watch sets:
/// subscribe when the first watch appears, unsubscribe when the last
/// stops; one streaming render_template subscription per distinct
/// watched template. Relevant events poke the matching poll loop
/// (state pokes throttled — the poll fallback catches anything
/// suppressed).
async fn subscription_manager(
    ws: Rc<WsClient>,
    watches: Watches,
    dash_watches: DashWatches,
    template_watches: TemplateWatches,
    state_poke: Rc<tokio::sync::Notify>,
    dash_poke: Rc<tokio::sync::Notify>,
    template_poke: Rc<tokio::sync::Notify>,
) {
    let mut state_sub: Option<u64> = None;
    let mut dash_sub: Option<u64> = None;
    let mut template_subs: std::collections::HashMap<String, u64> =
        std::collections::HashMap::new();
    loop {
        tokio::time::sleep(SUBS_SYNC_INTERVAL).await;

        if !watches.is_empty() && state_sub.is_none() {
            let watches = watches.clone();
            let poke = state_poke.clone();
            let last = std::cell::Cell::new(0i64);
            state_sub = Some(ws.subscribe_events(
                "state_changed",
                Rc::new(move |ev| {
                    if state_event_pokes(&watches.scopes(), ev) {
                        let now = now_millis();
                        if now - last.get() >= POKE_THROTTLE_MILLIS {
                            last.set(now);
                            poke.notify_one();
                        }
                    }
                }),
            ));
        } else if watches.is_empty() {
            if let Some(key) = state_sub.take() {
                ws.unsubscribe(key);
            }
        }

        if !dash_watches.is_empty() && dash_sub.is_none() {
            let dash_watches = dash_watches.clone();
            let poke = dash_poke.clone();
            dash_sub = Some(ws.subscribe_events(
                "lovelace_updated",
                Rc::new(move |ev| {
                    if dash_event_pokes(&dash_watches.scopes(), ev) {
                        poke.notify_one();
                    }
                }),
            ));
        } else if dash_watches.is_empty() {
            if let Some(key) = dash_sub.take() {
                ws.unsubscribe(key);
            }
        }

        // Templates: HA streams re-renders per render_template
        // subscription, so these are per-distinct-template. The event
        // just pokes the probe — the probe's REST re-render is the
        // compare that decides whether anything fires.
        let want: std::collections::HashSet<String> =
            template_watches.scopes().into_iter().map(|s| s.template).collect();
        for template in want.iter() {
            if !template_subs.contains_key(template) {
                let poke = template_poke.clone();
                let key = ws.subscribe_raw(
                    serde_json::json!({ "type": "render_template", "template": template }),
                    Rc::new(move |_ev| poke.notify_one()),
                );
                template_subs.insert(template.clone(), key);
            }
        }
        template_subs.retain(|template, key| {
            if want.contains(template) {
                true
            } else {
                ws.unsubscribe(*key);
                false
            }
        });
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // The connection config is grain-private state: it comes only
        // from the state-dir files (set through the web UI, or seeded
        // once from init.dat) and lives in this grain alone.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        config_ui::seed_from_init(&state_dir);
        let initial = config_ui::load_persisted(&state_dir);
        if !initial.configured() {
            tracing::info!(
                "ha-bridge: not configured yet; set the base URL + token via the grain's web UI"
            );
        }
        let cfg: ha::SharedConfig = Rc::new(RefCell::new(initial));
        let client = Rc::new(HaClient::new(cfg.clone())?);
        // The WebSocket transport (registries + dashboards). Same
        // trust path as REST: the egress proxy from the injected env,
        // done as an explicit CONNECT since tungstenite won't read
        // proxy vars itself.
        let ws_client = WsClient::new(cfg.clone(), ws::proxy_from_env());
        let dash = DashStore::new(ws_client.clone(), &state_dir);

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed via Self.restore at the next handshake. The poller
        // probes /api/states per watch and fires on a cursor advance;
        // a state_changed push subscription (managed below) pokes it
        // for near-instant fires while the grain is awake.
        // Unconfigured/unreachable probes just log and retry — the
        // subscription outlives an HA outage.
        let watches: Watches =
            WatchSet::load("homeassistant.changed", darude_runtime::watch::default_run_dir());
        let state_poke = Rc::new(tokio::sync::Notify::new());
        {
            let client = client.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(watches.clone().poll_loop_poked(
                POLL_INTERVAL,
                state_poke.clone(),
                move |scope: EntityFilter, cursor| {
                    let client = client.clone();
                    let cfg = cfg.clone();
                    async move {
                        if !cfg.borrow().configured() {
                            return Ok(None); // quiet until the UI is filled in
                        }
                        let states = client.states().await.map_err(|e| anyhow!("{e}"))?;
                        let (changes, next) =
                            ha::parse_changes(states, cursor, CHANGES_LIMIT, &scope);
                        Ok((!changes.is_empty() && next > cursor).then(|| Hit::cursor(next)))
                    }
                },
            ));
        }

        // Dashboard watches: hash-probe per watched dashboard (its own
        // watches.json, hence the subdir), poked by lovelace_updated.
        let dash_watches: DashWatches = WatchSet::load(
            "homeassistant.dashboard.changed",
            darude_runtime::watch::default_run_dir().join("dashboards"),
        );
        let dash_poke = Rc::new(tokio::sync::Notify::new());
        {
            let dash = dash.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(dash_watches.clone().poll_loop_poked(
                DASH_POLL_INTERVAL,
                dash_poke.clone(),
                move |scope: DashWatchScope, _cursor| {
                    let dash = dash.clone();
                    let cfg = cfg.clone();
                    async move {
                        if !cfg.borrow().configured() {
                            return Ok(None);
                        }
                        let hash = dash
                            .fetch(&scope.url_path)
                            .await
                            .map_err(|e| anyhow!("{e}"))?
                            .as_ref()
                            .map(dashboards::hash_config)
                            .unwrap_or_default();
                        if hash == scope.hash {
                            return Ok(None);
                        }
                        let url_path = scope.url_path.clone();
                        let mut hit = Hit::cursor(now_millis()).with_extra("urlPath", &url_path);
                        hit.scope = Some(DashWatchScope { url_path, hash });
                        Ok(Some(hit))
                    }
                },
            ));
        }

        // Template watches: re-render (REST) and compare per watch,
        // poked by HA's streaming render_template subscription.
        let template_watches: TemplateWatches = WatchSet::load(
            "homeassistant.template.changed",
            darude_runtime::watch::default_run_dir().join("templates"),
        );
        let template_poke = Rc::new(tokio::sync::Notify::new());
        {
            let client = client.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(template_watches.clone().poll_loop_poked(
                DASH_POLL_INTERVAL,
                template_poke.clone(),
                move |scope: TemplateWatchScope, _cursor| {
                    let client = client.clone();
                    let cfg = cfg.clone();
                    async move {
                        if !cfg.borrow().configured() {
                            return Ok(None);
                        }
                        let now = client
                            .render_template(&scope.template)
                            .await
                            .map_err(|e| anyhow!("{e}"))?;
                        if now == scope.last {
                            return Ok(None);
                        }
                        let mut hit = Hit::cursor(now_millis());
                        hit.scope =
                            Some(TemplateWatchScope { template: scope.template, last: now });
                        Ok(Some(hit))
                    }
                },
            ));
        }

        // Keep the push subscriptions in step with the watch sets.
        tokio::task::spawn_local(subscription_manager(
            ws_client.clone(),
            watches.clone(),
            dash_watches.clone(),
            template_watches.clone(),
            state_poke,
            dash_poke,
            template_poke,
        ));

        let factory: darude_runtime::sessions::SessionFactory = {
            let client = client.clone();
            let ws_client = ws_client.clone();
            let dash = dash.clone();
            let watches = watches.clone();
            let dash_watches = dash_watches.clone();
            let template_watches = template_watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let client = client.clone();
                let ws_client = ws_client.clone();
                let dash = dash.clone();
                let watches = watches.clone();
                let dash_watches = dash_watches.clone();
                let template_watches = template_watches.clone();
                Box::pin(async move {
                    // The per-session facts: whether the grant's rights
                    // allow mutations (callService, dashboard edits),
                    // and whether they allow administration (`admin`,
                    // or owner). A `read`-only powerbox grant gets a
                    // look-don't-touch view of the house.
                    let can_write = rights::allow_write(&ctx.rights);
                    let is_admin = rights::allows(&ctx.rights, "admin");

                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore — all
                    // three sets pull from the same handle (tokens are
                    // disjoint). (The pushed `restored` re-vend is
                    // retired.)
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                        dash_watches.rearm_from_self(&sc).await;
                        template_watches.rearm_from_self(&sc).await;
                    }

                    let bridge = HaBridge {
                        client,
                        ws: ws_client,
                        dash,
                        can_write,
                        is_admin,
                        watches,
                        dash_watches,
                        template_watches,
                    };
                    let cap: homeassistant_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "homeassistant.v1",
                        cap.into_client_hook(),
                        <homeassistant_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        HOMEASSISTANT_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("ha-bridge: serve_sessions ended: {e}");
            }
        });
        tracing::info!("ha-bridge: ready");

        // Serve the config UI last, so http.sock readiness implies the
        // capnp side is already up (the openai-provider ordering).
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, cfg, client, ws_client, state_dir).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

fn write_flow_step(mut b: homeassistant_v1::flow_step::Builder<'_>, s: &admin::FlowStep) {
    b.set_flow_id(&s.flow_id);
    b.set_kind(&s.kind);
    b.set_step_id(&s.step_id);
    b.set_schema_json(&s.schema_json);
    b.set_errors_json(&s.errors_json);
    b.set_reason(&s.reason);
    b.set_raw_json(&s.raw_json);
    let mut m = b.init_menu_options(s.menu_options.len() as u32);
    for (i, o) in s.menu_options.iter().enumerate() {
        m.set(i as u32, o);
    }
}

fn set_hacs_repo(mut b: homeassistant_v1::hacs_repository::Builder, r: &hacs::Repo) {
    b.set_id(&r.id);
    b.set_full_name(&r.full_name);
    b.set_name(&r.name);
    b.set_category(&r.category);
    b.set_description(&r.description);
    b.set_installed(r.installed);
    b.set_installed_version(&r.installed_version);
    b.set_available_version(&r.available_version);
    b.set_pending_upgrade(r.pending_upgrade);
    b.set_can_download(r.can_download);
    b.set_custom(r.custom);
    b.set_domain(&r.domain);
    b.set_stars(r.stars);
    b.set_status(&r.status);
    b.set_min_home_assistant(&r.min_home_assistant);
    b.set_last_updated(&r.last_updated);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_services_that_take_the_house_down_count_as_power() {
        assert!(is_power_service("homeassistant", "restart"));
        assert!(is_power_service("homeassistant", "stop"));
        assert!(is_power_service("hassio", "host_reboot"));
        assert!(!is_power_service("homeassistant", "reload_all"));
        assert!(!is_power_service("light", "turn_off"));
    }

    #[test]
    fn state_events_poke_only_matching_scopes() {
        use serde_json::json;
        let ev = |entity: &str, old: &str, new: &str| {
            json!({ "data": { "entity_id": entity,
                              "old_state": { "state": old },
                              "new_state": { "state": new } } })
        };
        let all = EntityFilter::default();
        let lights = EntityFilter { domain: "light".into(), ..Default::default() };
        let door_values_only = EntityFilter {
            entity_ids: vec!["binary_sensor.door".into()],
            state_changes_only: true,
            ..Default::default()
        };

        // Unfiltered watch: anything pokes.
        assert!(state_event_pokes(&[all], &ev("sensor.x", "1", "2")));
        // Domain scope: only its domain.
        assert!(state_event_pokes(
            std::slice::from_ref(&lights),
            &ev("light.kitchen", "off", "on")
        ));
        assert!(!state_event_pokes(std::slice::from_ref(&lights), &ev("sensor.x", "1", "2")));
        // stateChangesOnly sleeps through attribute-only churn (same
        // state value on both sides)…
        assert!(!state_event_pokes(
            std::slice::from_ref(&door_values_only),
            &ev("binary_sensor.door", "off", "off")
        ));
        // …but a value flip pokes.
        assert!(state_event_pokes(
            std::slice::from_ref(&door_values_only),
            &ev("binary_sensor.door", "off", "on")
        ));
        // Entity appearing (no old_state) counts as a value change.
        let appeared = serde_json::json!({ "data": {
            "entity_id": "binary_sensor.door", "old_state": null,
            "new_state": { "state": "on" } } });
        assert!(state_event_pokes(&[door_values_only], &appeared));
        // No scopes, or garbage events: never poke.
        assert!(!state_event_pokes(&[], &ev("light.kitchen", "off", "on")));
        assert!(!state_event_pokes(&[lights], &serde_json::json!({"data": {}})));
    }

    #[test]
    fn dash_events_poke_matching_url_paths() {
        use serde_json::json;
        let scope = |p: &str| DashWatchScope { url_path: p.into(), hash: String::new() };
        let ev = |url: serde_json::Value| json!({ "data": { "url_path": url, "mode": "storage" } });
        assert!(dash_event_pokes(&[scope("wall-tablet")], &ev(json!("wall-tablet"))));
        assert!(!dash_event_pokes(&[scope("wall-tablet")], &ev(json!("other-board"))));
        // null url_path is the default dashboard — our "" spelling.
        assert!(dash_event_pokes(&[scope("")], &ev(json!(null))));
        assert!(!dash_event_pokes(&[scope("wall-tablet")], &ev(json!(null))));
    }

    #[test]
    fn invalid_parts_collects_failed_validations() {
        use serde_json::json;
        assert!(invalid_parts(&json!({
            "trigger": {"valid": true},
            "action": {"valid": true}
        }))
        .is_empty());
        let problems = invalid_parts(&json!({
            "trigger": {"valid": false, "error": "Invalid trigger 'foo'"},
            "condition": {"valid": true},
            "action": {"valid": false}
        }));
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("Invalid trigger 'foo'"), "{problems:?}");
        assert!(problems[1].contains("action"), "{problems:?}");
        // A result with none of the keys (older HA?) is not a failure.
        assert!(invalid_parts(&json!({})).is_empty());
    }
}
