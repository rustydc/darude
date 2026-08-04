// Node-RED bridge — capnp-rpc <-> Node-RED Admin API.
//
// Trust posture (per-accessor real users, NO core patch):
// Node-RED's settings.js configures header-token auth — a `tokens` +
// `tokenHeader` ("x-darude-username") pair on the Admin API, and a
// header Passport strategy for the editor. So this bridge's whole job is:
//
//   serve session.sock for capnp nodered.v1, and stamp
//   `X-Darude-Username: <session principal>` on every Admin API call.
//
// Node-RED's `tokens` function grants those API calls full runtime
// permission; read-vs-write is enforced HERE, in the bridge
// (can_write, from the grant's rights), exactly like the miniflux and
// forgejo bridges. The editor (HTTP UI) doesn't pass through here:
// start.sh socats http.sock <-> nodered:1880 and the platformd proxy
// injects the identity + permission headers, which the editor strategy
// reads.
//
// Flow data is Node-RED's own JSON, passed through verbatim as Text.
//
// Egress: the bridge's loopback calls to Node-RED use a `.no_proxy()`
// client. Node-RED's OWN outbound (HTTP Request nodes) ride the
// HTTPS_PROXY the supervisor injects — that's the egress demo, and it
// happens on the Node-RED side, not here.

use anyhow::{anyhow, Context as _, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp::introspect::TypeVariant;
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use capnp_rpc::pry;
use darude_runtime::rights;
use darude_runtime::introspect::{self, InterfaceInfo, SchemaCache, Value};
use darude_runtime::json_value::{json_to_value, value_to_json};
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod nodered_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/nodered_v1_capnp.rs"));
}
use nodered_v1_capnp::nodered_v1;
const NODERED_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nodered-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::tool_names::{interface_label, HandleAllocator};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

const NODERED_BASE: &str = "http://127.0.0.1:1880";
const USER_HEADER: &str = "X-Darude-Username";
const ANON_USER: &str = "anonymous";

struct Inner {
    http: reqwest::Client,
    /// Caps a "darude call" flow node may reach — a PROJECTION of the
    /// grain's `Self.held()` stash entries (the same pull-primary sourcing
    /// grist uses for `=CALL(...)` formulas; docs/self-discovery.md step
    /// 5). Each pulled entry carries its interface id (+ CGR schema bytes
    /// when the local wire registry doesn't know the id), so the bridge
    /// introspects + dispatches it generically — nothing about the offered
    /// interface is known at compile or manifest time.
    ///
    /// `stash` is the source of truth, replaced wholesale on every sync
    /// (offered caps appear, severed ones disappear); `registry` is the
    /// introspected view the dispatcher reads, rebuilt on each sync. The
    /// dispatcher clones an `Rc` snapshot before any await so it never
    /// holds the `RefCell` borrow across one.
    stash: RefCell<Vec<StashedTool>>,
    registry: RefCell<Option<Rc<ToolRegistry>>>,
}

