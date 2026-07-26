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
//   serve session.sock for capnp homeassistant.v1, translating calls
//   to HA's REST API; and gate mutations by the session's rights,
//   frozen at handshake (`write`/`owner` unlocks callService — the
//   rustpad rule), so a `read` grant is a genuinely look-don't-touch
//   view of the house.
//
// Events are cursor-polled from /api/states (every entity carries
// last_updated), the silverbullet drain model: changesSince is an
// idempotent drain, watch is the durable-Trigger machinery from
// darude_runtime::watch. Entity removal is not observable (the row
// just stops appearing) — same caveat as the listing-poll bridges.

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
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

mod config_ui;
mod ha;

use ha::{EntityFilter, HaClient, HaState};

/// How often the durable-watch poller probes /api/states while the
/// grain is awake.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Max change events returned per changesSince / fired watch poll.
const CHANGES_LIMIT: u32 = 200;
/// getStates result cap: default when the request says 0, and hard max.
const DEFAULT_STATES_LIMIT: u32 = 500;
const HARD_STATES_LIMIT: u32 = 2000;

/// Durable subscriptions: the scope is the frozen entity filter, so a
/// watch on `binary_sensor` isn't woken by every thermostat tick.
type Watches = WatchSet<EntityFilter>;

/// One homeassistant.v1 capability. `can_write` is frozen from the
/// grant's rights at session-handshake time.
struct HaBridge {
    client: Rc<HaClient>,
    can_write: bool,
    watches: Watches,
}

impl HaBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        if self.can_write {
            Ok(())
        } else {
            Err(capnp::Error::failed(
                "homeassistant.v1: this cap is read-only (grant lacks `write`)".into(),
            ))
        }
    }
}

fn write_state(src: &HaState, omit_attributes: bool, mut dest: homeassistant_v1::entity_state::Builder) {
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut areas = client.areas().await?;
            areas.sort_by(|a, b| a.name.cmp(&b.name));
            let mut out = results.get().init_areas(areas.len() as u32);
            for (i, a) in areas.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&a.id);
                b.set_name(&a.name);
                let mut ids = b.init_entity_ids(a.entities.len() as u32);
                for (j, e) in a.entities.iter().enumerate() {
                    ids.set(j as u32, e.as_str());
                }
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
        Promise::from_future(async move {
            let mut states = client.states().await?;
            states.retain(|s| filter.matches(s));
            // The area filter needs the registry (a second, template-API
            // call) — only pay for it when asked.
            if !area.is_empty() {
                let areas = client.areas().await?;
                let hit = areas
                    .iter()
                    .find(|a| a.id == area || a.name.eq_ignore_ascii_case(&area))
                    .ok_or_else(|| {
                        capnp::Error::failed(format!("homeassistant.v1: no area {area:?}"))
                    })?;
                states.retain(|s| hit.entities.iter().any(|e| e == &s.entity_id));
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
            let filter = read_filter(req.get_domain()?, req.get_entity_ids()?, req.get_state_changes_only())?;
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
            let filter = read_filter(req.get_domain()?, req.get_entity_ids()?, req.get_state_changes_only())?;
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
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
        let client = self.client.clone();
        Promise::from_future(async move {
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
            let series = client
                .history(&entity_ids, start, end, minimal, significant)
                .await?;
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
        Promise::from_future(async move {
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

/// Whether a grant's rights allow calling services. "owner" (the
/// supervisor's owner-session grant) implies write.
fn rights_allow_write<S: AsRef<str>>(rights: &[S]) -> bool {
    rights.iter().any(|r| r.as_ref() == "write" || r.as_ref() == "owner")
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

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed from ctx.restored at the next handshake. The poller
        // probes /api/states per watch and fires on a cursor advance.
        // Unconfigured/unreachable probes just log and retry — the
        // subscription outlives an HA outage.
        let watches: Watches =
            WatchSet::load("homeassistant.changed", darude_runtime::watch::default_run_dir());
        {
            let client = client.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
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

        let factory: darude_runtime::sessions::SessionFactory = {
            let client = client.clone();
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let client = client.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    // The one per-session fact: whether the grant's
                    // rights allow callService. A `read`-only powerbox
                    // grant gets a look-don't-touch view of the house.
                    let can_write = rights_allow_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token. Bind each back to its watch.
                    watches.rearm(&mut ctx.restored);

                    let bridge = HaBridge { client, can_write, watches };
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
            config_ui::serve(socket, cfg, client, state_dir).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_allow_write_needs_write_or_owner() {
        assert!(rights_allow_write(&["write"]));
        assert!(rights_allow_write(&["owner"]));
        assert!(rights_allow_write(&["read", "write"]));
        assert!(!rights_allow_write(&["read"]));
        assert!(!rights_allow_write::<&str>(&[]));
        // No substring/prefix leniency: rights match exactly.
        assert!(!rights_allow_write(&["writer", "read-write"]));
    }
}
