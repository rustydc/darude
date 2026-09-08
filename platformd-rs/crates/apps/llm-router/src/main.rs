// LLM router app — fans one llm.chat.v1 out across several configured
// providers, selecting per request by model id.
//
// Authority: { secret: none, egress: false, caps: [llm.chat.v1 → each
// configured provider] }. Like the enforcer, it *provides and consumes*
// llm.chat.v1, so a consumer (chat / enforcer) can't tell it apart from
// a single provider. Its two jobs:
//
//   - listModels aggregates the catalogs of every upstream, stamping
//     each model with its originating provider so a UI can group by it,
//     and building the model-id → upstream routing table.
//   - chat / agent / agentStream read the request's `model`, look up
//     which upstream serves it, and forward there (falling back to a
//     default upstream for an empty/unknown model).
//
// Upstreams come from the manifest's `providers:` multi-binding require
// (`many: true`): every cap bound under it — install-time `from:` wiring
// or powerbox offers routed into the slot — is a provider, keyed by its
// binding label (offer label / providing sibling's grain id). The label
// is the group label when the provider doesn't stamp its own. Adding a
// provider is a powerbox offer into the slot, not a manifest edit; the
// platform re-handshakes this grain when the binding set changes, and
// the catalog rebuilds whenever the label set differs from the one it
// was built against.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use agent_core::ModelInfo;
use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::llm_chat_v1;
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionProvides, SlotDecl,
};

/// Aggregated catalog + routing table, built once from the upstreams'
/// listModels and shared grain-wide (model ids and provider labels are
/// stable across sessions, even though the upstream caps are per-session).
#[derive(Default)]
struct Catalog {
    models: Vec<ModelInfo>,
    /// model id -> upstream logical label.
    route: HashMap<String, String>,
}

struct Router {
    /// This session's upstream caps, keyed by logical label.
    upstreams: HashMap<String, llm_chat_v1::Client>,
    /// Where an empty/unknown model goes.
    default_label: String,
    catalog: Rc<RefCell<Catalog>>,
}

impl Router {
    /// Pick the upstream for `model`: the one whose catalog advertises
    /// it, else the default. None only if there are no upstreams.
    fn pick(&self, model: &str) -> Option<llm_chat_v1::Client> {
        let label = self
            .catalog
            .borrow()
            .route
            .get(model)
            .cloned()
            .unwrap_or_else(|| self.default_label.clone());
        self.upstreams.get(&label).or_else(|| self.upstreams.get(&self.default_label)).cloned()
    }
}

