// Anthropic provider app — holds the Anthropic API key + outbound
// network, and speaks the same llm.chat.v1 interface as the OpenAI
// provider. Authority: { secret: anthropic_key, egress: true }.
//
// The point of this crate: it shares the entire agent loop with the
// OpenAI provider via `agent-core`, differing only in its `ModelClient`
// impl (client.rs) and HTTP layer (anthropic.rs). Two keys, two
// processes, two disjoint compromise scopes — but one agent loop. A
// consumer (chat / enforcer / a model-router grain) can't tell which
// provider is behind the caretaker; both export llm.chat.v1.
//
// Key handling is intentionally lean here (env or a state-dir file) —
// the OpenAI grain's web key UI could be factored out and shared later.

mod anthropic;
mod client;

use std::cell::RefCell;
use std::rc::Rc;

use agent_core::{AgentOutput, ModelClient, ToolInput};
use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::{accept_cap, llm_chat_v1, persistent};
use serde_json::{json, Value};

pub(crate) const DEFAULT_MODEL: &str = "claude-haiku-4-5";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const KEY_FILE: &str = "anthropic_key";

type Shared = Rc<RefCell<String>>;

struct AnthropicProvider {
    api_key: Shared,
    model: Shared,
    http: reqwest::Client,
    /// Cached live model catalog (from `/v1/models`), shared grain-wide
    /// across sessions. `None` until first fetched; a failed fetch falls
    /// back to the curated default without poisoning the cache.
    models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>>,
}

impl persistent::Server for AnthropicProvider {}

