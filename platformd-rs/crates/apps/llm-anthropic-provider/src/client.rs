// Anthropic adapter: the `ModelClient` seam for agent-core.
//
// The interesting half of the multi-provider story lives here, because
// Anthropic's Messages API diverges from OpenAI in three ways the seam
// has to absorb:
//   - the system prompt is a top-level `system` field, not a message;
//   - a tool call is a `tool_use` content block on an assistant message
//     (not a separate `tool_calls` array);
//   - a tool result is a `tool_result` content block on a *user*
//     message, and consecutive results must be merged into one user
//     message so roles still alternate.
// agent-core's neutral `Turn` list makes all of that a pure translation;
// the loop itself is untouched.

use agent_core::{ModelClient, ModelTurn, ToolCall, ToolDef, Turn};
use anyhow::{anyhow, Result};
use darude_wire::text_writer_capnp::text_writer;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};

use crate::anthropic;
use crate::DEFAULT_MODEL;

/// Anthropic requires `max_tokens`; the neutral seam doesn't carry it
/// yet, so use a sane cap. (A future trait tweak could thread the
/// request's maxOutputTokens through.)
const DEFAULT_MAX_TOKENS: u32 = 4096;

pub struct AnthropicClient {
    pub api_key: String,
    pub http: reqwest::Client,
}

impl ModelClient for AnthropicClient {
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
            let (system, messages) = conv_to_anthropic(conv);
            let mut body = json!({
                "model": model,
                "max_tokens": DEFAULT_MAX_TOKENS,
                "messages": messages,
            });
            if !system.is_empty() {
                body["system"] = json!(system);
            }
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.iter().map(tooldef_to_anthropic).collect());
            }
            if let Some(t) = temperature {
                body["temperature"] = json!(t);
            }

            let resp = if let Some(sink) = sink {
                body["stream"] = json!(true);
                let sink = sink.clone();
                anthropic::post_stream(&self.http, &self.api_key, &body, move |chunk| {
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
                anthropic::post(&self.http, &self.api_key, &body).await?
            };

            Ok(parse_response(&resp))
        })
    }
}

/// Neutral turns → (system string, Anthropic `messages` array).
/// System turns fold into the top-level system field; tool results are
/// merged into a single trailing user message so roles alternate.
fn conv_to_anthropic(conv: &[Turn]) -> (String, Vec<Value>) {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_results: Vec<Value> = Vec::new();

    for turn in conv {
        match turn {
            Turn::System(s) => {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(s);
            }
            Turn::User(s) => {
                flush_results(&mut messages, &mut pending_results);
                messages.push(json!({ "role": "user", "content": s }));
            }
            Turn::Assistant { text, tool_calls } => {
                flush_results(&mut messages, &mut pending_results);
                let mut content: Vec<Value> = Vec::new();
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for tc in tool_calls {
                    let input: Value =
                        serde_json::from_str(&tc.args_json).unwrap_or_else(|_| json!({}));
                    content.push(json!({
                        "type": "tool_use", "id": tc.id, "name": tc.name, "input": input,
                    }));
                }
                if !content.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": content }));
                }
            }
            Turn::Tool { call_id, content } => {
                pending_results.push(json!({
                    "type": "tool_result", "tool_use_id": call_id, "content": content,
                }));
            }
        }
    }
    flush_results(&mut messages, &mut pending_results);
    (system, messages)
}

fn flush_results(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        messages.push(json!({ "role": "user", "content": std::mem::take(pending) }));
    }
}

/// Neutral tool def → Anthropic `{name, description, input_schema}`.
fn tooldef_to_anthropic(d: &ToolDef) -> Value {
    json!({
        "name": d.name,
        "description": d.description,
        "input_schema": d.parameters,
    })
}

/// Anthropic response JSON (buffered or reassembled stream) → ModelTurn.
fn parse_response(j: &Value) -> ModelTurn {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = j.get("content").and_then(Value::as_array) {
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("tool_use") => tool_calls.push(ToolCall {
                    id: b.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                    name: b.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    args_json: b.get("input").map(|v| v.to_string()).unwrap_or_else(|| "{}".into()),
                }),
                _ => {}
            }
        }
    }
    ModelTurn {
        text,
        tool_calls,
        input_tokens: j.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
        output_tokens: j.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_is_hoisted_and_tool_results_merge() {
        let conv = vec![
            Turn::System("manual".into()),
            Turn::System("cap-refs".into()),
            Turn::User("do it".into()),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![
                    ToolCall { id: "a".into(), name: "t1".into(), args_json: "{}".into() },
                    ToolCall { id: "b".into(), name: "t2".into(), args_json: "{\"x\":1}".into() },
                ],
            },
            Turn::Tool { call_id: "a".into(), content: "r1".into() },
            Turn::Tool { call_id: "b".into(), content: "r2".into() },
        ];
        let (system, messages) = conv_to_anthropic(&conv);
        // System turns folded into the top-level field.
        assert_eq!(system, "manual\n\ncap-refs");
        // user, assistant(2 tool_use), user(2 tool_result merged).
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["role"], "user");
        let results = messages[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["type"], "tool_result");
        assert_eq!(results[1]["tool_use_id"], "b");
    }

    #[test]
    fn parses_text_and_tool_use_blocks() {
        let resp = json!({
            "content": [
                { "type": "text", "text": "thinking " },
                { "type": "tool_use", "id": "tu_1", "name": "web_fetch", "input": { "url": "x" } },
                { "type": "text", "text": "done" },
            ],
            "usage": { "input_tokens": 12, "output_tokens": 7 },
        });
        let turn = parse_response(&resp);
        assert_eq!(turn.text, "thinking done");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "web_fetch");
        assert_eq!(turn.tool_calls[0].args_json, "{\"url\":\"x\"}");
        assert_eq!(turn.input_tokens, 12);
        assert_eq!(turn.output_tokens, 7);
    }
}