impl llm_chat_v1::Server for Router {
    fn list_models(
        &mut self,
        _params: llm_chat_v1::ListModelsParams,
        mut results: llm_chat_v1::ListModelsResults,
    ) -> Promise<(), capnp::Error> {
        // Serve the cached catalog once it's non-empty.
        if !self.catalog.borrow().models.is_empty() {
            agent_core::write_models(results.get(), &self.catalog.borrow().models);
            return Promise::ok(());
        }
        // Empty so far — (re)build from the upstreams. An upstream with
        // no key yet contributes nothing, so the catalog stays empty and
        // we rebuild again next call; once a key is entered upstream, the
        // rebuild picks up its real list. This is what lets the dropdown
        // appear after a key is added without restarting the grain.
        let upstreams = self.upstreams.clone();
        let mut ordered: Vec<String> = upstreams.keys().cloned().collect();
        ordered.sort();
        let catalog = self.catalog.clone();
        Promise::from_future(async move {
            let cat = build_catalog(&upstreams, &ordered).await;
            let models = cat.models.clone();
            *catalog.borrow_mut() = cat;
            agent_core::write_models(results.get(), &models);
            Ok(())
        })
    }

    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let in_req = pry!(pry!(params.get()).get_req());
        let model = pry!(pry!(in_req.get_model()).to_str()).to_string();
        let Some(upstream) = self.pick(&model) else {
            return Promise::err(capnp::Error::failed("router: no upstream providers".into()));
        };
        let mut req = upstream.chat_request();
        pry!(req.get().set_req(in_req));
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            results.get().set_resp(resp.get()?.get_resp()?)?;
            Ok(())
        })
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let in_req = pry!(pry!(params.get()).get_req());
        let model = pry!(pry!(in_req.get_model()).to_str()).to_string();
        let Some(upstream) = self.pick(&model) else {
            return Promise::err(capnp::Error::failed("router: no upstream providers".into()));
        };
        let mut req = upstream.agent_request();
        pry!(req.get().set_req(in_req));
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            results.get().set_resp(resp.get()?.get_resp()?)?;
            Ok(())
        })
    }

    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let in_req = pry!(p.get_req());
        let sink = pry!(p.get_sink());
        // Forward the optional live tool-event sink alongside.
        let events = if p.has_events() { Some(pry!(p.get_events())) } else { None };
        let model = pry!(pry!(in_req.get_model()).to_str()).to_string();
        let Some(upstream) = self.pick(&model) else {
            return Promise::err(capnp::Error::failed("router: no upstream providers".into()));
        };
        let mut req = upstream.agent_stream_request();
        pry!(req.get().set_req(in_req));
        req.get().set_sink(sink);
        if let Some(events) = events {
            req.get().set_events(events);
        }
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            results.get().set_resp(resp.get()?.get_resp()?)?;
            Ok(())
        })
    }
}