impl Inner {
    fn new() -> Result<Self> {
        // no_proxy(): the bridge talks to Node-RED on loopback. Only
        // Node-RED's own HTTP Request nodes should see HTTPS_PROXY.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            stash: RefCell::new(Vec::new()),
            registry: RefCell::new(None),
        })
    }

    /// Replace the tool stash with a fresh projection of held authority,
    /// then rebuild the registry. Wholesale replacement is the point:
    /// the stash mirrors `Self.held()`, so a severed grant's tool
    /// disappears instead of lingering as a dead hook.
    fn set_tools(&self, tools: Vec<StashedTool>) {
        *self.stash.borrow_mut() = tools;
        self.rebuild_tools();
    }

    /// Rebuild the introspected `ToolRegistry` from the current stash,
    /// keyed by **handle** (a safe form of the offer label, qualified by
    /// interface when several caps share a base name). Mirrors the grist
    /// bridge's rebuild_tools.
    fn rebuild_tools(&self) {
        let cache = SchemaCache::new();
        struct Resolved {
            interface_id: u64,
            interface_name: String,
            label: String,
            iface: InterfaceInfo,
            hook: Box<dyn ClientHook>,
        }
        let mut resolved: Vec<Resolved> = Vec::new();
        for t in self.stash.borrow().iter() {
            // Prefer the inline CGR; fall back to the wire registry for
            // built-in interfaces (sender may omit schema on re-send).
            let loaded = if !t.schema.is_empty() {
                cache.load(&t.schema)
            } else if let Some(bytes) = darude_wire::schema_for_interface_id(t.interface_id) {
                cache.load(bytes)
            } else {
                Err(anyhow!("no schema for interface {:#x}", t.interface_id))
            };
            if let Err(e) = loaded {
                tracing::warn!(iface = format!("{:#x}", t.interface_id), "nodered-bridge: load tool schema: {e}");
                continue;
            }
            let iface = match cache.interface(t.interface_id) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(iface = format!("{:#x}", t.interface_id), "nodered-bridge: introspect tool: {e}");
                    continue;
                }
            };
            let interface_name = interface_label(&cache, t.interface_id);
            resolved.push(Resolved {
                interface_id: t.interface_id,
                interface_name,
                label: t.label.clone(),
                iface,
                hook: t.hook.add_ref(),
            });
        }

        let items: Vec<(Option<&str>, u64)> = resolved
            .iter()
            .map(|r| ((!r.label.is_empty()).then_some(r.label.as_str()), r.interface_id))
            .collect();
        let (_alloc, handles) = HandleAllocator::from_batch(&items, &cache);

        let mut by_handle: HashMap<String, ToolEntry> = HashMap::new();
        for (r, handle) in resolved.into_iter().zip(handles) {
            by_handle.insert(
                handle.clone(),
                ToolEntry {
                    handle,
                    interface_id: r.interface_id,
                    interface_name: r.interface_name,
                    label: r.label,
                    iface: r.iface,
                    hook: r.hook,
                },
            );
        }
        tracing::info!(
            tools = ?by_handle.keys().collect::<Vec<_>>(),
            "nodered-bridge: tool registry rebuilt"
        );
        let registry = Rc::new(ToolRegistry { cache, by_handle });
        // Persist the cap catalog so the grain's start.sh can (re)generate
        // one Node-RED palette node per offered cap on the next launch. Same
        // {handle,iface,label,methods:[{name,params}]} shape `describe`
        // serves; gen-cap-nodes.js turns it into a node module. Written
        // atomically (tmp + rename) so a reader never sees a partial file.
        if let Ok(path) = std::env::var("DARUDE_NODERED_CAPS_FILE") {
            let catalog = describe_tools(&registry);
            match serde_json::to_vec_pretty(&catalog) {
                Ok(bytes) => {
                    let tmp = format!("{path}.tmp");
                    if let Err(e) = std::fs::write(&tmp, &bytes)
                        .and_then(|_| std::fs::rename(&tmp, &path))
                    {
                        tracing::warn!("nodered-bridge: write caps file {path}: {e}");
                    }
                }
                Err(e) => tracing::warn!("nodered-bridge: serialize caps catalog: {e}"),
            }
        }
        *self.registry.borrow_mut() = Some(registry);
    }
}

/// One offered cap, as pulled from a `Self.held()` stash entry.
/// `schema` is empty when the local wire registry knows the interface id
/// (rebuild_tools falls back to it); populated via `Self.get(label)` for
/// foreign interfaces the platform learned at some grain's handshake.
struct StashedTool {
    interface_id: u64,
    label: String,
    schema: Vec<u8>,
    hook: Box<dyn ClientHook>,
}

/// The caps a flow node can reach, keyed by handle. One `SchemaCache`
/// backs every entry's introspected schemas.
struct ToolRegistry {
    cache: SchemaCache,
    by_handle: HashMap<String, ToolEntry>,
}

struct ToolEntry {
    handle: String,
    interface_id: u64,
    interface_name: String,
    label: String,
    iface: InterfaceInfo,
    hook: Box<dyn ClientHook>,
}

