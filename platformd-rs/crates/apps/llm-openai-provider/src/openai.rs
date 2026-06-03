// HTTPS POST to the OpenAI chat-completions endpoint, in two flavors:
// a plain request/response (`post`) and a streaming one (`post_stream`)
// that parses the SSE event stream, delivering each content delta to a
// caller-supplied async sink as it arrives.
//
// The streaming path reassembles the streamed deltas into the same
// non-streamed-shape JSON the plain path returns (one
// choices[0].message with the fully concatenated content + assembled
// tool_calls), so the agent loop's response parsing is identical for
// both.

use anyhow::{anyhow, Result};
use futures::future::LocalBoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};

const ENDPOINT: &str = "https://api.openai.com/v1/chat/completions";
const MODELS_ENDPOINT: &str = "https://api.openai.com/v1/models";

/// GET the live model catalog. Returns the raw model ids OpenAI
/// advertises for this key (no display names — the API exposes none).
/// Caller filters to chat-capable models.
pub async fn list_models(client: &reqwest::Client, api_key: &str) -> Result<Vec<String>> {
    let res = client
        .get(MODELS_ENDPOINT)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| anyhow!("openai request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!(
            "openai {}: {}",
            status,
            text.chars().take(500).collect::<String>()
        ));
    }
    let j: Value = res.json().await.map_err(|e| anyhow!("openai parse: {e}"))?;
    Ok(j.get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

/// POST `body` and return the parsed JSON response. Rejects on a
/// non-2xx status with the status + a prefix of the body.
pub async fn post(client: &reqwest::Client, api_key: &str, body: &Value) -> Result<Value> {
    let res = client
        .post(ENDPOINT)
        .bearer_auth(api_key)
        .json(body)
        .send()
        .await
        .map_err(|e| anyhow!("openai request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!(
            "openai {}: {}",
            status,
            text.chars().take(500).collect::<String>()
        ));
    }
    res.json::<Value>().await.map_err(|e| anyhow!("openai parse: {e}"))
}

/// Streaming POST. `body` should set `"stream": true`. Each assistant
/// content delta is handed to `on_chunk` (awaited, so the caller can
/// push it through a capnp sink). Returns the reassembled
/// non-streamed-shape response once the stream completes.
pub async fn post_stream(
    client: &reqwest::Client,
    api_key: &str,
    body: &Value,
    mut on_chunk: impl FnMut(String) -> LocalBoxFuture<'static, Result<()>>,
) -> Result<Value> {
    let res = client
        .post(ENDPOINT)
        .bearer_auth(api_key)
        .json(body)
        .send()
        .await
        .map_err(|e| anyhow!("openai request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!(
            "openai {}: {}",
            status,
            text.chars().take(500).collect::<String>()
        ));
    }

    let mut content = String::new();
    let mut tool_calls: Vec<ToolCallAcc> = Vec::new();
    let mut prompt_tokens: u64 = 0;
    let mut completion_tokens: u64 = 0;

    // SSE frames can split across byte chunks, so buffer and only act on
    // complete `\n`-terminated lines.
    let mut buf = String::new();
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow!("openai stream: {e}"))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line = buf[..nl].trim().to_string();
            buf.drain(..=nl);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(delta) = event.pointer("/choices/0/delta/content").and_then(Value::as_str) {
                if !delta.is_empty() {
                    content.push_str(delta);
                    on_chunk(delta.to_string()).await?;
                }
            }
            if let Some(tcs) = event
                .pointer("/choices/0/delta/tool_calls")
                .and_then(Value::as_array)
            {
                for tc in tcs {
                    accumulate_tool_call(&mut tool_calls, tc);
                }
            }
            if let Some(u) = event.get("usage").filter(|u| !u.is_null()) {
                prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(prompt_tokens);
                completion_tokens =
                    u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(completion_tokens);
            }
        }
    }

    let mut message = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(
            tool_calls
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "type": "function",
                        "function": { "name": t.name, "arguments": t.arguments },
                    })
                })
                .collect(),
        );
    }
    Ok(json!({
        "choices": [{ "message": message }],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens },
    }))
}

struct ToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

// OpenAI streams tool calls as deltas keyed by `index`: the id + name
// arrive once, the arguments JSON string arrives in fragments. Stitch
// them back together by index.
fn accumulate_tool_call(accs: &mut Vec<ToolCallAcc>, tc: &Value) {
    let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    while accs.len() <= idx {
        accs.push(ToolCallAcc { id: String::new(), name: String::new(), arguments: String::new() });
    }
    let acc = &mut accs[idx];
    if let Some(id) = tc.get("id").and_then(Value::as_str) {
        if !id.is_empty() {
            acc.id = id.to_string();
        }
    }
    if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
        if !name.is_empty() {
            acc.name = name.to_string();
        }
    }
    if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
        acc.arguments.push_str(args);
    }
}
