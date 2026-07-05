// OpenAI provider app — holds the API key + outbound network.
//
// Authority: { secret: openai_key, egress: true, caps: [] }
//
// The trust terminus: the API key and outbound network capability live
// here and nowhere else. Compromise scope is one key and the prompts
// that transit through. The chat app and enforcer cannot see this
// process, its env, or anything in /darude/state on this instance.
//
// This is the production llm.chat.v1 provider. The agent() loop lowers
// each injected OpaqueCap to an OpenAI tool definition and dispatches
// tool calls dynamically against the cap — see agent.rs. (llm-fake is
// the wire-compatible stand-in used by the e2e scripts so tests don't
// need a key or egress.)

mod client;
mod key_ui;
mod openai;

use std::cell::RefCell;
use std::rc::Rc;

// Generated bindings for the test-only interfaces (Hello/Greeter/
// Bureau), built by build.rs alongside their CGR bytes. At the crate
// root because the generated code refers to itself as
// `crate::agent_test_capnp`.
#[cfg(test)]
mod agent_test_capnp {
    include!(concat!(env!("OUT_DIR"), "/agent_test_capnp.rs"));
}

use agent_core::{AgentOutput, ModelClient, ToolInput};
use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::{accept_cap, llm_chat_v1, persistent};
use serde_json::{json, Value};

pub(crate) const DEFAULT_MODEL: &str = "gpt-4o-mini";

struct OpenAIProvider {
    /// Shared with the key-entry UI: a key entered through the web UI
    /// takes effect on the next call without a restart.
    api_key: key_ui::KeyState,
    /// Default model picked through the web UI. Used when the
    /// per-request `model` field is empty (the chat grain leaves it
    /// empty today). Empty here means "fall back to DEFAULT_MODEL".
    model: key_ui::ModelState,
    fake: bool,
    /// Test-only scripted fake responses (one per agent step). Empty in
    /// production; `fake` is false there too.
    fake_script: Vec<agent_core::ModelTurn>,
    http: reqwest::Client,
    /// Cached live model catalog (from `/v1/models`), shared grain-wide
    /// across sessions. `None` until first fetched; the fetch is
    /// best-effort, so a failure falls back to the curated default
    /// without poisoning the cache.
    models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>>,
}

// LlmChatV1 extends(Persistent); the default save() returns
// "unimplemented" — the platform's caretaker handles save, not the
// provider (the grain never invokes save against the raw provider; the
// caretaker wraps it).
impl persistent::Server for OpenAIProvider {}

impl llm_chat_v1::Server for OpenAIProvider {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let mut messages: Vec<(String, String)> = Vec::new();
        for m in pry!(req.get_messages()).iter() {
            let role = role_str(pry!(m.get_role()));
            let content = pry!(pry!(m.get_content()).to_str()).to_string();
            messages.push((role.to_string(), content));
        }
        let model_in = pry!(pry!(req.get_model()).to_str()).to_string();
        let model = if !model_in.is_empty() {
            model_in
        } else {
            let saved = self.model.borrow().clone();
            if saved.is_empty() { DEFAULT_MODEL.to_string() } else { saved }
        };
        let temp = req.get_temperature();
        let temperature = if temp.is_nan() { None } else { Some(temp) };
        let max_out = req.get_max_output_tokens();

