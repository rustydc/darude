// agent() implementation for OpenAIProvider — tool-using loop.
//
// Flow per agent() call:
//
//   1. Read AgentRequest: messages, tools (List<OpaqueCap>), maxSteps.
//   2. For each OpaqueCap:
//        - ensure_loaded the schema into a per-call SchemaCache
//        - lower the interface to OpenAI tool definitions
//        - record (tool_name → cap_hook + method ordinal) for dispatch
//   3. Loop up to maxSteps:
//        - POST messages + tools to OpenAI /chat/completions
//        - If model returns text only: terminate, return AgentResponse{text}
//        - If model returns tool_calls: dispatch each, append result as
//          a "tool" role message, continue loop
//   4. Bail with `error` if maxSteps exhausted or any dispatch errors.
//
// STATUS: the loop machinery + schema/lowering integration are in
// place; dynamic capnp dispatch is stubbed at `dispatch_tool` and
// returns a placeholder error. The fake-mode path exercises every
// other piece end-to-end so we can prove the wire shape before
// completing the dispatch slice (which needs capnp's
// dynamic_struct / dynamic_value APIs threaded through new_call →
// AnyPointer params).

use anyhow::{anyhow, Context, Result};
use capnp::private::capability::ClientHook;
use capnp::schema_capnp::node;
use darude_runtime::{schema_cache::find_node, SchemaCache, ToolDialect};
use darude_wire::introspectable_capnp::opaque_cap;
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use serde_json::{json, Map, Value};

const DEFAULT_MAX_STEPS: u32 = 8;
const DEFAULT_MODEL: &str = "gpt-4o-mini";

