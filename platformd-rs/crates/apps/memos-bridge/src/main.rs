// Memos bridge — capnp-rpc <-> Memos REST + HTTP UI proxy.
//
// Trust posture (single-admin per grain): the bridge holds the
// admin credentials and acts as a hard authentication layer. The
// supervisor enforces darude-level access via caps; the bridge
// translates that into "memos always sees this one admin." No
// per-principal users inside memos, no token cache, no sign-in
// page in the browser.
//
// Two listeners on this process:
//
//   1. `session.sock` — capnp `memos.v1` server. Sessions get an
//      identical MemosBridge regardless of principal (the principal
//      still lands in our audit_log via the broker membrane; memos
//      itself sees only the admin). All REST calls authenticate via
//      Bearer with the stored admin accessToken.
//
//   2. `http.sock` — HTTP reverse proxy in front of memos:5230. We
//      strip any browser-supplied Cookie / Authorization, stamp
//      `Cookie: memos.access.token=<admin>` on every forwarded
//      request, and pass the response through. The browser never
//      sees the login page; memos sees an authenticated admin for
//      every UI request.
//
// On a 401 from upstream we re-sign-in once (the short-lived JWT
// can expire mid-grain-life) and retry. start.sh provisions the
// admin once on first launch via POST /api/v1/users and persists
// ADMIN_USER/ADMIN_PASS — we read both from env on every restart
// and rebuild the session token from there.

use anyhow::{anyhow, Context as _, Result};
use bytes::Bytes;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::memos_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::cell::RefCell;
use std::convert::Infallible;
use std::path::Path;
use std::rc::Rc;

const MEMOS_BASE: &str = "http://127.0.0.1:5230";
const DEFAULT_PAGE_SIZE: u32 = 20;
const HARD_PAGE_CAP: u32 = 100;

type ProxyBody = BoxBody<Bytes, Infallible>;

fn body_from(b: impl Into<Bytes>) -> ProxyBody {
    Full::new(b.into()).boxed()
}

/// Process-wide state: shared HTTP client, admin credentials, and
/// the current (refreshable) session state. The bridge holds the
/// only copy; both the capnp side and the HTTP proxy read it.
struct Inner {
    http: reqwest::Client,
    admin_user: String,
    admin_pass: String,
    /// Short-lived bearer for REST calls on the capnp side.
    /// Refreshed via sign_in on startup and on any 401.
    token: RefCell<String>,
    /// Full `name=value; name=value` cookie string captured from
    /// the sign-in response's Set-Cookie headers. memos sets two
    /// cookies (access + refresh, both HttpOnly); we need both
    /// pinned on every browser-side proxy hop or the frontend's
    /// RefreshToken poll fails with "refresh token not found" and
    /// the UI flips back to the login page even though the API
    /// calls themselves still succeed against the access cookie.
    cookie_header: RefCell<String>,
}