/// Sweep the upstreams' listModels into one catalog + routing table.
/// Tolerant: an upstream that doesn't implement listModels (or is
/// unavailable) contributes no models but stays routable as a fallback.
async fn build_catalog(
    upstreams: &HashMap<String, llm_chat_v1::Client>,
    ordered: &[String],
) -> Catalog {
    let mut cat = Catalog::default();
    for label in ordered {
        let Some(client) = upstreams.get(label) else { continue };
        match client.list_models_request().send().promise.await {
            Ok(resp) => {
                let models = resp
                    .get()
                    .map_err(|e| e.to_string())
                    .and_then(|r| agent_core::read_models(r).map_err(|e| e.to_string()));
                match models {
                    Ok(ms) => {
                        for mut m in ms {
                            if m.provider.is_empty() {
                                m.provider = label.clone();
                            }
                            cat.route.entry(m.id.clone()).or_insert_with(|| label.clone());
                            cat.models.push(m);
                        }
                    }
                    Err(e) => tracing::warn!("router: reading models from `{label}`: {e}"),
                }
            }
            Err(e) => {
                tracing::warn!("router: `{label}` listModels unavailable: {e}");
            }
        }
    }
    cat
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
        // The catalog is shared across sessions and rebuilt whenever a
        // handshake delivers a different binding set than the one it
        // was built against (a provider offered into — or severed from
        // — the slot re-handshakes this grain with the new set).
        let catalog: Rc<RefCell<Catalog>> = Rc::new(RefCell::new(Catalog::default()));
        let built_for: Rc<RefCell<Option<Vec<String>>>> = Rc::new(RefCell::new(None));

        // Upstream bindings are INSTANCE facts, delivered on the
        // platform channel (which re-handshakes on slot rebinds);
        // user sessions build their Router view from this cache.
        let cached: Rc<RefCell<HashMap<String, llm_chat_v1::Client>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let catalog = catalog.clone();
                let built_for = built_for.clone();
                let cached = cached.clone();
                Box::pin(async move {
                    let mut requires = ctx.requires;
                    // Initial bindings are a PULL (docs/self-discovery.md
                    // step 5): take the platform's `self` handle out FIRST
                    // (it must not be mistaken for a provider below), then
                    // merge the `providers` slot bindings in from
                    // Self.held().
                    if let Some(sc) = requires.take::<darude_runtime::self_::Client>("self") {
                        requires.pull_from_self(&sc).await;
                    }
                    // Every cap bound under any logical name is a provider,
                    // keyed by its binding label. (The manifest declares one
                    // `providers:` slot; reading every logical keeps a
                    // package that wires distinct singular names working.)
                    // Each platform handshake's set is COMPLETE — replace
                    // the cache, never merge.
                    let logicals: Vec<String> =
                        requires.logical_names().map(|s| s.to_string()).collect();
                    if !logicals.is_empty() {
                        let mut fresh: HashMap<String, llm_chat_v1::Client> = HashMap::new();
                        for logical in &logicals {
                            for (label, client) in requires.take_all::<llm_chat_v1::Client>(logical)
                            {
                                // Label collisions (two offers labeled the same)
                                // get a numeric suffix rather than shadowing.
                                let mut key = label.clone();
                                let mut n = 2;
                                while fresh.contains_key(&key) {
                                    key = format!("{label}-{n}");
                                    n += 1;
                                }
                                fresh.insert(key, client);
                            }
                        }
                        *cached.borrow_mut() = fresh;
                    }
                    let upstreams: HashMap<String, llm_chat_v1::Client> = cached.borrow().clone();
                    let mut ordered: Vec<String> = upstreams.keys().cloned().collect();
                    ordered.sort(); // deterministic default
                                    // ZERO upstreams is a legitimate launch state: with
                                    // install-time wiring gone, every provider arrives at
                                    // runtime through the powerbox (`providers` slot). Vend
                                    // a working session anyway — the catalog is empty and
                                    // each chat call fails with a clear "no provider" until
                                    // the first offer lands, which re-handshakes this grain
                                    // with the new binding set.
                    if upstreams.is_empty() {
                        tracing::info!("router: no upstreams bound yet — serving an empty catalog");
                    }

                    // (Re)build the shared catalog when the binding set
                    // changed since the last build.
                    if built_for.borrow().as_deref() != Some(&ordered[..]) {
                        let cat = build_catalog(&upstreams, &ordered).await;
                        tracing::info!(
                            "router: catalog has {} models across {} providers",
                            cat.models.len(),
                            ordered.len()
                        );
                        *catalog.borrow_mut() = cat;
                        *built_for.borrow_mut() = Some(ordered.clone());
                    }

                    let default_label = std::env::var("DARUDE_ROUTER_DEFAULT")
                        .ok()
                        .filter(|d| upstreams.contains_key(d))
                        .or_else(|| ordered.first().cloned())
                        .unwrap_or_default();

                    let cap: llm_chat_v1::Client =
                        capnp_rpc::new_client(Router { upstreams, default_label, catalog });
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });

        tracing::info!("router: ready");
        serve_grain(
            factory,
            GrainProfile {
                // The provider pool — code-declared (the manifest
                // exit); every binding arrives through the powerbox.
                slots: vec![SlotDecl {
                    name: "providers".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec!["complete".into()],
                    many: true,
                    doc: "llm providers this router fans out across".into(),
                }],
                ..Default::default()
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("serve_grain: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_for<'a>(route: &'a HashMap<String, String>, default: &'a str, model: &str) -> &'a str {
        route.get(model).map(|s| s.as_str()).unwrap_or(default)
    }

    #[test]
    fn selects_upstream_by_model_with_default_fallback() {
        let mut route = HashMap::new();
        route.insert("gpt-4o".to_string(), "openai".to_string());
        route.insert("claude-opus-4-8".to_string(), "anthropic".to_string());
        assert_eq!(route_for(&route, "openai", "claude-opus-4-8"), "anthropic");
        assert_eq!(route_for(&route, "openai", "gpt-4o"), "openai");
        // Unknown + empty fall back to the default.
        assert_eq!(route_for(&route, "openai", "mystery-model"), "openai");
        assert_eq!(route_for(&route, "anthropic", ""), "anthropic");
    }
}