        let api_key = self.api_key.borrow().clone();
        let fake = self.fake;
        let http = self.http.clone();
        Promise::from_future(async move {
            if fake {
                let last_user = messages
                    .iter()
                    .rev()
                    .find(|(r, _)| r == "user")
                    .map(|(_, c)| c.clone())
                    .unwrap_or_default();
                let mut resp = results.get().init_resp();
                resp.set_text(&format!("fake-echo: {last_user}"));
                resp.set_model(&format!("{model}-fake"));
                resp.set_input_tokens(last_user.len() as u32);
                resp.set_output_tokens(last_user.len() as u32 + 11);
                resp.set_provider_response_id(&format!("fake-{}", now_millis()));
                return Ok(());
            }

            let mut body = json!({
                "model": model,
                "messages": messages
                    .iter()
                    .map(|(r, c)| json!({ "role": r, "content": c }))
                    .collect::<Vec<_>>(),
            });
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }
            if max_out != 0 {
                body["max_tokens"] = json!(max_out);
            }
            let j = openai::post(&http, &api_key, &body)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let mut resp = results.get().init_resp();
            resp.set_text(j.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or(""));
            resp.set_model(j.get("model").and_then(Value::as_str).unwrap_or(""));
            if let Some(u) = j.get("usage") {
                resp.set_input_tokens(u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32);
                resp.set_output_tokens(
                    u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
                );
            }
            resp.set_provider_response_id(j.get("id").and_then(Value::as_str).unwrap_or(""));
            Ok(())
        })
    }

    fn list_models(
        &mut self,
        _params: llm_chat_v1::ListModelsParams,
        mut results: llm_chat_v1::ListModelsResults,
    ) -> Promise<(), capnp::Error> {
        // Fake mode or an explicit override: serve the curated list
        // without hitting the network (tests rely on this path).
        if self.fake || std::env::var_os("DARUDE_OPENAI_MODELS").is_some() {
            agent_core::write_models(results.get(), &openai_models());
            return Promise::ok(());
        }
        // Serve the cached live catalog once we've fetched one.
        if let Some(models) = self.models.borrow().as_ref() {
            agent_core::write_models(results.get(), models);
            return Promise::ok(());
        }
        let api_key = self.api_key.borrow().clone();
        // No key yet: return an *empty* catalog (not the curated
        // fallback) and don't cache it. A non-empty fallback here would
        // be cached by everything upstream (the router builds its
        // catalog once; the chat UI caches it) and mask the real list
        // forever. Empty keeps the dropdown hidden until a key is
        // entered, at which point the next call fetches the live list.
        if api_key.is_empty() {
            agent_core::write_models(results.get(), &[]);
            return Promise::ok(());
        }
        let http = self.http.clone();
        let cache = self.models.clone();
        Promise::from_future(async move {
            let models = match openai::list_models(&http, &api_key).await {
                Ok(ids) => models_from_ids(ids),
                Err(e) => {
                    // Transient failure: serve an empty catalog (uncached)
                    // so a later call retries rather than poisoning the
                    // upstream caches with a stale fallback.
                    tracing::warn!("openai: live listModels failed: {e}");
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

impl OpenAIProvider {
    /// Apply the UI-picked default when the caller didn't specify one;
    /// the model client applies the hard DEFAULT_MODEL if still empty.
    fn resolve_model(&self, requested: String) -> String {
        if !requested.is_empty() {
            return requested;
        }
        self.model.borrow().clone()
    }

    /// Pick the model client for this turn: the real OpenAI adapter, or
    /// the provider-agnostic fake (tests / no-key stand-in).
    fn model_client(&self) -> Box<dyn ModelClient> {
        if self.fake {
            Box::new(agent_core::FakeClient { script: self.fake_script.clone() })
        } else {
            Box::new(client::OpenAIClient {
                api_key: self.api_key.borrow().clone(),
                http: self.http.clone(),
            })
        }
    }
}

/// Turn the live `/v1/models` ids into a chat catalog: drop the
/// non-chat models (embeddings, audio, image, …) the same endpoint
/// also lists, sort for a stable order, and label each with its id
/// (OpenAI exposes no display name).
fn models_from_ids(ids: Vec<String>) -> Vec<agent_core::ModelInfo> {
    let mut ids: Vec<String> = ids.into_iter().filter(|id| is_chat_model(id)).collect();
    ids.sort();
    ids.into_iter()
        .map(|id| agent_core::ModelInfo {
            display_name: id.clone(),
            id,
            provider: "OpenAI".to_string(),
        })
        .collect()
}

/// Heuristic: `/v1/models` mixes chat models with embeddings, audio,
/// image, and moderation models that can't serve chat completions.
/// Exclude the ones whose id carries a known non-chat marker.
fn is_chat_model(id: &str) -> bool {
    const NON_CHAT: &[&str] = &[
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "davinci",
        "babbage",
        "moderation",
        "audio",
        "realtime",
        "transcribe",
        "image",
        "search",
    ];
    !NON_CHAT.iter().any(|kw| id.contains(kw))
}

/// Curated OpenAI catalog used for fake mode and as the
/// `DARUDE_OPENAI_MODELS` override (comma-separated ids). The live
/// path (a real key) ignores this and serves `/v1/models` instead.
fn openai_models() -> Vec<agent_core::ModelInfo> {
    if let Ok(csv) = std::env::var("DARUDE_OPENAI_MODELS") {
        return csv
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|id| agent_core::ModelInfo {
                id: id.to_string(),
                display_name: id.to_string(),
                provider: "OpenAI".to_string(),
            })
            .collect();
    }
    [("gpt-4o", "GPT-4o"), ("gpt-4o-mini", "GPT-4o mini")]
        .iter()
        .map(|(id, name)| agent_core::ModelInfo {
            id: id.to_string(),
            display_name: name.to_string(),
            provider: "OpenAI".to_string(),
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

/// Pull everything the agent loop needs out of the request reader (the
/// cap hooks included) into owned values, so the loop can run in a
/// `'static` async block after the reader is gone.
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

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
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
        // The key is grain-private state: it comes only from the web UI
        // (saved in this grain's private state dir) and lives in this
        // grain alone — never handed to the chat or enforcer, never
        // seeded from the platform environment.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        // First-run: promote a launcher-supplied key/model (init.dat)
        // into the canonical grain-private files. No-op once configured.
        key_ui::seed_from_init(&state_dir);
        let initial = key_ui::load_persisted(&state_dir).unwrap_or_default();
        if initial.is_empty() {
            eprintln!(
                "openai-provider: no API key yet; set one via the grain's web UI \
                 (Agent (model)) — calls to OpenAI will fail until then"
            );
        }
        let api_key: key_ui::KeyState = Rc::new(RefCell::new(initial));
        let initial_model = key_ui::load_persisted_model(&state_dir).unwrap_or_default();
        let model: key_ui::ModelState = Rc::new(RefCell::new(initial_model));

        let http = reqwest::Client::new();
        // Shared grain-wide: the model catalog is the same for every
        // session, so fetch it once and reuse across sessions.
        let models: Rc<RefCell<Option<Vec<agent_core::ModelInfo>>>> = Rc::new(RefCell::new(None));
        let factory_state = (api_key.clone(), model.clone(), http, models);
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let (api_key, model, http, models) = factory_state.clone();
                Box::pin(async move {
                    let provider = OpenAIProvider {
                        api_key,
                        model,
                        fake: false,
                        fake_script: Vec::new(),
                        http,
                        models,
                    };
                    let cap: llm_chat_v1::Client = capnp_rpc::new_client(provider);
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("openai-provider: serve_sessions ended: {e}");
            }
        });
        tracing::info!("openai-provider: ready");

        // Serve the key-entry UI if this grain has an HTTP route
        // (the agent package gives the provider one). Bind after
        // serve_sessions starts so http.sock readiness implies the
        // session listener is up for downstream grains.
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            key_ui::serve(socket, api_key, model, state_dir).await?;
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
    use capnp::capability::{FromClientHook, Promise};
    use capnp::traits::HasTypeId;
    use capnp_rpc::pry;

    use crate::agent_test_capnp::{bureau, greeter, hello};

    // The CGR for the test schema — stands in for the OpaqueCap.schema
    // payload that ships on the wire in production.
    const AGENT_TEST_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/agent_test.schema.bin"));

    #[test]
    fn models_from_ids_filters_and_sorts() {
        let ids = vec![
            "gpt-4o".to_string(),
            "text-embedding-3-small".to_string(),
            "whisper-1".to_string(),
            "gpt-4o-mini".to_string(),
            "dall-e-3".to_string(),
            "o1".to_string(),
            "tts-1".to_string(),
        ];
        let got: Vec<String> = models_from_ids(ids).into_iter().map(|m| m.id).collect();
        // Non-chat models dropped; chat models sorted; ids kept verbatim.
        assert_eq!(got, vec!["gpt-4o", "gpt-4o-mini", "o1"]);
    }

    struct HelloImpl;
    impl hello::Server for HelloImpl {
        fn greet(
            &mut self,
            params: hello::GreetParams,
            mut results: hello::GreetResults,
        ) -> Promise<(), capnp::Error> {
            let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
            let msg = if name.is_empty() { "hello there".to_string() } else { format!("hello {name}") };
            results.get().set_message(&msg);
            Promise::ok(())
        }
    }

    struct GreeterImpl {
        name: String,
    }
    impl greeter::Server for GreeterImpl {
        fn greet(
            &mut self,
            _params: greeter::GreetParams,
            mut results: greeter::GreetResults,
        ) -> Promise<(), capnp::Error> {
            results.get().set_message(&format!("hello {}", self.name));
            Promise::ok(())
        }
    }

    struct BureauImpl;
    impl bureau::Server for BureauImpl {
        fn make_greeter(
            &mut self,
            params: bureau::MakeGreeterParams,
            mut results: bureau::MakeGreeterResults,
        ) -> Promise<(), capnp::Error> {
            let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
            let g: greeter::Client = capnp_rpc::new_client(GreeterImpl { name });
            results.get().set_greeter(g);
            Promise::ok(())
        }
        fn call_greeter(
            &mut self,
            params: bureau::CallGreeterParams,
            mut results: bureau::CallGreeterResults,
        ) -> Promise<(), capnp::Error> {
            let g = pry!(pry!(params.get()).get_g());
            let req = g.greet_request();
            Promise::from_future(async move {
                let resp = req.send().promise.await?;
                let msg = resp.get()?.get_message()?;
                results.get().set_echoed(msg);
                Ok(())
            })
        }
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    fn tool_call_turn(id: &str, fn_name: &str, args: Value) -> agent_core::ModelTurn {
        agent_core::ModelTurn {
            text: String::new(),
            tool_calls: vec![agent_core::ToolCall {
                id: id.to_string(),
                name: fn_name.to_string(),
                args_json: args.to_string(),
            }],
            input_tokens: 10,
            output_tokens: 5,
        }
    }

    fn text_turn(text: &str) -> agent_core::ModelTurn {
        agent_core::ModelTurn { text: text.to_string(), ..Default::default() }
    }

    // Proves the full dynamic-dispatch path: an OpaqueCap carrying CGR
    // bytes is loaded at runtime, lowered to a tool, fake-mode "calls"
    // it, and the JSON-args -> param-struct -> cap call -> result-struct
    // -> JSON-result hop round-trips.
    #[test]
    fn basic_dispatch() {
        block_on(async {
            let provider =
                OpenAIProvider { api_key: Rc::new(RefCell::new(String::new())), model: Rc::new(RefCell::new(String::new())), fake: true, fake_script: vec![], http: reqwest::Client::new(), models: Rc::new(RefCell::new(None)) };
            let client: llm_chat_v1::Client = capnp_rpc::new_client(provider);

            let mut req = client.agent_request();
            {
                let mut areq = req.get().init_req();
                {
                    let mut msgs = areq.reborrow().init_messages(1);
                    let mut m = msgs.reborrow().get(0);
                    m.set_role(llm_chat_v1::Role::User);
                    m.set_content("please greet someone");
                }
                areq.reborrow().set_max_steps(4);
                areq.reborrow().set_temperature(f32::NAN);
                let mut tools = areq.reborrow().init_tools(1);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(<hello::Client as HasTypeId>::TYPE_ID);
                oc.set_label("hello");
                oc.set_schema(AGENT_TEST_SCHEMA);
                let hello_cap: hello::Client = capnp_rpc::new_client(HelloImpl);
                oc.reborrow().init_cap().set_as_capability(hello_cap.into_client_hook());
            }

            let resp = req.send().promise.await.expect("agent call");
            let ar = resp.get().unwrap().get_resp().unwrap();
            assert_eq!(ar.get_error().unwrap().to_str().unwrap(), "", "no error");
            assert_eq!(ar.get_text().unwrap().to_str().unwrap(), "fake-agent: done");

            let steps = ar.get_steps().unwrap();
            let mut tool_result: Option<(String, String)> = None;
            for s in steps.iter() {
                if matches!(s.get_kind().unwrap(), llm_chat_v1::StepKind::ToolResult) {
                    tool_result = Some((
                        s.get_tool_name().unwrap().to_str().unwrap().to_string(),
                        s.get_text().unwrap().to_str().unwrap().to_string(),
                    ));
                }
            }
            let (name, text) = tool_result.expect("a tool_result step");
            // Label "hello" becomes the tool prefix.
            assert_eq!(name, "hello_greet");
            let result: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(result.get("message").and_then(Value::as_str), Some("hello there"));
        });
    }

    // Proves cap-ref translation end-to-end: a typed-cap return mints a
    // new cap-ref + new tools; calling the new tool dispatches against
    // it; and passing the cap-ref back as a param resolves to the real
    // cap at the receiver.
    #[test]
    fn cap_ref_translation() {
        block_on(async {
            // cap://1 is the Bureau (initial tool). makeGreeter's
            // returned Greeter becomes cap://2.
            let script = vec![
                tool_call_turn("c1", "bureau_makeGreeter", json!({ "name": "world" })),
                tool_call_turn("c2", "greeter_greet", json!({})),
                tool_call_turn("c3", "bureau_callGreeter", json!({ "g": "cap://2" })),
                text_turn("all done"),
            ];
            let provider =
                OpenAIProvider { api_key: Rc::new(RefCell::new(String::new())), model: Rc::new(RefCell::new(String::new())), fake: true, fake_script: script, http: reqwest::Client::new(), models: Rc::new(RefCell::new(None)) };
            let client: llm_chat_v1::Client = capnp_rpc::new_client(provider);

            let mut req = client.agent_request();
            {
                let mut areq = req.get().init_req();
                {
                    let mut msgs = areq.reborrow().init_messages(1);
                    let mut m = msgs.reborrow().get(0);
                    m.set_role(llm_chat_v1::Role::User);
                    m.set_content("greet someone, then echo it");
                }
                areq.reborrow().set_max_steps(8);
                areq.reborrow().set_temperature(f32::NAN);
                let mut tools = areq.reborrow().init_tools(1);
                let mut oc = tools.reborrow().get(0);
                oc.set_interface_id(<bureau::Client as HasTypeId>::TYPE_ID);
                oc.set_label("bureau");
                oc.set_schema(AGENT_TEST_SCHEMA);
                let bureau_cap: bureau::Client = capnp_rpc::new_client(BureauImpl);
                oc.reborrow().init_cap().set_as_capability(bureau_cap.into_client_hook());
            }

            let resp = req.send().promise.await.expect("agent call");
            let ar = resp.get().unwrap().get_resp().unwrap();
            assert_eq!(ar.get_error().unwrap().to_str().unwrap(), "", "no error");
            assert_eq!(ar.get_text().unwrap().to_str().unwrap(), "all done");

            let mut by_tool: std::collections::HashMap<String, String> = Default::default();
            for s in ar.get_steps().unwrap().iter() {
                if matches!(s.get_kind().unwrap(), llm_chat_v1::StepKind::ToolResult) {
                    by_tool.insert(
                        s.get_tool_name().unwrap().to_str().unwrap().to_string(),
                        s.get_text().unwrap().to_str().unwrap().to_string(),
                    );
                }
            }

            // makeGreeter's typed return became a cap-ref string.
            let mg: Value = serde_json::from_str(&by_tool["bureau_makeGreeter"]).unwrap();
            let greeter_ref = mg.get("greeter").and_then(Value::as_str).expect("greeter field");
            assert!(greeter_ref.starts_with("cap://"), "greeter is a cap-ref: {greeter_ref}");

            // The newly-introduced tool — named from the returned cap's
            // interface (sanitized lowercase: "Greeter" -> "greeter") —
            // dispatched against the new cap.
            let gr: Value = serde_json::from_str(&by_tool["greeter_greet"]).unwrap();
            assert_eq!(gr.get("message").and_then(Value::as_str), Some("hello world"));

            // The cap-ref param resolved to the real cap at the receiver.
            let cg: Value = serde_json::from_str(&by_tool["bureau_callGreeter"]).unwrap();
            assert_eq!(cg.get("echoed").and_then(Value::as_str), Some("hello world"));
        });
    }
}
