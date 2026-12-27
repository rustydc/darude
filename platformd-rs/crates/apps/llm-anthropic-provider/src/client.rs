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
//
// Multimodal: user parts and tool-result blobs render as content
// blocks — `image` for image/*, `document` for PDFs (user turns only;
// tool_result accepts text + image blocks). Assistant turns replay
// their `vendor` payload (the verbatim content-block array from the
// prior step, thinking blocks included) so signed thinking state
// round-trips through multi-step tool use.

use agent_core::{ModelClient, ModelTurn, Part, StepParams, ToolCall, ToolDef, Turn};
use anyhow::{anyhow, Result};
use base64::prelude::*;
use futures::future::LocalBoxFuture;
use serde_json::{json, Value};

use crate::anthropic;
use crate::DEFAULT_MODEL;

/// Anthropic requires `max_tokens`; used when the request doesn't
/// carry a maxOutputTokens of its own.
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Beta flag for mid-conversation tool changes: tools declared with
/// `defer_loading: true` stay out of the rendered (and cached) prompt
/// prefix entirely, and enter the model's context via `tool_addition`
/// blocks on system-role messages at the point they became available.
const TOOL_STREAM_BETA: &str = "mid-conversation-tool-changes-2026-07-01";

/// Models that support the mid-conversation-tool-changes beta (Claude
/// Opus 5 and the Fable/Mythos tier onward). Everything else — the
/// haiku default included — takes the legacy rendering: active tools
/// inlined flat, ToolsAdded text folded into the system prompt.
/// Extend as models ship.
fn supports_tool_stream(model: &str) -> bool {
    ["claude-opus-5", "claude-fable-5", "claude-mythos-5"].iter().any(|p| model.starts_with(p))
}

/// Models on the adaptive-thinking API (the 4.6 generation onward):
/// reasoning is asked for with `thinking: {type: "adaptive"}` plus
/// `output_config.effort`, and the legacy `budget_tokens` shape is
/// rejected. Earlier thinking-capable models (haiku-4-5, sonnet-4-5,
/// opus-4-5, …) still take `{type: "enabled", budget_tokens}`.
/// Extend as models ship.
fn uses_adaptive_thinking(model: &str) -> bool {
    [
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-mythos-5",
    ]
    .iter()
    .any(|p| model.starts_with(p))
}

/// Models where thinking cannot be disabled (`{type: "disabled"}` is
/// rejected — it is always on). "none" degrades to omitting the param.
fn always_thinks(model: &str) -> bool {
    ["claude-fable-5", "claude-mythos-5"].iter().any(|p| model.starts_with(p))
}

/// Legacy thinking budget for an effort tier (API minimum is 1024,
/// and the budget must stay below `max_tokens` — apply_reasoning bumps
/// `max_tokens` by the budget so the answer keeps its full room).
fn thinking_budget(effort: &str) -> u32 {
    match effort {
        "low" => 2048,
        "medium" => 8192,
        _ => 16384,
    }
}

