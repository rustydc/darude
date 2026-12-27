// OpenRouter adapter: the `ModelClient` seam for agent-core.
//
// OpenRouter speaks the OpenAI *chat-completions* dialect (one
// endpoint fronting many vendors' models), which differs from both
// in-tree siblings: the OpenAI adapter targets the newer Responses API
// and the Anthropic adapter the Messages API. The shapes this seam
// absorbs:
//   - a tool call is a `tool_calls` array entry on the assistant
//     message (with a nested `function` envelope);
//   - a tool result is a `tool`-role message whose content is
//     text-only forever — so tool-result blobs (images, PDFs, text
//     files) ride as a sibling user message after the results;
//   - there is no mid-conversation tool delivery: `Turn::ToolsAdded`
//     renders its announcement as a system message in place and folds
//     the defs into the flat top-level tool array.
// agent-core's neutral `Turn` list makes all of that a pure
// translation; the loop itself is untouched.
//
// Assistant turns replay their `vendor` payload (the verbatim
// chat-completions message object from the prior step,
// `reasoning_details` included) so a reasoning model's state
// round-trips through multi-step tool use — OpenRouter's replay
// convention for the vendors that require it.

use agent_core::{ModelClient, ModelTurn, Part, StepParams, ToolCall, ToolDef, Turn};
use anyhow::{anyhow, Result};
use base64::prelude::*;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};

use crate::openrouter;
use crate::DEFAULT_MODEL;

pub struct OpenRouterClient {
    pub api_key: String,
    pub http: reqwest::Client,
}

