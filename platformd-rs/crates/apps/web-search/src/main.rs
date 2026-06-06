// web-search — a grain providing web.search.v1, backed by the Brave
// Search API. The user offers its cap to a chat; the agent gains a
// `search(query)` tool that returns titles/urls/snippets, which it
// can pair with web.fetch.v1 to read the interesting pages.
//
// The Brave API key + egress live in this grain, not the agent. The
// key arrives as the BRAVE_SEARCH_API_KEY instance secret (the same
// env-var path the LLM provider's OpenAI key uses). Every search is
// a broker-audited caretaker call; revoking the offered cap cuts
// the agent's search access.
//
// Provider-agnostic interface: web.search.v1 is just query ->
// results. Brave is the backend here; a SearXNG compose-grain or
// Tavily could drop in behind the same interface later.
//
// Failures (missing key, HTTP error, decode error) come back
// IN-BAND (empty results + non-empty `error`), not as capnp errors,
// so the model gets a tool result it can reason about.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::web_search_v1;
use std::rc::Rc;

const DEFAULT_COUNT: u32 = 10;
const MAX_COUNT: u32 = 20;
const SEARCH_TIMEOUT_SECS: u64 = 15;
const DEFAULT_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";

#[derive(Clone)]
struct WebSearch {
    client: reqwest::Client,
    api_key: Option<String>,
    endpoint: String,
}

/// One result extracted from a Brave response.
struct Hit {
    title: String,
    url: String,
    snippet: String,
}

/// Parse Brave's web-search JSON into hits. Brave returns
/// `{ "web": { "results": [ { "title", "url", "description" } ] } }`.
/// `description` is the snippet (Brave includes <strong> highlight
/// tags; we strip them for clean model input). Pure — unit tested.
fn parse_brave(json: &serde_json::Value) -> Vec<Hit> {
    let Some(results) = json.get("web").and_then(|w| w.get("results")).and_then(|r| r.as_array())
    else {
        return Vec::new();
    };
    results
        .iter()
        .filter_map(|r| {
            let url = r.get("url")?.as_str()?.to_string();
            let title = strip_tags(r.get("title").and_then(|v| v.as_str()).unwrap_or(""));
            let snippet =
                strip_tags(r.get("description").and_then(|v| v.as_str()).unwrap_or(""));
            Some(Hit { title, url, snippet })
        })
        .collect()
}

/// Strip the lightweight HTML highlight tags Brave puts in titles
/// and descriptions (<strong>, </strong>). Cheap tag remover — not
/// a general HTML parser; Brave's markup is limited to these.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

impl web_search_v1::Server for WebSearch {
    fn search(
        &mut self,
        params: web_search_v1::SearchParams,
        mut results: web_search_v1::SearchResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let requested = req.get_count();
        let count = if requested == 0 {
            DEFAULT_COUNT
        } else {
            requested.min(MAX_COUNT)
        };
        let this = self.clone();

        Promise::from_future(async move {
            let mut resp = results.get().init_resp();
            let Some(api_key) = this.api_key.as_ref() else {
                resp.set_error("BRAVE_SEARCH_API_KEY not configured for this grain");
                resp.init_results(0);
                return Ok(());
            };
            if query.trim().is_empty() {
                resp.set_error("empty query");
                resp.init_results(0);
                return Ok(());
            }

            let send = this
                .client
                .get(&this.endpoint)
                .query(&[("q", query.as_str()), ("count", &count.to_string())])
                .header("Accept", "application/json")
                .header("X-Subscription-Token", api_key)
                .send()
                .await;

            let hits = match send {
                Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                    Ok(v) => parse_brave(&v),
                    Err(e) => {
                        resp.set_error(&format!("decode failed: {e}"));
                        resp.init_results(0);
                        return Ok(());
                    }
                },
                Ok(r) => {
                    resp.set_error(&format!("search failed: HTTP {}", r.status().as_u16()));
                    resp.init_results(0);
                    return Ok(());
                }
                Err(e) => {
                    resp.set_error(&format!("request failed: {e}"));
                    resp.init_results(0);
                    return Ok(());
                }
            };

            resp.set_error("");
            let mut out = resp.init_results(hits.len() as u32);
            for (i, h) in hits.iter().enumerate() {
                let mut e = out.reborrow().get(i as u32);
                e.set_title(&h.title);
                e.set_url(&h.url);
                e.set_snippet(&h.snippet);
            }
            Ok(())
        })
    }
}