/// Apply the request's reasoning effort to `body` (which already
/// carries `max_tokens`). Returns true when thinking was explicitly
/// tiered on — the caller must then leave `temperature` unset (the
/// API rejects the combination).
///
/// "" is the stack's default: reasoning models reason. On the
/// adaptive generation that costs nothing to ask for — the model
/// decides per turn whether and how much to think — so it goes on,
/// unless the caller steered sampling (`sampling` = a temperature is
/// set; the two knobs conflict, and an absent effort defers to the
/// explicit temperature). Legacy models stay off by default: their
/// thinking needs a fixed budget, a flat cost bump nobody asked for.
///
/// "none" is the explicit off switch, best-effort: `{type:
/// "disabled"}` where the API accepts it, omitted on models that
/// always think and on legacy models (already off).
fn apply_reasoning(body: &mut Value, model: &str, effort: &str, sampling: bool) -> bool {
    let modern = uses_adaptive_thinking(model);
    match effort {
        "" => {
            if modern && !sampling {
                body["thinking"] = json!({ "type": "adaptive" });
            }
            false
        }
        "none" => {
            if modern && !always_thinks(model) {
                body["thinking"] = json!({ "type": "disabled" });
            }
            false
        }
        _ => {
            if modern {
                body["thinking"] = json!({ "type": "adaptive" });
                body["output_config"] = json!({ "effort": effort });
            } else {
                let budget = thinking_budget(effort);
                let max = body["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS as u64) as u32;
                body["max_tokens"] = json!(max.saturating_add(budget));
                body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            }
            true
        }
    }
}

pub struct AnthropicClient {
    pub api_key: String,
    pub http: reqwest::Client,
}

impl ModelClient for AnthropicClient {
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
            let modern = supports_tool_stream(model);
            let (system, messages, folded) = conv_to_anthropic(conv, modern);
            let mut body = json!({
                "model": model,
                "max_tokens": max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
                "messages": messages,
            });
            if !system.is_empty() {
                // Block form so the prefix breakpoint can ride on it: a
                // breakpoint here caches everything before it — the
                // tool array and the system prompt — across the steps
                // of the loop and the turns of the conversation.
                body["system"] = json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": { "type": "ephemeral" },
                }]);
            }
            // Modern: inline builtins + every cap tool declared
            // deferred (excluded from the rendered prompt until a
            // tool_addition references it), so the array — and the
            // cached prefix — never changes shape as tools activate.
            // Legacy: builtins + the currently-active defs, flat.
            let mut tool_arr: Vec<Value> = tools.iter().map(tooldef_to_anthropic).collect();
            if modern {
                tool_arr.extend(deferred.iter().map(|d| {
                    let mut v = tooldef_to_anthropic(d);
                    v["defer_loading"] = json!(true);
                    v
                }));
            } else {
                tool_arr.extend(folded.iter().map(tooldef_to_anthropic));
            }
            if !tool_arr.is_empty() {
                body["tools"] = Value::Array(tool_arr);
            }
            let reasoning =
                apply_reasoning(&mut body, model, reasoning_effort, temperature.is_some());
            // Thinking and sampling temperature are mutually exclusive
            // on this API; an explicitly requested effort wins.
            if !reasoning {
                if let Some(t) = temperature {
                    body["temperature"] = json!(t);
                }
            }
            mark_incremental_cache(&mut body);
            let beta = modern.then_some(TOOL_STREAM_BETA);

            let resp = if let Some(sink) = sink {
                body["stream"] = json!(true);
                let sink = sink.clone();
                anthropic::post_stream(&self.http, &self.api_key, &body, beta, move |chunk| {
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
                anthropic::post(&self.http, &self.api_key, &body, beta).await?
            };

            Ok(parse_response(&resp))
        })
    }
}

/// Move the incremental cache breakpoint to the newest user message:
/// its last text/tool_result block gets `cache_control`, so each loop
/// step (and each conversation turn) re-reads the whole prior prefix
/// from cache and writes only the new suffix. The marker is metadata —
/// content hashing ignores it — so moving it forward never invalidates
/// what's already cached.
fn mark_incremental_cache(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else { return };
    for m in messages.iter_mut().rev() {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = m.get_mut("content") else { return };
        // String content → single-text-block form, marked.
        if let Some(s) = content.as_str().map(str::to_string) {
            *content = json!([{
                "type": "text",
                "text": s,
                "cache_control": { "type": "ephemeral" },
            }]);
            return;
        }
        if let Some(blocks) = content.as_array_mut() {
            if let Some(last) = blocks.last_mut() {
                let kind = last.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "text" | "tool_result" | "image" | "document") {
                    last["cache_control"] = json!({ "type": "ephemeral" });
                }
            }
        }
        return;
    }
}

/// One content block for a message part. `in_tool_result` restricts
/// the vocabulary to what a tool_result's content accepts (text +
/// image); PDFs there degrade to a text note — the Tool arm routes
/// them around as sibling document blocks instead, so this arm only
/// fires if one slips through.
fn part_block(p: &Part, in_tool_result: bool) -> Value {
    match p {
        Part::Text(t) => json!({ "type": "text", "text": t }),
        Part::Blob { mime_type, file_name, data } => {
            if mime_type.starts_with("image/") {
                json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": BASE64_STANDARD.encode(data),
                    },
                })
            } else if Part::is_texty(mime_type) {
                // Text decodes straight into a text block, headed by
                // the file name so the model knows what it's reading.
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
            } else if mime_type == "application/pdf" && !in_tool_result {
                let mut block = json!({
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": "application/pdf",
                        "data": BASE64_STANDARD.encode(data),
                    },
                });
                if !file_name.is_empty() {
                    block["title"] = json!(file_name);
                }
                block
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