impl Inner {
    fn new(admin_user: String, admin_pass: String) -> Result<Self> {
        // No proxies — only `lo` is up in the netns.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            admin_user,
            admin_pass,
            token: RefCell::new(String::new()),
            cookie_header: RefCell::new(String::new()),
        })
    }

    /// Sign in as the admin and stash both the bearer (for REST)
    /// and the full Set-Cookie set (for the HTTP proxy).
    /// Idempotent — calling it again refreshes both.
    async fn sign_in(&self) -> Result<()> {
        let body = serde_json::json!({
            "passwordCredentials": {
                "username": self.admin_user,
                "password": self.admin_pass,
            }
        });
        let resp = self
            .http
            .post(format!("{MEMOS_BASE}/api/v1/auth/signin"))
            .json(&body)
            .send()
            .await
            .context("admin sign-in send")?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body_bytes = resp.bytes().await.context("read sign-in response")?;
        if !status.is_success() {
            return Err(anyhow!(
                "sign-in failed: HTTP {status}: {}",
                String::from_utf8_lossy(&body_bytes)
            ));
        }
        let signin: SignInResponse =
            serde_json::from_slice(&body_bytes).context("parse sign-in response")?;
        if signin.access_token.is_empty() {
            return Err(anyhow!("sign-in response had empty accessToken"));
        }

        // Collect every cookie the SignIn response set. Verified
        // against memos v0.29 (./memos --addr 127.0.0.1 + curl -i):
        //   - The header name is Grpc-Metadata-Set-Cookie (NOT
        //     Set-Cookie) — grpc-gateway prefixes server-set
        //     metadata that way. We look at both just to be safe
        //     against version drift.
        //   - Only one cookie is set: `memos_refresh=<jwt>`,
        //     HttpOnly, ~30-day expiry. The accessToken is body-
        //     only and stored in the browser's localStorage by
        //     the SPA.
        // We take only the name=value pair before the first ';'
        // so the proxy can join them with `; ` on the outgoing
        // Cookie header.
        let mut cookies: Vec<String> = Vec::new();
        for header_name in &["set-cookie", "grpc-metadata-set-cookie"] {
            for h in headers.get_all(*header_name) {
                if let Ok(s) = h.to_str() {
                    let nv = s.split(';').next().unwrap_or("").trim();
                    if !nv.is_empty() {
                        cookies.push(nv.to_string());
                    }
                }
            }
        }
        if cookies.is_empty() {
            tracing::warn!(
                "memos-bridge: sign-in returned no Set-Cookie / \
                 Grpc-Metadata-Set-Cookie headers; the HTTP proxy will \
                 not be able to authenticate browser RefreshToken calls"
            );
        }
        let cookie_header = cookies.join("; ");

        *self.token.borrow_mut() = signin.access_token;
        *self.cookie_header.borrow_mut() = cookie_header;
        tracing::debug!(
            cookies = cookies.len(),
            "memos-bridge: admin sign-in refreshed"
        );
        Ok(())
    }

    fn current_token(&self) -> String {
        self.token.borrow().clone()
    }

    fn current_cookie_header(&self) -> String {
        self.cookie_header.borrow().clone()
    }
}

#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct SignInResponse {
    #[serde(rename = "accessToken")]
    access_token: String,
}

