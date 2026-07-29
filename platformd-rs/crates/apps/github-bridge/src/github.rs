// GitHub REST client + the pure change-feed core.
//
// Everything here goes through the grain's egress proxy (reqwest picks
// up the supervisor-injected HTTP(S)_PROXY env vars), authenticated by
// the personal access token from the grain's private state. Two hosts
// carry the whole bridge, both pinned in the manifest allowlist:
//
//   api.github.com  — the REST API (/repos/{owner}/{repo}/…, /search)
//   github.com      — git smart-HTTP ({owner}/{repo}.git/…)
//
// Rate-limit posture: unlike the loopback bridges this upstream is
// metered (5k requests/hour per token), so the change feed is fetched
// with ETag conditional requests — a 304 costs no rate limit and the
// cached page is reused — and the watch poller runs at a remote-polite
// interval (main.rs), not the 5s loopback cadence.

use std::cell::RefCell;
use std::rc::Rc;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

const API_BASE: &str = "https://api.github.com";
const GIT_BASE: &str = "https://github.com";
/// GitHub requires a User-Agent on every API request.
const USER_AGENT: &str = "darude-github-bridge";
const API_VERSION: &str = "2022-11-28";
/// Events fetched per feed read (GitHub per_page max is 100). Fixed —
/// changesSince truncates client-side — so the ETag stays comparable
/// across reads.
pub const CHANGES_LIMIT: u32 = 100;

/// Grain-private connection config, shared between the capnp server,
/// the watch poller, and the config web UI (which mutates it).
#[derive(Default, Clone)]
pub struct Config {
    /// "owner/repo" on github.com.
    pub repo: String,
    /// Personal access token — ideally fine-grained and scoped to this
    /// one repository, so the secret held here matches the authority
    /// the grain claims.
    pub token: String,
}

impl Config {
    pub fn configured(&self) -> bool {
        !self.repo.is_empty() && !self.token.is_empty()
    }
}

pub type SharedConfig = Rc<RefCell<Config>>;

/// Normalize a user-entered repository: accept "owner/repo", a github.com
/// URL (https or ssh, with or without .git), and reduce all of them to
/// the canonical "owner/repo".
pub fn normalize_repo(raw: &str) -> Result<String, String> {
    let mut s = raw.trim();
    for p in ["https://github.com/", "http://github.com/", "github.com/", "git@github.com:"] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest;
            break;
        }
    }
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    let mut parts = s.split('/');
    let (owner, repo) = match (parts.next(), parts.next(), parts.next()) {
        (Some(o), Some(r), None) if !o.is_empty() && !r.is_empty() => (o, r),
        _ => return Err("repository must be owner/repo (or a github.com URL)".into()),
    };
    let ok = |p: &str| {
        p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !ok(owner) || !ok(repo) {
        return Err("owner/repo may only contain letters, digits, '-', '_' and '.'".into());
    }
    Ok(format!("{owner}/{repo}"))
}

/// Cached last events-feed read: the ETag plus the page it named, keyed
/// by the repo it was fetched for (a re-pointed grain must not serve a
/// stale repo's feed).
struct EventsCache {
    repo: String,
    etag: String,
    events: Rc<Vec<GhEvent>>,
}

pub struct GhClient {
    http: reqwest::Client,
    cfg: SharedConfig,
    events_cache: RefCell<Option<EventsCache>>,
}

impl GhClient {
    pub fn new(cfg: SharedConfig) -> anyhow::Result<Self> {
        // Default client: honors the supervisor-injected proxy env vars,
        // which is the only way out of the netns.
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(Self { http, cfg, events_cache: RefCell::new(None) })
    }

    /// The configured "owner/repo" + token, or the model-readable
    /// not-configured error. Pub because the search path builds its own
    /// absolute URL (that API lives outside /repos).
    pub fn repo_and_token(&self) -> Result<(String, String), capnp::Error> {
        let cfg = self.cfg.borrow();
        if !cfg.configured() {
            return Err(capnp::Error::failed(
                "forgejo.v1 (github): not configured — set the repository and access \
                 token in the grain's web UI"
                    .into(),
            ));
        }
        Ok((cfg.repo.clone(), cfg.token.clone()))
    }

    fn api_headers(&self, rb: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
        rb.bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
    }

