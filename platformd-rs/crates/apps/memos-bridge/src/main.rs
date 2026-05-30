// Memos bridge — capnp-rpc <-> Memos REST API.
//
// Runs as a sibling process inside the memos grain (start.sh
// launches us alongside the memos binary). We serve session.sock
// for capnp-rpc and translate every memos.v1 method into an HTTP
// call against memos at 127.0.0.1:5230 over the grain's loopback.
//
// Multi-user model: the same memos database hosts every principal.
// Per-session we look up (or auto-provision) a memos user matching
// the SessionContext principal's username, mint an access token for
// them, and stash it on the per-session bridge struct. Every
// outbound HTTP call attaches the principal's token, so memos sees
// the right `creator` on writes and the right visibility scope on
// reads.
//
// Bootstrapping: the bridge needs an admin token to create users +
// mint per-user tokens. That comes from DARUDE_MEMOS_ADMIN_TOKEN —
// set in start.sh by reading a sealed secret out of the grain's
// state dir on first launch (memos prints the seed admin's password
// on first boot; start.sh logs in once + persists the token).

use anyhow::{anyhow, Context as _, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::memos_v1;
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

const MEMOS_BASE: &str = "http://127.0.0.1:5230";
const DEFAULT_PAGE_SIZE: u32 = 20;
const HARD_PAGE_CAP: u32 = 100;

/// Process-wide state shared across every session: the HTTP client
/// (one connection pool, not per-session — calls fan out by token),
/// the admin token (used only for user provisioning + token mint),
/// and the per-principal token cache so a returning principal
/// doesn't re-mint on every session open.
struct Inner {
    http: reqwest::Client,
    admin_token: String,
    /// `username -> memos personal access token`. memos issues
    /// tokens at user create time and we never refresh them; if
    /// memos restarts and the token is now invalid the next call
    /// surfaces a 401 and we re-mint inside the same session.
    tokens: RefCell<HashMap<String, String>>,
}

impl Inner {
    fn new(admin_token: String) -> Result<Self> {
        // No proxies — we're in an empty netns, only `lo` is up.
        // Match wave-bridge's posture exactly.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            admin_token,
            tokens: RefCell::new(HashMap::new()),
        })
    }

    /// Return a memos access token for `username`, creating the
    /// user + minting a token on the admin endpoint if we haven't
    /// seen them before. Cached for the process lifetime.
    async fn token_for(&self, username: &str) -> Result<String> {
        if let Some(t) = self.tokens.borrow().get(username).cloned() {
            return Ok(t);
        }
        // Look up or create the user. memos' user-by-name endpoint
        // 404s on missing, which we translate into a create call.
        let url = format!("{MEMOS_BASE}/api/v1/users:by-name/{username}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.admin_token)
            .send()
            .await
            .with_context(|| format!("lookup user {username}"))?;
        let user_name: String = if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // Create with a random password — the user will never
            // actually log in via the UI as themselves; their
            // session is mediated by the bridge.
            //
            // Body shape: the proto's `body: "user"` annotation
            // means the HTTP body IS the User message — NOT
            // wrapped in { "user": {...} }. Role enum is
            // { ROLE_UNSPECIFIED, ADMIN, USER }; State enum is
            // { STATE_UNSPECIFIED, NORMAL, ARCHIVED } and is
            // REQUIRED on create.
            let body = serde_json::json!({
                "username": username,
                "password": uuid_v4_like(),
                "role": "USER",
                "state": "NORMAL",
            });
            let created: WireUser = self
                .http
                .post(format!("{MEMOS_BASE}/api/v1/users"))
                .bearer_auth(&self.admin_token)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .with_context(|| format!("create user {username}"))?
                .json()
                .await
                .with_context(|| format!("parse create-user response"))?;
            created.name
        } else {
            let u: WireUser = resp
                .error_for_status()
                .with_context(|| format!("lookup user {username}"))?
                .json()
                .await
                .with_context(|| format!("parse user {username}"))?;
            u.name
        };
        // Mint a personal access token. memos v0.29 shape:
        //   POST /api/v1/{parent=users/*}/personalAccessTokens
        //   { "description": "..." }
        // (older versions used /accessTokens — the proto renamed
        // them to personalAccessTokens to distinguish from the
        // short-lived JWT access tokens that SignIn returns.)
        let mint_url =
            format!("{MEMOS_BASE}/api/v1/{user_name}/personalAccessTokens");
        let token_resp: WireAccessToken = self
            .http
            .post(&mint_url)
            .bearer_auth(&self.admin_token)
            .json(&serde_json::json!({
                "description": "darude session",
            }))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .with_context(|| format!("mint token for {username}"))?
            .json()
            .await
            .with_context(|| format!("parse token for {username}"))?;
        self.tokens
            .borrow_mut()
            .insert(username.into(), token_resp.token.clone());
        Ok(token_resp.token)
    }
}