pub async fn handle_agent(
    fake: bool,
    api_key: &str,
    http: &reqwest::Client,
    // Auto-generated wrapper: `agent(req :AgentRequest) -> (resp
    // :AgentResponse)` produces a params Reader with .get_req()
    // and a response Builder we fill in directly (caller does
    // results.get().init_resp() before passing in).
    params: llm_chat_v1::agent_params::Reader<'_>,
    mut response: llm_chat_v1::agent_response::Builder<'_>,
) -> Result<()> {
    let req = params.get_req()?;
    let max_steps = if req.get_max_steps() > 0 {
        req.get_max_steps()
    } else {
        DEFAULT_MAX_STEPS
    };

    // 1+2. Build SchemaCache + tool registry from the OpaqueCaps.
    let cache = SchemaCache::new();
    let mut tools_json: Vec<Value> = Vec::new();
    let mut registry: std::collections::HashMap<String, Tool> = Default::default();
    let tools_list = req.get_tools()?;
    for i in 0..tools_list.len() {
        let oc: opaque_cap::Reader<'_> = tools_list.get(i);
        let iface_id = oc.get_interface_id();
        let schema_bytes = oc.get_schema()?;
        cache.ensure_loaded(iface_id, schema_bytes).with_context(|| {
            format!("loading schema for tool[{i}] iface 0x{iface_id:016x}")
        })?;
        // Extract the cap as an untyped ClientHook via any generated
        // Client type (matches the pattern in BootstrapApiImpl).
        // .get_cap() returns AnyPointer::Reader directly (not Result),
        // .get_as_capability() needs a typed carrier — any generated
        // Client works since we unwrap to hook immediately.
        let cap_carrier: darude_wire::bootstrap_capnp::bootstrap_api::Client =
            oc.get_cap().get_as_capability()?;
        use capnp::capability::FromClientHook;
        let cap_hook = cap_carrier.into_client_hook();

        let (mut these_tools, methods) = cache.with_cgr(iface_id, |cgr| {
            let tools =
                darude_runtime::lower_to_tool_schema(cgr, iface_id, ToolDialect::OpenAI)?;
            let methods = collect_method_descriptors(cgr, iface_id)?;
            Ok((tools, methods))
        })?;
        for tool in these_tools.iter_mut() {
            let name = tool["function"]["name"]
                .as_str()
                .ok_or_else(|| anyhow!("tool missing function.name"))?
                .to_string();
            let method_name = name
                .rsplit('.')
                .next()
                .ok_or_else(|| anyhow!("malformed tool name {name}"))?;
            let m = methods
                .iter()
                .find(|m| m.name == method_name)
                .ok_or_else(|| anyhow!("dispatch lookup miss for {name}"))?;
            registry.insert(
                name.clone(),
                Tool {
                    cap_hook: cap_hook.add_ref(),
                    interface_id: iface_id,
                    method_ordinal: m.ordinal,
                    param_struct_id: m.param_struct_id,
                    result_struct_id: m.result_struct_id,
                },
            );
        }
        tools_json.append(&mut these_tools);
    }

    // Pre-seed conversation from AgentRequest.messages.
    let mut conversation: Vec<Value> = Vec::new();
    for m in req.get_messages()?.iter() {
        let role = match m.get_role()? {
            llm_chat_v1::Role::System => "system",
            llm_chat_v1::Role::User => "user",
            llm_chat_v1::Role::Assistant => "assistant",
        };
        let content = m.get_content()?.to_str()?.to_string();
        conversation.push(json!({ "role": role, "content": content }));
    }

    let model = {
        let m = req.get_model()?.to_str()?;
        if m.is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            m.to_string()
        }
    };
    let temperature = {
        let t = req.get_temperature();
        if t.is_nan() {
            None
        } else {
            Some(t)
        }
    };

    // 3. Tool-call loop.
    let mut steps_emitted: Vec<StepRecord> = Vec::new();
    let mut final_text = String::new();
    let mut error_text = String::new();
    for step in 1..=max_steps {
        let openai_resp = if fake {
            fake_openai_step(&conversation, &tools_json, step)
        } else {
            real_openai_step(http, api_key, &model, temperature, &conversation, &tools_json).await?
        };
        let assistant_content = openai_resp
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let input_tokens = openai_resp
            .pointer("/usage/prompt_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;
        let output_tokens = openai_resp
            .pointer("/usage/completion_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32;
        steps_emitted.push(StepRecord {
            kind: llm_chat_v1::StepKind::ModelTurn,
            text: assistant_content.clone(),
            tool_name: String::new(),
            tool_args: String::new(),
            input_tokens,
            output_tokens,
        });

        let tool_calls_val = openai_resp.pointer("/choices/0/message/tool_calls").cloned();
        let assistant_msg = openai_resp
            .pointer("/choices/0/message")
            .cloned()
            .unwrap_or_else(|| json!({"role": "assistant", "content": ""}));
        conversation.push(assistant_msg);

        let tool_calls = match tool_calls_val {
            Some(Value::Array(a)) if !a.is_empty() => a,
            _ => {
                final_text = assistant_content;
                break;
            }
        };

        for call in tool_calls {
            let id = call
                .pointer("/id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let fn_name = call
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args_str = call
                .pointer("/function/arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}")
                .to_string();
            let args_val: Value =
                serde_json::from_str(&args_str).unwrap_or(Value::Object(Map::new()));
            let result_json = match registry.get(&fn_name) {
                Some(tool) => dispatch_tool(&cache, tool, &args_val)
                    .await
                    .unwrap_or_else(|e| json!({ "error": e.to_string() })),
                None => json!({ "error": format!("no such tool: {fn_name}") }),
            };
            steps_emitted.push(StepRecord {
                kind: llm_chat_v1::StepKind::ToolResult,
                text: result_json.to_string(),
                tool_name: fn_name.clone(),
                tool_args: args_str.clone(),
                input_tokens: 0,
                output_tokens: 0,
            });
            conversation.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": result_json.to_string(),
            }));
        }
    }
    if final_text.is_empty() && error_text.is_empty() {
        error_text = format!("exceeded maxSteps ({max_steps})");
    }

    // 4. Pack into AgentResponse.
    response.reborrow().set_text(&final_text);
    response.reborrow().set_error(&error_text);
    let mut steps_b = response.init_steps(steps_emitted.len() as u32);
    for (i, s) in steps_emitted.iter().enumerate() {
        let mut e = steps_b.reborrow().get(i as u32);
        e.set_kind(s.kind);
        e.set_text(&s.text);
        e.set_tool_name(&s.tool_name);
        e.set_tool_args(&s.tool_args);
        e.set_input_tokens(s.input_tokens);
        e.set_output_tokens(s.output_tokens);
    }
    Ok(())
}

struct StepRecord {
    kind: llm_chat_v1::StepKind,
    text: String,
    tool_name: String,
    tool_args: String,
    input_tokens: u32,
    output_tokens: u32,
}