    /// One REST call under this grain's repo, e.g. `("/branches")`.
    /// `body` Some(...) is sent as JSON.
    pub async fn send_json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        suffix: &str,
        body: Option<Value>,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        let (repo, token) = self.repo_and_token()?;
        let url = format!("{API_BASE}/repos/{repo}{suffix}");
        self.send_json_abs(method, &url, body, &token, ctx).await
    }

    /// Same, against an absolute api.github.com URL (the search API
    /// lives outside /repos).
    pub async fn send_json_abs<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
        token: &str,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        let mut rb = self.api_headers(self.http.request(method, url), token);
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        rb.send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("github {ctx}: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("github {ctx} parse: {e}")))
    }

    /// A mutating call whose response body we don't need (merge).
    pub async fn send_unit(
        &self,
        method: reqwest::Method,
        suffix: &str,
        body: Value,
        ctx: &str,
    ) -> Result<(), capnp::Error> {
        let (repo, token) = self.repo_and_token()?;
        let url = format!("{API_BASE}/repos/{repo}{suffix}");
        self.api_headers(self.http.request(method, &url), &token)
            .json(&body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("github {ctx}: {e}")))?;
        Ok(())
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        suffix: &str,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        self.send_json(reqwest::Method::GET, suffix, None, ctx).await
    }

    /// The token holder — everything this bridge does is attributed to
    /// this one account (the miniflux posture; see the manifest note).
    pub async fn repo_info(&self) -> Result<WireRepo, capnp::Error> {
        self.get_json("", "getRepo").await
    }

    /// `branch`, or the repo's default branch when empty.
    pub async fn resolve_branch(&self, branch: &str) -> Result<String, capnp::Error> {
        if !branch.is_empty() {
            return Ok(branch.to_string());
        }
        Ok(self.repo_info().await?.default_branch)
    }

    /// Create `new_branch` off `from`'s head. GitHub's contents API has
    /// no new_branch shorthand (Forgejo's does), so the bridge does the
    /// two-step itself: resolve the base head sha, mint the ref.
    pub async fn create_branch(&self, new_branch: &str, from: &str) -> Result<(), capnp::Error> {
        let head: WireRef = self
            .get_json(&format!("/git/ref/heads/{}", path_enc(from)), "resolve base branch")
            .await?;
        let _: Value = self
            .send_json(
                reqwest::Method::POST,
                "/git/refs",
                Some(json!({ "ref": format!("refs/heads/{new_branch}"), "sha": head.object.sha })),
                "create branch",
            )
            .await?;
        Ok(())
    }

    /// One git smart-HTTP round-trip to github.com. Basic auth carries
    /// the PAT (the x-access-token convention); status/Content-Type/body
    /// are relayed verbatim — git conveys auth/not-found as HTTP status
    /// the shim must pass through, so no error_for_status here.
    pub async fn git_request(
        &self,
        method: reqwest::Method,
        suffix: &str,
        protocol: &str,
        body: Option<(String, Vec<u8>)>,
        ctx: &str,
    ) -> Result<(u16, String, Vec<u8>), capnp::Error> {
        let (repo, token) = self.repo_and_token()?;
        let url = format!("{GIT_BASE}/{repo}.git{suffix}");
        let mut rb = self
            .http
            .request(method, &url)
            .basic_auth("x-access-token", Some(&token))
            // Packfile turns can far outlast the API timeout.
            .timeout(std::time::Duration::from_secs(300));
        if !protocol.is_empty() {
            rb = rb.header("Git-Protocol", protocol);
        }
        if let Some((content_type, bytes)) = body {
            rb = rb.header(reqwest::header::CONTENT_TYPE, content_type).body(bytes);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| capnp::Error::failed(format!("github {ctx}: {e}")))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| capnp::Error::failed(format!("github {ctx}: read body: {e}")))?;
        Ok((status, content_type, bytes.to_vec()))
    }

    /// The newest CHANGES_LIMIT repo events, ETag-cached: a 304 revalidation
    /// is free against the rate limit and returns the cached page, so the
    /// watch poller's steady state costs nothing while the repo is quiet.
    pub async fn events(&self) -> Result<Rc<Vec<GhEvent>>, capnp::Error> {
        let (repo, token) = self.repo_and_token()?;
        let url = format!("{API_BASE}/repos/{repo}/events?per_page={CHANGES_LIMIT}");
        let cached_etag = self
            .events_cache
            .borrow()
            .as_ref()
            .filter(|c| c.repo == repo && !c.etag.is_empty())
            .map(|c| c.etag.clone());
        let mut rb = self.api_headers(self.http.get(&url), &token);
        if let Some(etag) = &cached_etag {
            rb = rb.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| capnp::Error::failed(format!("github changesSince: {e}")))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(c) = self.events_cache.borrow().as_ref() {
                return Ok(c.events.clone());
            }
        }
        let resp = resp
            .error_for_status()
            .map_err(|e| capnp::Error::failed(format!("github changesSince: {e}")))?;
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let events: Vec<GhEvent> = resp
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("github changesSince parse: {e}")))?;
        let events = Rc::new(events);
        *self.events_cache.borrow_mut() =
            Some(EventsCache { repo, etag, events: events.clone() });
        Ok(events)
    }
}