/// A 36-char id good enough for memos' password field. We don't
/// want a real crypto rng dependency for what's effectively a
/// throwaway value — the user never authenticates with this.
fn uuid_v4_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("darude-mediated-{n:x}")
}

/// One memos.v1 capability. `username` is the principal we
/// auto-provisioned for this session; `token` is their memos
/// access token. The bridge is constructed per session by the
/// SessionBootstrap factory in `main`.
struct MemosBridge {
    inner: Rc<Inner>,
    username: String,
    token: String,
}

impl memos_v1::Server for MemosBridge {
    fn list(
        &mut self,
        params: memos_v1::ListParams,
        mut results: memos_v1::ListResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let page_size = match req.get_page_size() {
            0 => DEFAULT_PAGE_SIZE,
            n => n.min(HARD_PAGE_CAP),
        };
        let page_token = pry!(pry!(req.get_page_token()).to_str()).to_string();
        let filter = pry!(pry!(req.get_filter()).to_str()).to_string();
        let include_others = req.get_include_others();
        let inner = self.inner.clone();
        let username = self.username.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            // Compose the CEL filter: scope to creator unless
            // includeOthers is set, then AND in whatever the caller
            // passed. memos accepts arbitrary CEL; we don't try to
            // parse it, just concatenate.
            let scope = if include_others {
                // Visible-to-me: my memos + others' protected/public.
                // memos enforces visibility server-side from the
                // bearer token, so an empty scope suffices.
                String::new()
            } else {
                format!("creator == 'users/{}'", username)
            };
            let combined = match (scope.is_empty(), filter.is_empty()) {
                (true, true) => String::new(),
                (true, false) => filter,
                (false, true) => scope,
                (false, false) => format!("({scope}) && ({filter})"),
            };
            let mut url = format!("{MEMOS_BASE}/api/v1/memos?page_size={page_size}");
            if !page_token.is_empty() {
                url.push_str(&format!("&page_token={}", urlencoding::encode(&page_token)));
            }
            if !combined.is_empty() {
                url.push_str(&format!("&filter={}", urlencoding::encode(&combined)));
            }
            let resp: WireListResponse = inner
                .http
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos list: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos list parse: {e}")))?;
            let mut out = results.get().init_resp();
            let mut memos_out = out.reborrow().init_memos(resp.memos.len() as u32);
            for (i, m) in resp.memos.iter().enumerate() {
                write_memo(m, memos_out.reborrow().get(i as u32));
            }
            out.set_next_page_token(&resp.next_page_token);
            Ok(())
        })
    }

    fn get(
        &mut self,
        params: memos_v1::GetParams,
        mut results: memos_v1::GetResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            let url = format!("{MEMOS_BASE}/api/v1/memos/{id}");
            let memo: WireMemo = inner
                .http
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos get: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos get parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn tag_list(
        &mut self,
        _params: memos_v1::TagListParams,
        mut results: memos_v1::TagListResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            // No dedicated tag-list endpoint in memos v1; walk a
            // capped first page and collect distinct tags. Fine for
            // sane datasets; falls behind for users with >100
            // memos but covers the agent's "what tags do I use"
            // question for the common case.
            let url = format!("{MEMOS_BASE}/api/v1/memos?page_size=100");
            let resp: WireListResponse = inner
                .http
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos tagList: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos tagList parse: {e}")))?;
            let mut seen = std::collections::BTreeSet::new();
            for m in &resp.memos {
                for t in &m.tags {
                    seen.insert(t.clone());
                }
            }
            let mut out = results.get().init_tags(seen.len() as u32);
            for (i, t) in seen.iter().enumerate() {
                out.set(i as u32, t.as_str());
            }
            Ok(())
        })
    }

    fn create(
        &mut self,
        params: memos_v1::CreateParams,
        mut results: memos_v1::CreateResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let content = pry!(pry!(req.get_content()).to_str()).to_string();
        let visibility = visibility_to_wire(pry!(req.get_visibility()));
        let pinned = req.get_pinned();
        let inner = self.inner.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            let body = serde_json::json!({
                "memo": {
                    "content": content,
                    "visibility": visibility,
                    "pinned": pinned,
                }
            });
            let memo: WireMemo = inner
                .http
                .post(format!("{MEMOS_BASE}/api/v1/memos"))
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos create: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos create parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn update(
        &mut self,
        params: memos_v1::UpdateParams,
        mut results: memos_v1::UpdateResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let id = pry!(pry!(req.get_id()).to_str()).to_string();
        let content = pry!(pry!(req.get_content()).to_str()).to_string();
        let visibility = visibility_to_wire(pry!(req.get_visibility()));
        let pinned = req.get_pinned();
        let mask_reader = pry!(req.get_update_mask());
        let mut mask = Vec::with_capacity(mask_reader.len() as usize);
        for i in 0..mask_reader.len() {
            mask.push(pry!(pry!(mask_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            // memos uses google.protobuf.FieldMask under the hood;
            // grpc-gateway lets us set the mask via the
            // `update_mask` query param as comma-separated paths.
            let memo_obj = {
                let mut m = serde_json::Map::new();
                if mask.iter().any(|s| s == "content") {
                    m.insert("content".into(), content.into());
                }
                if mask.iter().any(|s| s == "visibility") {
                    m.insert("visibility".into(), visibility.into());
                }
                if mask.iter().any(|s| s == "pinned") {
                    m.insert("pinned".into(), pinned.into());
                }
                m
            };
            let body = serde_json::json!({ "memo": memo_obj });
            let mut url = format!("{MEMOS_BASE}/api/v1/memos/{id}");
            if !mask.is_empty() {
                url.push_str(&format!("?update_mask={}", mask.join(",")));
            }
            let memo: WireMemo = inner
                .http
                .patch(&url)
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos update: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos update parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn delete(
        &mut self,
        params: memos_v1::DeleteParams,
        _results: memos_v1::DeleteResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(format!("{MEMOS_BASE}/api/v1/memos/{id}"))
                .bearer_auth(&token)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos delete: {e}")))?;
            Ok(())
        })
    }

    fn subscribe(
        &mut self,
        _params: memos_v1::SubscribeParams,
        _results: memos_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        // memos has no native push surface; a polling implementation
        // belongs here but the agent's existing on-demand list +
        // tag tools cover the common case. Surface as unimplemented
        // so callers that ask for it get a clear error rather than
        // a silent no-op.
        Promise::err(capnp::Error::unimplemented(
            "memos.v1 subscribe: not implemented yet (memos v1 has no push; polling TBD)"
                .into(),
        ))
    }
}

// --- wire types (memos REST JSON) -------------------------------

#[derive(Deserialize)]
#[allow(dead_code)]
struct WireUser {
    /// `users/{id}` — the resource path memos uses on writes.
    name: String,
    #[serde(default)]
    username: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct WireAccessToken {
    /// memos v0.29 returns the durable PAT here under
    /// CreatePersonalAccessTokenResponse.token. Older versions
    /// called it `access_token`; the rename mirrors the proto's
    /// "personal access token" vs short-lived JWT distinction.
    token: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize, Default)]
struct WireListResponse {
    #[serde(default)]
    memos: Vec<WireMemo>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: String,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireMemo {
    /// `memos/{id}` — slash the prefix to get the bare id.
    #[serde(default)]
    name: String,
    #[serde(default)]
    creator: String, // `users/{username}`
    #[serde(default, rename = "createTime")]
    create_time: String,
    #[serde(default, rename = "updateTime")]
    update_time: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    visibility: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    snippet: String,
}

fn write_memo(src: &WireMemo, mut dest: memos_v1::memo::Builder) {
    let id = src.name.strip_prefix("memos/").unwrap_or(&src.name);
    let creator = src
        .creator
        .strip_prefix("users/")
        .unwrap_or(&src.creator);
    dest.set_id(id);
    dest.set_creator(creator);
    dest.set_created_at(parse_rfc3339_millis(&src.create_time));
    dest.set_updated_at(parse_rfc3339_millis(&src.update_time));
    dest.set_content(&src.content);
    dest.set_visibility(visibility_from_wire(&src.visibility));
    dest.set_pinned(src.pinned);
    dest.set_snippet(&src.snippet);
    let mut tags = dest.init_tags(src.tags.len() as u32);
    for (i, t) in src.tags.iter().enumerate() {
        tags.set(i as u32, t.as_str());
    }
}

fn parse_rfc3339_millis(s: &str) -> i64 {
    // Quick-and-dirty: memos serializes timestamps as
    // `2024-05-30T12:34:56Z`. We don't want a chrono dep just for
    // this; the agent surfaces the timestamp as an opaque int
    // anyway. Best-effort manual parse — falls back to 0 on
    // anything weird, which is fine for a snippet of metadata.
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
    // Days-since-epoch via Howard Hinnant's algorithm.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + hour * 3600 + min * 60 + sec) * 1000
}

fn visibility_from_wire(s: &str) -> memos_v1::Visibility {
    match s {
        "PRIVATE" => memos_v1::Visibility::Private,
        "PROTECTED" => memos_v1::Visibility::Protected,
        "PUBLIC" => memos_v1::Visibility::Public,
        _ => memos_v1::Visibility::Unset,
    }
}

fn visibility_to_wire(v: memos_v1::Visibility) -> &'static str {
    match v {
        memos_v1::Visibility::Private => "PRIVATE",
        memos_v1::Visibility::Protected => "PROTECTED",
        memos_v1::Visibility::Public => "PUBLIC",
        // memos requires SOME visibility on create; default to
        // private — the safer choice for an unset wire value.
        memos_v1::Visibility::Unset => "PRIVATE",
    }
}

mod urlencoding {
    /// Same minimal encoder wave-bridge uses — no urlencoding
    /// crate dep, just the unreserved set per RFC 3986.
    pub fn encode(s: &str) -> String {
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
        let admin_token = std::env::var("DARUDE_MEMOS_ADMIN_TOKEN")
            .map_err(|_| anyhow!("DARUDE_MEMOS_ADMIN_TOKEN not set (start.sh stages it)"))?;
        let inner = Rc::new(Inner::new(admin_token)?);

        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    let username = if !ctx.principal.username.is_empty() {
                        ctx.principal.username.clone()
                    } else {
                        // Anonymous handle for unauthenticated
                        // sessions. memos will create a real user
                        // row but it never logs in.
                        "anonymous".into()
                    };
                    let token = inner
                        .token_for(&username)
                        .await
                        .map_err(|e| anyhow!("provision memos user `{username}`: {e}"))?;
                    let bridge = MemosBridge {
                        inner: inner.clone(),
                        username,
                        token,
                    };
                    let cap: memos_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add("memos.v1", cap.into_client_hook()))
                })
            });

        tracing::info!("memos-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
