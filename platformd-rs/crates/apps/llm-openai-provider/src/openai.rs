// HTTPS POST to the OpenAI Responses endpoint, in two flavors: a plain
// request/response (`post`) and a streaming one (`post_stream`) that
// parses the SSE event stream, delivering each output-text delta to a
// caller-supplied async sink as it arrives.
//
// The Responses API (unlike the legacy chat-completions API it
// replaces here) makes the streaming path trivial to reassemble: the
// terminal `response.completed` / `response.failed` /
// `response.incomplete` event carries the complete response object, so
// both flavors return the identical non-streamed shape and the
// adapter's parsing is shared.

use anyhow::{anyhow, Result};
use futures::future::LocalBoxFuture;
use futures::StreamExt;
use serde_json::Value;

const ENDPOINT: &str = "https://api.openai.com/v1/responses";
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
    let j: Value = res.json().await.map_err(|e| anyhow!("openai parse: {e}"))?;
    finished_response(j)
}

/// Streaming POST. `body` should set `"stream": true`. Each output-text
/// delta is handed to `on_chunk` (awaited, so the caller can push it
/// through a capnp sink). Returns the complete response object from the
/// stream's terminal event.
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

    let mut final_response: Option<Value> = None;

    // SSE frames can split across byte chunks, so buffer and only act on
    // complete `\n`-terminated lines. Every Responses stream event also
    // carries its type inside the JSON payload, so `event:` lines can
    // be skipped.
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
            match event.get("type").and_then(Value::as_str) {
                Some("response.output_text.delta") => {
                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            on_chunk(delta.to_string()).await?;
                        }
                    }
                }
                // Terminal events all carry the full response object.
                Some("response.completed")
                | Some("response.failed")
                | Some("response.incomplete") => {
                    if let Some(r) = event.get("response") {
                        final_response = Some(r.clone());
                    }
                }
                Some("error") => {
                    return Err(anyhow!("openai stream error: {}", stream_error_detail(&event)));
                }
                _ => {}
            }
        }
    }

    match final_response {
        Some(r) => finished_response(r),
        None => Err(anyhow!("openai stream ended without a terminal response event")),
    }
}

/// The human-readable detail of a stream `error` event. The message
/// sits at the top level on Responses-API events but nested under
/// `error.message` on others; the code rides along when present. If
/// neither shape matches, surface the raw event (truncated) — an
/// unexplained "unknown stream error" helps nobody.
fn stream_error_detail(event: &Value) -> String {
    let msg = event
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| event.pointer("/error/message").and_then(Value::as_str));
    let code = event
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| event.pointer("/error/code").and_then(Value::as_str));
    match (msg, code) {
        (Some(m), Some(c)) => format!("{m} (code {c})"),
        (Some(m), None) => m.to_string(),
        (None, _) => event.to_string().chars().take(300).collect(),
    }
}

/// Reject a response the API itself marked as failed/incomplete, so the
/// agent loop surfaces the real reason instead of an empty turn.
fn finished_response(j: Value) -> Result<Value> {
    match j.get("status").and_then(Value::as_str) {
        Some("failed") => {
            let msg = j
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("no error detail");
            Err(anyhow!("openai response failed: {msg}"))
        }
        Some("incomplete") => {
            let reason = j
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            // Incomplete (e.g. max_output_tokens hit) still carries the
            // partial output; log and hand it back rather than erroring.
            tracing::warn!("openai response incomplete: {reason}");
            Ok(j)
        }
        _ => Ok(j),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_error_detail_reads_both_shapes() {
        // Responses-API shape: message/code at the top level.
        assert_eq!(
            stream_error_detail(&json!({
                "type": "error", "message": "rate limited", "code": "rate_limit_exceeded"
            })),
            "rate limited (code rate_limit_exceeded)"
        );
        // Nested shape: under an `error` object.
        assert_eq!(
            stream_error_detail(&json!({
                "type": "error", "error": {"message": "bad key", "code": "invalid_api_key"}
            })),
            "bad key (code invalid_api_key)"
        );
        assert_eq!(
            stream_error_detail(&json!({"type": "error", "message": "just text"})),
            "just text"
        );
        // Unrecognized shape: surface the raw event, never "unknown".
        let raw = stream_error_detail(&json!({"type": "error", "weird": true}));
        assert!(raw.contains("weird"));
    }
}