// === JSON wire types (GitHub REST v3) ===

#[derive(Deserialize, Default)]
pub struct WireRepo {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub clone_url: String,
    #[serde(default)]
    pub ssh_url: String,
    #[serde(default)]
    pub stargazers_count: i64,
    #[serde(default)]
    pub forks_count: i64,
    /// Disk usage in KB — GitHub has no `empty` flag, so size==0 stands
    /// in for "no commits yet" (the schema field is cosmetic).
    #[serde(default)]
    pub size: i64,
}

#[derive(Deserialize, Default)]
pub struct WireRef {
    #[serde(default)]
    pub object: WireRefObject,
}

#[derive(Deserialize, Default)]
pub struct WireRefObject {
    #[serde(default)]
    pub sha: String,
}

#[derive(Deserialize, Clone, Default)]
pub struct GhActor {
    #[serde(default)]
    pub login: String,
}

/// One item off GET /repos/{owner}/{repo}/events — GitHub's unified
/// repo activity stream (pushes, issues, comments, PRs). Delivery is
/// best-effort and lags a little (GitHub documents up to a few
/// minutes); the drain model absorbs that, it just means "eventually".
#[derive(Deserialize, Clone, Default)]
pub struct GhEvent {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub actor: GhActor,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub created_at: String,
}

/// One row of the forgejo.v1 Change list, ready to write to the wire.
pub struct ChangeRow {
    pub op_type: String,
    pub actor: String,
    pub ref_name: String,
    pub content: String,
    pub at: i64,
}