/// PULL-FIRST tool sourcing (docs/self-discovery.md step 5, replacing the
/// retired `accept_cap.v1` inlet): project the grain's `Self.held()` stash
/// entries into the tool stash. Grants only (the grain's own saved watch
/// triggers are Source::Saved and must not become tools). Entries whose
/// interface id the local wire registry doesn't know get their CGR schema
/// bytes via `Self.get(label)` — the platform's registry learns foreign
/// interfaces at their grain's handshake, so generic dispatch of
/// never-compiled-here interfaces keeps working. Best-effort: a discovery
/// hiccup keeps the current stash.
async fn sync_tools_from_self(inner: &Rc<Inner>, sc: &darude_runtime::self_::Client) {
    let resp = match sc.held_request().send().promise.await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("nodered-bridge: self.held: {e}");
            return;
        }
    };
    let mut tools: Vec<StashedTool> = Vec::new();
    let mut need_schema: Vec<usize> = Vec::new();
    {
        let entries = match resp.get().and_then(|r| r.get_entries()) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("nodered-bridge: self.held entries: {e}");
                return;
            }
        };
        for e in entries.iter() {
            use darude_wire::self_v1_capnp::self_::Source;
            if e.get_source().unwrap_or(Source::Saved) != Source::Grant {
                continue;
            }
            let label = e.get_label().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
            let interface_id = e.get_interface_id();
            if label.is_empty() || interface_id == 0 || !e.has_cap() {
                continue;
            }
            // The phantom type is irrelevant — the hook is the real cap.
            let Ok(carrier) = e.get_cap().get_as_capability::<darude_runtime::self_::Client>()
            else {
                continue;
            };
            if darude_wire::schema_for_interface_id(interface_id).is_none() {
                need_schema.push(tools.len());
            }
            tools.push(StashedTool {
                interface_id,
                label: label.to_string(),
                schema: Vec::new(),
                hook: carrier.into_client_hook(),
            });
        }
    }
    for i in need_schema {
        let mut req = sc.get_request();
        req.get().set_label(&tools[i].label);
        let Ok(resp) = req.send().promise.await else { continue };
        let Ok(g) = resp.get() else { continue };
        if g.get_found() {
            if let Ok(s) = g.get_schema() {
                tools[i].schema = s.to_vec();
            }
        }
    }
    tracing::info!(count = tools.len(), "nodered-bridge: tool stash synced from Self");
    inner.set_tools(tools);
}

/// The `Self.watch` callback: an authority change (offer approved, grant
/// severed) re-projects the tool stash from Self while the grain runs; a
/// dormant grain re-syncs at its next handshake. A live cap handed to
/// `Self.watch`; empty Persistent (never saved — the platform fires it
/// directly while connected, and the subscription dies with the session).
struct RefreshTools {
    inner: Rc<Inner>,
    sc: darude_runtime::self_::Client,
}
impl darude_wire::persistent_capnp::persistent::Server for RefreshTools {}
impl darude_wire::trigger_v1_capnp::trigger::Server for RefreshTools {
    fn trigger(
        &mut self,
        _: darude_wire::trigger_v1_capnp::trigger::TriggerParams,
        _: darude_wire::trigger_v1_capnp::trigger::TriggerResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let sc = self.sc.clone();
        Promise::from_future(async move {
            sync_tools_from_self(&inner, &sc).await;
            Ok(())
        })
    }
}

/// One nodered.v1 capability. `principal` is stamped on X-Darude-Username
/// (the calling session's handle); `can_write` is the grant's read/write
/// split, frozen at handshake.
struct NoderedBridge {
    inner: Rc<Inner>,
    principal: String,
    can_write: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl NoderedBridge {
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("nodered", "write", self.can_write)
    }

    /// GET `url`, returning the response body text.
    async fn get_text(
        inner: &Inner,
        principal: &str,
        url: String,
        ctx: &str,
    ) -> Result<String, capnp::Error> {
        inner
            .http
            .get(&url)
            .header(USER_HEADER, principal)
            .header("Node-RED-API-Version", "v1")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("nodered {ctx}: {e}")))?
            .text()
            .await
            .map_err(|e| capnp::Error::failed(format!("nodered {ctx} read: {e}")))
    }
}

