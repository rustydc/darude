// Mealie SSO shim — the grain's HTTP entrypoint that makes Mealie's web
// UI auto-authenticate from the darude shell, with no Mealie login page.
//
// The problem: Mealie's frontend is a Nuxt SPA that holds its JWT
// client-side and shows a login page until it finds one. There's no
// trusted-header hook (unlike the patched memos/miniflux), and the
// upstream Python/Vue image isn't rebuilt from source here. So instead
// of patching Mealie, this shim sits in front of Mealie's Caddy and
// turns every accessor into the one household account:
//
//   1. At boot it logs in once as the household account (the same
//      MEALIE_USERNAME / MEALIE_PASSWORD the bridge uses) and holds the
//      Bearer token.
//   2. It binds the grain's $DARUDE_HTTP_SOCKET and reverse-proxies
//      every request to Mealie's Caddy on 127.0.0.1:9000.
//   3. On `/api/*` requests it injects `Authorization: Bearer <token>`
//      (overriding whatever the browser sent) — so the API is always
//      authenticated regardless of what the SPA holds. This half is
//      completely independent of Mealie's frontend internals.
//   4. On every response it sets the cookie the Nuxt SPA reads its token
//      from — `mealie.access_token` (the AUTH_TOKEN constant in Mealie's
//      nuxt.config). The browser then boots straight into the app, no
//      login page. The SPA's own /api calls carry that token; step 3
//      re-stamps a fresh one anyway, so a stale cookie never matters.
//
// WHO may reach the grain is still the darude shell's job (the platform
// reverse proxy gates access and injects identity upstream of us); this
// shim only fixes the identity *inside* the grain — exactly the role the
// DARUDE_PROXY_USER pin plays for miniflux. Single-account by design:
// you, your partner, and any bound agent all land on the one household
// and co-edit the same shopping lists.
//
// Token lifetime: start.sh sets TOKEN_TIME high (default 30 days), so the
// boot token is effectively long-lived; hibernation / restart re-logs-in.

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tower::Service as _;

const DEFAULT_BASE: &str = "http://127.0.0.1:9000";
const DEFAULT_UPSTREAM: &str = "127.0.0.1:9000";
const DEFAULT_USER: &str = "admin";
const DEFAULT_PASSWORD: &str = "MyPassword";
// The cookie Mealie's Nuxt SPA reads its access token from
// (frontend/nuxt.config.ts: `const AUTH_TOKEN = "mealie.access_token"`).
const AUTH_COOKIE: &str = "mealie.access_token";

struct AppState {
    /// "127.0.0.1:9000" — Mealie's Caddy.
    upstream: String,
    /// Precomputed `Bearer <token>` for /api/* injection.
    bearer: HeaderValue,
    /// Precomputed `mealie.access_token=<token>; ...` for the SPA.
    set_cookie: HeaderValue,
    /// Mealie's OWN Set-Cookie headers from the login response —
    /// crucially `mealie.refresh_token` (HttpOnly). The v2 SPA decides
    /// "am I logged in?" by POSTing /api/auth/refresh with that cookie
    /// at boot; without it the access-token stamp alone still lands on
    /// the /login page. Replayed on every response like the token.
    login_cookies: Vec<HeaderValue>,
}

#[derive(Deserialize)]
struct WireToken {
    access_token: String,
}

