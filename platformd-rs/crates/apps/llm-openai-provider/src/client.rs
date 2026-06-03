// OpenAI adapter: the `ModelClient` seam for agent-core.
//
// Translates agent-core's neutral conversation + tool defs into the
// OpenAI chat-completions wire shape, performs one model turn (buffered
// or streaming), and parses the response back into a neutral ModelTurn.
// Everything provider-specific about "talk to OpenAI" lives here +
// openai.rs; the loop itself is in agent-core.

use agent_core::{ModelClient, ModelTurn, ToolCall, ToolDef, Turn};
use anyhow::{anyhow, Result};
use darude_wire::text_writer_capnp::text_writer;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};

use crate::openai;
use crate::DEFAULT_MODEL;

pub struct OpenAIClient {
    pub api_key: String,
    pub http: reqwest::Client,
}

impl ModelClient for OpenAIClient {
    fn step<'a>(
        &'a self,
        conv: &'a [Turn],
        tools: &'a [ToolDef],
        model: &'a str,
        temperature: Option<f32>,
        sink: Option<&'a text_writer::Client>,
    ) -> LocalBoxFuture<'a, Result<ModelTurn>> {
        Box::pin(async move {
            let model = if model.is_empty() { DEFAULT_MODEL } else { model };
            let mut body = json!({ "model": model, "messages": conv_to_openai(conv) });
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.iter().map(tooldef_to_openai).collect());
                body["tool_choice"] = json!("auto");
            }
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }

            let resp = if let Some(sink) = sink {
                body["stream"] = json!(true);
                body["stream_options"] = json!({ "include_usage": true });
                let sink = sink.clone();
                openai::post_stream(&self.http, &self.api_key, &body, move |chunk| {
                    let sink = sink.clone();
                    Box::pin(async move {
                        let mut req = sink.append_request();
                        req.get().set_text(&chunk);
                        req.send().promise.await.map_err(|e| anyhow!("sink append: {e}"))?;
                        Ok(())
                    })
                })
                .await?
            } else {
                openai::post(&self.http, &self.api_key, &body).await?
            };

            Ok(parse_response(&resp))
        })
    }
}

/// Neutral turns → OpenAI `messages` array.
fn conv_to_openai(conv: &[Turn]) -> Vec<Value> {
    conv.iter()
        .map(|t| match t {
            Turn::System(s) => json!({ "role": "system", "content": s }),
            Turn::User(s) => json!({ "role": "user", "content": s }),
            Turn::Assistant { text, tool_calls } => {
                let mut m = json!({ "role": "assistant", "content": text });
                if !tool_calls.is_empty() {
                    m["tool_calls"] = Value::Array(
                        tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": { "name": tc.name, "arguments": tc.args_json },
                                })
                            })
                            .collect(),
                    );
                }
                m
            }
            Turn::Tool { call_id, content } => {
                json!({ "role": "tool", "tool_call_id": call_id, "content": content })
            }
        })
        .collect()
}

/// Neutral tool def → OpenAI `{type:function, function:{...}}` envelope.
fn tooldef_to_openai(d: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": d.name,
            "description": d.description,
            "parameters": d.parameters,
        },
    })
}

/// OpenAI response JSON (buffered or reassembled stream) → ModelTurn.
fn parse_response(j: &Value) -> ModelTurn {
    let text = j
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(arr) = j.pointer("/choices/0/message/tool_calls").and_then(Value::as_array) {
        for tc in arr {
            tool_calls.push(ToolCall {
                id: tc.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                name: tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string(),
                args_json: tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_string(),
            });
        }
    }
    ModelTurn {
        text,
        tool_calls,
        input_tokens: j.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
        output_tokens: j.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0)
            as u32,
    }
}