/// Per-session capability. Single-admin model: every session
/// holds the same Rc<Inner> and authenticates as the admin.
struct MemosBridge {
    inner: Rc<Inner>,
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
        let _include_others = req.get_include_others();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let mut url = format!("{MEMOS_BASE}/api/v1/memos?pageSize={page_size}");
            if !page_token.is_empty() {
                url.push_str(&format!("&pageToken={}", urlencode(&page_token)));
            }
            if !filter.is_empty() {
                url.push_str(&format!("&filter={}", urlencode(&filter)));
            }
            let resp: WireListResponse = bearer_json_get(&inner, &url)
                .await
                .map_err(|e| capnp::Error::failed(format!("memos list: {e}")))?;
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
        Promise::from_future(async move {
            let url = format!("{MEMOS_BASE}/api/v1/memos/{id}");
            let memo: WireMemo = bearer_json_get(&inner, &url)
                .await
                .map_err(|e| capnp::Error::failed(format!("memos get: {e}")))?;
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
        Promise::from_future(async move {
            // No dedicated tag-list endpoint in memos v1; sweep a
            // first page and collect distinct tags.
            let url = format!("{MEMOS_BASE}/api/v1/memos?pageSize=100");
            let resp: WireListResponse = bearer_json_get(&inner, &url)
                .await
                .map_err(|e| capnp::Error::failed(format!("memos tagList: {e}")))?;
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
        Promise::from_future(async move {
            let body = serde_json::json!({
                "content": content,
                "visibility": visibility,
                "pinned": pinned,
            });
            let memo: WireMemo = bearer_json_post(&inner,
                &format!("{MEMOS_BASE}/api/v1/memos"), body)
                .await
                .map_err(|e| capnp::Error::failed(format!("memos create: {e}")))?;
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
        Promise::from_future(async move {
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
            let body = serde_json::Value::Object(m);
            let mut url = format!("{MEMOS_BASE}/api/v1/memos/{id}");
            if !mask.is_empty() {
                url.push_str(&format!("?updateMask={}", mask.join(",")));
            }
            let memo: WireMemo = bearer_json_patch(&inner, &url, body)
                .await
                .map_err(|e| capnp::Error::failed(format!("memos update: {e}")))?;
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
        Promise::from_future(async move {
            bearer_delete(&inner, &format!("{MEMOS_BASE}/api/v1/memos/{id}"))
                .await
                .map_err(|e| capnp::Error::failed(format!("memos delete: {e}")))?;
            Ok(())
        })
    }

    fn subscribe(
        &mut self,
        _params: memos_v1::SubscribeParams,
        _results: memos_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::unimplemented(
            "memos.v1 subscribe: not implemented yet (memos v1 has no push; polling TBD)"
                .into(),
        ))
    }
}

// --- bearer helpers (with one auto-retry on 401) ----------------

async fn bearer_json_get<T: for<'a> Deserialize<'a>>(
    inner: &Rc<Inner>,
    url: &str,
) -> Result<T> {
    bearer_call(inner, |t| inner.http.get(url).bearer_auth(t)).await
}

async fn bearer_json_post<T: for<'a> Deserialize<'a>>(
    inner: &Rc<Inner>,
    url: &str,
    body: serde_json::Value,
) -> Result<T> {
    bearer_call(inner, |t| {
        inner.http.post(url).bearer_auth(t).json(&body)
    })
    .await
}

async fn bearer_json_patch<T: for<'a> Deserialize<'a>>(
    inner: &Rc<Inner>,
    url: &str,
    body: serde_json::Value,
) -> Result<T> {
    bearer_call(inner, |t| {
        inner.http.patch(url).bearer_auth(t).json(&body)
    })
    .await
}

async fn bearer_delete(inner: &Rc<Inner>, url: &str) -> Result<()> {
    let token = inner.current_token();
    let resp = inner.http.delete(url).bearer_auth(&token).send().await?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        // Refresh and retry once.
        inner.sign_in().await?;
        let token = inner.current_token();
        inner
            .http
            .delete(url)
            .bearer_auth(&token)
            .send()
            .await?
            .error_for_status()?;
        return Ok(());
    }
    resp.error_for_status()?;
    Ok(())
}

async fn bearer_call<T, F>(inner: &Rc<Inner>, mkreq: F) -> Result<T>
where
    T: for<'a> Deserialize<'a>,
    F: Fn(&str) -> reqwest::RequestBuilder,
{
    let token = inner.current_token();
    let resp = mkreq(&token).send().await?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        inner.sign_in().await?;
        let token = inner.current_token();
        return Ok(mkreq(&token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?);
    }
    Ok(resp.error_for_status()?.json().await?)
}

// --- HTTP proxy with cookie injection ---------------------------

async fn run_http_proxy(socket_path: &Path, inner: Rc<Inner>) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    let listener = tokio::net::UnixListener::bind(socket_path)
        .with_context(|| format!("bind {}", socket_path.display()))?;
    tracing::info!(socket = %socket_path.display(), "memos-bridge: http proxy listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);
        let inner_for_conn = inner.clone();
        tokio::task::spawn_local(async move {
            let svc = service_fn(move |req: Request<Incoming>| {
                let inner = inner_for_conn.clone();
                async move { Ok::<_, Infallible>(proxy_request(req, inner).await) }
            });
            if let Err(e) = http1::Builder::new()
                .serve_connection(io, svc)
                .with_upgrades()
                .await
            {
                tracing::debug!("memos-bridge: proxy conn ended: {e}");
            }
        });
    }
}

async fn proxy_request(req: Request<Incoming>, inner: Rc<Inner>) -> Response<ProxyBody> {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");

    // Intercept /api/v1/auth/refresh. memos v0.29 has a bug here:
    // the refresh cookie is emitted as `Grpc-Metadata-Set-Cookie`
    // instead of `Set-Cookie`, so no browser ever stores it, and
    // memos's own RefreshToken handler then rejects every request
    // with "refresh token not found" (verified by hitting the
    // endpoint directly with the freshly-minted cookie in every
    // plausible header position). The frontend treats that 401 as
    // "logged out" and renders the login page.
    //
    // Sidestep the whole thing: synthesize a successful refresh
    // response from our admin sign-in. The frontend trusts the
    // returned accessToken and stays in the signed-in state.
    if path_and_query.starts_with("/api/v1/auth/refresh") {
        // Refresh the admin token so the value we hand back is
        // fresh (~15min JWT lifetime); ignore the request body
        // entirely.
        if let Err(e) = inner.sign_in().await {
            tracing::warn!("memos-bridge: refresh-intercept sign-in failed: {e}");
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body_from(format!("refresh proxy failed: {e}")))
                .unwrap();
        }
        let token = inner.current_token();
        // memos's RefreshTokenResponse shape: { accessToken,
        // expiresAt }. Compute expiresAt 15 minutes out — close
        // enough to memos's real value; the frontend uses it
        // only to decide when to refresh again, which we'll
        // happily handle the same way.
        let exp = std::time::SystemTime::now()
            + std::time::Duration::from_secs(15 * 60);
        let exp_secs = exp
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // RFC3339 expiry. Cheap-but-correct local formatter to
        // avoid pulling chrono just for this one field.
        let expires_at = format_unix_rfc3339(exp_secs as i64);
        let body = serde_json::json!({
            "accessToken": token,
            "expiresAt": expires_at,
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(body_from(body.to_string()))
            .unwrap();
    }

    let url = format!("{MEMOS_BASE}{path_and_query}");
    let method = req.method().clone();
    let req_headers = req.headers().clone();
    let body_bytes = match req.into_body().collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(body_from(format!("bad request body: {e}")))
                .unwrap();
        }
    };

    // Build the outbound request.
    let admin_cookies = inner.current_cookie_header();
    let admin_bearer = inner.current_token();
    let method_rq = match reqwest::Method::from_bytes(method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(e) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(body_from(format!("bad method: {e}")))
                .unwrap();
        }
    };
    let mut rb = inner.http.request(method_rq.clone(), &url);
    // Forward headers but scrub credentials + hop-by-hop.
    for (name, value) in &req_headers {
        let n = name.as_str().to_ascii_lowercase();
        if matches!(
            n.as_str(),
            "cookie"
                | "authorization"
                | "host"
                | "content-length"
                | "connection"
                | "transfer-encoding"
                | "upgrade"
                | "proxy-connection"
        ) {
            continue;
        }
        if let Ok(s) = value.to_str() {
            rb = rb.header(name.as_str(), s);
        }
    }
    // Inject both forms of auth. memos uses different middleware
    // for different endpoints — most data routes accept either
    // the cookie or the Bearer, but /api/v1/auth/me is Bearer-only
    // (verified — it 401s with cookie alone and 200s with
    // Bearer). Sending both covers every endpoint without us
    // having to track which is which.
    rb = rb.header("Cookie", &admin_cookies);
    rb = rb.header("Authorization", format!("Bearer {admin_bearer}"));
    rb = rb.body(body_bytes.clone());

    let resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body_from(format!("upstream error: {e}")))
                .unwrap();
        }
    };

    // 401? Refresh the token and retry once.
    let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        if let Err(e) = inner.sign_in().await {
            tracing::warn!("memos-bridge: token refresh failed during proxy: {e}");
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body_from(format!("auth refresh failed: {e}")))
                .unwrap();
        }
        let admin_cookies = inner.current_cookie_header();
        let admin_bearer = inner.current_token();
        let mut rb = inner.http.request(method_rq, &url);
        for (name, value) in &req_headers {
            let n = name.as_str().to_ascii_lowercase();
            if matches!(
                n.as_str(),
                "cookie"
                    | "authorization"
                    | "host"
                    | "content-length"
                    | "connection"
                    | "transfer-encoding"
                    | "upgrade"
                    | "proxy-connection"
            ) {
                continue;
            }
            if let Ok(s) = value.to_str() {
                rb = rb.header(name.as_str(), s);
            }
        }
        rb = rb.header("Cookie", &admin_cookies);
        rb = rb.header("Authorization", format!("Bearer {admin_bearer}"));
        rb = rb.body(body_bytes);
        match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(body_from(format!("upstream error: {e}")))
                    .unwrap();
            }
        }
    } else {
        resp
    };

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let resp_body = resp.bytes().await.unwrap_or_default();

    let mut builder = Response::builder().status(status.as_u16());
    for (name, value) in &resp_headers {
        let n = name.as_str().to_ascii_lowercase();
        // Strip hop-by-hop + the upstream's auth cookie (we replace
        // it with our own admin cookie on every request, so let the
        // browser not cache theirs).
        if matches!(
            n.as_str(),
            "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailers"
                | "upgrade"
                | "set-cookie"
                | "content-length"
        ) {
            continue;
        }
        builder = builder.header(name.as_str(), value);
    }
    builder
        .body(body_from(resp_body))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(body_from("response build failed"))
                .unwrap()
        })
}