/// Pure core of changesSince: keep events after `since`, oldest-first,
/// capped at `limit`, and compute the next cursor (max created kept, or
/// `since` when nothing is newer). The feed pages newest-first with no
/// time filter of its own, so the bridge fetches the newest page and
/// re-filters against the cursor client-side — same shape as the
/// forgejo bridge's activity feed. `opType` carries GitHub's event
/// names (PushEvent, IssuesEvent, …), not Forgejo's action names.
pub fn parse_changes(events: &[GhEvent], since: i64, limit: u32) -> (Vec<ChangeRow>, i64) {
    let mut kept: Vec<ChangeRow> = events
        .iter()
        .filter(|e| parse_rfc3339_millis(&e.created_at) > since)
        .map(|e| ChangeRow {
            op_type: e.kind.clone(),
            actor: e.actor.login.clone(),
            ref_name: e
                .payload
                .get("ref")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            content: compact_content(&e.kind, &e.payload),
            at: parse_rfc3339_millis(&e.created_at),
        })
        .collect();
    kept.sort_by_key(|c| c.at);
    kept.truncate(limit as usize);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// A context-lean summary of one event's payload: enough for a consumer
/// to decide what to drill into, never the unbounded raw payload (a
/// PushEvent carries full commit lists; comment events carry bodies).
fn compact_content(kind: &str, payload: &Value) -> String {
    let issue_number = |key: &str| payload.get(key).and_then(|v| v.get("number")).cloned();
    let issue_title = |key: &str| payload.get(key).and_then(|v| v.get("title")).cloned();
    let action = payload.get("action").cloned();
    let out = match kind {
        "PushEvent" => {
            let commits: Vec<Value> = payload
                .get("commits")
                .and_then(Value::as_array)
                .map(|cs| {
                    cs.iter()
                        .take(20)
                        .map(|c| {
                            json!({
                                "sha": c.get("sha").and_then(Value::as_str).unwrap_or(""),
                                "message": c
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .lines()
                                    .next()
                                    .unwrap_or(""),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            json!({ "commits": commits, "size": payload.get("size").cloned() })
        }
        "IssuesEvent" => {
            json!({ "action": action, "number": issue_number("issue"), "title": issue_title("issue") })
        }
        "PullRequestEvent" => json!({
            "action": action,
            "number": issue_number("pull_request"),
            "title": issue_title("pull_request"),
        }),
        "IssueCommentEvent" => json!({ "action": action, "number": issue_number("issue") }),
        "PullRequestReviewEvent" | "PullRequestReviewCommentEvent" => {
            json!({ "action": action, "number": issue_number("pull_request") })
        }
        "CreateEvent" | "DeleteEvent" => json!({ "refType": payload.get("ref_type").cloned() }),
        "ReleaseEvent" => json!({
            "action": action,
            "tag": payload.get("release").and_then(|r| r.get("tag_name")).cloned(),
        }),
        _ => return String::new(),
    };
    out.to_string()
}

// === helpers ===

/// Decode GitHub's base64 content (which carries embedded newlines)
/// into raw bytes.
pub fn decode_b64(s: &str) -> Vec<u8> {
    use base64::Engine;
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .unwrap_or_default()
}

/// Parse an RFC3339 timestamp to unix millis. Reads the leading
/// `YYYY-MM-DDTHH:MM:SS` as civil-UTC fields (the trailing zone offset
/// is ignored — GitHub emits Z; good enough for cursor ordering).
/// Too-short values map to 0.
pub fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
    };
    let year = parse(0, 4).unwrap_or(0);
    let month = parse(5, 7).unwrap_or(0);
    let day = parse(8, 10).unwrap_or(0);
    let hour = parse(11, 13).unwrap_or(0);
    let min = parse(14, 16).unwrap_or(0);
    let sec = parse(17, 19).unwrap_or(0);
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + hour * 3600 + min * 60 + sec) * 1000
}

/// `?ref=<branch>` query, or empty when no ref was given.
pub fn ref_query(reff: &str) -> String {
    if reff.is_empty() {
        String::new()
    } else {
        format!("?ref={}", q_enc(reff))
    }
}

/// Percent-encode a path, preserving `/` separators.
pub fn path_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-encode a query-parameter value.
pub fn q_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_repo_accepts_common_forms() {
        for raw in [
            "rustydc/darude",
            " rustydc/darude ",
            "https://github.com/rustydc/darude",
            "https://github.com/rustydc/darude.git",
            "github.com/rustydc/darude/",
            "git@github.com:rustydc/darude.git",
        ] {
            assert_eq!(normalize_repo(raw).unwrap(), "rustydc/darude", "raw: {raw:?}");
        }
    }

    #[test]
    fn normalize_repo_rejects_junk() {
        for raw in ["", "darude", "a/b/c", "owner/", "/repo", "own er/repo", "o/r?x=1"] {
            assert!(normalize_repo(raw).is_err(), "raw: {raw:?}");
        }
    }

    fn ev(kind: &str, created: &str, payload: Value) -> GhEvent {
        GhEvent {
            kind: kind.into(),
            created_at: created.into(),
            payload,
            ..Default::default()
        }
    }

    #[test]
    fn parse_changes_filters_orders_caps_and_cursors() {
        // Feed order is newest-first; parse_changes flips to oldest-first.
        let events = vec![
            ev("IssuesEvent", "2024-01-01T00:00:30Z", json!({"action": "opened", "issue": {"number": 7, "title": "t"}})),
            ev(
                "PushEvent",
                "2024-01-01T00:00:20Z",
                json!({"ref": "refs/heads/main", "size": 1,
                       "commits": [{"sha": "abc", "message": "fix: x\n\nbody"}]}),
            ),
            ev("PushEvent", "2024-01-01T00:00:05Z", json!({})), // at cursor boundary: excluded
        ];
        let since = parse_rfc3339_millis("2024-01-01T00:00:05Z");
        let (changes, next) = parse_changes(&events, since, 100);
        let ops: Vec<&str> = changes.iter().map(|c| c.op_type.as_str()).collect();
        assert_eq!(ops, ["PushEvent", "IssuesEvent"]); // oldest-first, boundary excluded
        assert_eq!(changes[0].ref_name, "refs/heads/main");
        // Compact summary: first message line only, no bodies.
        assert!(changes[0].content.contains("\"fix: x\""));
        assert!(!changes[0].content.contains("body"));
        assert!(changes[1].content.contains("\"number\":7"));
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:30Z"));
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(&[], next, 100);
        assert!(none.is_empty());
        assert_eq!(n2, next);
        // limit caps oldest-first, cursor only advances past what was kept.
        let (one, n3) = parse_changes(&events, since, 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].op_type, "PushEvent");
        assert_eq!(n3, parse_rfc3339_millis("2024-01-01T00:00:20Z"));
    }
}
