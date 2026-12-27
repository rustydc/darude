// HTTPS POST to the OpenRouter chat-completions endpoint, buffered
// (`post`) and streaming (`post_stream`). OpenRouter speaks the OpenAI
// chat-completions dialect (not the Responses API), so the streaming
// path reassembles the SSE delta stream back into the buffered shape —
// a `choices[0].message` object plus `usage` — and the adapter's
// response parsing is identical for both, same trick the OpenAI and
// Anthropic HTTP layers use.

use agent_core::http_retry::send_with_retry;
use anyhow::{anyhow, Result};
use futures::future::LocalBoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};

const ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
const MODELS_ENDPOINT: &str = "https://openrouter.ai/api/v1/models";

/// GET the live model catalog: `(id, display_name)` pairs. OpenRouter's
/// `/api/v1/models` exposes a friendly `name` per model and only lists
/// chat-capable models, so no filtering is needed.
pub async fn list_models(client: &reqwest::Client, api_key: &str) -> Result<Vec<(String, String)>> {
    let res = client
        .get(MODELS_ENDPOINT)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| anyhow!("openrouter request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!(
            "openrouter {}: {}",
            status,
            text.chars().take(500).collect::<String>()
        ));
    }
    let j: Value = res.json().await.map_err(|e| anyhow!("openrouter parse: {e}"))?;
    Ok(j.get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?.to_string();
                    let name = m.get("name").and_then(Value::as_str).unwrap_or(&id).to_string();
                    Some((id, name))
                })
                .collect()
        })
        .unwrap_or_default())
}

/// POST `body` and return the parsed JSON response. OpenRouter reports
/// some failures (moderation, upstream provider errors) as a 200 whose
/// body carries an `error` object, so that shape is rejected here too.
pub async fn post(client: &reqwest::Client, api_key: &str, body: &Value) -> Result<Value> {
    let res =
        send_with_retry("openrouter", || client.post(ENDPOINT).bearer_auth(api_key).json(body))
            .await?;
    let j: Value = res.json().await.map_err(|e| anyhow!("openrouter parse: {e}"))?;
    if let Some(err) = j.get("error") {
        return Err(anyhow!("openrouter error: {}", error_detail(err)));
    }
    if j.pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|v| !v.is_empty())
    {
        check_tool_completion(j.pointer("/choices/0/finish_reason").and_then(Value::as_str), true)?;
    }
    Ok(j)
}

// A tool call can fit in the same event as its finish reason. Check
// after collecting all fragments, before any are handed to the loop.
fn check_tool_completion(reason: Option<&str>, done: bool) -> Result<()> {
    match reason {
        Some(why @ ("error" | "length" | "content_filter")) => {
            Err(anyhow!("openrouter stopped before tool calls completed ({why})"))
        }
        Some("tool_calls") => Ok(()),
        _ if done => Ok(()),
        _ => Err(anyhow!("openrouter stream ended before tool calls completed")),
    }
}

/// Streaming POST. `body` should set `"stream": true` (the caller also
/// sets `stream_options.include_usage` so the terminal chunk carries
/// usage). Each content delta is handed to `on_chunk`; deltas for
/// content, tool calls, reasoning details, usage, and the model id are
/// accumulated and returned as one buffered-shape response.
pub async fn post_stream(
    client: &reqwest::Client,
    api_key: &str,
    body: &Value,
    mut on_chunk: impl FnMut(String) -> LocalBoxFuture<'static, Result<()>>,
) -> Result<Value> {
    // Retries cover request establishment only; once the stream has
    // begun, an error mid-stream propagates (no partial replay).
    let res =
        send_with_retry("openrouter", || client.post(ENDPOINT).bearer_auth(api_key).json(body))
            .await?;

    let mut acc = StreamAcc::default();
    let mut done = false;
    let mut finish_reason = None;

    // SSE frames can split across byte chunks, so buffer and only act
    // on complete `\n`-terminated lines. OpenRouter also interleaves
    // `: OPENROUTER PROCESSING` comment lines as keepalives; those
    // fall out with everything else that isn't a `data:` line.
    let mut buf = Vec::new();
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow!("openrouter stream: {e}"))?;
        buf.extend_from_slice(&bytes);
        while let Some(line) = agent_core::next_sse_line(&mut buf)? {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                done = true;
                continue;
            }
            if data.is_empty() {
                continue;
            }
            let event: Value =
                serde_json::from_str(data).map_err(|e| anyhow!("openrouter stream parse: {e}"))?;
            // Mid-stream failures arrive as an `error` object on an
            // otherwise-normal chunk.
            if let Some(err) = event.get("error") {
                return Err(anyhow!("openrouter stream error: {}", error_detail(err)));
            }
            if let Some(reason) = event.pointer("/choices/0/finish_reason").and_then(Value::as_str)
            {
                finish_reason = Some(reason.to_string());
            }
            for text in acc.absorb(&event) {
                if !text.is_empty() {
                    on_chunk(text).await?;
                }
            }
        }
    }

    if !acc.tool_calls.is_empty() {
        check_tool_completion(finish_reason.as_deref(), done)?;
    }
    Ok(acc.into_response())
}

