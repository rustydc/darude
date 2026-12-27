// OpenAI adapter: the `ModelClient` seam for agent-core.
//
// Translates agent-core's neutral conversation + tool defs into the
// OpenAI Responses wire shape, performs one model turn (buffered or
// streaming), and parses the response back into a neutral ModelTurn.
// Everything provider-specific about "talk to OpenAI" lives here +
// openai.rs; the loop itself is in agent-core.
//
// Why Responses (not chat-completions): tool results can carry image
// content parts (chat-completions' `tool` role is text-only forever),
// and reasoning models round-trip their reasoning items across the
// steps of a tool loop. We run it stateless — `store: false`, the
// full conversation resent each step, encrypted reasoning content
// requested so nothing depends on server-side state.

use agent_core::{ModelClient, ModelTurn, Part, StepParams, ToolCall, ToolDef, Turn};
use anyhow::{anyhow, Result};
use base64::prelude::*;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};

use crate::openai;
use crate::DEFAULT_MODEL;

pub struct OpenAIClient {
    pub api_key: String,
    pub http: reqwest::Client,
}

impl ModelClient for OpenAIClient {
    fn step<'a>(&'a self, p: StepParams<'a>) -> LocalBoxFuture<'a, Result<ModelTurn>> {
        let StepParams {
            conv,
            tools,
            deferred,
            model,
            temperature,
            max_output_tokens,
            reasoning_effort,
            sink,
        } = p;
        Box::pin(async move {
            let model = if model.is_empty() { DEFAULT_MODEL } else { model };
            let mut body = json!({
                "model": model,
                "input": conv_to_openai(conv),
                // Stateless: the loop owns the conversation and resends
                // it each step. Nothing persists at OpenAI, matching the
                // platform's the-provider-holds-no-state posture.
                "store": false,
                // With store:false, reasoning models hand their
                // reasoning state back as encrypted content on the
                // reasoning items, which we replay verbatim (see the
                // vendor payload). Non-reasoning models just don't
                // produce reasoning items.
                "include": ["reasoning.encrypted_content"],
            });
            // The top-level `tools` param carries only the small inline
            // set (loop builtins) so it stays byte-stable across steps
            // and turns — cap-derived tools ride in-stream as
            // `additional_tools` input items at the point they were
            // granted/expanded (see conv_to_openai), which is what
            // keeps OpenAI's prefix cache warm as the tool set grows.
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.iter().map(tooldef_to_openai).collect());
            }
            if !tools.is_empty() || !deferred.is_empty() {
                body["tool_choice"] = json!("auto");
            }
            // Only explicit tiers ride the wire. "" defers to the
            // server default (reasoning models reason on their own);
            // "none" has nothing to map to — the o-series can't
            // disable reasoning — so it degrades to the default too.
            // Non-reasoning models (gpt-4o…) reject the param
            // outright, so skip rather than fail the whole turn.
            let tiered = matches!(reasoning_effort, "low" | "medium" | "high");
            let reasoning = tiered && supports_reasoning(model);
            if reasoning {
                body["reasoning"] = json!({ "effort": reasoning_effort });
            } else if tiered {
                tracing::debug!("openai: {model} has no reasoning knob; effort ignored");
            }
            // Reasoning models reject sampling temperature; the
            // requested effort wins.
            if !reasoning {
                if let Some(t) = temperature {
                    body["temperature"] = json!(t);
                }
            }
            if let Some(m) = max_output_tokens {
                body["max_output_tokens"] = json!(m);
            }

            let resp = if let Some(sink) = sink {
                body["stream"] = json!(true);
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

/// OpenAI models that accept the Responses `reasoning` param — the
/// o-series and the gpt-5 family. Chat models without a reasoning mode
/// (gpt-4o…) 400 on the param, so the caller gates on this instead of
/// passing the effort through blindly. Extend as models ship.
fn supports_reasoning(model: &str) -> bool {
    ["o1", "o3", "o4", "gpt-5"].iter().any(|p| model.starts_with(p))
}

/// One input content part for a message part. `in_tool_result`
/// restricts blobs to what a function_call_output accepts everywhere
/// (text + images); PDFs there degrade to a text note — same policy as
/// the Anthropic adapter, so tool behavior is provider-independent.
fn part_content(p: &Part, in_tool_result: bool) -> Value {
    match p {
        Part::Text(t) => json!({ "type": "input_text", "text": t }),
        Part::Blob { mime_type, file_name, data } => {
            if mime_type.starts_with("image/") {
                let url = format!("data:{mime_type};base64,{}", BASE64_STANDARD.encode(data));
                json!({ "type": "input_image", "image_url": url })
            } else if Part::is_texty(mime_type) {
                // Text decodes straight into an input_text part, headed
                // by the file name so the model knows what it's reading.
                match std::str::from_utf8(data) {
                    Ok(text) => json!({
                        "type": "input_text",
                        "text": format!(
                            "--- {} ({mime_type}) ---\n{text}",
                            if file_name.is_empty() { "attached file" } else { file_name },
                        ),
                    }),
                    Err(_) => json!({
                        "type": "input_text",
                        "text": format!(
                            "[attachment {} claims {mime_type} but is not valid UTF-8]",
                            if file_name.is_empty() { "(unnamed)" } else { file_name },
                        ),
                    }),
                }
            } else if mime_type == "application/pdf" && !in_tool_result {
                let url = format!("data:{mime_type};base64,{}", BASE64_STANDARD.encode(data));
                json!({
                    "type": "input_file",
                    "filename": if file_name.is_empty() { "document.pdf" } else { file_name },
                    "file_data": url,
                })
            } else {
                json!({
                    "type": "input_text",
                    "text": format!(
                        "[attachment {} of type {} cannot be shown here]",
                        if file_name.is_empty() { "(unnamed)" } else { file_name },
                        mime_type,
                    ),
                })
            }
        }
    }
}

/// A forgotten blob's payload is blanked in place (see agent-core's
/// blob_forget); skip those when rendering.
fn blob_is_blank(p: &Part) -> bool {
    matches!(p, Part::Blob { data, .. } if data.is_empty())
}

/// Blobs that nest inside a function_call_output (text + images). PDFs
/// don't — they ride as a sibling user message right after it. Same
/// policy as the Anthropic adapter, so tool behavior is
/// provider-independent.
fn inlines_in_tool_result(p: &Part) -> bool {
    match p {
        Part::Text(_) => true,
        Part::Blob { mime_type, .. } => {
            mime_type.starts_with("image/") || Part::is_texty(mime_type)
        }
    }
}

/// A user/system input message item. Single-text messages use the
/// plain-string content form; anything richer becomes a part array.
pub(crate) fn input_message(role: &str, parts: &[Part]) -> Value {
    if let [Part::Text(t)] = parts {
        return json!({ "role": role, "content": t });
    }
    let content: Vec<Value> =
        parts.iter().filter(|p| !blob_is_blank(p)).map(|p| part_content(p, false)).collect();
    json!({ "role": role, "content": content })
}

/// Neutral turns → Responses `input` item array.
fn conv_to_openai(conv: &[Turn]) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    for t in conv {
        match t {
            Turn::System(s) => items.push(json!({ "role": "system", "content": s })),
            Turn::ToolsAdded { text, tools } => {
                // Tools become available AT this point in the input —
                // the Responses API's native mid-conversation tool
                // delivery ("Tools in an additional_tools item become
                // available only after that item appears in the
                // input"). Appending here instead of growing the
                // top-level `tools` param preserves the cached prefix.
                if !text.is_empty() {
                    items.push(json!({ "role": "system", "content": text }));
                }
                if !tools.is_empty() {
                    items.push(json!({
                        "type": "additional_tools",
                        "role": "developer",
                        "tools": tools.iter().map(tooldef_to_openai).collect::<Vec<_>>(),
                    }));
                }
            }
            Turn::User(parts) => items.push(input_message("user", parts)),
            Turn::Assistant { text, tool_calls, vendor } => {
                // Replay the verbatim output items from the step that
                // produced this turn — message, function_call, and
                // reasoning items (whose encrypted content is how a
                // reasoning model keeps its state across the loop).
                if let Some(Value::Array(prior)) = vendor {
                    if !prior.is_empty() {
                        items.extend(prior.iter().cloned());
                        continue;
                    }
                }
                if !text.is_empty() {
                    items.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
                for tc in tool_calls {
                    items.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": tc.args_json,
                    }));
                }
            }
            Turn::Tool { call_id, content, blobs } => {
                // function_call_output content accepts text + images.
                // PDFs ride as a sibling user message right after it
                // (the result text carries the blob:// id tying them
                // together).
                let live: Vec<&Part> = blobs.iter().filter(|b| !blob_is_blank(b)).collect();
                let (inline, siblings): (Vec<&&Part>, Vec<&&Part>) =
                    live.iter().partition(|b| inlines_in_tool_result(b));
                let output = if inline.is_empty() {
                    json!(content)
                } else {
                    let mut parts = vec![json!({ "type": "input_text", "text": content })];
                    parts.extend(inline.iter().map(|b| part_content(b, true)));
                    Value::Array(parts)
                };
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
                if !siblings.is_empty() {
                    let content: Vec<Value> =
                        siblings.iter().map(|b| part_content(b, false)).collect();
                    items.push(json!({ "role": "user", "content": content }));
                }
            }
        }
    }
    items
}

