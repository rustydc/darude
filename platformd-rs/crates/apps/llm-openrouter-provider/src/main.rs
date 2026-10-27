// OpenRouter provider app — holds the OpenRouter API key + outbound
// network, and speaks the same llm.chat.v1 interface as the OpenAI and
// Anthropic providers. Authority: { secret: openrouter_key, egress: true }.
//
// One key, many vendors: OpenRouter fronts the catalogs of OpenAI,
// Anthropic, Google, Meta, Mistral and the rest behind a single
// OpenAI-compatible chat-completions endpoint, so this one grain opens
// the whole roster to the agent stack. It shares the entire agent loop
// with the sibling providers via `agent-core`, differing only in its
// `ModelClient` impl (client.rs) and HTTP layer (openrouter.rs). A
// consumer (chat / enforcer / a model-router grain) can't tell which
// provider is behind the caretaker; all export llm.chat.v1. Separate
// process = separate key = disjoint compromise scope.
//
// Key handling is intentionally lean here (a state-dir file, matching
// the Anthropic provider) — the OpenAI grain's web key UI could be
// factored out and shared later.

mod client;
mod openrouter;

use std::cell::RefCell;
use std::rc::Rc;

use agent_core::ModelClient;
use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::llm_chat_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde_json::{json, Value};

pub(crate) const DEFAULT_MODEL: &str = "openai/gpt-4o-mini";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const KEY_FILE: &str = "openrouter_key";
const MODEL_FILE: &str = "openrouter_model";

type Shared = Rc<RefCell<String>>;

struct OpenRouterProvider {
    api_key: Shared,
    model: Shared,
    http: reqwest::Client,
    /// Cached live model catalog (from `/api/v1/models`), shared
    /// grain-wide across sessions. `None` until first fetched; a failed
    /// fetch falls back to the curated default without poisoning the
    /// cache.
    models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>>,
}

impl llm_chat_v1::Server for OpenRouterProvider {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let mut messages: Vec<Value> = Vec::new();
        for m in pry!(req.get_messages()).iter() {
            let msg = pry!(agent_core::read_message_flat(m));
            messages.push(json!({
                "role": msg.role,
                "content": client::parts_to_content(&msg.parts),
            }));
        }
        let model = self.resolve_model(pry!(pry!(req.get_model()).to_str()).to_string());
        let model = if model.is_empty() { DEFAULT_MODEL.to_string() } else { model };
        let temp = req.get_temperature();
        let temperature = if temp.is_nan() { None } else { Some(temp) };
        let max_out = req.get_max_output_tokens();

        let api_key = self.api_key.borrow().clone();
        let http = self.http.clone();
        Promise::from_future(async move {
            let mut body = json!({
                "model": model,
                "max_tokens": if max_out != 0 { max_out } else { DEFAULT_MAX_TOKENS },
                "messages": messages,
            });
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }
            let j = openrouter::post(&http, &api_key, &body)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let mut resp = results.get().init_resp();
            resp.set_text(
                j.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or(""),
            );
            resp.set_model(j.get("model").and_then(Value::as_str).unwrap_or(&model));
            resp.set_input_tokens(
                j.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
            );
            resp.set_output_tokens(
                j.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
            );
            resp.set_provider_response_id(j.get("id").and_then(Value::as_str).unwrap_or(""));
            Ok(())
        })
    }

    fn list_models(
        &mut self,
        _params: llm_chat_v1::ListModelsParams,
        mut results: llm_chat_v1::ListModelsResults,
    ) -> Promise<(), capnp::Error> {
        // Explicit override: skip the network, serve the curated list.
        if std::env::var_os("DARUDE_OPENROUTER_MODELS").is_some() {
            agent_core::write_models(results.get(), &openrouter_models());
            return Promise::ok(());
        }
        // Serve the cached live catalog if we've already fetched one.
        if let Some(models) = self.models.borrow().as_ref() {
            agent_core::write_models(results.get(), models);
            return Promise::ok(());
        }
        let api_key = self.api_key.borrow().clone();
        // No key yet: return an *empty* catalog (not the curated
        // fallback) and don't cache it. A non-empty fallback would be
        // cached by everything upstream (the router builds its catalog
        // once; the chat UI caches it) and mask the real list forever.
        // Empty keeps the dropdown hidden until a key is entered, at
        // which point the next call fetches the live list.
        if api_key.is_empty() {
            agent_core::write_models(results.get(), &[]);
            return Promise::ok(());
        }
        let http = self.http.clone();
        let cache = self.models.clone();
        Promise::from_future(async move {
            let models: Vec<agent_core::ModelInfo> =
                match openrouter::list_models(&http, &api_key).await {
                    Ok(pairs) => models_from_pairs(pairs),
                    Err(e) => {
                        // Transient failure: serve an empty catalog (uncached)
                        // so a later call retries rather than poisoning the
                        // upstream caches with a stale fallback.
                        tracing::warn!("openrouter: live listModels failed: {e}");
                        Vec::new()
                    }
                };
            // Cache only a real, non-empty result.
            if !models.is_empty() {
                *cache.borrow_mut() = Some(models.clone());
            }
            agent_core::write_models(results.get(), &models);
            Ok(())
        })
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let mut input = pry!(agent_core::read_agent_request(pry!(pry!(params.get()).get_req())));
        input.model = self.resolve_model(input.model);
        let client = self.model_client();
        Promise::from_future(async move {
            let out = agent_core::run_agent(client.as_ref(), input, None, None).await;
            agent_core::write_agent_response(results.get().init_resp(), out);
            Ok(())
        })
    }

    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let sink = pry!(p.get_sink());
        // Optional live tool-event sink — absent callers just get no
        // per-call events.
        let events = if p.has_events() { Some(pry!(p.get_events())) } else { None };
        let mut input = pry!(agent_core::read_agent_request(pry!(p.get_req())));
        input.model = self.resolve_model(input.model);
        let client = self.model_client();
        Promise::from_future(async move {
            let out = agent_core::run_agent(client.as_ref(), input, Some(sink), events).await;
            agent_core::write_agent_response(results.get().init_resp(), out);
            Ok(())
        })
    }
}