/// Build a Node-RED context URL from a scope ("global" | "flow:<id>" |
/// "node:<id>") and an optional key.
fn context_url(scope: &str, key: &str) -> String {
    let path = if scope == "global" {
        "global".to_string()
    } else if let Some(id) = scope.strip_prefix("flow:") {
        format!("flow/{id}")
    } else if let Some(id) = scope.strip_prefix("node:") {
        format!("node/{id}")
    } else {
        scope.to_string()
    };
    let mut url = format!("{NODERED_BASE}/context/{path}");
    if !key.is_empty() {
        url.push('/');
        url.push_str(key);
    }
    url
}

// ---------------------------------------------------------------------
// Durable change notifications (docs/durable-held-caps.md)
// ---------------------------------------------------------------------

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet
/// owns persistence to run/watches.json, handshake re-arm, and the
/// poll-and-fire loop. One grain = one flow workspace with no change
/// feed, so the per-watch probe context is the principal to stamp on
/// the Admin API call plus the last-seen flows `rev`.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    #[serde(default)]
    principal: String,
    #[serde(default)]
    rev: String,
}

/// How often the durable-watch poller re-reads the flows rev while awake.
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Pull the `rev` out of a v2 `GET /flows` response. Under
/// `Node-RED-API-Version: v2` the Admin API answers `{rev, flows}` —
/// `rev` is Node-RED's own opaque hash of the workspace, new on every
/// deploy. (The bridge's other calls speak v1, where the response is
/// the bare flows array and carries no rev.)
fn rev_from_v2_flows(body: &str) -> Result<String> {
    serde_json::from_str::<Json>(body)
        .ok()
        .and_then(|v| v.get("rev").and_then(|r| r.as_str().map(String::from)))
        .ok_or_else(|| anyhow!("no `rev` in v2 flows response"))
}

/// Fetch the workspace's current flows rev: `GET /flows` under the v2
/// Admin API, stamping `principal` on X-Darude-Username like every
/// other Admin API call.
async fn fetch_current_rev(http: &reqwest::Client, principal: &str) -> Result<String> {
    let body = http
        .get(format!("{NODERED_BASE}/flows"))
        .header(USER_HEADER, principal)
        .header("Node-RED-API-Version", "v2")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("GET /flows (v2)")?
        .text()
        .await
        .context("read /flows (v2)")?;
    rev_from_v2_flows(&body)
}

impl nodered_v1::Server for NoderedBridge {
    // === Flows ===

