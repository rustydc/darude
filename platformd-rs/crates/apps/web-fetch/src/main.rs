// web-fetch — a grain providing web.fetch.v1, an HTTP(S) GET tool
// the user can offer to an LLM agent via the powerbox.
//
// The agent dispatches `fetch(url)` like any other tool; this grain
// performs the request (it holds the egress, the agent doesn't) and
// returns a truncated text body. Every call is a broker-audited
// caretaker hop, and revoking the offered cap cuts the agent's web
// access cleanly.
//
// Failures are returned IN-BAND (status=0 + error text), not as
// capnp errors, so the model gets a tool result it can reason about
// ("the page 404'd", "DNS failed") rather than an exception that
// aborts the agent loop.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::web_fetch_v1;
use std::rc::Rc;

/// Default + hard cap on returned *text* body bytes. Keeps one big
/// page from blowing the model's context window. A request's maxBytes
/// can lower this but not raise it past the hard ceiling.
const DEFAULT_MAX_BYTES: usize = 64 * 1024;
const HARD_MAX_BYTES: usize = 1024 * 1024;

/// Cap on a binary (image/PDF) response, which rides the `blob` field
/// whole rather than being truncated. Deliberately the agent loop's
/// MAX_TOOL_BLOB_BYTES: below it the loop shows the payload to the
/// model, above it the loop refuses anyway, so matching the two means
/// this grain rejects exactly what could not have been viewed — no
/// band of images the loop would render fine but the fetch declines.
///
/// Separate from HARD_MAX_BYTES because the two bound different
/// things: text competes for context (where 1 MiB is already far past
/// the 32 KiB the loop inlines), while a blob is named by a ref and
/// costs context only when viewed.
const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024;
const FETCH_TIMEOUT_SECS: u64 = 20;

struct WebFetch {
    client: reqwest::Client,
}

impl web_fetch_v1::Server for WebFetch {
    fn fetch(
        &mut self,
        params: web_fetch_v1::FetchParams,
        mut results: web_fetch_v1::FetchResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let url = pry!(pry!(req.get_url()).to_str()).to_string();
        let requested = req.get_max_bytes() as usize;
        let max_bytes = if requested == 0 {
            DEFAULT_MAX_BYTES
        } else {
            requested.min(HARD_MAX_BYTES)
        };
        let client = self.client.clone();

        Promise::from_future(async move {
            let mut resp = results.get().init_resp();
            // Only http(s); reject everything else (file://, etc.)
            // so the tool can't be steered into reading local
            // resources through whatever the URL crate would allow.
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                resp.set_status(0);
                resp.set_error("url must be http(s)");
                return Ok(());
            }
            match client.get(&url).send().await {
                Ok(r) => {
                    let status = r.status().as_u16() as u32;
                    let content_type = r
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    // Binary responses (images, PDFs) return raw bytes in
                    // `data` so an agent loop can show them to the model.
                    // Truncating binary yields garbage, so an oversized
                    // response errors in-band instead.
                    if is_binary(&content_type) {
                        match r.bytes().await {
                            Ok(bytes) => {
                                resp.set_status(status);
                                resp.set_content_type(&content_type);
                                if bytes.len() > MAX_BLOB_BYTES {
                                    resp.set_error(format!(
                                        "binary response of {} bytes exceeds the {} byte cap",
                                        bytes.len(),
                                        MAX_BLOB_BYTES,
                                    ));
                                } else {
                                    resp.set_error("");
                                    let mut blob = resp.init_blob();
                                    blob.set_mime_type(&content_type);
                                    blob.set_file_name(file_name_from_url(&url));
                                    blob.set_data(&bytes);
                                }
                            }
                            Err(e) => {
                                resp.set_status(status);
                                resp.set_content_type(&content_type);
                                resp.set_error(format!("body read failed: {e}"));
                            }
                        }
                        return Ok(());
                    }
                    // reqwest's text() decodes per the charset; we
                    // then truncate on a char boundary.
                    match r.text().await {
                        Ok(full) => {
                            let (body, truncated) = truncate_on_char_boundary(&full, max_bytes);
                            resp.set_status(status);
                            resp.set_content_type(&content_type);
                            resp.set_body(body);
                            resp.set_truncated(truncated);
                            resp.set_error("");
                        }
                        Err(e) => {
                            resp.set_status(status);
                            resp.set_content_type(&content_type);
                            resp.set_error(format!("body decode failed: {e}"));
                        }
                    }
                }
                Err(e) => {
                    resp.set_status(0);
                    resp.set_error(format!("request failed: {e}"));
                }
            }
            Ok(())
        })
    }
}

/// Content types that ride the binary `blob` field instead of the
/// decoded-text `body`: what the agent loop can show a model directly.
fn is_binary(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime.starts_with("image/") || mime == "application/pdf"
}

/// Best-effort file name for a fetched blob: the URL's last path
/// segment, query stripped. Display/type-hint only — empty is fine.
fn file_name_from_url(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or("").trim_end_matches('/').rsplit('/').next()
        .filter(|seg| seg.contains('.') && !seg.contains(':'))
        .unwrap_or("")
        .to_string()
}