impl OpenRouterProvider {
    fn resolve_model(&self, requested: String) -> String {
        if !requested.is_empty() {
            return requested;
        }
        self.model.borrow().clone()
    }

    fn model_client(&self) -> Box<dyn ModelClient> {
        Box::new(client::OpenRouterClient {
            api_key: self.api_key.borrow().clone(),
            http: self.http.clone(),
        })
    }
}

/// Turn the live catalog's `(id, name)` pairs into a chat catalog,
/// sorted by id for a stable order. Everything groups under one
/// "OpenRouter" label — the ids themselves carry the upstream vendor
/// (`anthropic/…`, `openai/…`), and the label names the grain that
/// holds the key, matching how the router buckets providers.
fn models_from_pairs(pairs: Vec<(String, String)>) -> Vec<agent_core::ModelInfo> {
    let mut pairs = pairs;
    pairs.sort();
    pairs
        .into_iter()
        .map(|(id, display_name)| agent_core::ModelInfo {
            id,
            display_name,
            provider: "OpenRouter".to_string(),
        })
        .collect()
}

/// Curated OpenRouter catalog used as the `DARUDE_OPENROUTER_MODELS`
/// override (comma-separated ids). The live path (a real key) ignores
/// this and serves `/api/v1/models` instead.
fn openrouter_models() -> Vec<agent_core::ModelInfo> {
    if let Ok(csv) = std::env::var("DARUDE_OPENROUTER_MODELS") {
        return csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|id| agent_core::ModelInfo {
                id: id.to_string(),
                display_name: id.to_string(),
                provider: "OpenRouter".to_string(),
            })
            .collect();
    }
    [
        ("openai/gpt-4o", "GPT-4o"),
        ("openai/gpt-4o-mini", "GPT-4o mini"),
        ("anthropic/claude-sonnet-4.5", "Claude Sonnet 4.5"),
    ]
    .iter()
    .map(|(id, name)| agent_core::ModelInfo {
        id: id.to_string(),
        display_name: name.to_string(),
        provider: "OpenRouter".to_string(),
    })
    .collect()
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
        // The key is grain-private state: it comes only from the
        // state-dir file and lives in this grain alone — never handed
        // to the chat/enforcer, never env-seeded.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        let read_state = |file: &str| {
            std::fs::read_to_string(state_dir.join(file))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_default()
        };
        let initial = read_state(KEY_FILE);
        if initial.is_empty() {
            eprintln!(
                "openrouter-provider: no API key yet; set one \
                 (write $DARUDE_STATE_DIR/{KEY_FILE}); calls will fail until then"
            );
        }
        // Default model: the state-dir file, else the env override.
        let initial_model = {
            let m = read_state(MODEL_FILE);
            if m.is_empty() {
                std::env::var("OPENROUTER_MODEL").unwrap_or_default()
            } else {
                m
            }
        };
        let api_key: Shared = Rc::new(RefCell::new(initial));
        let model: Shared = Rc::new(RefCell::new(initial_model));
        let http = reqwest::Client::new();
        // Shared grain-wide: the catalog is identical for every session,
        // so fetch it once and reuse it across sessions.
        let models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>> = Rc::new(RefCell::new(None));

        let factory_state = (api_key, model, http, models);
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let (api_key, model, http, models) = factory_state.clone();
                Box::pin(async move {
                    let provider = OpenRouterProvider { api_key, model, http, models };
                    let cap: llm_chat_v1::Client = capnp_rpc::new_client(provider);
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("openrouter-provider: serve_sessions ended: {e}");
            }
        });
        tracing::info!("openrouter-provider: ready");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_from_pairs_sorts_and_labels() {
        let pairs = vec![
            ("openai/gpt-4o".to_string(), "GPT-4o".to_string()),
            ("anthropic/claude-sonnet-4.5".to_string(), "Claude Sonnet 4.5".to_string()),
        ];
        let got = models_from_pairs(pairs);
        assert_eq!(got[0].id, "anthropic/claude-sonnet-4.5");
        assert_eq!(got[0].display_name, "Claude Sonnet 4.5");
        assert_eq!(got[1].id, "openai/gpt-4o");
        assert!(got.iter().all(|m| m.provider == "OpenRouter"));
    }
}