/// Load the Brave API key from the grain's private state dir
/// (`$DARUDE_STATE_DIR/brave_key`), falling back to the
/// `BRAVE_SEARCH_API_KEY` env var. The state-file path is the primary
/// one — it matches how the OpenAI/Anthropic provider grains hold their
/// keys (grain-private state, set out of band, never seeded from the
/// platform environment). The env fallback stays for compatibility.
/// Returns `None` when neither is set; `search()` then returns an
/// in-band error.
fn load_brave_key() -> Option<String> {
    if let Ok(dir) = std::env::var("DARUDE_STATE_DIR") {
        if let Ok(s) = std::fs::read_to_string(std::path::Path::new(&dir).join("brave_key")) {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    std::env::var("BRAVE_SEARCH_API_KEY").ok().filter(|s| !s.is_empty())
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
        let api_key = load_brave_key();
        if api_key.is_none() {
            tracing::warn!(
                "web-search: no Brave key — search() will return an error result \
                 until one is set ($DARUDE_STATE_DIR/brave_key or BRAVE_SEARCH_API_KEY)"
            );
        }
        let endpoint =
            std::env::var("BRAVE_SEARCH_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.into());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(SEARCH_TIMEOUT_SECS))
            .user_agent("darude-web-search/0.1")
            .build()
            .map_err(|e| anyhow::anyhow!("build http client: {e}"))?;
        let shared = Rc::new((client, api_key, endpoint));
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let shared = shared.clone();
                Box::pin(async move {
                    let cap: web_search_v1::Client = capnp_rpc::new_client(WebSearch {
                        client: shared.0.clone(),
                        api_key: shared.1.clone(),
                        endpoint: shared.2.clone(),
                    });
                    Ok(SessionProvides::new().add("web.search.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("web-search: ready");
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

    #[test]
    fn strips_brave_highlight_tags() {
        assert_eq!(strip_tags("the <strong>rust</strong> lang"), "the rust lang");
        assert_eq!(strip_tags("plain"), "plain");
        assert_eq!(strip_tags("<b>a</b><i>b</i>"), "ab");
    }

    #[test]
    fn parses_brave_payload() {
        let json = serde_json::json!({
            "web": { "results": [
                { "title": "Rust <strong>lang</strong>", "url": "https://rust-lang.org",
                  "description": "A <strong>systems</strong> language" },
                { "title": "No URL skipped" }
            ]}
        });
        let hits = parse_brave(&json);
        assert_eq!(hits.len(), 1, "result without url is skipped");
        assert_eq!(hits[0].title, "Rust lang");
        assert_eq!(hits[0].url, "https://rust-lang.org");
        assert_eq!(hits[0].snippet, "A systems language");
    }

    #[test]
    fn parses_empty_when_no_web_key() {
        assert!(parse_brave(&serde_json::json!({})).is_empty());
        assert!(parse_brave(&serde_json::json!({"web": {}})).is_empty());
    }

    /// End-to-end: a local server returns a Brave-shaped payload;
    /// search() (pointed at it via endpoint override) round-trips
    /// the parsed results through capnp. Proves the method actually
    /// hits the endpoint, sends the auth header, and fills the
    /// result list — no real Brave API or key needed.
    #[test]
    fn search_round_trips_against_mock_brave() {
        use capnp::capability::FromClientHook;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::task::spawn_local(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let reqstr = String::from_utf8_lossy(&buf[..n]);
                    // The grain must send the subscription token header.
                    assert!(
                        reqstr.contains("x-subscription-token: test-key")
                            || reqstr.contains("X-Subscription-Token: test-key"),
                        "auth header missing; got:\n{reqstr}"
                    );
                    let body = serde_json::json!({
                        "web": { "results": [
                            { "title": "Example", "url": "https://example.com",
                              "description": "An <strong>example</strong> domain" }
                        ]}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            let cap: web_search_v1::Client = capnp_rpc::new_client(WebSearch {
                client,
                api_key: Some("test-key".into()),
                endpoint: format!("http://{addr}/"),
            });

            let mut req = cap.search_request();
            {
                let mut r = req.get().init_req();
                r.set_query("example");
                r.set_count(5);
            }
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap().get_resp().unwrap();
            assert_eq!(r.get_error().unwrap().to_str().unwrap(), "");
            let results = r.get_results().unwrap();
            assert_eq!(results.len(), 1);
            let hit = results.get(0);
            assert_eq!(hit.get_title().unwrap().to_str().unwrap(), "Example");
            assert_eq!(hit.get_url().unwrap().to_str().unwrap(), "https://example.com");
            assert_eq!(
                hit.get_snippet().unwrap().to_str().unwrap(),
                "An example domain"
            );
        });
    }

    /// No API key → in-band error, not a capnp failure.
    #[test]
    fn missing_key_returns_in_band_error() {
        use capnp::capability::FromClientHook;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let cap: web_search_v1::Client = capnp_rpc::new_client(WebSearch {
                client: reqwest::Client::new(),
                api_key: None,
                endpoint: DEFAULT_ENDPOINT.into(),
            });
            let mut req = cap.search_request();
            req.get().init_req().set_query("anything");
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap().get_resp().unwrap();
            assert!(r
                .get_error()
                .unwrap()
                .to_str()
                .unwrap()
                .contains("BRAVE_SEARCH_API_KEY"));
            assert_eq!(r.get_results().unwrap().len(), 0);
        });
    }
}