/// Blobs that nest inside a tool_result's content (text + images). PDFs
/// don't — they ride as sibling document blocks in the same user
/// message instead.
fn inlines_in_tool_result(p: &Part) -> bool {
    match p {
        Part::Text(_) => true,
        Part::Blob { mime_type, .. } => {
            mime_type.starts_with("image/") || Part::is_texty(mime_type)
        }
    }
}

/// A user message's content: a plain string for the common single-text
/// case, else an array of content blocks.
pub(crate) fn parts_to_content(parts: &[Part]) -> Value {
    if let [Part::Text(t)] = parts {
        return json!(t);
    }
    Value::Array(parts.iter().filter(|p| !blob_is_blank(p)).map(|p| part_block(p, false)).collect())
}

/// Neutral turns → (system string, Anthropic `messages` array, folded
/// tool defs). System turns fold into the top-level system field; tool
/// results are merged into a single trailing user message so roles
/// alternate.
///
/// `modern` selects how `Turn::ToolsAdded` renders. Modern (the
/// mid-conversation-tool-changes beta): a system-role MESSAGE at that
/// point in the stream — announcement text plus one `tool_addition`
/// block per def, referencing its deferred declaration in the tool
/// array — so tools enter context where they were granted and nothing
/// earlier re-renders. Legacy: the announcement folds into the
/// top-level system field and the defs are returned in the third tuple
/// slot for flat inlining into the tool array (the pre-beta behavior).
fn conv_to_anthropic(conv: &[Turn], modern: bool) -> (String, Vec<Value>, Vec<ToolDef>) {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_results: Vec<Value> = Vec::new();
    let mut folded: Vec<ToolDef> = Vec::new();

    for turn in conv {
        match turn {
            Turn::System(s) => {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(s);
            }
            Turn::ToolsAdded { text, tools } => {
                if modern {
                    flush_results(&mut messages, &mut pending_results);
                    let mut blocks: Vec<Value> = Vec::new();
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                    for d in tools {
                        blocks.push(json!({
                            "type": "tool_addition",
                            "tool": { "type": "tool_reference", "name": d.name },
                        }));
                    }
                    if !blocks.is_empty() {
                        messages.push(json!({ "role": "system", "content": blocks }));
                    }
                } else {
                    if !text.is_empty() {
                        if !system.is_empty() {
                            system.push_str("\n\n");
                        }
                        system.push_str(text);
                    }
                    folded.extend(tools.iter().cloned());
                }
            }
            Turn::User(parts) => {
                flush_results(&mut messages, &mut pending_results);
                messages.push(json!({ "role": "user", "content": parts_to_content(parts) }));
            }
            Turn::Assistant { text, tool_calls, vendor } => {
                flush_results(&mut messages, &mut pending_results);
                // Replay the verbatim content-block array from the step
                // that produced this turn (thinking blocks included —
                // Anthropic requires them back unchanged in tool loops).
                if let Some(v) = vendor {
                    if v.as_array().is_some_and(|a| !a.is_empty()) {
                        messages.push(json!({ "role": "assistant", "content": v }));
                        continue;
                    }
                }
                let mut content: Vec<Value> = Vec::new();
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for tc in tool_calls {
                    let input = serde_json::from_str::<Value>(&tc.args_json)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    content.push(json!({
                        "type": "tool_use", "id": tc.id, "name": tc.name, "input": input,
                    }));
                }
                if !content.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": content }));
                }
            }
            Turn::Tool { call_id, content, blobs } => {
                // Anthropic only allows text + image blocks inside a
                // tool_result's content. PDFs ride as sibling document
                // blocks in the same user message, right after their
                // tool_result (the result text carries the blob:// id
                // tying them together).
                let live: Vec<&Part> = blobs.iter().filter(|b| !blob_is_blank(b)).collect();
                let (inline, siblings): (Vec<&&Part>, Vec<&&Part>) =
                    live.iter().partition(|b| inlines_in_tool_result(b));
                let content_val = if inline.is_empty() {
                    json!(content)
                } else {
                    // Text first (the JSON the model reads, with the
                    // placeholder note), then the payloads themselves.
                    let mut blocks = vec![json!({ "type": "text", "text": content })];
                    blocks.extend(inline.iter().map(|b| part_block(b, true)));
                    Value::Array(blocks)
                };
                let mut block = json!({
                    "type": "tool_result", "tool_use_id": call_id, "content": content_val,
                });
                if serde_json::from_str::<Value>(content)
                    .is_ok_and(|v| agent_core::result_is_error(&v))
                {
                    block["is_error"] = json!(true);
                }
                pending_results.push(block);
                pending_results.extend(siblings.iter().map(|b| part_block(b, false)));
            }
        }
    }
    flush_results(&mut messages, &mut pending_results);
    (system, messages, folded)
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
/// The full content-block array is kept as the turn's vendor payload
/// so the next step can replay it verbatim.
fn parse_response(j: &Value) -> ModelTurn {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut vendor =
        j.get("content").filter(|c| c.as_array().is_some_and(|a| !a.is_empty())).cloned();
    if let Some(blocks) = vendor.as_mut().and_then(Value::as_array_mut) {
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
                Some("tool_use") => {
                    tool_calls.push(ToolCall {
                        id: b.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                        name: b.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                        args_json: b["input"].to_string(),
                    });
                    // The loop rejects malformed inputs. Only the replay
                    // envelope needs an object alongside that error result.
                    if !b["input"].is_object() {
                        b["input"] = json!({});
                    }
                }
                _ => {}
            }
        }
    }
    // Anthropic reports cache traffic OUTSIDE usage.input_tokens
    // (reads = prefix served from cache, writes = prefix newly cached
    // at this step's breakpoints). The wire contract is the inclusive
    // convention — inputTokens covers the whole prompt, cache counts
    // are portions of it — so fold both back into input_tokens here.
    let uncached_in = j.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    let cache_read =
        j.pointer("/usage/cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    let cache_write =
        j.pointer("/usage/cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    ModelTurn {
        text,
        tool_calls,
        input_tokens: uncached_in.saturating_add(cache_read).saturating_add(cache_write),
        output_tokens: j.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0)
            as u32,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        vendor,
        model: j.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_input_is_rejected_and_replay_carries_the_error() {
        let resp = json!({"content":[{"type":"tool_use","id":"a","name":"t","input":null}]});
        let turn = parse_response(&resp);
        assert_eq!(turn.tool_calls[0].args_json, "null");
        let conv = vec![
            Turn::Assistant {
                text: String::new(),
                tool_calls: turn.tool_calls,
                vendor: turn.vendor,
            },
            Turn::Tool {
                call_id: "a".into(),
                content: json!({"error":"invalid input"}).to_string(),
                blobs: vec![],
            },
        ];
        let (_, messages, _) = conv_to_anthropic(&conv, true);
        assert_eq!(messages[0]["content"][0]["input"], json!({}));
        assert_eq!(messages[1]["content"][0]["is_error"], true);
    }

    #[test]
    fn system_is_hoisted_and_tool_results_merge() {
        let conv = vec![
            Turn::System("manual".into()),
            Turn::System("cap-refs".into()),
            Turn::user_text("do it"),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![
                    ToolCall { id: "a".into(), name: "t1".into(), args_json: "{}".into() },
                    ToolCall { id: "b".into(), name: "t2".into(), args_json: "{\"x\":1}".into() },
                ],
                vendor: None,
            },
            Turn::Tool { call_id: "a".into(), content: "r1".into(), blobs: vec![] },
            Turn::Tool { call_id: "b".into(), content: "r2".into(), blobs: vec![] },
        ];
        let (system, messages, _) = conv_to_anthropic(&conv, true);
        // System turns folded into the top-level field.
        assert_eq!(system, "manual\n\ncap-refs");
        // user, assistant(2 tool_use), user(2 tool_result merged).
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "do it");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["role"], "user");
        let results = messages[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["type"], "tool_result");
        assert_eq!(results[1]["tool_use_id"], "b");
    }

    fn tools_added_turn() -> Turn {
        Turn::ToolsAdded {
            text: "Capabilities you hold:\n  cap://echo — echo tool".into(),
            tools: vec![ToolDef {
                name: "echo_ping".into(),
                description: "ping".into(),
                parameters: json!({ "type": "object", "properties": {} }),
            }],
        }
    }

    #[test]
    fn modern_renders_tools_added_as_system_message_with_tool_addition() {
        let conv = vec![Turn::System("manual".into()), tools_added_turn(), Turn::user_text("go")];
        let (system, messages, folded) = conv_to_anthropic(&conv, true);
        // Base prompt hoisted; the grant announcement stays positional.
        assert_eq!(system, "manual");
        assert!(folded.is_empty());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        let blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert!(blocks[0]["text"].as_str().unwrap().contains("cap://echo"));
        assert_eq!(blocks[1]["type"], "tool_addition");
        assert_eq!(blocks[1]["tool"]["type"], "tool_reference");
        assert_eq!(blocks[1]["tool"]["name"], "echo_ping");
        assert_eq!(messages[1]["role"], "user");
    }

    #[test]
    fn legacy_folds_tools_added_into_system_and_tool_array() {
        let conv = vec![Turn::System("manual".into()), tools_added_turn(), Turn::user_text("go")];
        let (system, messages, folded) = conv_to_anthropic(&conv, false);
        // Announcement joins the system prompt; the def comes back for
        // flat inlining; no system-role message appears mid-stream.
        assert!(system.starts_with("manual\n\n"));
        assert!(system.contains("cap://echo"));
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].name, "echo_ping");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
    }

    #[test]
    fn tool_stream_support_is_gated_by_model_family() {
        assert!(supports_tool_stream("claude-opus-5"));
        assert!(supports_tool_stream("claude-fable-5"));
        assert!(!supports_tool_stream("claude-haiku-4-5"));
        assert!(!supports_tool_stream("claude-sonnet-4-6"));
        assert!(!supports_tool_stream(""));
    }

    #[test]
    fn reasoning_maps_to_adaptive_thinking_on_modern_models() {
        let mut body = json!({ "model": "claude-opus-4-8", "max_tokens": 4096 });
        assert!(apply_reasoning(&mut body, "claude-opus-4-8", "high", false));
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        // No budget shape, and max_tokens untouched (adaptive needs no
        // headroom bump).
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert_eq!(body["max_tokens"], 4096);
    }

    #[test]
    fn reasoning_maps_to_budget_thinking_on_legacy_models() {
        let mut body = json!({ "model": "claude-haiku-4-5", "max_tokens": 4096 });
        assert!(apply_reasoning(&mut body, "claude-haiku-4-5", "medium", false));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        // The budget must stay below max_tokens: the answer's room is
        // preserved by bumping the cap by the budget.
        assert_eq!(body["max_tokens"], 4096 + 8192);
    }

    #[test]
    fn default_effort_turns_adaptive_on_where_asking_is_free() {
        // Modern model, no caller temperature: adaptive by default,
        // at the vendor's own depth (no output_config).
        let mut body = json!({ "model": "claude-sonnet-4-6", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-sonnet-4-6", "", false));
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body.get("output_config").is_none());
        assert_eq!(body["max_tokens"], 4096);
        // A caller-set temperature defers: the knobs conflict, and an
        // absent effort loses to an explicit temperature.
        let mut body = json!({ "model": "claude-sonnet-4-6", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-sonnet-4-6", "", true));
        assert!(body.get("thinking").is_none());
        // Legacy models stay off by default (thinking there is a flat
        // budget cost, opt-in only).
        let mut body = json!({ "model": "claude-haiku-4-5", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-haiku-4-5", "", false));
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 4096);
    }

    #[test]
    fn none_disables_thinking_where_the_api_allows() {
        // Modern model: the explicit off switch.
        let mut body = json!({ "model": "claude-opus-4-8", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-opus-4-8", "none", false));
        assert_eq!(body["thinking"]["type"], "disabled");
        // Always-thinking models reject "disabled" — omit instead.
        let mut body = json!({ "model": "claude-fable-5", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-fable-5", "none", false));
        assert!(body.get("thinking").is_none());
        // Legacy models are already off — nothing to send.
        let mut body = json!({ "model": "claude-haiku-4-5", "max_tokens": 4096 });
        assert!(!apply_reasoning(&mut body, "claude-haiku-4-5", "none", false));
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn cache_marker_lands_on_newest_user_message() {
        let mut body = json!({ "messages": [
            { "role": "user", "content": "one" },
            { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "a", "content": "r" },
            ]},
            { "role": "system", "content": [{ "type": "tool_addition",
                "tool": { "type": "tool_reference", "name": "t" } }] },
        ]});
        mark_incremental_cache(&mut body);
        let msgs = body["messages"].as_array().unwrap();
        // The earlier user message is untouched (still string content)...
        assert!(msgs[0]["content"].is_string());
        // ...and the newest USER message got the breakpoint (the
        // trailing system tool_addition message is skipped).
        let blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn parses_text_and_tool_use_blocks() {
        let resp = json!({
            "content": [
                { "type": "text", "text": "thinking " },
                { "type": "tool_use", "id": "tu_1", "name": "web_fetch", "input": { "url": "x" } },
                { "type": "text", "text": "done" },
            ],
            "usage": { "input_tokens": 12, "output_tokens": 7,
                       "cache_read_input_tokens": 900, "cache_creation_input_tokens": 40 },
        });
        let turn = parse_response(&resp);
        assert_eq!(turn.text, "thinking done");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "web_fetch");
        assert_eq!(turn.tool_calls[0].args_json, "{\"url\":\"x\"}");
        // Anthropic reports cache traffic outside input_tokens; the
        // adapter folds it back in (inclusive wire convention), so
        // input = 12 uncached + 900 read + 40 written.
        assert_eq!(turn.input_tokens, 952);
        assert_eq!(turn.output_tokens, 7);
        assert_eq!(turn.cache_read_tokens, 900);
        assert_eq!(turn.cache_write_tokens, 40);
        // The whole content array is kept for verbatim replay.
        assert_eq!(turn.vendor.as_ref().unwrap().as_array().unwrap().len(), 3);
    }

    #[test]
    fn user_blobs_render_as_image_and_document_blocks() {
        let conv = vec![Turn::User(vec![
            Part::Text("look at these".into()),
            Part::Blob {
                mime_type: "image/png".into(),
                file_name: "a.png".into(),
                data: vec![1, 2],
            },
            Part::Blob {
                mime_type: "application/pdf".into(),
                file_name: "r.pdf".into(),
                data: vec![3],
            },
        ])];
        let (_, messages, _) = conv_to_anthropic(&conv, true);
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[2]["type"], "document");
        assert_eq!(content[2]["title"], "r.pdf");
    }

    #[test]
    fn tool_result_blobs_render_images_inline_and_pdfs_as_siblings() {
        let conv = vec![
            Turn::user_text("go"),
            Turn::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "a".into(),
                    name: "t".into(),
                    args_json: "{}".into(),
                }],
                vendor: None,
            },
            Turn::Tool {
                call_id: "a".into(),
                content: "{\"ok\":true}".into(),
                blobs: vec![
                    Part::Blob {
                        mime_type: "image/jpeg".into(),
                        file_name: "".into(),
                        data: vec![9],
                    },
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
        let (_, messages, _) = conv_to_anthropic(&conv, true);
        let results = messages[2]["content"].as_array().unwrap();
        // tool_result + sibling document, in one user message.
        assert_eq!(results.len(), 2);
        let blocks = results[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        // PDFs aren't accepted inside tool_result content — they ride
        // as sibling document blocks in the same user message.
        assert_eq!(results[1]["type"], "document");
        assert_eq!(results[1]["title"], "x.pdf");
    }

    #[test]
    fn text_blobs_decode_into_headed_text_blocks() {
        let conv = vec![Turn::User(vec![Part::Blob {
            mime_type: "application/json".into(),
            file_name: "cfg.json".into(),
            data: b"{\"a\":1}".to_vec(),
        }])];
        let (_, messages, _) = conv_to_anthropic(&conv, true);
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("--- cfg.json (application/json) ---\n"));
        assert!(text.ends_with("{\"a\":1}"));
    }

    #[test]
    fn assistant_vendor_payload_replays_verbatim() {
        let vendor = json!([
            { "type": "thinking", "thinking": "hmm", "signature": "sig" },
            { "type": "text", "text": "hi" },
        ]);
        let conv = vec![
            Turn::user_text("go"),
            Turn::Assistant { text: "hi".into(), tool_calls: vec![], vendor: Some(vendor.clone()) },
        ];
        let (_, messages, _) = conv_to_anthropic(&conv, true);
        assert_eq!(messages[1]["content"], vendor);
    }
}