/// Log in as the household account, retrying while Mealie warms up (first
/// boot runs migrations + creates the default user before /api/auth/token
/// will succeed).
async fn login(base: &str, user: &str, pass: &str) -> Result<(String, Vec<String>)> {
    // no_proxy(): loopback to Mealie; the per-grain HTTPS_PROXY is for
    // Mealie's own recipe-scraping egress, never us.
    let http = reqwest::Client::builder().no_proxy().build()?;
    let mut last = String::new();
    for attempt in 0..60 {
        match http
            .post(format!("{base}/api/auth/token"))
            .form(&[("username", user), ("password", pass)])
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(resp) => {
                let cookies: Vec<String> = resp
                    .headers()
                    .get_all(reqwest::header::SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    // strip Domain= so the cookie binds to the grain host
                    .map(|c| {
                        c.split("; ")
                            .filter(|a| !a.to_ascii_lowercase().starts_with("domain="))
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .collect();
                match resp.json::<WireToken>().await {
                    Ok(t) => return Ok((t.access_token, cookies)),
                    Err(e) => last = format!("parse: {e}"),
                }
            }
            Err(e) => last = e.to_string(),
        }
        if attempt == 0 {
            tracing::info!("mealie-sso: waiting for Mealie to accept login…");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(anyhow!(
        "mealie-sso: could not log in after retries: {last}"
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let http_sock = std::env::var("DARUDE_HTTP_SOCKET")
        .map_err(|_| anyhow!("mealie-sso: DARUDE_HTTP_SOCKET not set"))?;
    let base = std::env::var("MEALIE_BASE").unwrap_or_else(|_| DEFAULT_BASE.to_string());
    let upstream =
        std::env::var("MEALIE_UPSTREAM").unwrap_or_else(|_| DEFAULT_UPSTREAM.to_string());
    let user = std::env::var("MEALIE_USERNAME").unwrap_or_else(|_| DEFAULT_USER.to_string());
    let pass = std::env::var("MEALIE_PASSWORD").unwrap_or_else(|_| DEFAULT_PASSWORD.to_string());

    let (token, login_cookie_strs) = login(&base, &user, &pass).await?;
    let bearer = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| anyhow!("mealie-sso: bad token for header: {e}"))?;
    // Not HttpOnly: the SPA's JS reads this cookie. SameSite=Lax is enough
    // — the grain is same-origin behind the platform proxy.
    let set_cookie = HeaderValue::from_str(&format!("{AUTH_COOKIE}={token}; Path=/; SameSite=Lax"))
        .map_err(|e| anyhow!("mealie-sso: bad cookie value: {e}"))?;
    let login_cookies: Vec<HeaderValue> = login_cookie_strs
        .iter()
        .filter_map(|c| HeaderValue::from_str(c).ok())
        .collect();
    tracing::info!(n = login_cookies.len(), "mealie-sso: captured login cookies");
    let state = Arc::new(AppState {
        upstream,
        bearer,
        set_cookie,
        login_cookies,
    });

    let app = Router::new().fallback(proxy).with_state(state);

    // Bind the grain's http.sock (clear any stale socket first). Binding it
    // is the platform's ingress contract; its appearance is also a readiness
    // signal. Mealie is already up (start.sh waited on :9000 before us), so
    // the login above succeeded before we start serving.
    //
    // axum::serve only accepts a TcpListener, so we serve the UnixListener
    // by hand — the upstream axum "unix domain socket" recipe: accept, wrap
    // the router as a hyper service, and serve each connection with upgrades
    // (so websockets pass through).
    let _ = std::fs::remove_file(&http_sock);
    let listener = tokio::net::UnixListener::bind(&http_sock)
        .map_err(|e| anyhow!("mealie-sso: bind {http_sock}: {e}"))?;
    tracing::info!(sock = %http_sock, "mealie-sso: serving");
    let mut make_service = app.into_make_service();
    loop {
        let (socket, _addr) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("mealie-sso: accept failed: {e}");
                continue;
            }
        };
        // IntoMakeService is always ready and infallible; yields a Router clone.
        let tower_service = match make_service.call(&socket).await {
            Ok(s) => s,
            Err(e) => match e {},
        };
        tokio::spawn(async move {
            let io = TokioIo::new(socket);
            let hyper_service = hyper::service::service_fn(move |req: Request<Incoming>| {
                tower_service.clone().call(req)
            });
            if let Err(e) = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(io, hyper_service)
                .await
            {
                tracing::debug!("mealie-sso: connection ended: {e}");
            }
        });
    }
}

/// Reverse-proxy every request to Mealie's Caddy, injecting the household
/// Bearer on /api/* and stamping the SPA's auth cookie on the response.
async fn proxy(State(st): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let path = req.uri().path().to_string();
    let pq = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let is_api = path.starts_with("/api/");

    // Build the upstream request headers: copy the client's, then override
    // Authorization on /api with our household token (drop the client's
    // first so it can't shadow ours).
    let mut out_headers = req.headers().clone();
    // Identity encoding: the HTML injection below edits the body, so a
    // gzipped upstream response would be garbage. Loopback — free.
    out_headers.remove(header::ACCEPT_ENCODING);
    if is_api {
        out_headers.remove(header::AUTHORIZATION);
        out_headers.insert(header::AUTHORIZATION, st.bearer.clone());
    }

    let result = if is_websocket_upgrade(req.headers()) {
        proxy_ws(&st, &pq, req, out_headers).await
    } else {
        proxy_http(&st, &pq, req, out_headers).await
    };

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!("mealie-sso: proxy error: {e}");
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(Body::from(format!("mealie-sso: {e}")))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
    }
}

/// Plain HTTP request: open a fresh upstream connection, forward, stream
/// the response back, and append the SPA auth cookie.
async fn proxy_http(
    st: &AppState,
    pq: &str,
    req: Request<Body>,
    out_headers: HeaderMap,
) -> Result<Response> {
    let stream = tokio::net::TcpStream::connect(&st.upstream).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    // Keep the connection task alive for the streamed response body.
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let (parts, body) = req.into_parts();
    let mut out_req = Request::builder().method(parts.method).uri(pq);
    for (k, v) in out_headers.iter() {
        out_req = out_req.header(k, v);
    }
    if !out_headers.contains_key(header::HOST) {
        out_req = out_req.header(header::HOST, "localhost");
    }
    let out_req = out_req.body(body)?;

    let upstream = send.send_request(out_req).await?;
    let (mut parts, upstream_body) = upstream.into_parts();
    // Stamp the cookie the SPA reads its token from, so it boots logged-in.
    // append (not insert) to coexist with any Set-Cookie Mealie sent.
    parts
        .headers
        .append(header::SET_COOKIE, st.set_cookie.clone());
    // NOTE: Mealie's own login Set-Cookie headers are deliberately NOT
    // replayed: its access-token cookie is HttpOnly under the SAME name,
    // and replaying it clobbers the readable copy the localStorage seed
    // below depends on (found live: document.cookie went empty).

    // Mealie v2's SPA decides "am I logged in?" from nuxt-auth
    // localStorage (`auth._token.local` = "Bearer <jwt>"), NOT from the
    // AUTH_TOKEN cookie — found live: with a valid token cookie present
    // and /api answering 200, the SPA still routes to /login. HTTP
    // can't write another origin's localStorage, so inject a boot
    // script into every HTML page that seeds those keys from our
    // cookie before the app starts.
    let is_html = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false);
    if is_html {
        let collected = http_body_util::BodyExt::collect(upstream_body)
            .await?
            .to_bytes();
        let html = String::from_utf8_lossy(&collected);
        const SEED: &str = "<script>(function(){\
var m=document.cookie.match(/(?:^|; )mealie\\.access_token=([^;]+)/);\
if(m){localStorage.setItem('auth.strategy','local');\
localStorage.setItem('auth._token.local','Bearer '+m[1]);\
localStorage.setItem('auth._token_expiration.local',String(Date.now()+6*3600*1000));}\
})();</script>";
        let injected = if let Some(idx) = html.find("<head>") {
            let mut s = String::with_capacity(html.len() + SEED.len());
            s.push_str(&html[..idx + 6]);
            s.push_str(SEED);
            s.push_str(&html[idx + 6..]);
            s
        } else {
            format!("{SEED}{html}")
        };
        parts.headers.remove(header::CONTENT_LENGTH);
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(injected.len()));
        return Ok(Response::from_parts(parts, Body::from(injected)));
    }
    Ok(Response::from_parts(parts, Body::new(upstream_body)))
}