impl llm_chat_v1::Server for AnthropicProvider {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        // Split system turns out (Anthropic wants them top-level).
        let mut system = String::new();
        let mut messages: Vec<Value> = Vec::new();
        for m in pry!(req.get_messages()).iter() {
            let role = role_str(pry!(m.get_role()));
            let content = pry!(pry!(m.get_content()).to_str()).to_string();
            if role == "system" {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&content);
            } else {
                messages.push(json!({ "role": role, "content": content }));
            }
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
            if !system.is_empty() {
                body["system"] = json!(system);
            }
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }
            let j = anthropic::post(&http, &api_key, &body)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let mut resp = results.get().init_resp();
            // Concatenate text blocks.
            let mut text = String::new();
            if let Some(blocks) = j.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("text") {
                        text.push_str(b.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                }
            }
            resp.set_text(&text);
            resp.set_model(j.get("model").and_then(Value::as_str).unwrap_or(&model));
            resp.set_input_tokens(
                j.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
            );
            resp.set_output_tokens(
                j.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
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
        if std::env::var_os("DARUDE_ANTHROPIC_MODELS").is_some() {
            agent_core::write_models(results.get(), &anthropic_models());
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
            let models: Vec<agent_core::ModelInfo> = match anthropic::list_models(&http, &api_key)
                .await
            {
                Ok(pairs) => pairs
                    .into_iter()
                    .map(|(id, display_name)| agent_core::ModelInfo {
                        id,
                        display_name,
                        provider: "Anthropic".to_string(),
                    })
                    .collect(),
                Err(e) => {
                    // Transient failure: serve an empty catalog (uncached)
                    // so a later call retries rather than poisoning the
                    // upstream caches with a stale fallback.
                    tracing::warn!("anthropic: live listModels failed: {e}");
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
        let (messages, tools, model, temperature, max_steps) =
            pry!(read_agent_request(pry!(pry!(params.get()).get_req())));
        let model = self.resolve_model(model);
        let client = self.model_client();
        Promise::from_future(async move {
            let out = agent_core::run_agent(
                client.as_ref(),
                messages,
                tools,
                model,
                temperature,
                max_steps,
                None,
                None,
            )
            .await;
            write_agent_response(results.get().init_resp(), out);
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
        let (messages, tools, model, temperature, max_steps) =
            pry!(read_agent_request(pry!(p.get_req())));
        let model = self.resolve_model(model);
        let client = self.model_client();
        Promise::from_future(async move {
            let out = agent_core::run_agent(
                client.as_ref(),
                messages,
                tools,
                model,
                temperature,
                max_steps,
                Some(sink),
                events,
            )
            .await;
            write_agent_response(results.get().init_resp(), out);
            Ok(())
        })
    }
}

impl AnthropicProvider {
    fn resolve_model(&self, requested: String) -> String {
        if !requested.is_empty() {
            return requested;
        }
        self.model.borrow().clone()
    }

    fn model_client(&self) -> Box<dyn ModelClient> {
        Box::new(client::AnthropicClient {
            api_key: self.api_key.borrow().clone(),
            http: self.http.clone(),
        })
    }
}

/// Curated Anthropic catalog used as the `DARUDE_ANTHROPIC_MODELS`
/// override (comma-separated ids). The live path (a real key) ignores
/// this and serves `/v1/models` instead.
fn anthropic_models() -> Vec<agent_core::ModelInfo> {
    if let Ok(csv) = std::env::var("DARUDE_ANTHROPIC_MODELS") {
        return csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|id| agent_core::ModelInfo {
                id: id.to_string(),
                display_name: id.to_string(),
                provider: "Anthropic".to_string(),
            })
            .collect();
    }
    [
        ("claude-opus-4-8", "Claude Opus 4.8"),
        ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
        ("claude-haiku-4-5", "Claude Haiku 4.5"),
    ]
    .iter()
    .map(|(id, name)| agent_core::ModelInfo {
        id: id.to_string(),
        display_name: name.to_string(),
        provider: "Anthropic".to_string(),
    })
    .collect()
}

fn role_str(role: llm_chat_v1::Role) -> &'static str {
    match role {
        llm_chat_v1::Role::System => "system",
        llm_chat_v1::Role::User => "user",
        llm_chat_v1::Role::Assistant => "assistant",
    }
}

fn read_agent_request(
    req: llm_chat_v1::agent_request::Reader,
) -> Result<(Vec<(String, String)>, Vec<ToolInput>, String, Option<f32>, u32), capnp::Error> {
    let mut messages = Vec::new();
    for m in req.get_messages()?.iter() {
        let role = role_str(m.get_role()?);
        messages.push((role.to_string(), m.get_content()?.to_str()?.to_string()));
    }
    let mut tools = Vec::new();
    for oc in req.get_tools()?.iter() {
        let cap: accept_cap::Client = oc.get_cap().get_as_capability()?;
        tools.push(ToolInput {
            interface_id: oc.get_interface_id(),
            schema: oc.get_schema()?.to_vec(),
            label: oc.get_label()?.to_str()?.to_string(),
            hook: cap.into_client_hook(),
        });
    }
    let model = req.get_model()?.to_str()?.to_string();
    let temp = req.get_temperature();
    let temperature = if temp.is_nan() { None } else { Some(temp) };
    let max_steps = req.get_max_steps();
    Ok((messages, tools, model, temperature, max_steps))
}

fn write_agent_response(mut resp: llm_chat_v1::agent_response::Builder, out: AgentOutput) {
    resp.reborrow().set_text(&out.text);
    resp.reborrow().set_error(&out.error);
    let mut steps = resp.init_steps(out.steps.len() as u32);
    for (i, s) in out.steps.iter().enumerate() {
        let mut e = steps.reborrow().get(i as u32);
        e.set_kind(match s.kind {
            agent_core::StepKind::ModelTurn => llm_chat_v1::StepKind::ModelTurn,
            agent_core::StepKind::ToolResult => llm_chat_v1::StepKind::ToolResult,
        });
        e.set_text(&s.text);
        e.set_tool_name(&s.tool_name);
        e.set_tool_args(&s.tool_args);
        e.set_input_tokens(s.input_tokens);
        e.set_output_tokens(s.output_tokens);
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
        // The key is grain-private state: it comes only from the
        // state-dir file (set through the web UI) and lives in this
        // grain alone — never handed to the chat/enforcer, never env-seeded.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        let initial = std::fs::read_to_string(state_dir.join(KEY_FILE))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        if initial.is_empty() {
            eprintln!(
                "anthropic-provider: no API key yet; set one via the grain's web UI \
                 (write $DARUDE_STATE_DIR/{KEY_FILE}); calls will fail until then"
            );
        }
        let api_key: Shared = Rc::new(RefCell::new(initial));
        let model: Shared =
            Rc::new(RefCell::new(std::env::var("ANTHROPIC_MODEL").unwrap_or_default()));
        let http = reqwest::Client::new();
        // Shared grain-wide: the catalog is identical for every session,
        // so fetch it once and reuse it across sessions.
        let models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>> = Rc::new(RefCell::new(None));

        let factory_state = (api_key, model, http, models);
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let (api_key, model, http, models) = factory_state.clone();
                Box::pin(async move {
                    let provider = AnthropicProvider { api_key, model, http, models };
                    let cap: llm_chat_v1::Client = capnp_rpc::new_client(provider);
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("anthropic-provider: serve_sessions ended: {e}");
            }
        });
        tracing::info!("anthropic-provider: ready");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