/// The human-readable detail of an `error` object: message + code when
/// present, else the raw object (truncated) — an unexplained "unknown
/// error" helps nobody.
fn error_detail(err: &Value) -> String {
    let msg = err.get("message").and_then(Value::as_str);
    // `code` is a number on some errors, a string on others.
    let code = err.get("code").map(|c| match c {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    match (msg, code) {
        (Some(m), Some(c)) => format!("{m} (code {c})"),
        (Some(m), None) => m.to_string(),
        (None, _) => err.to_string().chars().take(300).collect(),
    }
}

/// Accumulates a chat-completions delta stream back into the buffered
/// response shape. Tool calls arrive as fragments keyed by `index`
/// (first fragment carries id + name, later ones append argument
/// text); reasoning details likewise merge by `index`, appending the
/// incremental string fields so a reasoning model's replay payload
/// survives streaming.
#[derive(Default)]
struct StreamAcc {
    text: String,
    tool_calls: Vec<ToolCallAcc>,
    reasoning_details: Vec<Value>,
    usage: Option<Value>,
    model: String,
    id: String,
}

#[derive(Default)]
struct ToolCallAcc {
    id: String,
    name: String,
    args: String,
}

impl StreamAcc {
    /// Fold one stream event in; returns any content deltas to hand to
    /// the caller's sink.
    fn absorb(&mut self, event: &Value) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(m) = event.get("model").and_then(Value::as_str) {
            self.model = m.to_string();
        }
        if let Some(id) = event.get("id").and_then(Value::as_str) {
            self.id = id.to_string();
        }
        if let Some(u) = event.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(u.clone());
        }
        let Some(delta) = event.pointer("/choices/0/delta") else {
            return out;
        };
        if let Some(t) = delta.get("content").and_then(Value::as_str) {
            self.text.push_str(t);
            out.push(t.to_string());
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                let idx = c.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                while self.tool_calls.len() <= idx {
                    self.tool_calls.push(ToolCallAcc::default());
                }
                let acc = &mut self.tool_calls[idx];
                if let Some(id) = c.get("id").and_then(Value::as_str) {
                    acc.id.push_str(id);
                }
                if let Some(n) = c.pointer("/function/name").and_then(Value::as_str) {
                    acc.name.push_str(n);
                }
                if let Some(a) = c.pointer("/function/arguments").and_then(Value::as_str) {
                    acc.args.push_str(a);
                }
            }
        }
        if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
            for d in details {
                self.absorb_reasoning_detail(d);
            }
        }
        out
    }

    /// Merge one reasoning-detail fragment by its `index`: the first
    /// fragment establishes the object, later ones append the
    /// incremental string fields (`text`, `data`, `summary`) and
    /// overwrite the rest (`signature`, `id`, ...).
    fn absorb_reasoning_detail(&mut self, d: &Value) {
        let idx = d.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        while self.reasoning_details.len() <= idx {
            self.reasoning_details.push(json!({}));
        }
        let acc = &mut self.reasoning_details[idx];
        let Some(obj) = d.as_object() else { return };
        for (k, v) in obj {
            match (k.as_str(), v.as_str()) {
                ("text" | "data" | "summary", Some(s)) => {
                    let cur = acc.get(k).and_then(Value::as_str).unwrap_or("");
                    acc[k] = json!(format!("{cur}{s}"));
                }
                _ => acc[k] = v.clone(),
            }
        }
    }

    fn into_response(self) -> Value {
        let mut message = json!({ "role": "assistant" });
        message["content"] = if self.text.is_empty() { Value::Null } else { json!(self.text) };
        if !self.tool_calls.is_empty() {
            message["tool_calls"] = Value::Array(
                self.tool_calls
                    .into_iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.args },
                        })
                    })
                    .collect(),
            );
        }
        if !self.reasoning_details.is_empty() {
            message["reasoning_details"] = Value::Array(self.reasoning_details);
        }
        let mut resp = json!({
            "id": self.id,
            "model": self.model,
            "choices": [{ "message": message }],
        });
        if let Some(u) = self.usage {
            resp["usage"] = u;
        }
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incomplete_tool_fragments_even_with_a_done_marker() {
        assert!(check_tool_completion(Some("length"), true).is_err());
        assert!(check_tool_completion(None, false).is_err());
        assert!(check_tool_completion(Some("tool_calls"), false).is_ok());
        assert!(check_tool_completion(None, true).is_ok());
    }

    #[test]
    fn stream_acc_reassembles_text_tool_calls_and_usage() {
        let mut acc = StreamAcc::default();
        let events = [
            json!({ "id": "gen-1", "model": "openai/gpt-4o-mini",
                    "choices": [{ "delta": { "role": "assistant", "content": "hel" } }] }),
            json!({ "choices": [{ "delta": { "content": "lo" } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [
                { "index": 0, "id": "call_1",
                  "function": { "name": "web_fetch", "arguments": "{\"ur" } },
            ]}}]}),
            json!({ "choices": [{ "delta": { "tool_calls": [
                { "index": 0, "function": { "arguments": "l\":1}" } },
            ]}}]}),
            json!({ "choices": [{ "delta": {} }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 7 } }),
        ];
        let mut streamed = String::new();
        for e in &events {
            for t in acc.absorb(e) {
                streamed.push_str(&t);
            }
        }
        assert_eq!(streamed, "hello");
        let resp = acc.into_response();
        assert_eq!(resp["model"], "openai/gpt-4o-mini");
        assert_eq!(resp["id"], "gen-1");
        let msg = &resp["choices"][0]["message"];
        assert_eq!(msg["content"], "hello");
        assert_eq!(msg["tool_calls"][0]["id"], "call_1");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "web_fetch");
        assert_eq!(msg["tool_calls"][0]["function"]["arguments"], "{\"url\":1}");
        assert_eq!(resp["usage"]["prompt_tokens"], 12);
    }

    #[test]
    fn stream_acc_merges_reasoning_details_by_index() {
        let mut acc = StreamAcc::default();
        acc.absorb(&json!({ "choices": [{ "delta": { "reasoning_details": [
            { "index": 0, "type": "reasoning.text", "text": "thinking " },
        ]}}]}));
        acc.absorb(&json!({ "choices": [{ "delta": { "reasoning_details": [
            { "index": 0, "type": "reasoning.text", "text": "hard", "signature": "sig" },
        ]}}]}));
        let resp = acc.into_response();
        let details = resp["choices"][0]["message"]["reasoning_details"].as_array().unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0]["text"], "thinking hard");
        assert_eq!(details[0]["signature"], "sig");
        // No content deltas → content stays null, no tool_calls key.
        assert!(resp["choices"][0]["message"]["content"].is_null());
        assert!(resp["choices"][0]["message"].get("tool_calls").is_none());
    }

    #[test]
    fn error_detail_reads_both_code_shapes() {
        assert_eq!(
            error_detail(&json!({ "message": "rate limited", "code": 429 })),
            "rate limited (code 429)"
        );
        assert_eq!(
            error_detail(&json!({ "message": "bad key", "code": "invalid_api_key" })),
            "bad key (code invalid_api_key)"
        );
        assert_eq!(error_detail(&json!({ "message": "just text" })), "just text");
        // Unrecognized shape: surface the raw object, never "unknown".
        assert!(error_detail(&json!({ "weird": true })).contains("weird"));
    }
}