/// WebSocket-aware path: forward the upgrade and, once both sides agree,
/// splice the raw bytes. Mirrors the platform's own grain proxy. Mealie
/// may use websockets for realtime; this keeps the shim transparent.
async fn proxy_ws(
    st: &AppState,
    pq: &str,
    mut req: Request<Body>,
    out_headers: HeaderMap,
) -> Result<Response> {
    let client_upgrade = req
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
        .ok_or_else(|| anyhow!("no OnUpgrade on incoming request"))?;
    let method = req.method().clone();

    let stream = tokio::net::TcpStream::connect(&st.upstream).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    let mut out_req = Request::builder().method(method).uri(pq);
    for (k, v) in out_headers.iter() {
        out_req = out_req.header(k, v);
    }
    if !out_headers.contains_key(header::HOST) {
        out_req = out_req.header(header::HOST, "localhost");
    }
    let out_req = out_req.body(Body::empty())?;

    let upstream_resp = send.send_request(out_req).await?;
    let status = upstream_resp.status();
    let resp_headers = upstream_resp.headers().clone();

    if status != StatusCode::SWITCHING_PROTOCOLS {
        // Upstream declined the upgrade — forward its response straight through.
        let (_p, body) = upstream_resp.into_parts();
        let mut builder = Response::builder().status(status);
        for (k, v) in resp_headers.iter() {
            builder = builder.header(k, v);
        }
        return Ok(builder.body(Body::new(body))?);
    }

    let upstream_upgrade = hyper::upgrade::on(upstream_resp);
    tokio::spawn(async move {
        let (client_up, upstream_up) = match tokio::try_join!(client_upgrade, upstream_upgrade) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("mealie-sso: ws upgrade join failed: {e}");
                return;
            }
        };
        let mut client_io = TokioIo::new(client_up);
        let mut upstream_io = TokioIo::new(upstream_up);
        if let Err(e) = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io).await {
            tracing::debug!("mealie-sso: ws copy ended: {e}");
        }
    });

    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for (k, v) in resp_headers.iter() {
        builder = builder.header(k, v);
    }
    Ok(builder.body(Body::empty())?)
}

/// True iff the request is a WebSocket protocol-upgrade (both
/// `Upgrade: websocket` and a `Connection: upgrade` token).
fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let is_ws = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !is_ws {
        return false;
    }
    headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
        })
        .unwrap_or(false)
}