    fn get_flows(
        &mut self,
        _params: nodered_v1::GetFlowsParams,
        mut results: nodered_v1::GetFlowsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body = NoderedBridge::get_text(
                &inner,
                &principal,
                format!("{NODERED_BASE}/flows"),
                "getFlows",
            )
            .await?;
            results.get().set_flows_json(&body);
            Ok(())
        })
    }

    fn deploy_flows(
        &mut self,
        params: nodered_v1::DeployFlowsParams,
        _results: nodered_v1::DeployFlowsResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let flows_json = pry!(pry!(p.get_flows_json()).to_str()).to_string();
        let deployment_type = match pry!(pry!(p.get_deployment_type()).to_str()) {
            "" => "full".to_string(),
            d => d.to_string(),
        };
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            inner
                .http
                .post(format!("{NODERED_BASE}/flows"))
                .header(USER_HEADER, &principal)
                .header("Node-RED-API-Version", "v1")
                .header("Node-RED-Deployment-Type", deployment_type)
                .header("content-type", "application/json")
                .body(flows_json)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("nodered deployFlows: {e}")))?;
            Ok(())
        })
    }

    fn get_flow(
        &mut self,
        params: nodered_v1::GetFlowParams,
        mut results: nodered_v1::GetFlowResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body = NoderedBridge::get_text(
                &inner,
                &principal,
                format!("{NODERED_BASE}/flow/{id}"),
                "getFlow",
            )
            .await?;
            results.get().set_flow_json(&body);
            Ok(())
        })
    }

    fn create_flow(
        &mut self,
        params: nodered_v1::CreateFlowParams,
        mut results: nodered_v1::CreateFlowResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let flow_json = pry!(pry!(pry!(params.get()).get_flow_json()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body = inner
                .http
                .post(format!("{NODERED_BASE}/flow"))
                .header(USER_HEADER, &principal)
                .header("content-type", "application/json")
                .body(flow_json)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("nodered createFlow: {e}")))?
                .text()
                .await
                .map_err(|e| capnp::Error::failed(format!("nodered createFlow read: {e}")))?;
            // Response is { id, ... } — pull out the new flow's id.
            let id = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("id").and_then(|i| i.as_str().map(String::from)))
                .unwrap_or_default();
            results.get().set_id(&id);
            Ok(())
        })
    }

    fn update_flow(
        &mut self,
        params: nodered_v1::UpdateFlowParams,
        _results: nodered_v1::UpdateFlowResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_id()).to_str()).to_string();
        let flow_json = pry!(pry!(p.get_flow_json()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            inner
                .http
                .put(format!("{NODERED_BASE}/flow/{id}"))
                .header(USER_HEADER, &principal)
                .header("content-type", "application/json")
                .body(flow_json)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("nodered updateFlow: {e}")))?;
            Ok(())
        })
    }

    fn delete_flow(
        &mut self,
        params: nodered_v1::DeleteFlowParams,
        _results: nodered_v1::DeleteFlowResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(format!("{NODERED_BASE}/flow/{id}"))
                .header(USER_HEADER, &principal)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("nodered deleteFlow: {e}")))?;
            Ok(())
        })
    }

    // === Runtime introspection ===

    fn list_nodes(
        &mut self,
        _params: nodered_v1::ListNodesParams,
        mut results: nodered_v1::ListNodesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body = NoderedBridge::get_text(
                &inner,
                &principal,
                format!("{NODERED_BASE}/nodes"),
                "listNodes",
            )
            .await?;
            results.get().set_nodes_json(&body);
            Ok(())
        })
    }

    fn get_settings(
        &mut self,
        _params: nodered_v1::GetSettingsParams,
        mut results: nodered_v1::GetSettingsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body = NoderedBridge::get_text(
                &inner,
                &principal,
                format!("{NODERED_BASE}/settings"),
                "getSettings",
            )
            .await?;
            results.get().set_settings_json(&body);
            Ok(())
        })
    }

    // === Context ===

    fn get_context(
        &mut self,
        params: nodered_v1::GetContextParams,
        mut results: nodered_v1::GetContextResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let scope = pry!(pry!(p.get_scope()).to_str()).to_string();
        let key = pry!(pry!(p.get_key()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let body =
                NoderedBridge::get_text(&inner, &principal, context_url(&scope, &key), "getContext")
                    .await?;
            results.get().set_value_json(&body);
            Ok(())
        })
    }

    fn delete_context(
        &mut self,
        params: nodered_v1::DeleteContextParams,
        _results: nodered_v1::DeleteContextResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let scope = pry!(pry!(p.get_scope()).to_str()).to_string();
        let key = pry!(pry!(p.get_key()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(context_url(&scope, &key))
                .header(USER_HEADER, &principal)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("nodered deleteContext: {e}")))?;
            Ok(())
        })
    }

    // === Invoking flows ===

    fn call_endpoint(
        &mut self,
        params: nodered_v1::CallEndpointParams,
        mut results: nodered_v1::CallEndpointResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let method = match pry!(pry!(req.get_method()).to_str()) {
            "" => "GET".to_string(),
            m => m.to_uppercase(),
        };
        let path = pry!(pry!(req.get_path()).to_str()).to_string();
        let body = pry!(pry!(req.get_body()).to_str()).to_string();
        let content_type = match pry!(pry!(req.get_content_type()).to_str()) {
            "" => "application/json".to_string(),
            c => c.to_string(),
        };
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        Promise::from_future(async move {
            let m = reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|e| capnp::Error::failed(format!("nodered callEndpoint method: {e}")))?;
            let url = if path.starts_with('/') {
                format!("{NODERED_BASE}{path}")
            } else {
                format!("{NODERED_BASE}/{path}")
            };
            let mut rb = inner.http.request(m, url).header(USER_HEADER, &principal);
            if !body.is_empty() {
                rb = rb.header("content-type", content_type).body(body);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("nodered callEndpoint: {e}")))?;
            let status = resp.status().as_u16();
            let text = resp
                .text()
                .await
                .map_err(|e| capnp::Error::failed(format!("nodered callEndpoint read: {e}")))?;
            let mut out = results.get().init_resp();
            out.set_status(status);
            out.set_body(&text);
            Ok(())
        })
    }

    // === Durable change notifications (docs/durable-held-caps.md) ===

    fn watch(
        &mut self,
        params: nodered_v1::WatchParams,
        mut results: nodered_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let notify_hook = pry!((|| {
            Ok::<_, capnp::Error>(
                params
                    .get()?
                    .get_req()?
                    .get_notify_me()
                    .get_as_capability::<darude_runtime::persistent::Client>()?
                    .into_client_hook(),
            )
        })());
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // Seed the scope with the workspace's rev as of registration,
            // so a fresh watch fires only on a real later deploy — not on
            // "the workspace has flows".
            let rev = fetch_current_rev(&inner.http, &principal)
                .await
                .map_err(|e| capnp::Error::failed(format!("nodered watch: {e}")))?;
            let scope = WatchScope { principal, rev };
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, now_millis()).await?;
            let watch_cap: nodered_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl nodered_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: nodered_v1::watch::StopParams,
        _results: nodered_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let inner = Rc::new(Inner::new()?);

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. One flow workspace with
        // no change feed, so the poller re-reads the flows `rev` under the
        // v2 Admin API and fires when it moves — i.e. once per (coalesced)
        // deploy.
        let watches: Watches =
            WatchSet::load("nodered.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, _cursor| {
                    let inner = inner.clone();
                    async move {
                        let rev = fetch_current_rev(&inner.http, &scope.principal).await?;
                        if rev == scope.rev {
                            return Ok(None);
                        }
                        // Changed: fire with the detection time as the opaque
                        // cursor, the new rev in the payload, and carry the
                        // rev forward in the scope.
                        Ok(Some(Hit {
                            next_cursor: now_millis(),
                            scope: Some(WatchScope { rev: rev.clone(), ..scope }),
                            extras: vec![("rev".to_string(), rev)],
                        }))
                    }
                },
            ));
        }

        // Tool inlet socket (optional; start.sh sets the path). The
        // "darude call" Node-RED node connects here and speaks
        // newline-JSON: `{"op":"describe"}` lists offered caps + methods,
        // `{"handle","method","args"}` dispatches one call. Spawned on the
        // LocalSet so cap dispatch (!Send) shares the bridge's thread with
        // serve_sessions.
        if let Ok(sock) = std::env::var("DARUDE_NODERED_TOOL_SOCK") {
            let inner = inner.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = serve_tool_socket(inner, PathBuf::from(sock)).await {
                    tracing::error!("nodered-bridge: tool socket failed: {e}");
                }
            });
        }

        tracing::info!("nodered-bridge: ready");
        let factory: darude_runtime::sessions::SessionFactory = {
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let inner = inner.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2). Bind each back to its watch.
                    // PULL-FIRST re-arm (docs/self-discovery.md step 5):
                    // re-derive each saved token's durable Trigger via
                    // Self.restore. The pushed `restored` re-vend below
                    // stays as the fallback until every consumer is
                    // migrated and the push arm is deleted.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        watches.rearm_from_self(&sc).await;
                        // Subscribe to authority changes so an offer/sever
                        // re-projects the tool stash while the grain runs.
                        // Registered per platform handshake (self-healing:
                        // a stale watch's callback dies with its session
                        // and deregisters). Best-effort.
                        let cb: darude_wire::trigger_v1_capnp::trigger::Client =
                            capnp_rpc::new_client(RefreshTools {
                                inner: inner.clone(),
                                sc: sc.clone(),
                            });
                        let mut wreq = sc.watch_request();
                        wreq.get().set_cb(cb);
                        if let Err(e) = wreq.send().promise.await {
                            tracing::warn!("nodered-bridge: self.watch register: {e}");
                        }
                        // Prime the tool stash before the handshake
                        // completes — the pull replaces the accept-push
                        // delivery, so it must be just as prompt.
                        sync_tools_from_self(&inner, &sc).await;
                    }
                    watches.rearm(&mut ctx.restored);

                    let can_write = rights::allow_write(&ctx.rights);
                    // Stamp the caller's real handle; Node-RED's header-token
                    // auth resolves it. Read/write is enforced here from the
                    // grant (Node-RED grants the API call full perms).
                    let principal = if ctx.principal.username.is_empty() {
                        ANON_USER.to_string()
                    } else {
                        ctx.principal.username.clone()
                    };
                    let bridge = NoderedBridge {
                        inner: inner.clone(),
                        principal,
                        can_write,
                        watches: watches.clone(),
                    };
                    let cap: nodered_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add_with_schema(
                            "nodered.v1",
                            cap.into_client_hook(),
                            <nodered_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                            NODERED_V1_SCHEMA.to_vec(),
                        ))
                })
            })
        };
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