impl ModelClient for OpenRouterClient {
    fn step<'a>(&'a self, p: StepParams<'a>) -> LocalBoxFuture<'a, Result<ModelTurn>> {
        // No deferred-declaration channel in chat-completions.
        let StepParams {
            conv,
            tools,
            model,
            temperature,
            max_output_tokens,
            reasoning_effort,
            sink,
            ..
        } = p;
        Box::pin(async move {
            let model = if model.is_empty() { DEFAULT_MODEL } else { model };
            let (messages, folded) = conv_to_openrouter(conv);
            let mut body = json!({
                "model": model,
                "messages": messages,
            });
            // Chat-completions has one flat tool array: builtins plus
            // whichever cap tools the ToolsAdded turns have activated.
            // (`deferred` defs not yet announced stay out — the model
            // reaches them through the expand builtin, same as the
            // legacy Anthropic rendering.)
            let mut tool_arr: Vec<Value> = tools.iter().map(tooldef_to_openrouter).collect();
            tool_arr.extend(folded.iter().map(tooldef_to_openrouter));
            if !tool_arr.is_empty() {
                body["tools"] = Value::Array(tool_arr);
                body["tool_choice"] = json!("auto");
            }
            // OpenRouter's unified reasoning param: it normalizes the
            // effort to each vendor's knob (a thinking budget for
            // Anthropic models, effort for OpenAI, …) and ignores it
            // on models with no reasoning support. "" defers to each
            // model's own default; "none" is the unified off switch
            // (best-effort — always-on reasoners ignore it).
            let reasoning = matches!(reasoning_effort, "low" | "medium" | "high");
            if reasoning {
                body["reasoning"] = json!({ "effort": reasoning_effort });
            } else if reasoning_effort == "none" {
                body["reasoning"] = json!({ "enabled": false });
            }
            // Reasoning and sampling temperature don't combine on
            // several upstream vendors; an explicitly requested effort
            // wins.
            if !reasoning {
                if let Some(t) = temperature {
                    body["temperature"] = json!(t);
                }
            }
            if let Some(m) = max_output_tokens {
                body["max_tokens"] = json!(m);
            }

            let resp = if let Some(sink) = sink {
                body["stream"] = json!(true);
                // The terminal chunk carries usage only when asked.
                body["stream_options"] = json!({ "include_usage": true });
                let sink = sink.clone();
                openrouter::post_stream(&self.http, &self.api_key, &body, move |chunk| {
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
                openrouter::post(&self.http, &self.api_key, &body).await?
            };

            Ok(parse_response(&resp))
        })
    }
}

/// One content part for a user message. Chat-completions' multimodal
/// vocabulary: `image_url` (data URI) for images, `file` for PDFs;
/// text files decode straight into text parts, headed by the file
/// name. Same degradation policy as the sibling adapters, so tool
/// behavior is provider-independent.
fn part_content(p: &Part) -> Value {
    match p {
        Part::Text(t) => json!({ "type": "text", "text": t }),
        Part::Blob { mime_type, file_name, data } => {
            if mime_type.starts_with("image/") {
                let url = format!("data:{mime_type};base64,{}", BASE64_STANDARD.encode(data));
                json!({ "type": "image_url", "image_url": { "url": url } })
            } else if Part::is_texty(mime_type) {
                match std::str::from_utf8(data) {
                    Ok(text) => json!({
                        "type": "text",
                        "text": format!(
                            "--- {} ({mime_type}) ---\n{text}",
                            if file_name.is_empty() { "attached file" } else { file_name },
                        ),
                    }),
                    Err(_) => json!({
                        "type": "text",
                        "text": format!(
                            "[attachment {} claims {mime_type} but is not valid UTF-8]",
                            if file_name.is_empty() { "(unnamed)" } else { file_name },
                        ),
                    }),
                }
            } else if mime_type == "application/pdf" {
                let url = format!("data:{mime_type};base64,{}", BASE64_STANDARD.encode(data));
                json!({
                    "type": "file",
                    "file": {
                        "filename": if file_name.is_empty() { "document.pdf" } else { file_name },
                        "file_data": url,
                    },
                })
            } else {
                json!({
                    "type": "text",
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

/// A user message's content: a plain string for the common single-text
/// case, else an array of content parts.
pub(crate) fn parts_to_content(parts: &[Part]) -> Value {
    if let [Part::Text(t)] = parts {
        return json!(t);
    }
    Value::Array(parts.iter().filter(|p| !blob_is_blank(p)).map(part_content).collect())
}

/// Neutral turns → (chat-completions `messages` array, folded tool
/// defs). A `tool`-role message's content is text-only in
/// chat-completions, so tool-result blobs ride as one sibling user
/// message *after* the run of tool results they belong to (the result
/// text carries the blob:// ids tying them together) — flushed late so
/// every result answering one assistant turn stays contiguous.
fn conv_to_openrouter(conv: &[Turn]) -> (Vec<Value>, Vec<ToolDef>) {
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_blobs: Vec<Value> = Vec::new();
    let mut folded: Vec<ToolDef> = Vec::new();

    for turn in conv {
        match turn {
            Turn::System(s) => {
                flush_blobs(&mut messages, &mut pending_blobs);
                messages.push(json!({ "role": "system", "content": s }));
            }
            Turn::ToolsAdded { text, tools } => {
                flush_blobs(&mut messages, &mut pending_blobs);
                // No native mid-conversation tool delivery here: the
                // announcement stays positional as a system message and
                // the defs join the flat tool array.
                if !text.is_empty() {
                    messages.push(json!({ "role": "system", "content": text }));
                }
                folded.extend(tools.iter().cloned());
            }
            Turn::User(parts) => {
                flush_blobs(&mut messages, &mut pending_blobs);
                messages.push(json!({ "role": "user", "content": parts_to_content(parts) }));
            }
            Turn::Assistant { text, tool_calls, vendor } => {
                flush_blobs(&mut messages, &mut pending_blobs);
                // Replay the verbatim message object from the step that
                // produced this turn (reasoning_details included — how
                // a reasoning model keeps its state across the loop).
                if let Some(v) = vendor {
                    if v.is_object() {
                        messages.push(v.clone());
                        continue;
                    }
                }
                let mut msg = json!({ "role": "assistant" });
                msg["content"] = if text.is_empty() { Value::Null } else { json!(text) };
                if !tool_calls.is_empty() {
                    msg["tool_calls"] = Value::Array(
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
                messages.push(msg);
            }
            Turn::Tool { call_id, content, blobs } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content,
                }));
                pending_blobs.extend(blobs.iter().filter(|b| !blob_is_blank(b)).map(part_content));
            }
        }
    }
    flush_blobs(&mut messages, &mut pending_blobs);
    (messages, folded)
}

fn flush_blobs(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        messages.push(json!({ "role": "user", "content": std::mem::take(pending) }));
    }
}

/// Neutral tool def → chat-completions function tool (nested
/// `function` envelope — the flat form is the Responses-API shape).
fn tooldef_to_openrouter(d: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": d.name,
            "description": d.description,
            "parameters": d.parameters,
        },
    })
}

/// Chat-completions JSON (buffered or streamed-then-reassembled) →
/// ModelTurn. The whole message object is kept as the turn's vendor
/// payload so the next step can replay it verbatim (reasoning_details
/// included).
fn parse_response(j: &Value) -> ModelTurn {
    let msg = j.pointer("/choices/0/message").cloned().unwrap_or(Value::Null);
    let mut tool_calls = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for c in calls {
            tool_calls.push(ToolCall {
                id: c.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                name: c.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string(),
                args_json: c
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    ModelTurn {
        text: msg.get("content").and_then(Value::as_str).unwrap_or("").to_string(),
        tool_calls,
        // OpenRouter reports the inclusive convention the wire contract
        // wants: prompt_tokens covers the whole prompt and
        // cached_tokens is the portion of it served from cache. No
        // cache-write figure exists.
        input_tokens: j.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32,
        output_tokens: j.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0)
            as u32,
        cache_read_tokens: j
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        cache_write_tokens: 0,
        model: j.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
        vendor: msg.is_object().then_some(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conv_renders_chat_completions_messages() {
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
            Turn::Tool { call_id: "c1".into(), content: "{\"ok\":true}".into(), blobs: vec![] },
        ];
        let (messages, folded) = conv_to_openrouter(&conv);
        assert!(folded.is_empty());
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "system");
        // Rich user message: parts array with image + file.
        let content = messages[1]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert!(content[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert_eq!(content[2]["type"], "file");
        assert_eq!(content[2]["file"]["filename"], "r.pdf");
        // Assistant text + nested-envelope tool call on one message.
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "checking");
        assert_eq!(messages[2]["tool_calls"][0]["type"], "function");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "t");
        // Tool result: text-only tool-role message.
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "c1");
        assert_eq!(messages[3]["content"], "{\"ok\":true}");
    }

    #[test]
    fn tool_result_blobs_ride_as_sibling_user_message_after_the_results() {
        let conv = vec![
            Turn::user_text("go"),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![
                    ToolCall { id: "a".into(), name: "t1".into(), args_json: "{}".into() },
                    ToolCall { id: "b".into(), name: "t2".into(), args_json: "{}".into() },
                ],
                vendor: None,
            },
            Turn::Tool {
                call_id: "a".into(),
                content: "r1".into(),
                blobs: vec![Part::Blob {
                    mime_type: "image/jpeg".into(),
                    file_name: "".into(),
                    data: vec![9],
                }],
            },
            Turn::Tool {
                call_id: "b".into(),
                content: "r2".into(),
                blobs: vec![
                    // Forgotten (blanked) blobs are dropped entirely.
                    Part::Blob {
                        mime_type: "image/png".into(),
                        file_name: "".into(),
                        data: vec![],
                    },
                ],
            },
        ];
        let (messages, _) = conv_to_openrouter(&conv);
        // user, assistant, tool, tool, THEN the blob sibling — the two
        // tool messages answering one assistant turn stay contiguous.
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[4]["role"], "user");
        let content = messages[4]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "image_url");
    }

