// Fake LLM — wire-compatible stand-in for llm-openai-provider used
// by the e2e scripts. No network, no API key, no egress requirement.
// Responses are deterministic in the same shape llm-openai-provider's
// fake mode produces so MVP-era assertions
// (fake-echo: <msg>, model=gpt-4o-mini-fake, etc.) still hold.

use agent_core::{AgentOutput, ModelClient, ModelTurn, ToolCall, ToolDef, ToolInput, Turn};
use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::{accept_cap, llm_chat_v1, persistent};
use darude_wire::text_writer_capnp::text_writer;
use futures::future::LocalBoxFuture;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

struct FakeLlm;

/// Deterministic "model" for agent() turns, driven by directives the
/// caller embeds in its last user message — one per line:
///
///   !tool <tool_name> <json-args>
///
/// Each directive becomes one model turn emitting exactly that tool
/// call; the closing turn echoes every tool result back as
/// `fake-tools: [...]` so an e2e can assert the full round trip
/// (dispatch → membrane → grain → result → model) from the chat reply
/// alone. No directives = no tool calls (the plain "fake-agent: done"
/// path, preserved for the older assertions).
struct DirectiveClient {
    directives: Vec<ToolCall>,
}

/// Parse `!tool name {json}` lines out of a message.
fn parse_directives(msg: &str) -> Vec<ToolCall> {
    let mut out = Vec::new();
    for line in msg.lines() {
        let Some(rest) = line.trim().strip_prefix("!tool ") else { continue };
        let rest = rest.trim();
        let (name, args) = match rest.split_once(char::is_whitespace) {
            Some((n, a)) => (n.to_string(), a.trim().to_string()),
            None => (rest.to_string(), "{}".to_string()),
        };
        if name.is_empty() {
            continue;
        }
        out.push(ToolCall {
            id: format!("call_fake_{}", out.len() + 1),
            name,
            args_json: args,
        });
    }
    out
}