// ---------------------------------------------------------------------
// Tool inlet: generic dispatch against offered caps
// ---------------------------------------------------------------------

/// One request line on the tool socket: which cap (by handle), which
/// method, and the args as a JSON object. Schema-directed coercion
/// happens in `json_to_value` against the method's param schema.
#[derive(Deserialize)]
struct ToolCall {
    handle: String,
    method: String,
    #[serde(default)]
    args: Json,
}

/// Dispatch one tool call against the registry and return the result as
/// JSON. Generic over the interface: looks the method up in the
/// introspected schema, marshals args in, calls through the live cap
/// (which traverses the broker membrane), marshals the result back.
async fn dispatch_tool(reg: &ToolRegistry, call: &ToolCall) -> Result<Json> {
    let entry = reg
        .by_handle
        .get(&call.handle)
        .ok_or_else(|| anyhow!("cap `{}` not offered into this grain", call.handle))?;
    let method = entry
        .iface
        .method(&call.method)
        .ok_or_else(|| anyhow!("`{}` has no method `{}`", call.handle, call.method))?
        .clone();
    let param_schema = reg
        .cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{}` not loaded", call.method))?;
    let result_schema = reg
        .cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| anyhow!("result schema for `{}` not loaded", call.method))?;

    let args = if call.args.is_null() { json!({}) } else { call.args.clone() };
    let arg_value = build_args(param_schema, &args)?;
    let hook = entry.hook.add_ref();
    let result = introspect::dynamic_call(
        &*hook,
        entry.interface_id,
        &method,
        param_schema,
        result_schema,
        &arg_value,
    )
    .await?;
    Ok(value_to_json(&unwrap_result(result_schema, result)))
}

/// Catalog of offered caps + their methods, for the `describe` op the
/// "darude call" node uses to populate its cap/method dropdowns.
fn describe_tools(reg: &ToolRegistry) -> Vec<Json> {
    let mut out: Vec<Json> = reg
        .by_handle
        .values()
        .map(|entry| {
            let methods: Vec<Json> = entry
                .iface
                .methods
                .iter()
                .map(|m| json!({ "name": m.name, "params": method_param_names(reg, m) }))
                .collect();
            json!({
                "handle": entry.handle,
                "iface": entry.interface_name,
                "label": entry.label,
                "methods": methods,
            })
        })
        .collect();
    out.sort_by(|a, b| a["handle"].as_str().cmp(&b["handle"].as_str()));
    out
}

/// The kwarg names for `method`, matching `build_args`: for the
/// `method (req :T)` shape the names are `T`'s fields; otherwise the param
/// struct's own fields.
fn method_param_names(reg: &ToolRegistry, method: &introspect::MethodInfo) -> Vec<String> {
    let Some(param_schema) = reg.cache.struct_schema(method.param_type_id) else {
        return Vec::new();
    };
    let schema = match single_struct_field(param_schema) {
        Some((_, inner)) => inner,
        None => param_schema,
    };
    let Ok(fields) = schema.get_non_union_fields() else {
        return Vec::new();
    };
    (0..fields.len())
        .filter_map(|i| {
            fields
                .get(i)
                .get_proto()
                .get_name()
                .ok()
                .and_then(|n| n.to_str().ok())
                .map(|s| s.to_string())
        })
        .collect()
}

/// Build the param `Value` from a JSON args object. When the method takes
/// a single inner struct (`method (req :T)`), the args fill that inner
/// struct; otherwise they map onto the param struct's own fields.
fn build_args(param_schema: StructSchema, args: &Json) -> Result<Value> {
    if let Some((field, inner)) = single_struct_field(param_schema) {
        Ok(Value::struct_of([(field, json_to_value(args, inner)?)]))
    } else {
        json_to_value(args, param_schema)
    }
}

/// If `schema` is a struct with exactly one field that is itself a struct
/// (`method (req :T)` / `-> (resp :T)`), return that field's name + inner
/// schema.
fn single_struct_field(schema: StructSchema) -> Option<(String, StructSchema)> {
    let fields = schema.get_fields().ok()?;
    if fields.len() != 1 {
        return None;
    }
    let f = fields.get(0);
    if let TypeVariant::Struct(inner) = f.get_type().which() {
        let name = f.get_proto().get_name().ok()?.to_str().ok()?.to_string();
        Some((name, inner.into()))
    } else {
        None
    }
}

/// Unwrap a single-struct-field result (`-> (resp :T)`) to its inner
/// struct, so callers read result fields directly.
fn unwrap_result(result_schema: StructSchema, value: Value) -> Value {
    match single_struct_field(result_schema) {
        Some((field, _)) => value.get(&field).cloned().unwrap_or(Value::Null),
        None => value,
    }
}

/// Serve the tool socket: newline-delimited JSON, one request per line,
/// one `{"result":…}` / `{"tools":…}` / `{"error":…}` reply per line.
/// Lives on the LocalSet alongside serve_sessions so cap calls (!Send)
/// dispatch on the same thread that owns them.
async fn serve_tool_socket(inner: Rc<Inner>, path: PathBuf) -> Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("bind tool socket at {}", path.display()))?;
    tracing::info!("nodered-bridge: tool socket listening at {}", path.display());
    loop {
        let (stream, _) = listener.accept().await?;
        let inner = inner.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = handle_tool_conn(inner, stream).await {
                tracing::warn!("nodered-bridge: tool connection ended: {e}");
            }
        });
    }
}

async fn handle_tool_conn(inner: Rc<Inner>, stream: tokio::net::UnixStream) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = process_tool_line(&inner, &line).await;
        let mut buf = serde_json::to_vec(&reply)?;
        buf.push(b'\n');
        write_half.write_all(&buf).await?;
        write_half.flush().await?;
    }
    Ok(())
}

async fn process_tool_line(inner: &Inner, line: &str) -> Json {
    let v: Json = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return json!({ "error": format!("malformed tool line: {e}") }),
    };
    // Snapshot the registry (an Rc clone) and drop the borrow before any
    // await. `describe` is answered even with an empty registry.
    let reg = inner.registry.borrow().as_ref().cloned();
    if v.get("op").and_then(Json::as_str) == Some("describe") {
        let tools = reg.as_deref().map(describe_tools).unwrap_or_default();
        return json!({ "tools": tools });
    }
    let Some(reg) = reg else {
        return json!({ "error": "no caps offered into this grain yet" });
    };
    let call: ToolCall = match serde_json::from_value(v) {
        Ok(c) => c,
        Err(e) => return json!({ "error": format!("malformed tool call: {e}") }),
    };
    match dispatch_tool(&reg, &call).await {
        Ok(result) => json!({ "result": result }),
        Err(e) => json!({ "error": e.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_from_v2_flows_extracts_rev() {
        // The v2 Admin API answers { rev, flows }; rev is Node-RED's own
        // opaque hash of the workspace, new on every deploy.
        let body = r#"{"rev":"abc123def4567890","flows":[{"id":"t1","type":"tab","label":"Flow 1"}]}"#;
        assert_eq!(rev_from_v2_flows(body).unwrap(), "abc123def4567890");
    }

    #[test]
    fn rev_from_v2_flows_rejects_revless_shapes() {
        // A v1 response is the bare flows array — no rev to extract. The
        // probe must error (and skip that poll) rather than treat "" as a
        // rev and fire on every tick.
        assert!(rev_from_v2_flows(r#"[{"id":"t1","type":"tab"}]"#).is_err());
        assert!(rev_from_v2_flows(r#"{"flows":[]}"#).is_err());
        assert!(rev_from_v2_flows("not json").is_err());
        // A non-text rev is malformed too.
        assert!(rev_from_v2_flows(r#"{"rev":42,"flows":[]}"#).is_err());
    }
}
