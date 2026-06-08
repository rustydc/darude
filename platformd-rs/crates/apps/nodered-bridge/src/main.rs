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

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::nodered_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use std::rc::Rc;

const NODERED_BASE: &str = "http://127.0.0.1:1880";
const USER_HEADER: &str = "X-Darude-Username";
const ANON_USER: &str = "anonymous";

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        // no_proxy(): the bridge talks to Node-RED on loopback. Only
        // Node-RED's own HTTP Request nodes should see HTTPS_PROXY.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }
}

/// One nodered.v1 capability. `principal` is stamped on X-Darude-Username
/// (the calling session's handle); `can_write` is the grant's read/write
/// split, frozen at handshake.
struct NoderedBridge {
    inner: Rc<Inner>,
    principal: String,
    can_write: bool,
}

impl NoderedBridge {
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        if self.can_write {
            None
        } else {
            Some(capnp::Error::failed(
                "nodered: read-only cap — this method needs the `write` right".into(),
            ))
        }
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
        tracing::info!("nodered-bridge: ready");
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    let can_write = ctx.rights.iter().any(|r| r == "write" || r == "owner");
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
                    };
                    let cap: nodered_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add("nodered.v1", cap.into_client_hook()))
                })
            });
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