    #[test]
    fn tools_added_renders_system_message_and_folds_defs() {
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
        let (messages, folded) = conv_to_openrouter(&conv);
        assert_eq!(messages.len(), 3);
        // Announcement stays positional as a system message...
        assert_eq!(messages[1]["role"], "system");
        assert!(messages[1]["content"].as_str().unwrap().contains("cap://echo"));
        // ...and the def comes back for flat inlining into `tools`.
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].name, "echo_ping");
        assert_eq!(tooldef_to_openrouter(&folded[0])["function"]["name"], "echo_ping");
    }

    #[test]
    fn assistant_vendor_message_replays_verbatim() {
        let vendor = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{ "id": "c1", "type": "function",
                             "function": { "name": "t", "arguments": "{}" } }],
            "reasoning_details": [{ "type": "reasoning.text", "text": "hmm" }],
        });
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
        let (messages, _) = conv_to_openrouter(&conv);
        // The vendor message replaces the reconstructed form entirely.
        assert_eq!(messages[1], vendor);
    }

    #[test]
    fn text_blobs_decode_into_headed_text_parts() {
        let conv = vec![Turn::User(vec![Part::Blob {
            mime_type: "text/csv".into(),
            file_name: "d.csv".into(),
            data: b"a,b\n1,2".to_vec(),
        }])];
        let (messages, _) = conv_to_openrouter(&conv);
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("--- d.csv (text/csv) ---\n"));
        assert!(text.ends_with("a,b\n1,2"));
    }

    #[test]
    fn parses_message_tool_calls_and_usage() {
        let resp = json!({
            "id": "gen-1",
            "model": "anthropic/claude-sonnet-4.5",
            "choices": [{ "message": {
                "role": "assistant",
                "content": "hello world",
                "tool_calls": [{ "id": "c9", "type": "function",
                                 "function": { "name": "web_fetch",
                                               "arguments": "{\"url\":\"x\"}" } }],
            }}],
            "usage": { "prompt_tokens": 12, "completion_tokens": 7,
                       "prompt_tokens_details": { "cached_tokens": 8 } },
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
        assert_eq!(turn.model, "anthropic/claude-sonnet-4.5");
        // The whole message object is kept for verbatim replay.
        assert_eq!(turn.vendor.as_ref().unwrap()["content"], "hello world");
    }

    #[test]
    fn parses_null_content_as_empty_text() {
        let resp = json!({
            "choices": [{ "message": { "role": "assistant", "content": null,
                "tool_calls": [{ "id": "c1", "type": "function",
                                 "function": { "name": "t", "arguments": "{}" } }] } }],
        });
        let turn = parse_response(&resp);
        assert_eq!(turn.text, "");
        assert_eq!(turn.tool_calls.len(), 1);
        assert!(turn.vendor.is_some());
    }
}