#[allow(dead_code)] // method_ordinal + struct ids used by the dispatch
                    // slice that lands the dynamic capnp call.
struct Tool {
    cap_hook: Box<dyn ClientHook>,
    interface_id: u64,
    method_ordinal: u16,
    param_struct_id: u64,
    result_struct_id: u64,
}

#[derive(Debug, Clone)]
struct MethodDescriptor {
    name: String,
    ordinal: u16,
    param_struct_id: u64,
    result_struct_id: u64,
}

fn collect_method_descriptors(
    cgr: capnp::schema_capnp::code_generator_request::Reader<'_>,
    iface_id: u64,
) -> Result<Vec<MethodDescriptor>> {
    find_node(cgr, iface_id, |n| {
        let iface = match n.which()? {
            node::Interface(i) => i,
            _ => return Err(anyhow!("not an interface")),
        };
        let methods = iface.get_methods()?;
        let mut out = Vec::new();
        for (idx, m) in methods.iter().enumerate() {
            out.push(MethodDescriptor {
                name: m.get_name()?.to_string()?,
                ordinal: idx as u16,
                param_struct_id: m.get_param_struct_type(),
                result_struct_id: m.get_result_struct_type(),
            });
        }
        Ok(out)
    })
}

/// Dispatch a tool call via dynamic capnp.
///
/// SLICE-IN-PROGRESS: today this returns a placeholder result so
/// the loop machinery + fake-mode path are fully exercisable. Real
/// implementation needs to:
///   1. cap_hook.new_call(interface_id, method_ordinal, None) →
///      typeless Request whose params are an AnyPointer.
///   2. Initialize that AnyPointer as a dynamic struct of
///      `param_struct_id`, populated from `args` JSON.
///   3. Send, await response.
///   4. Walk the result AnyPointer (as a dynamic struct of
///      `result_struct_id`), serialize back to JSON.
///
/// The capnp::dynamic_struct + dynamic_value APIs are present in
/// capnp 0.20 but their interaction with AnyPointer-typed
/// request/response slots needs care — separate slice.
async fn dispatch_tool(_cache: &SchemaCache, tool: &Tool, args: &Value) -> Result<Value> {
    Ok(json!({
        "stub": true,
        "note": "dynamic capnp dispatch not yet implemented",
        "would_call": {
            "interface_id": format!("0x{:016x}", tool.interface_id),
            "method_ordinal": tool.method_ordinal,
            "param_struct_id": format!("0x{:016x}", tool.param_struct_id),
            "args": args,
        }
    }))
}

async fn real_openai_step(
    http: &reqwest::Client,
    api_key: &str,
    model: &str,
    temperature: Option<f32>,
    conversation: &[Value],
    tools: &[Value],
) -> Result<Value> {
    let mut body = json!({
        "model": model,
        "messages": conversation,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
        body["tool_choice"] = json!("auto");
    }
    if let Some(t) = temperature {
        body["temperature"] = json!(t);
    }
    let res = http
        .post("https://api.openai.com/v1/chat/completions")
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("openai request: {e}"))?;
    if !res.status().is_success() {
        let s = res.status();
        let t = res.text().await.unwrap_or_default();
        return Err(anyhow!(
            "openai {}: {}",
            s,
            t.chars().take(500).collect::<String>()
        ));
    }
    res.json::<Value>()
        .await
        .map_err(|e| anyhow!("openai parse: {e}"))
}

/// Fake-mode: first step requests a tool call to the first
/// available tool; second step returns plain text. Lets the entire
/// loop run without an OpenAI key — useful for tests + dev.
fn fake_openai_step(conversation: &[Value], tools: &[Value], step: u32) -> Value {
    let saw_tool = conversation
        .iter()
        .any(|m| m.get("role") == Some(&json!("tool")));
    if step == 1 && !tools.is_empty() && !saw_tool {
        let first = &tools[0];
        let fn_name = first
            .pointer("/function/name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        return json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_fake_1",
                        "type": "function",
                        "function": {
                            "name": fn_name,
                            "arguments": "{}",
                        }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
        });
    }
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "fake-agent: done"
            }
        }],
        "usage": { "prompt_tokens": 15, "completion_tokens": 4 }
    })
}