// --- wire types -------------------------------------------------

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
    #[serde(default)]
    name: String,
    #[serde(default)]
    creator: String,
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
    let creator = src.creator.strip_prefix("users/").unwrap_or(&src.creator);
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

/// Format a unix-seconds timestamp as a UTC RFC 3339 string like
/// `2026-05-30T19:43:18Z`. Cheap inverse of parse_rfc3339_millis,
/// used by the /auth/refresh intercept to fill the expiresAt
/// field without dragging in chrono.
fn format_unix_rfc3339(secs: i64) -> String {
    // Howard Hinnant's days-from-civil, inverted.
    let mut days = secs.div_euclid(86400);
    let time_of_day = secs.rem_euclid(86400);
    let hour = time_of_day / 3600;
    let min = (time_of_day / 60) % 60;
    let sec = time_of_day % 60;
    days += 719468;
    let era = if days >= 0 { days / 146097 } else { (days - 146096) / 146097 };
    let doe = days - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z"
    )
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
        memos_v1::Visibility::Unset => "PRIVATE",
    }
}

fn urlencode(s: &str) -> String {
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
        let admin_user = std::env::var("DARUDE_MEMOS_ADMIN_USER")
            .map_err(|_| anyhow!("DARUDE_MEMOS_ADMIN_USER not set (start.sh stages it)"))?;
        let admin_pass = std::env::var("DARUDE_MEMOS_ADMIN_PASS")
            .map_err(|_| anyhow!("DARUDE_MEMOS_ADMIN_PASS not set (start.sh stages it)"))?;
        let inner = Rc::new(Inner::new(admin_user, admin_pass)?);

        // Sign in once at startup. The token is short-lived; we
        // refresh on 401. If memos isn't fully up yet (race with
        // start.sh's port check) retry briefly.
        let mut last_err: Option<anyhow::Error> = None;
        for _ in 0..30 {
            match inner.sign_in().await {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }
        if let Some(e) = last_err {
            return Err(anyhow!("memos-bridge: initial sign-in failed: {e}"));
        }

        // capnp side: every session uses the admin token.
        let inner_for_factory = inner.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |_ctx: SessionContext| {
                let inner = inner_for_factory.clone();
                Box::pin(async move {
                    let bridge = MemosBridge { inner };
                    let cap: memos_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add("memos.v1", cap.into_client_hook()))
                })
            });
        let session_task = tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("memos-bridge: serve_sessions ended: {e}");
            }
        });

        // HTTP proxy side: bind DARUDE_HTTP_SOCKET, forward to
        // memos:5230 with the admin cookie stamped on every request.
        let http_sock = std::env::var("DARUDE_HTTP_SOCKET")
            .map_err(|_| anyhow!("DARUDE_HTTP_SOCKET not set"))?;
        let inner_for_proxy = inner.clone();
        let proxy_task = tokio::task::spawn_local(async move {
            if let Err(e) = run_http_proxy(Path::new(&http_sock), inner_for_proxy).await {
                tracing::error!("memos-bridge: http proxy ended: {e}");
            }
        });

        tracing::info!("memos-bridge: ready (session.sock + http.sock)");
        // Whichever side dies first takes the process down so the
        // supervisor sees the grain failure.
        tokio::select! {
            _ = session_task => {}
            _ = proxy_task => {}
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