impl ModelClient for DirectiveClient {
    fn step<'a>(
        &'a self,
        conv: &'a [Turn],
        _tools: &'a [ToolDef],
        _model: &'a str,
        _temperature: Option<f32>,
        _sink: Option<&'a text_writer::Client>,
    ) -> LocalBoxFuture<'a, Result<ModelTurn>> {
        Box::pin(async move {
            // Count only the turns THIS agent invocation produced: the
            // chat hands us the full conversation history, so anything
            // before the last user message belongs to earlier turns and
            // must not shift our directive index (or leak its tool
            // results into the closing echo).
            let since = conv
                .iter()
                .rposition(|t| matches!(t, Turn::User(_)))
                .map(|i| i + 1)
                .unwrap_or(0);
            let tail = &conv[since..];
            let step_no = tail.iter().filter(|t| matches!(t, Turn::Assistant { .. })).count();
            if let Some(call) = self.directives.get(step_no) {
                return Ok(ModelTurn {
                    text: String::new(),
                    tool_calls: vec![call.clone()],
                    input_tokens: 10,
                    output_tokens: 5,
                });
            }
            // Closing turn: surface the raw tool results so callers
            // (and tests) can see exactly what came back.
            let results: Vec<&str> = tail
                .iter()
                .filter_map(|t| match t {
                    Turn::Tool { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .collect();
            Ok(ModelTurn {
                text: format!("fake-tools: [{}]", results.join(", ")),
                input_tokens: 15,
                output_tokens: 4,
                ..Default::default()
            })
        })
    }
}

/// Pull the agent request into owned values (mirrors the real
/// providers' read_agent_request).
fn read_agent_request(
    req: llm_chat_v1::agent_request::Reader,
) -> capnp::Result<(Vec<(String, String)>, Vec<ToolInput>, String, u32)> {
    let mut messages = Vec::new();
    for m in req.get_messages()?.iter() {
        let role = match m.get_role()? {
            llm_chat_v1::Role::System => "system",
            llm_chat_v1::Role::Assistant => "assistant",
            llm_chat_v1::Role::User => "user",
        };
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
    Ok((messages, tools, model, req.get_max_steps()))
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

// LlmChatV1 extends(Persistent); the default save() returns
// "unimplemented" which is what we want — the platform's caretaker
// (not the raw provider) handles save.
impl persistent::Server for FakeLlm {}

impl llm_chat_v1::Server for FakeLlm {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        // Last user message; if there isn't one, fall back to empty.
        let mut last_user = String::new();
        let msgs = pry!(req.get_messages());
        for i in (0..msgs.len()).rev() {
            let m = msgs.get(i);
            if matches!(pry!(m.get_role()), llm_chat_v1::Role::User) {
                last_user = pry!(pry!(m.get_content()).to_str()).to_string();
                break;
            }
        }
        let text = format!("fake-echo: {last_user}");
        let mut resp = results.get().init_resp();
        resp.set_text(&text);
        resp.set_model("gpt-4o-mini-fake");
        resp.set_input_tokens(last_user.len() as u32);
        resp.set_output_tokens(last_user.len() as u32 + 11);
        resp.set_provider_response_id(&format!("fake-{}", now_millis()));
        Promise::ok(())
    }

    // withTag is gone from llm.chat.v1 — delegation tagging is now
    // the generic Taggable interface, handled entirely by the
    // platform caretaker (taggable.capnp). Providers never see it.

    fn list_models(
        &mut self,
        _params: llm_chat_v1::ListModelsParams,
        mut results: llm_chat_v1::ListModelsResults,
    ) -> Promise<(), capnp::Error> {
        let models = [("gpt-4o-mini-fake", "Fake model", "Fake")];
        let mut list = results.get().init_models(models.len() as u32);
        for (i, (id, name, prov)) in models.iter().enumerate() {
            let mut e = list.reborrow().get(i as u32);
            e.set_id(id);
            e.set_display_name(name);
            e.set_provider(prov);
        }
        Promise::ok(())
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let (messages, tools, model, max_steps) =
            pry!(read_agent_request(pry!(pry!(params.get()).get_req())));
        let directives = messages
            .iter()
            .rev()
            .find(|(role, _)| role == "user")
            .map(|(_, content)| parse_directives(content))
            .unwrap_or_default();
        if directives.is_empty() {
            // No directives: keep the historical fixed reply — no
            // tool calls, no loop, same shape older e2e asserts on.
            let mut resp = results.get().init_resp();
            resp.set_text("fake-agent: done");
            resp.set_error("");
            let _ = resp.init_steps(0);
            return Promise::ok(());
        }
        // Directive mode: run the REAL agent loop (introspection,
        // dynamic dispatch, cap-ref registry) against the scripted
        // model, so a tool call travels the same path a live
        // provider's would — through the membrane and back.
        let steps_needed = directives.len() as u32 + 1;
        let client = DirectiveClient { directives };
        Promise::from_future(async move {
            let out = agent_core::run_agent(
                &client,
                messages,
                tools,
                model,
                None,
                max_steps.max(steps_needed),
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
        // Take the last user message and echo it back through the
        // sink word-by-word with a small delay — visibly streams
        // through the chat-app's SSE pipeline.
        let req = pry!(pry!(params.get()).get_req());
        let mut last_user = String::new();
        let msgs = pry!(req.get_messages());
        for i in (0..msgs.len()).rev() {
            let m = msgs.get(i);
            if matches!(pry!(m.get_role()), llm_chat_v1::Role::User) {
                last_user = pry!(pry!(m.get_content()).to_str()).to_string();
                break;
            }
        }
        let sink: darude_wire::text_writer_capnp::text_writer::Client =
            pry!(pry!(params.get()).get_sink());
        // Optional live tool-event sink: replay a fixed started →
        // finished pair for a pretend tool so the chat UI's badge
        // rendering can be exercised without a real provider.
        let events = if pry!(params.get()).has_events() {
            Some(pry!(pry!(params.get()).get_events()))
        } else {
            None
        };
        let full = format!("fake-stream: {last_user}");
        let chunks: Vec<String> = split_for_streaming(&full);
        Promise::from_future(async move {
            if let Some(events) = &events {
                let send = |phase, result: &str| {
                    let mut req = events.tool_event_request();
                    {
                        let mut e = req.get().init_ev();
                        e.set_call_id("call_fake_1");
                        e.set_tool_name("fake_tool");
                        e.set_phase(phase);
                        e.set_args("{\"query\":\"fake\"}");
                        e.set_result(result);
                        e.set_is_error(false);
                    }
                    req.send().promise
                };
                let _ = send(llm_chat_v1::ToolEventPhase::Started, "").await;
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                let _ = send(llm_chat_v1::ToolEventPhase::Finished, "{\"ok\":true}").await;
            }
            for chunk in &chunks {
                let mut req = sink.append_request();
                req.get().set_text(chunk);
                if req.send().promise.await.is_err() {
                    // Sink unreachable; stop early but still return
                    // a valid AgentResponse so the caller can see
                    // partial output in resp.text.
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            let mut resp = results.get().init_resp();
            resp.set_text(&full);
            resp.set_error("");
            let _ = resp.init_steps(0);
            Ok(())
        })
    }
}

/// Split a string for visible chunked streaming. Splits on
/// whitespace, keeping the trailing space on each chunk so the
/// receiver can append() and see words land sequentially without
/// having to insert spaces themselves.
fn split_for_streaming(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in s.chars() {
        current.push(c);
        if c == ' ' {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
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
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(|_ctx: SessionContext| {
                Box::pin(async {
                    let cap: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("llm-fake: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_directives;

    #[test]
    fn directives_parse_name_and_args() {
        let msg = "please do things\n!tool web_fetch {\"url\":\"http://x\"}\n!tool ping\n";
        let d = parse_directives(msg);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].name, "web_fetch");
        assert_eq!(d[0].args_json, "{\"url\":\"http://x\"}");
        assert_eq!(d[1].name, "ping");
        assert_eq!(d[1].args_json, "{}");
        assert_ne!(d[0].id, d[1].id, "each call gets its own id");
        assert!(parse_directives("no directives here").is_empty());
    }
}