/// Neutral tool def → Responses function tool (flat, no `function`
/// envelope — that was the chat-completions shape).
fn tooldef_to_openai(d: &ToolDef) -> Value {
    json!({
        "type": "function",
        "name": d.name,
        "description": d.description,
        "parameters": d.parameters,
    })
}

/// The response's assistant text: every output_text part of every
/// message item, concatenated.
pub(crate) fn output_text(j: &Value) -> String {
    let mut text = String::new();
    if let Some(items) = j.get("output").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for p in parts {
                    if p.get("type").and_then(Value::as_str) == Some("output_text") {
                        text.push_str(p.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                }
            }
        }
    }
    text
}

/// Responses JSON (buffered or streamed-then-reassembled) → ModelTurn.
/// The full output-item array is kept as the turn's vendor payload so
/// the next step can replay it verbatim (reasoning items included).
fn parse_response(j: &Value) -> ModelTurn {
    let mut tool_calls = Vec::new();
    if let Some(items) = j.get("output").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                tool_calls.push(ToolCall {
                    id: item.get("call_id").and_then(Value::as_str).unwrap_or("").to_string(),
                    name: item.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    args_json: item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                });
            }
        }
    }
    ModelTurn {
        text: output_text(j),
        tool_calls,
        input_tokens: j.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
        output_tokens: j.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0)
            as u32,
        // OpenAI already reports the wire contract's inclusive
        // convention: cached_tokens is a subset of input_tokens. No
        // cache-write figure exists (caching is automatic).
        cache_read_tokens: j
            .pointer("/usage/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        cache_write_tokens: 0,
        vendor: j.get("output").filter(|o| o.as_array().is_some_and(|a| !a.is_empty())).cloned(),
        model: j.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conv_renders_input_items() {
        let conv = vec![
            Turn::System("manual".into()),
            Turn::User(vec![
                Part::Text("look".into()),
                Part::Blob { mime_type: "image/png".into(), file_name: "".into(), data: vec![1] },
                Part::Blob {
                    mime_type: "application/pdf".into(),
                    file_name: "r.pdf".into(),
                    data: vec![2],
                },
            ]),
            Turn::Assistant {
                text: "checking".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    args_json: "{\"x\":1}".into(),
                }],
                vendor: None,
            },
            Turn::Tool {
                call_id: "c1".into(),
                content: "{\"ok\":true}".into(),
                blobs: vec![Part::Blob {
                    mime_type: "image/jpeg".into(),
                    file_name: "".into(),
                    data: vec![3],
                }],
            },
        ];
        let items = conv_to_openai(&conv);
        assert_eq!(items[0]["role"], "system");
        // Rich user message: parts array with image + file.
        let content = items[1]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
        assert!(content[1]["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        assert_eq!(content[2]["type"], "input_file");
        assert_eq!(content[2]["filename"], "r.pdf");
        // Assistant text + function_call are separate items.
        assert_eq!(items[2]["role"], "assistant");
        assert_eq!(items[3]["type"], "function_call");
        assert_eq!(items[3]["call_id"], "c1");
        // Tool result with an image → content-part array output.
        assert_eq!(items[4]["type"], "function_call_output");
        let out = items[4]["output"].as_array().unwrap();
        assert_eq!(out[0]["type"], "input_text");
        assert_eq!(out[1]["type"], "input_image");
    }

    #[test]
    fn tool_result_pdfs_ride_as_sibling_user_message() {
        let conv = vec![
            Turn::user_text("go"),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    args_json: "{}".into(),
                }],
                vendor: None,
            },
            Turn::Tool {
                call_id: "c1".into(),
                content: "{\"ok\":true}".into(),
                blobs: vec![
                    Part::Blob {
                        mime_type: "application/pdf".into(),
                        file_name: "x.pdf".into(),
                        data: vec![9],
                    },
                    // Forgotten (blanked) blobs are dropped entirely.
                    Part::Blob {
                        mime_type: "image/png".into(),
                        file_name: "".into(),
                        data: vec![],
                    },
                ],
            },
        ];
        let items = conv_to_openai(&conv);
        // No inline blobs → plain-string output, then the sibling.
        assert_eq!(items[2]["type"], "function_call_output");
        assert_eq!(items[2]["output"], "{\"ok\":true}");
        assert_eq!(items[3]["role"], "user");
        let content = items[3]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "input_file");
        assert_eq!(content[0]["filename"], "x.pdf");
    }

    #[test]
    fn text_blobs_decode_into_headed_input_text() {
        let conv = vec![Turn::User(vec![Part::Blob {
            mime_type: "text/csv".into(),
            file_name: "d.csv".into(),
            data: b"a,b\n1,2".to_vec(),
        }])];
        let items = conv_to_openai(&conv);
        let content = items[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("--- d.csv (text/csv) ---\n"));
        assert!(text.ends_with("a,b\n1,2"));
    }

    #[test]
    fn assistant_vendor_items_replay_verbatim() {
        let vendor = json!([
            { "type": "reasoning", "id": "rs_1", "encrypted_content": "opaque" },
            { "type": "function_call", "call_id": "c1", "name": "t", "arguments": "{}" },
        ]);
        let conv = vec![
            Turn::user_text("go"),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    args_json: "{}".into(),
                }],
                vendor: Some(vendor.clone()),
            },
        ];
        let items = conv_to_openai(&conv);
        // The vendor items replace the reconstructed forms entirely.
        assert_eq!(items.len(), 3);
        assert_eq!(items[1], vendor[0]);
        assert_eq!(items[2], vendor[1]);
    }

    #[test]
    fn tools_added_renders_announcement_and_additional_tools_item() {
        let conv = vec![
            Turn::System("manual".into()),
            Turn::ToolsAdded {
                text: "Capabilities you hold:\n  cap://echo — echo tool".into(),
                tools: vec![ToolDef {
                    name: "echo_ping".into(),
                    description: "ping".into(),
                    parameters: json!({ "type": "object", "properties": {} }),
                }],
            },
            Turn::user_text("go"),
        ];
        let items = conv_to_openai(&conv);
        assert_eq!(items.len(), 4);
        // Announcement rides as a system item at the grant point...
        assert_eq!(items[1]["role"], "system");
        assert!(items[1]["content"].as_str().unwrap().contains("cap://echo"));
        // ...followed by the additional_tools item with full schemas.
        assert_eq!(items[2]["type"], "additional_tools");
        assert_eq!(items[2]["role"], "developer");
        let tools = items[2]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["name"], "echo_ping");
        assert_eq!(items[3]["role"], "user");
        // An empty ToolsAdded (all parked behind expand) renders only
        // its announcement — no empty additional_tools item.
        let conv = vec![Turn::ToolsAdded { text: "caps".into(), tools: vec![] }];
        let items = conv_to_openai(&conv);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["role"], "system");
    }

    #[test]
    fn reasoning_support_is_gated_by_model_family() {
        assert!(supports_reasoning("o3-mini"));
        assert!(supports_reasoning("gpt-5"));
        assert!(supports_reasoning("gpt-5-mini"));
        assert!(!supports_reasoning("gpt-4o"));
        assert!(!supports_reasoning("gpt-4o-mini"));
        assert!(!supports_reasoning(""));
    }

    #[test]
    fn parses_message_and_function_call_items() {
        let resp = json!({
            "status": "completed",
            "output": [
                { "type": "reasoning", "id": "rs_1", "summary": [] },
                { "type": "message", "role": "assistant", "content": [
                    { "type": "output_text", "text": "hello " },
                    { "type": "output_text", "text": "world" },
                ]},
                { "type": "function_call", "call_id": "c9", "name": "web_fetch",
                  "arguments": "{\"url\":\"x\"}" },
            ],
            "usage": { "input_tokens": 12, "output_tokens": 7,
                       "input_tokens_details": { "cached_tokens": 8 } },
        });
        let turn = parse_response(&resp);
        assert_eq!(turn.text, "hello world");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "c9");
        assert_eq!(turn.tool_calls[0].args_json, "{\"url\":\"x\"}");
        assert_eq!(turn.input_tokens, 12);
        assert_eq!(turn.output_tokens, 7);
        assert_eq!(turn.cache_read_tokens, 8);
        assert_eq!(turn.cache_write_tokens, 0);
        assert_eq!(turn.vendor.as_ref().unwrap().as_array().unwrap().len(), 3);
    }
}
