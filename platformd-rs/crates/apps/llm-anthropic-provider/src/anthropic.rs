// HTTPS POST to the Anthropic Messages endpoint, buffered (`post`) and
// streaming (`post_stream`). The streaming path reassembles the SSE
// event stream into the same shape the buffered path returns (a
// `content` block array + `usage`), so the adapter's response parsing
// is identical for both — same trick openai.rs uses.

use anyhow::{anyhow, Result};
use futures::future::LocalBoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};

const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const MODELS_ENDPOINT: &str = "https://api.anthropic.com/v1/models";
const VERSION: &str = "2023-06-01";

/// GET the live model catalog: `(id, display_name)` pairs. Anthropic's
/// `/v1/models` exposes a friendly `display_name` per model, and every
/// entry is chat-capable, so no filtering is needed. The catalog is
/// small (well under the default page size), so a single page suffices.
pub async fn list_models(client: &reqwest::Client, api_key: &str) -> Result<Vec<(String, String)>> {
    let res = client
        .get(MODELS_ENDPOINT)
        .header("x-api-key", api_key)
        .header("anthropic-version", VERSION)
        .send()
        .await
        .map_err(|e| anyhow!("anthropic request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!("anthropic {}: {}", status, text.chars().take(500).collect::<String>()));
    }
    let j: Value = res.json().await.map_err(|e| anyhow!("anthropic parse: {e}"))?;
    Ok(j.get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?.to_string();
                    let name =
                        m.get("display_name").and_then(Value::as_str).unwrap_or(&id).to_string();
                    Some((id, name))
                })
                .collect()
        })
        .unwrap_or_default())
}

fn request(
    client: &reqwest::Client,
    api_key: &str,
    body: &Value,
    beta: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut req = client
        .post(ENDPOINT)
        .header("x-api-key", api_key)
        .header("anthropic-version", VERSION);
    if let Some(beta) = beta {
        req = req.header("anthropic-beta", beta);
    }
    req.json(body)
}

/// POST `body` and return the parsed JSON response. `beta`, if set, is
/// sent as an `anthropic-beta` header (comma-separable feature flags —
/// e.g. mid-conversation tool changes).
pub async fn post(
    client: &reqwest::Client,
    api_key: &str,
    body: &Value,
    beta: Option<&str>,
) -> Result<Value> {
    let res = request(client, api_key, body, beta)
        .send()
        .await
        .map_err(|e| anyhow!("anthropic request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!("anthropic {}: {}", status, text.chars().take(500).collect::<String>()));
    }
    res.json::<Value>().await.map_err(|e| anyhow!("anthropic parse: {e}"))
}

/// Streaming POST. `body` should set `"stream": true`. Each text delta
/// is handed to `on_chunk`. Returns a reassembled buffered-shape
/// response (`{ content: [...], usage: {...} }`) once the stream ends.
pub async fn post_stream(
    client: &reqwest::Client,
    api_key: &str,
    body: &Value,
    beta: Option<&str>,
    mut on_chunk: impl FnMut(String) -> LocalBoxFuture<'static, Result<()>>,
) -> Result<Value> {
    let res = request(client, api_key, body, beta)
        .send()
        .await
        .map_err(|e| anyhow!("anthropic request: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(anyhow!("anthropic {}: {}", status, text.chars().take(500).collect::<String>()));
    }

    // Content blocks accumulate by index; text blocks stream, tool_use
    // blocks collect their input JSON fragments.
    let mut blocks: Vec<BlockAcc> = Vec::new();
    let mut input_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut cache_read_tokens: u64 = 0;
    let mut cache_write_tokens: u64 = 0;

    let mut buf = String::new();
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow!("anthropic stream: {e}"))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line = buf[..nl].trim().to_string();
            buf.drain(..=nl);
            let Some(data) = line.strip_prefix("data:") else {
                continue; // skip `event:` lines and blanks
            };
            let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            match ev.get("type").and_then(Value::as_str) {
                Some("message_start") => {
                    input_tokens = ev
                        .pointer("/message/usage/input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(input_tokens);
                    // Cache accounting rides message_start's usage;
                    // both are reported separately from input_tokens.
                    cache_read_tokens = ev
                        .pointer("/message/usage/cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(cache_read_tokens);
                    cache_write_tokens = ev
                        .pointer("/message/usage/cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(cache_write_tokens);
                }
                Some("content_block_start") => {
                    let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    ensure(&mut blocks, idx);
                    let cb = ev.get("content_block");
                    blocks[idx].kind =
                        cb.and_then(|c| c.get("type")).and_then(Value::as_str).unwrap_or("text").to_string();
                    if let Some(id) = cb.and_then(|c| c.get("id")).and_then(Value::as_str) {
                        blocks[idx].id = id.to_string();
                    }
                    if let Some(name) = cb.and_then(|c| c.get("name")).and_then(Value::as_str) {
                        blocks[idx].name = name.to_string();
                    }
                    // redacted_thinking arrives whole on the start event.
                    if let Some(data) = cb.and_then(|c| c.get("data")).and_then(Value::as_str) {
                        blocks[idx].data = data.to_string();
                    }
                }
                Some("content_block_delta") => {
                    let idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    ensure(&mut blocks, idx);
                    let delta = ev.get("delta");
                    match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) =
                                delta.and_then(|d| d.get("text")).and_then(Value::as_str)
                            {
                                blocks[idx].text.push_str(t);
                                on_chunk(t.to_string()).await?;
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(p) =
                                delta.and_then(|d| d.get("partial_json")).and_then(Value::as_str)
                            {
                                blocks[idx].json.push_str(p);
                            }
                        }
                        // Thinking blocks: kept so the reassembled
                        // response replays faithfully on later steps
                        // (never streamed to the user's sink).
                        Some("thinking_delta") => {
                            if let Some(t) =
                                delta.and_then(|d| d.get("thinking")).and_then(Value::as_str)
                            {
                                blocks[idx].text.push_str(t);
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(s) =
                                delta.and_then(|d| d.get("signature")).and_then(Value::as_str)
                            {
                                blocks[idx].signature.push_str(s);
                            }
                        }
                        _ => {}
                    }
                }
                Some("message_delta") => {
                    output_tokens = ev
                        .pointer("/usage/output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(output_tokens);
                }
                _ => {}
            }
        }
    }

    let content: Vec<Value> = blocks
        .into_iter()
        .map(|b| match b.kind.as_str() {
            "tool_use" => {
                let input: Value = serde_json::from_str(&b.json).unwrap_or_else(|_| json!({}));
                json!({ "type": "tool_use", "id": b.id, "name": b.name, "input": input })
            }
            "thinking" => {
                json!({ "type": "thinking", "thinking": b.text, "signature": b.signature })
            }
            "redacted_thinking" => json!({ "type": "redacted_thinking", "data": b.data }),
            _ => json!({ "type": "text", "text": b.text }),
        })
        .collect();

    Ok(json!({
        "content": content,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_input_tokens": cache_read_tokens,
            "cache_creation_input_tokens": cache_write_tokens,
        },
    }))
}

#[derive(Default)]
struct BlockAcc {
    kind: String,
    id: String,
    name: String,
    text: String,
    json: String,
    signature: String,
    data: String,
}

fn ensure(blocks: &mut Vec<BlockAcc>, idx: usize) {
    while blocks.len() <= idx {
        blocks.push(BlockAcc::default());
    }
}