/// Truncate `s` to at most `max` bytes without splitting a UTF-8
/// char. Returns (slice, was_truncated).
fn truncate_on_char_boundary(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(FETCH_TIMEOUT_SECS))
            .user_agent("darude-web-fetch/0.1")
            .build()
            .map_err(|e| anyhow::anyhow!("build http client: {e}"))?;
        let client = Rc::new(client);
        // web.fetch.v1 has no per-principal behavior — every session
        // gets the same WebFetch impl regardless of the caller. The
        // factory still runs per session so reqwest's connection
        // pool isn't shared across sessions (cleaner shutdown).
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let client = client.clone();
                Box::pin(async move {
                    let cap: web_fetch_v1::Client = capnp_rpc::new_client(WebFetch {
                        client: (*client).clone(),
                    });
                    Ok(SessionProvides::new()
                        .add("web.fetch.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("web-fetch: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end: stand up a tiny HTTP server, call fetch()
    /// through a real capnp client, and verify the response struct.
    /// Proves the grain's method actually performs the request and
    /// fills status/contentType/body — not just the helper logic.
    #[test]
    fn fetch_round_trips_against_local_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            // Minimal HTTP/1.1 server: one response with a known body.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::task::spawn_local(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await; // consume request
                    let body = "hello from test";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.flush().await;
                }
            });

            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap();
            let cap: web_fetch_v1::Client = capnp_rpc::new_client(WebFetch { client });

            let mut req = cap.fetch_request();
            req.get().init_req().set_url(format!("http://{addr}/"));
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap().get_resp().unwrap();
            assert_eq!(r.get_status(), 200);
            assert_eq!(r.get_body().unwrap().to_str().unwrap(), "hello from test");
            assert!(r.get_content_type().unwrap().to_str().unwrap().contains("text/plain"));
            assert_eq!(r.get_error().unwrap().to_str().unwrap(), "");
            assert!(!r.get_truncated());
        });
    }

    /// Non-http(s) schemes are rejected in-band (status=0 + error),
    /// so the tool can't be steered into reading file:// or other
    /// local resources.
    #[test]
    fn rejects_non_http_scheme() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let cap: web_fetch_v1::Client = capnp_rpc::new_client(WebFetch {
                client: reqwest::Client::new(),
            });
            let mut req = cap.fetch_request();
            req.get().init_req().set_url("file:///etc/passwd");
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap().get_resp().unwrap();
            assert_eq!(r.get_status(), 0);
            assert!(r.get_error().unwrap().to_str().unwrap().contains("http(s)"));
        });
    }

    /// A binary response in the band the blob cap opened — bigger than
    /// the text ceiling, smaller than MAX_BLOB_BYTES — comes back as a
    /// populated blob rather than an in-band size error. This is the
    /// range the agent loop would happily show the model, so a refusal
    /// here would be the grain second-guessing a limit it doesn't own.
    #[test]
    fn binary_under_the_blob_cap_returns_a_blob() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Over HARD_MAX_BYTES (the text ceiling), under MAX_BLOB_BYTES:
        // the whole point of splitting the two constants.
        let png = vec![0x89u8; 2 * 1024 * 1024];
        assert!(png.len() > HARD_MAX_BYTES && png.len() < MAX_BLOB_BYTES);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let body = png.clone();
            tokio::task::spawn_local(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                    let _ = s.flush().await;
                }
            });

            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap();
            let cap: web_fetch_v1::Client = capnp_rpc::new_client(WebFetch { client });
            let mut req = cap.fetch_request();
            req.get().init_req().set_url(format!("http://{addr}/cat.png"));
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap().get_resp().unwrap();

            assert_eq!(r.get_error().unwrap().to_str().unwrap(), "");
            assert_eq!(r.get_status(), 200);
            let blob = r.get_blob().unwrap();
            assert_eq!(blob.get_mime_type().unwrap().to_str().unwrap(), "image/png");
            assert_eq!(blob.get_file_name().unwrap().to_str().unwrap(), "cat.png");
            assert_eq!(blob.get_data().unwrap().len(), png.len());
            // Binary rides `blob`, never the text body, and is never
            // truncated — so `truncated` stays false at any size.
            assert_eq!(r.get_body().unwrap().to_str().unwrap(), "");
            assert!(!r.get_truncated());
        });
    }

    #[test]
    fn truncate_respects_char_boundary() {
        // "héllo" — é is 2 bytes (0xC3 0xA9). Truncating at 2 bytes
        // must back off to 1 ('h') rather than split é.
        let (s, t) = truncate_on_char_boundary("héllo", 2);
        assert_eq!(s, "h");
        assert!(t);
        // Exact fit: no truncation.
        let (s, t) = truncate_on_char_boundary("hi", 2);
        assert_eq!(s, "hi");
        assert!(!t);
        // Under: no truncation.
        let (s, t) = truncate_on_char_boundary("hi", 10);
        assert_eq!(s, "hi");
        assert!(!t);
    }
}
