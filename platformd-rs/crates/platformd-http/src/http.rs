// HTTP layer — axum app construction + the auth/session routes.
//
// Direct port of the shell-side routes in packages/platformd/src/
// server.ts: /, /shell/*, /login (GET+POST), /signup (GET+POST),
// /setup (GET+POST), /logout (POST), /api/me. Subdomain routing and
// the per-grain proxy land in slice 7; install + /api/instances and
// friends land in slice 6.

use anyhow::Result;
use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;

use darude_platformd_lib::auth::{
    consume_setup_token, create_session, delete_session, ensure_setup_token, parse_cookies,
    verify_password, SESSION_COOKIE_NAME,
};
use darude_platformd_lib::reqctx::{
    err, instances_payload, json, require_instance_manager, require_subtree_manager, session_user,
};
use darude_platformd_lib::state::AppState;
use darude_platformd_lib::users::{
    count_admins, create_user, get_password_hash, get_user_by_handle, list_users, UserRow,
};

mod devices;
mod install;
mod invites;
mod launcher;
mod oauth;
mod sharing;

// --- Shell asset bundling ---------------------------------------------------

const INDEX_HTML: &str = include_str!("shell/index.html");
const LOGIN_HTML: &str = include_str!("shell/login.html");
const SIGNUP_HTML: &str = include_str!("shell/signup.html");
const SETUP_HTML: &str = include_str!("shell/setup.html");

// The shell is a no-build Preact + HTM app. index.html declares an import
// map and loads /shell/app/main.js as an ES module; the app modules and
// the vendored Preact/HTM ESM builds are embedded here and served as
// static assets under /shell/. None carry secrets — all data flows
// through the session-gated /api/* endpoints — so they're served
// unauthenticated alongside the auth pages.
const APP_MAIN_JS: &str = include_str!("shell/app/main.js");
const APP_PREACT_JS: &str = include_str!("shell/app/preact.js");
const APP_API_JS: &str = include_str!("shell/app/api.js");
const APP_UI_JS: &str = include_str!("shell/app/ui.js");
const APP_CTX_JS: &str = include_str!("shell/app/ctx.js");
const APP_WORKSPACE_JS: &str = include_str!("shell/app/workspace.js");
const APP_AGENTS_JS: &str = include_str!("shell/app/agents.js");
const APP_NAV_JS: &str = include_str!("shell/app/nav.js");
const APP_DASHBOARD_JS: &str = include_str!("shell/app/dashboard.js");
const APP_CONSOLE_JS: &str = include_str!("shell/app/console.js");
const VENDOR_PREACT_JS: &str = include_str!("shell/vendor/preact.module.js");
const VENDOR_HOOKS_JS: &str = include_str!("shell/vendor/hooks.module.js");
const VENDOR_HTM_JS: &str = include_str!("shell/vendor/htm.module.js");

// PWA plumbing. The manifest + icons make the shell installable on a
// phone; the service worker (served at root scope, /sw.js) receives Web
// Push and shows notifications. All static, no secrets.
const MANIFEST_JSON: &str = include_str!("shell/manifest.webmanifest");
const SW_JS: &str = include_str!("shell/sw.js");
const ICON_192: &[u8] = include_bytes!("shell/icon-192.png");
const ICON_512: &[u8] = include_bytes!("shell/icon-512.png");

const CT_HTML: &str = "text/html; charset=utf-8";
const CT_JS: &str = "text/javascript; charset=utf-8";
const CT_MANIFEST: &str = "application/manifest+json";
const CT_PNG: &str = "image/png";

/// A static shell asset addressed by its `/shell/<name>` path, returning
/// the content-type and embedded body. Matching is exact (an allowlist),
/// so there's no path-traversal surface.
fn shell_asset(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "" | "index.html" => (CT_HTML, INDEX_HTML),
        "login.html" => (CT_HTML, LOGIN_HTML),
        "signup.html" => (CT_HTML, SIGNUP_HTML),
        "setup.html" => (CT_HTML, SETUP_HTML),
        "invite.css" => ("text/css; charset=utf-8", include_str!("shell/invite.css")),
        "account-invite.js" => (CT_JS, include_str!("shell/account-invite.js")),
        "invite.js" => (CT_JS, include_str!("shell/invite.js")),
        "shell.css" => ("text/css; charset=utf-8", include_str!("shell/shell.css")),
        "app/main.js" => (CT_JS, APP_MAIN_JS),
        "app/notifications.js" => (CT_JS, include_str!("shell/app/notifications.js")),
        "app/preact.js" => (CT_JS, APP_PREACT_JS),
        "app/api.js" => (CT_JS, APP_API_JS),
        "app/ui.js" => (CT_JS, APP_UI_JS),
        "app/ctx.js" => (CT_JS, APP_CTX_JS),
        "app/workspace.js" => (CT_JS, APP_WORKSPACE_JS),
        "app/agents.js" => (CT_JS, APP_AGENTS_JS),
        "app/nav.js" => (CT_JS, APP_NAV_JS),
        "app/dashboard.js" => (CT_JS, APP_DASHBOARD_JS),
        "app/console.js" => (CT_JS, APP_CONSOLE_JS),
        "vendor/preact.module.js" => (CT_JS, VENDOR_PREACT_JS),
        "vendor/hooks.module.js" => (CT_JS, VENDOR_HOOKS_JS),
        "vendor/htm.module.js" => (CT_JS, VENDOR_HTM_JS),
        _ => return None,
    })
}

// Shell assets are embedded in the binary and change with every deploy;
// `no-cache` makes a browser revalidate (here: refetch) rather than run a
// heuristically-cached module from before the deploy.
fn static_response(content_type: &'static str, body: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("cache-control", "no-cache")
        .body(Body::from(body))
        .unwrap()
}

// --- PWA static endpoints ---------------------------------------------------
//
// Served at ROOT paths, not under /shell/: a service worker's maximum
// scope is its script's directory, and we want scope "/" so one worker
// covers the whole shell origin. Unauthenticated like the other shell
// assets. sw.js is no-store so a deploy's new worker is picked up on
// the next visit instead of after the HTTP cache expires.

async fn route_sw_js() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", CT_JS)
        .header("cache-control", "no-store")
        .body(Body::from(SW_JS))
        .unwrap()
}

async fn route_manifest() -> Response {
    static_response(CT_MANIFEST, MANIFEST_JSON)
}

async fn route_icon_192() -> Response {
    static_bytes_response(CT_PNG, ICON_192)
}

async fn route_icon_512() -> Response {
    static_bytes_response(CT_PNG, ICON_512)
}

fn static_bytes_response(content_type: &'static str, body: &'static [u8]) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("cache-control", "public, max-age=86400")
        .body(Body::from(body))
        .unwrap()
}

// --- Web Push API -----------------------------------------------------------
//
// The subscription flow (crypto + delivery live in push.rs): the page
// asks for the VAPID public key, subscribes with the browser's push
// service, and hands the resulting endpoint + keys back here, stored
// against the logged-in user. `test` round-trips a real notification so
// a phone can be verified end-to-end from the account menu. The PushCtx
// arrives via Extension (installed in serve()); when absent (VAPID key
// unavailable, or a bare test router), push routes answer 503.

#[derive(Deserialize)]
struct PushSubscribePayload {
    endpoint: String,
    keys: PushSubscribeKeys,
}

#[derive(Deserialize)]
struct PushSubscribeKeys {
    p256dh: String,
    auth: String,
}

#[derive(Deserialize)]
struct PushUnsubscribePayload {
    endpoint: String,
}

#[derive(Deserialize)]
struct PushPreferences {
    endpoint: Option<String>,
}

// The endpoint is a secret, so pass it in the body, never the URL. A
// PushSubscription may belong to a previous login on this same browser.
async fn route_push_preferences(
    State(state): State<AppState>,
    ext: Option<axum::Extension<std::sync::Arc<darude_platformd_lib::push::PushCtx>>>,
    headers: HeaderMap,
    Json(p): Json<PushPreferences>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Ok(grains) = darude_platformd_lib::notifications::preferences(&state.broker, &user.id)
    else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t load notification preferences.");
    };
    let registered = match state.db.with(|c| {
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM push_subscriptions WHERE user_id = ?1 AND endpoint = ?2)",
            rusqlite::params![user.id, p.endpoint],
            |row| row.get::<_, bool>(0),
        )
    }) {
        Ok(registered) => registered,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t check this device."),
    };
    json(
        StatusCode::OK,
        serde_json::json!({
            "available": ext.is_some_and(|ctx| ctx.vapid.is_some()),
            "registered": registered, "grains": grains,
        }),
    )
}

#[derive(Deserialize)]
struct GrainNotificationSetting {
    enabled: bool,
}

async fn route_grain_notifications(
    State(state): State<AppState>,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(p): Json<GrainNotificationSetting>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
    let Some(session) = cookies.get(SESSION_COOKIE_NAME) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    match darude_platformd_lib::notifications::set_enabled(
        &state.broker,
        &user,
        session,
        &instance_id,
        p.enabled,
    ) {
        Ok(true) => json(StatusCode::OK, serde_json::json!({"enabled": p.enabled})),
        Ok(false) => {
            err(StatusCode::FORBIDDEN, "This grain is no longer available for notifications.")
        }
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t save notification preferences."),
    }
}

fn push_ctx_or_503(
    ext: &Option<axum::Extension<std::sync::Arc<darude_platformd_lib::push::PushCtx>>>,
) -> Result<&darude_platformd_lib::push::PushCtx, Response> {
    match ext {
        Some(axum::Extension(ctx)) if ctx.vapid.is_some() => Ok(ctx),
        _ => Err(err(StatusCode::SERVICE_UNAVAILABLE, "push is not available on this server")),
    }
}

async fn route_api_push_vapid_key(
    State(state): State<AppState>,
    ext: Option<axum::Extension<std::sync::Arc<darude_platformd_lib::push::PushCtx>>>,
    headers: HeaderMap,
) -> Response {
    if session_user(&state, &headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    }
    let ctx = match push_ctx_or_503(&ext) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let key = ctx.vapid.as_ref().expect("checked").public_key_b64();
    json(StatusCode::OK, serde_json::json!({ "key": key }))
}

async fn route_api_push_subscribe(
    State(state): State<AppState>,
    ext: Option<axum::Extension<std::sync::Arc<darude_platformd_lib::push::PushCtx>>>,
    headers: HeaderMap,
    Json(p): Json<PushSubscribePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(r) = push_ctx_or_503(&ext) {
        return r;
    }
    let ua = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or_default();
    match darude_platformd_lib::push::add_subscription(
        &state.db,
        &user.id,
        &p.endpoint,
        &p.keys.p256dh,
        &p.keys.auth,
        ua,
    ) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Err(e) => err(StatusCode::BAD_REQUEST, format!("subscribe: {e:#}")),
    }
}

async fn route_api_push_unsubscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(p): Json<PushUnsubscribePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    match darude_platformd_lib::push::remove_subscription(&state.db, &user.id, &p.endpoint) {
        Ok(removed) => json(StatusCode::OK, serde_json::json!({ "removed": removed })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("unsubscribe: {e:#}")),
    }
}

async fn route_api_push_test(
    State(state): State<AppState>,
    ext: Option<axum::Extension<std::sync::Arc<darude_platformd_lib::push::PushCtx>>>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let ctx = match push_ctx_or_503(&ext) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let note = darude_platformd_lib::push::Notification {
        title: "Darude",
        body: "Test notification — push is working on this device.",
        url: "/shell/",
        tag: "test",
    };
    match darude_platformd_lib::push::send_to_user(ctx, &state.db, &user.id, &note).await {
        Ok(n) => json(StatusCode::OK, serde_json::json!({ "delivered": n })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("push test: {e:#}")),
    }
}

fn html(body: &'static str) -> Response {
    static_response(CT_HTML, body)
}

fn redirect(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header("location", header_or(location, "/"))
        .body(Body::empty())
        .unwrap()
}

/// Wall-clock millis since the epoch (matches the platformd convention).
fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `; Secure` when the shell is served over https, so the session bearer is
/// never attached to a plaintext request. `state.public_scheme` is the
/// authority on the deployment's external scheme (it is `https` behind a TLS
/// terminator even though platformd itself listens on http).
fn cookie_secure(state: &AppState) -> bool {
    state.public_scheme.eq_ignore_ascii_case("https")
}

fn session_cookie(token: &str, secure: bool) -> HeaderValue {
    // The server's sliding idle timeout decides when a session ends (see
    // auth::SESSION_IDLE_TTL_MS); the cookie just has to outlive it, and
    // it is only set at login, so give it the longest life browsers honor
    // (400 days) rather than a fixed span that would log out a session in
    // daily use.
    let max_age = 400 * 24 * 3600;
    let sec = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{sec}"
    ))
    .expect("static cookie")
}

fn clear_cookie(secure: bool) -> HeaderValue {
    let sec = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{sec}"
    ))
    .unwrap()
}

/// Reserved platform cookies that must NEVER reach a grain. `darude_session`
/// is the shell session bearer — it is scoped `Path=/` on the shell origin,
/// so the browser attaches it to `/app/<id>/…` path-proxied requests; a grain
/// that received it could impersonate the user against the shell (account
/// takeover from inside the sandbox). `darude_grain` is the HMAC handoff
/// cookie platformd consumes itself; a grain has no use for it and forwarding
/// it only widens the blast radius of a compromised grain. Both are stripped
/// from the forwarded `Cookie` header on every proxy path.
const RESERVED_FORWARD_COOKIES: [&str; 2] =
    [SESSION_COOKIE_NAME, darude_platformd_lib::handoff::GRAIN_COOKIE_NAME];

/// Drop reserved platform cookies from a `Cookie` header value. Returns the
/// sanitized value, or `None` if nothing survives (in which case the caller
/// omits the header entirely).
fn sanitize_cookie_header(raw: &str) -> Option<String> {
    let kept: Vec<&str> = raw
        .split(';')
        .map(|pair| pair.trim())
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("").trim();
            !pair.is_empty() && !RESERVED_FORWARD_COOKIES.contains(&name)
        })
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

/// Build the outbound header set for a grain proxy from the inbound request.
///
/// Two scrubs happen here, and both are load-bearing for the security model:
///   * `X-Darude-*` is dropped wholesale — per-request identity is injected
///     by the caller from the authenticated session, never trusted from the
///     client, so a grain can't spoof another user by setting the header.
///   * the `Cookie` header has reserved platform cookies stripped
///     (`RESERVED_FORWARD_COOKIES`) so the shell session/handoff bearers
///     never cross into a grain.
///
/// Uses `append` (not `insert`) so repeated inbound headers keep all their
/// values instead of collapsing to the last.
fn forward_headers(inbound: &axum::http::HeaderMap) -> axum::http::HeaderMap {
    let mut out = axum::http::HeaderMap::new();
    for (k, v) in inbound {
        let n = k.as_str().to_ascii_lowercase();
        if n.starts_with("x-darude-") {
            continue;
        }
        if n == "cookie" {
            // Sanitize, then drop the header if nothing survives. An
            // unparseable Cookie value (non-UTF-8) is also dropped rather
            // than forwarded raw.
            if let Ok(Some(clean)) = v.to_str().map(sanitize_cookie_header) {
                if let Ok(hv) = HeaderValue::from_str(&clean) {
                    out.append(axum::http::header::COOKIE, hv);
                }
            }
            continue;
        }
        out.append(k, v.clone());
    }
    out
}

/// A header value from arbitrary text, with a safe fallback instead of a
/// panic when the text contains bytes illegal in a header (control chars,
/// non-ASCII). Platform-generated ids/handles are normally clean; this keeps
/// a stray byte from panicking the request task on the proxy hot path.
fn header_or(s: &str, fallback: &'static str) -> HeaderValue {
    HeaderValue::from_str(s).unwrap_or_else(|_| HeaderValue::from_static(fallback))
}

// SameSite/Secure attributes for the per-grain cookie. The shell frames
// grains in an iframe under the shell host, which makes the grain a
// *cross-site* context (a grain lives on a different registrable domain,
// e.g. chat-abc.localhost vs localhost). A SameSite=Lax cookie is never
// sent on cross-site iframe requests, so embedded grains would loop
// forever through /_handoff. `SameSite=None; Secure; Partitioned` sends
// the cookie in that context and (via CHIPS) survives third-party-cookie
// blocking, partitioned to the shell's top-level site.
//
// `Secure` is honored over http on localhost/loopback (a browser
// secure-context exception) and required on https. On a plain-http
// non-loopback host iframing can't work regardless, so we keep Lax there
// to preserve direct (non-framed) grain access.
fn grain_cookie_attrs(state: &AppState) -> &'static str {
    let host = state.public_host.split(':').next().unwrap_or("");
    // The CHIPS treatment (None+Secure+Partitioned) is for LOCALHOST dev
    // only: `x.localhost` and `localhost` are host-only sites (no
    // registrable domain), so Chrome treats the shell iframing a grain as
    // CROSS-site there and a Lax cookie never arrives — the /_handoff loop
    // the comment above describes.
    //
    // On a real domain the topology makes that impossible: grain hosts are
    // always `<slug>.<shell-host>`, same-site with the shell, so Lax
    // reaches the iframe fine. And Partitioned is actively harmful there:
    // service-worker script fetches run outside any cookie partition, so
    // Chrome WITHHOLDS CHIPS cookies from them — the grain-host dispatch
    // then 302s the cookieless fetch to /_handoff and SW registration dies
    // with "script resource is behind a redirect" (silverbullet's PWA,
    // live on an https deploy). Lax cookies ride SW fetches normally.
    let localhost_ctx = host == "localhost"
        || host == "127.0.0.1"
        || host == "[::1]"
        || host.ends_with(".localhost");
    if localhost_ctx {
        "SameSite=None; Secure; Partitioned"
    } else if state.public_scheme == "https" {
        // A seven-day bearer for the grain: on a real https deploy it must
        // never ride plaintext. (The shell session cookie already does this.)
        "SameSite=Lax; Secure"
    } else {
        "SameSite=Lax"
    }
}

// Re-stamp the SameSite/Secure/Partitioned attributes on every cookie an
// upstream grain sets, so its *own* session cookie survives being framed
// cross-site in the shell iframe — the same treatment `grain_cookie_attrs`
// already gives darude's grain cookie.
//
// Grains always run embedded in the shell's iframe, which makes them a
// cross-site (third-party) context. An app that sets a `SameSite=Lax`
// cookie (the express-session / helmet default) — or that can't emit
// `Partitioned` at all — has that cookie withheld by the browser inside
// the frame, even though it works fine in a first-party new tab. HedgeDoc
// is the motivating case: its socket.io handshake gatekeeper
// (`lib/realtime.js` `secure()`) rejects any connection whose handshake
// carries no `connect.sid` cookie ("AUTH failed: No cookie transmitted."),
// so the realtime editor never connects in the frame. The proxy passes
// upstream `Set-Cookie` through verbatim, so the fix is here: strip the
// app's own SameSite/Secure/Partitioned and append the cross-site-iframe
// attributes. On a plain-http non-loopback deploy `grain_cookie_attrs` is
// just "SameSite=Lax", leaving these cookies as the app intended.
fn rewrite_grain_set_cookies(mut resp: Response, state: &AppState) -> Response {
    let headers = resp.headers_mut();
    let existing: Vec<HeaderValue> = headers.get_all("set-cookie").iter().cloned().collect();
    if existing.is_empty() {
        return resp;
    }
    let attrs = grain_cookie_attrs(state);
    headers.remove("set-cookie");
    for v in existing {
        let Ok(s) = v.to_str() else {
            // Non-UTF8 cookie value: pass it through untouched.
            headers.append("set-cookie", v);
            continue;
        };
        // Keep name=value and every attribute except the ones we own.
        let mut kept: Vec<&str> = Vec::new();
        for (i, part) in s.split(';').enumerate() {
            let t = part.trim();
            if i == 0 {
                kept.push(t);
                continue;
            }
            let lower = t.to_ascii_lowercase();
            if lower == "secure" || lower == "partitioned" || lower.starts_with("samesite") {
                continue;
            }
            kept.push(t);
        }
        let rebuilt = format!("{}; {}", kept.join("; "), attrs);
        match HeaderValue::from_str(&rebuilt) {
            Ok(hv) => headers.append("set-cookie", hv),
            Err(_) => headers.append("set-cookie", v),
        };
    }
    resp
}

// --- Session extraction -----------------------------------------------------

fn sanitize_user(u: &UserRow, avatar_updated_at: Option<i64>) -> serde_json::Value {
    // Field names are snake_case to match the shell HTML's reads
    // (me.is_admin, me.display_name, u.created_at, etc. in
    // shell/index.html). `avatar_updated_at` is null when the user has no
    // avatar (the shell renders initials in that case); when set it doubles
    // as a cache-buster for the /api/.../avatar image URL.
    serde_json::json!({
        "id": u.id,
        "handle": u.handle,
        "display_name": u.display_name,
        "is_admin": u.is_admin,
        "is_anonymous": u.is_anonymous,
        "kind": u.kind,
        "created_at": u.created_at,
        "avatar_updated_at": avatar_updated_at,
    })
}

/// The CSRF gate for state-changing shell requests (see `route_by_host`).
/// `public_host` is the shell's `host[:port]`; `origin` and `sfs` are the
/// request's `Origin` and `Sec-Fetch-Site` headers.
///
/// Allowed: an `Origin` whose host is the shell (loopback spellings of a
/// loopback shell host count as the same); no `Origin` and either no
/// `Sec-Fetch-Site` (not a browser) or one of `same-origin` / `none`
/// (user-initiated navigation). Refused: any other origin — a grain
/// subdomain (same-site, so `Sec-Fetch-Site: same-site`), or anything
/// cross-site.
fn same_origin_request(public_host: &str, origin: Option<&str>, sfs: Option<&str>) -> bool {
    fn host_of(url_or_host: &str) -> (String, Option<u16>) {
        let hp = url_or_host.split("://").nth(1).unwrap_or(url_or_host);
        let hp = hp.split('/').next().unwrap_or(hp).to_ascii_lowercase();
        let (h, p) = match hp.rfind(':') {
            // `[::1]:7777` / `host:7777`; a bare v6 literal has no port here.
            Some(i) if !hp.ends_with(']') => (hp[..i].to_string(), hp[i + 1..].parse().ok()),
            _ => (hp.clone(), None),
        };
        let h = match h.as_str() {
            "127.0.0.1" | "[::1]" | "::1" => "localhost".to_string(),
            _ => h,
        };
        (h, p)
    }
    match origin {
        Some(o) if o != "null" => {
            let (oh, op) = host_of(o);
            let (sh, sp) = host_of(public_host);
            let default = |scheme: &str| if scheme == "https" { 443 } else { 80 };
            let oscheme = o.split("://").next().unwrap_or("http");
            oh == sh && op.unwrap_or(default(oscheme)) == sp.unwrap_or(default(oscheme))
        }
        // `Origin: null` is an opaque origin (a sandboxed frame, a data: URL):
        // never the shell.
        Some(_) => false,
        None => matches!(sfs, None | Some("same-origin") | Some("none")),
    }
}

fn sanitize_next_path(s: Option<&str>) -> Option<String> {
    let s = s?;
    // Only same-origin paths. Reject anything that could exfiltrate the
    // session via a 302 to an attacker-controlled site: a scheme, a
    // protocol-relative `//host`, or the `/\host` spelling browsers fold
    // into it.
    if !s.starts_with('/') || s.starts_with("//") || s.starts_with("/\\") {
        return None;
    }
    // The value becomes a `location` header. Anything outside visible
    // ASCII (control bytes, a CR/LF header injection, non-ASCII a proxy
    // may mangle) is illegal there; a real path arrives percent-encoded.
    if s.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return None;
    }
    Some(s.to_string())
}

// --- Routes -----------------------------------------------------------------

async fn route_root(State(state): State<AppState>, req: Request<Body>) -> Response {
    // / and /shell/ both serve the user's home page; gate behind login.
    let path = req.uri().path();
    if path == "/" || path == "/shell" || path == "/shell/" {
        if session_user(&state, req.headers()).is_none() {
            return redirect("/login");
        }
        return html(INDEX_HTML);
    }
    // /shell/<asset> — the auth pages and the static shell JS/vendor
    // bundles are served unauthenticated.
    let name = path.trim_start_matches("/shell/");
    if let Some((content_type, body)) = shell_asset(name) {
        return static_response(content_type, body);
    }
    // Otherwise treat it as a client-side route of the shell SPA
    // (e.g. /shell/grain/<id> or /shell/<tab>) so a reload or a
    // shared deep link lands on the same page. Gated like the root.
    if session_user(&state, req.headers()).is_none() {
        return redirect("/login");
    }
    html(INDEX_HTML)
}

#[derive(Deserialize)]
struct LoginQuery {
    next: Option<String>,
}

async fn route_login_get(
    State(state): State<AppState>,
    Query(q): Query<LoginQuery>,
    req: Request<Body>,
) -> Response {
    let admin_count = match count_admins(&state.db) {
        Ok(n) => n,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if admin_count == 0 {
        return redirect("/setup");
    }
    if session_user(&state, req.headers()).is_some_and(|u| !u.is_anonymous) {
        let next = sanitize_next_path(q.next.as_deref()).unwrap_or_else(|| "/shell/".to_string());
        return redirect(&next);
    }
    sharing::private(html(LOGIN_HTML))
}

#[derive(Deserialize)]
struct LoginPayload {
    handle: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

// Online-guessing defenses for the password login. Each verify is a
// deliberately expensive scrypt hash (32 MiB), so unbounded attempts are both
// a credential-guessing oracle and a self-inflicted CPU DoS. We cap
// consecutive failures per handle within a rolling window; a success clears
// the counter. State is process-global (fine for a single-node platform) and
// held only across a synchronous map op, never an await.
const LOGIN_MAX_FAILS: u32 = 10;
const LOGIN_WINDOW_MS: i64 = 15 * 60 * 1000;

fn login_throttle() -> &'static std::sync::Mutex<HashMap<String, (u32, i64)>> {
    static M: std::sync::OnceLock<std::sync::Mutex<HashMap<String, (u32, i64)>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// True if `handle` has hit the failure cap inside the current window.
fn login_locked_out(handle: &str) -> bool {
    let now = now_millis();
    let mut m = login_throttle().lock().unwrap();
    match m.get(handle).copied() {
        Some((_, first)) if now - first > LOGIN_WINDOW_MS => {
            m.remove(handle);
            false
        }
        Some((count, _)) => count >= LOGIN_MAX_FAILS,
        None => false,
    }
}

fn login_record_failure(handle: &str) {
    let now = now_millis();
    let mut m = login_throttle().lock().unwrap();
    let e = m.entry(handle.to_string()).or_insert((0, now));
    if now - e.1 > LOGIN_WINDOW_MS {
        *e = (0, now);
    }
    e.0 += 1;
}

fn login_clear_failures(handle: &str) {
    login_throttle().lock().unwrap().remove(handle);
}

/// A fixed valid scrypt hash used to equalize timing when the handle doesn't
/// exist, so a missing user can't be told from a wrong password by response
/// latency (no user-enumeration oracle). Computed once.
fn dummy_password_hash() -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        darude_platformd_lib::auth::hash_password("darude-timing-equalizer").unwrap_or_default()
    })
}

async fn route_login_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<LoginPayload>,
) -> Response {
    let handle_key = body.handle.trim().to_ascii_lowercase();
    if login_locked_out(&handle_key) {
        return err(StatusCode::TOO_MANY_REQUESTS, "too many failed attempts; try again later");
    }
    // Resolve the user + hash, but ALWAYS run exactly one scrypt verify —
    // against the real hash when present, a dummy otherwise — so timing
    // doesn't leak whether the handle exists.
    let found = match get_user_by_handle(&state.db, &body.handle) {
        Ok(Some(u)) => match get_password_hash(&state.db, &u.id) {
            Ok(Some(h)) => Some((u, h)),
            _ => None,
        },
        Ok(None) => None,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // scrypt at these parameters is tens of milliseconds of pure CPU
    // (seconds on a debug build) — run it on the blocking pool, never
    // inline on the single-threaded runtime, or every login stalls all
    // grain RPC, SSE, and proxying for the duration.
    let authed = {
        let password = body.password.clone();
        let hash = match &found {
            Some((_, hash)) => hash.clone(),
            None => dummy_password_hash().to_string(),
        };
        let user_exists = found.is_some();
        match tokio::task::spawn_blocking(move || verify_password(&password, &hash)).await {
            Ok(ok) => ok && user_exists,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    let Some((u, _)) = found.filter(|_| authed) else {
        login_record_failure(&handle_key);
        return err(StatusCode::UNAUTHORIZED, "invalid credentials");
    };
    login_clear_failures(&handle_key);
    let session = match create_session(&state.db, &u.id, None) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if end_guest_session(&state, &headers).is_err() {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn’t close the previous guest session.",
        );
    }
    let next = sanitize_next_path(body.next.as_deref()).unwrap_or_else(|| "/shell/".to_string());
    let mut resp = json(
        StatusCode::OK,
        serde_json::json!({
            "ok": true,
            "user": sanitize_user(&u, darude_platformd_lib::users::get_avatar_updated_at(&state.db, &u.id).ok().flatten()),
            "next": next,
        }),
    );
    resp.headers_mut().insert("set-cookie", session_cookie(&session.id, cookie_secure(&state)));
    resp
}

// Replacing the guest cookie on sign-in also ends its notification consent.
fn end_guest_session(state: &AppState, headers: &HeaderMap) -> Result<()> {
    let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
    if let Some(token) = cookies.get(SESSION_COOKIE_NAME) {
        state.db.with(|c| c.execute(
            "DELETE FROM sessions WHERE id = ?1 AND user_id IN (SELECT id FROM users WHERE is_anonymous = 1)",
            [token],
        ))?;
    }
    Ok(())
}

async fn route_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
    if let Some(tok) = cookies.get(SESSION_COOKIE_NAME) {
        let _ = delete_session(&state.db, tok);
    }
    let mut resp = json(StatusCode::OK, serde_json::json!({ "ok": true }));
    resp.headers_mut().insert("set-cookie", clear_cookie(cookie_secure(&state)));
    resp
}

async fn route_setup_get(State(state): State<AppState>) -> Response {
    match count_admins(&state.db) {
        Ok(0) => html(SETUP_HTML),
        Ok(_) => redirect("/login"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SetupPayload {
    token: String,
    handle: String,
    #[serde(rename = "displayName")]
    display_name: String,
    password: String,
}

async fn route_setup_post(
    State(state): State<AppState>,
    Json(body): Json<SetupPayload>,
) -> Response {
    match consume_setup_token(&state.db, &body.token) {
        Ok(true) => {}
        Ok(false) => return err(StatusCode::BAD_REQUEST, "invalid or expired setup token"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let user = match create_user(&state.db, &body.handle, &body.display_name, &body.password, true)
    {
        Ok(u) => u,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    // No more auto-chat: users land empty and launch apps explicitly
    // from the shell's apps tab. The provider + enforcer singletons
    // are still seeded so that an LLM cap exists for whatever a user
    // launches first.
    let session = match create_session(&state.db, &user.id, None) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut resp =
        json(StatusCode::OK, serde_json::json!({ "ok": true, "user": sanitize_user(&user, None) }));
    resp.headers_mut().insert("set-cookie", session_cookie(&session.id, cookie_secure(&state)));
    resp
}

async fn route_api_me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match session_user(&state, &headers) {
        Some(u) => {
            let av =
                darude_platformd_lib::users::get_avatar_updated_at(&state.db, &u.id).ok().flatten();
            json(StatusCode::OK, sanitize_user(&u, av))
        }
        None => err(StatusCode::UNAUTHORIZED, "not logged in"),
    }
}

// --- avatars -----------------------------------------------------------
//
// Stored bytes are served by these handlers; nothing points at a third
// party. The shell hits /api/me/avatar and /api/users/:id/avatar with the
// real user id over an authed session; grains embed
// /_darude/avatar/{opaque-id}.webp, intercepted in the proxy paths below so
// the grain process never sees the bytes (see serve_grain_avatar).

fn avatar_bytes_response(content_type: &str, bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        // Capability URL, per-user content: keep it out of shared caches and
        // short-lived so an avatar change shows up quickly.
        .header("cache-control", "private, max-age=60")
        .body(Body::from(bytes))
        .unwrap()
}

fn avatar_svg_response(svg: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "image/svg+xml; charset=utf-8")
        .header("cache-control", "private, max-age=60")
        .body(Body::from(svg))
        .unwrap()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Up to two uppercase initials from a display name (first + last word).
fn initials_of(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut out = String::new();
    if let Some(c) = words.first().and_then(|w| w.chars().next()) {
        out.extend(c.to_uppercase());
    }
    if words.len() > 1 {
        if let Some(c) = words.last().and_then(|w| w.chars().next()) {
            out.extend(c.to_uppercase());
        }
    }
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// A deterministic initials avatar. `seed` drives the background hue; for the
/// grain path we pass the opaque per-instance id so the generated color stays
/// per-instance and uncorrelatable, never the real user id.
fn initials_avatar_svg(name: &str, seed: &str) -> String {
    let initials = xml_escape(&initials_of(name));
    let mut h: u32 = 0;
    for b in seed.bytes() {
        h = h.wrapping_mul(31).wrapping_add(b as u32);
    }
    let hue = h % 360;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80" viewBox="0 0 80 80"><rect width="80" height="80" fill="hsl({hue},52%,45%)"/><text x="40" y="40" dy=".35em" fill="#fff" font-family="ui-sans-serif,system-ui,sans-serif" font-size="32" font-weight="600" text-anchor="middle">{initials}</text></svg>"##
    )
}

async fn route_api_me_avatar_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    match darude_platformd_lib::users::get_user_avatar(&state.db, &user.id) {
        Ok(Some((ct, bytes))) => avatar_bytes_response(&ct, bytes),
        _ => err(StatusCode::NOT_FOUND, "no avatar"),
    }
}

async fn route_api_me_avatar_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let declared =
        headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes =
        match axum::body::to_bytes(req.into_body(), darude_platformd_lib::users::AVATAR_MAX_BYTES)
            .await
        {
            Ok(b) => b,
            // Over the limit (or a read error) — to_bytes caps at the limit.
            Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "avatar too large (max 512 KiB)"),
        };
    let Some(ct) = darude_platformd_lib::users::avatar_content_type(&declared, &bytes) else {
        return err(StatusCode::BAD_REQUEST, "unsupported image (png, jpeg, webp, or gif only)");
    };
    if let Err(e) = darude_platformd_lib::users::set_user_avatar(&state.db, &user.id, ct, &bytes) {
        tracing::error!("set avatar: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "store avatar");
    }
    let av = darude_platformd_lib::users::get_avatar_updated_at(&state.db, &user.id).ok().flatten();
    json(StatusCode::OK, sanitize_user(&user, av))
}

async fn route_api_me_avatar_delete(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(e) = darude_platformd_lib::users::delete_user_avatar(&state.db, &user.id) {
        tracing::error!("delete avatar: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "delete avatar");
    }
    json(StatusCode::OK, sanitize_user(&user, None))
}

// --- app icons ----------------------------------------------------------
//
// The manifest's optional `icon:` (a file inside the app dir), served by
// package (/api/apps/:pkg/icon — the catalog/install UI, where no grain
// is running) and by instance (/api/instances/:id/icon — the shell's
// grain lists and powerbox dialogs). A missing field or file falls back
// to a generated letter tile seeded by the package id, so every app has
// something. Grain-tab favicons stay the GRAIN's business (normal HTTP —
// it serves its own /favicon.ico through the proxy); the subdomain proxy
// only substitutes the app icon when the grain answers 404.

fn icon_content_type(rel: &str) -> &'static str {
    match std::path::Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

const ICON_MAX_BYTES: u64 = 1024 * 1024;

/// The icon for a package: manifest `icon:` file if present and sane,
/// else a generated letter tile (same generator as avatars — hue seeded
/// by the package id, letters from the app name).
fn icon_response_for_package(state: &AppState, package_id: &str) -> Response {
    let manifest =
        darude_platformd_lib::rpc::offer::read_manifest_for_package(&state.db, package_id).ok();
    let name = manifest.as_ref().map(|m| m.name.clone()).unwrap_or_else(|| "?".into());
    if let Some((mime, bytes)) =
        manifest.and_then(|m| m.icon).and_then(|rel| package_icon(state, package_id, &rel))
    {
        return avatar_bytes_response(mime, bytes);
    }
    avatar_svg_response(initials_avatar_svg(&name, package_id))
}

fn package_icon(state: &AppState, package_id: &str, rel: &str) -> Option<(&'static str, Vec<u8>)> {
    let source: String = state
        .db
        .with(|c| {
            c.query_row("SELECT source_url FROM app_packages WHERE id=?1", [package_id], |r| {
                r.get(0)
            })
        })
        .ok()?;
    let dir = std::fs::canonicalize(source.strip_prefix("file://")?).ok()?;
    let file = dir.join(rel).canonicalize().ok()?;
    let metadata = file.metadata().ok()?;
    if !file.starts_with(&dir) || !metadata.is_file() || metadata.len() > ICON_MAX_BYTES {
        return None;
    }
    Some((icon_content_type(rel), std::fs::read(file).ok()?))
}

/// The shell's own favicon: an inline dune-crest mark on the accent
/// blue. Grain hosts get their app's icon through the proxy fallback;
/// this covers the shell origin (dashboard, login, setup).
async fn route_shell_favicon() -> Response {
    avatar_svg_response(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
  <rect width="64" height="64" rx="14" fill="#2563eb"/>
  <path d="M8 44 C 20 20, 30 20, 38 32 C 44 41, 52 41, 56 36 L 56 48 L 8 48 Z"
        fill="#ffffff" opacity="0.92"/>
</svg>"##
            .to_string(),
    )
}

/// GET /api/apps/:package_id/icon — the catalog's install/launch UI.
async fn route_api_app_icon(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(package_id): axum::extract::Path<String>,
) -> Response {
    if session_user(&state, &headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    }
    icon_response_for_package(&state, &package_id)
}

/// GET /api/instances/:id/icon — grain lists, powerbox dialogs.
async fn route_api_instance_icon(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if session_user(&state, &headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    }
    icon_response_for_package_of_instance(&state, &id)
}

/// Inject the grain's PERSONA into an outbound proxy request: when the
/// instance is bound to an agent ("acts as" — a live `acts-as` broker
/// cap), the grain learns who it speaks as through the same header
/// channel that carries the caller's identity:
///
///   X-Darude-Acts-As:       the agent's handle (e.g. `tars`)
///   X-Darude-Acts-As-Name:  the agent's display name
///
/// Both are absent when the grain isn't embodied. Re-resolved per
/// request — exactly like the access check — so unbind, suspend, or a
/// sever of the acts-as cap drops the persona on the very next
/// request. Grains use it for presentation (an assistant bubble that
/// wears the agent's face via /_darude/avatar/by-handle/); authority
/// and audit attribution ride the capability layer, never this header.
fn inject_acts_as_headers(state: &AppState, instance_id: &str, out: &mut axum::http::HeaderMap) {
    let Ok(Some((agent_id, _cap_id))) =
        darude_platformd_lib::users::agent_for_grain(&state.broker, &state.db, instance_id)
    else {
        return;
    };
    let Ok(Some(agent)) = darude_platformd_lib::users::get_user_by_id(&state.db, &agent_id) else {
        return;
    };
    if let Ok(v) = agent.handle.parse() {
        out.insert("x-darude-acts-as", v);
    }
    if let Ok(v) = agent.display_name.parse() {
        out.insert("x-darude-acts-as-name", v);
    }
}

/// PUT /api/service-accounts/:id/avatar — give an agent a face. An agent
/// can never log in, so /api/me/avatar can't reach it; the agent's OWNER
/// (or an admin) sets it here. Everything downstream needs no wiring: the
/// grain paths (/_darude/avatar/{id}.webp and by-handle/) and the shell
/// lists all read the same user_avatars row.
async fn route_api_service_account_avatar_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: Request<Body>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let target = match darude_platformd_lib::users::get_user_by_id(&state.db, &id) {
        Ok(Some(u)) if u.is_agent() => u,
        Ok(_) => return err(StatusCode::NOT_FOUND, "no such agent"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !user.is_admin {
        let owner =
            darude_platformd_lib::users::service_account_owner(&state.db, &id).ok().flatten();
        if owner.as_deref() != Some(user.id.as_str()) {
            return err(StatusCode::FORBIDDEN, "only the agent's owner (or an admin)");
        }
    }
    let declared =
        headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes =
        match axum::body::to_bytes(req.into_body(), darude_platformd_lib::users::AVATAR_MAX_BYTES)
            .await
        {
            Ok(b) => b,
            Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "avatar too large (max 512 KiB)"),
        };
    let Some(ct) = darude_platformd_lib::users::avatar_content_type(&declared, &bytes) else {
        return err(StatusCode::BAD_REQUEST, "unsupported image (png, jpeg, webp, or gif only)");
    };
    if let Err(e) = darude_platformd_lib::users::set_user_avatar(&state.db, &target.id, ct, &bytes)
    {
        tracing::error!("set agent avatar: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "store avatar");
    }
    let av =
        darude_platformd_lib::users::get_avatar_updated_at(&state.db, &target.id).ok().flatten();
    json(StatusCode::OK, sanitize_user(&target, av))
}

/// DELETE /api/service-accounts/:id/avatar — back to generated initials.
/// Same owner-or-admin gate as the PUT.
async fn route_api_service_account_avatar_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let target = match darude_platformd_lib::users::get_user_by_id(&state.db, &id) {
        Ok(Some(u)) if u.is_agent() => u,
        Ok(_) => return err(StatusCode::NOT_FOUND, "no such agent"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !user.is_admin {
        let owner =
            darude_platformd_lib::users::service_account_owner(&state.db, &id).ok().flatten();
        if owner.as_deref() != Some(user.id.as_str()) {
            return err(StatusCode::FORBIDDEN, "only the agent's owner (or an admin)");
        }
    }
    if let Err(e) = darude_platformd_lib::users::delete_user_avatar(&state.db, &target.id) {
        tracing::error!("delete agent avatar: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "delete avatar");
    }
    json(StatusCode::OK, sanitize_user(&target, None))
}

/// Any logged-in member may view another member's avatar (avatars aren't
/// secret within the platform). 404 when none — the shell knows from
/// `avatar_updated_at` and renders initials client-side instead.
async fn route_api_user_avatar_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if session_user(&state, &headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    }
    match darude_platformd_lib::users::get_user_avatar(&state.db, &id) {
        Ok(Some((ct, bytes))) => avatar_bytes_response(&ct, bytes),
        _ => err(StatusCode::NOT_FOUND, "no avatar"),
    }
}

/// Serve a grain-embedded avatar, called by the proxy instead of forwarding
/// to the grain (so the grain never sees the bytes). Two keying schemes share
/// the `_darude/avatar/` prefix:
///
///   * `{user-id}.ext` — the stable `X-Darude-User-Id`. (This was a
///     per-instance opaque id when the platform aimed for cross-grain
///     unlinkability; grains receive the linkable global username anyway,
///     so the indirection bought nothing and is gone.)
///   * `by-handle/{handle}.ext` — keyed on the global login handle. Used by
///     identity-bearing bridge apps (forgejo, memos, …) whose upstream only
///     knows users by the handle it auto-provisioned from `X-Darude-Username`.
fn serve_grain_avatar(state: &AppState, _instance_id: &str, seg: &str) -> Response {
    if let Some(handle_seg) = seg.strip_prefix("by-handle/") {
        let handle = handle_seg.split('.').next().unwrap_or("");
        return match darude_platformd_lib::users::get_user_by_handle(&state.db, handle) {
            Ok(Some(u)) => serve_user_avatar_or_initials(state, &u.id, &u.display_name),
            // Unknown handle → neutral generated avatar (no name leak), so a
            // stale reference still renders rather than breaking the image.
            _ => avatar_svg_response(initials_avatar_svg("?", handle)),
        };
    }
    let user_id = seg.split('.').next().unwrap_or("");
    match darude_platformd_lib::users::get_user_by_id(&state.db, user_id) {
        Ok(Some(u)) => serve_user_avatar_or_initials(state, &u.id, &u.display_name),
        // Unknown/foreign id: a neutral generated avatar (reveals no name) so
        // a stale embed still renders rather than 404-ing into a broken image.
        _ => avatar_svg_response(initials_avatar_svg("?", user_id)),
    }
}

/// What an unauthenticated avatar fetch gets: a neutral "?" tile seeded
/// only on the text the requester supplied. No lookup happens, so the
/// response is identical for a real id, a stale one, and a guess.
fn avatar_placeholder_response(seg: &str) -> Response {
    let key = seg.split('.').next().unwrap_or("");
    avatar_svg_response(initials_avatar_svg("?", key))
}

/// The uploaded avatar for `user_id`, else a generated initials SVG from
/// `name`. The initials background color is seeded on the real `user_id` so a
/// user has one consistent color across every grain and the shell (the shell's
/// `avatarColor` hashes the same id with the same algorithm). The seed only
/// drives a hue — it never reaches the grain, which receives just the pixels.
fn serve_user_avatar_or_initials(state: &AppState, user_id: &str, name: &str) -> Response {
    if let Ok(Some((ct, bytes))) = darude_platformd_lib::users::get_user_avatar(&state.db, user_id)
    {
        return avatar_bytes_response(&ct, bytes);
    }
    avatar_svg_response(initials_avatar_svg(name, user_id))
}

// --- App construction --------------------------------------------------------

async fn route_healthz() -> Response {
    json(StatusCode::OK, serde_json::json!({"ok": true}))
}

/// Wake-on-call for HTTP grains. Ask the supervisor to ensure the
/// instance is Ready (start it if hibernated/never-started, await
/// http.sock), bounded by a timeout. Returns Ok once the grain is
/// up. Idempotent and cheap when the grain is already running. The
/// caller invokes this only when the grain's http.sock is missing —
/// so a warm grain never pays the command round-trip.
async fn wake_http_grain(state: &AppState, instance_id: &str) -> Result<(), String> {
    wake_via(state.supervisor_tx.as_ref(), instance_id).await
}

/// Channel-only core of wake_http_grain, split out so it's testable
/// without a full AppState. Sends EnsureRunning and awaits the
/// supervisor's reply, bounded by a timeout.
async fn wake_via(
    tx: Option<&tokio::sync::mpsc::UnboundedSender<darude_platformd_lib::state::SupervisorCmd>>,
    instance_id: &str,
) -> Result<(), String> {
    let Some(tx) = tx else {
        return Err("no supervisor".into());
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    tx.send(darude_platformd_lib::state::SupervisorCmd::EnsureRunning {
        instance_id: instance_id.to_string(),
        respond: resp_tx,
    })
    .map_err(|_| "supervisor channel closed".to_string())?;
    match tokio::time::timeout(std::time::Duration::from_secs(30), resp_rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("supervisor dropped wake response".into()),
        Err(_) => Err("wake timed out".into()),
    }
}

/// Is the legacy `/app/<id>/` path proxy enabled? OFF by default; opt in
/// with `DARUDE_PATH_PROXY=1`. Read once.
///
/// The path proxy serves grain-controlled content on the SHELL origin, where
/// the `Path=/` session cookie is attached — so any JS a grain serves could
/// `fetch('/api/…', {credentials})` and act as the user (account takeover from
/// inside the sandbox). Production reaches grains only via per-grain
/// subdomains (`route_grain_subdomain`), which are a separate origin. The
/// path proxy exists only for the curl-driven e2e/dev scripts, which can't do
/// the subdomain cookie handoff; those set the env var. It must never be on
/// in a real deployment.
fn path_proxy_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("DARUDE_PATH_PROXY").ok().as_deref(),
            Some("1") | Some("true") | Some("yes")
        )
    })
}

/// /app/<instance_id>/<rest...> — legacy port-based grain reverse
/// proxy. Mirrors the TS dispatchGrain shape but reached via shell
/// path rather than subdomain. Subdomain dispatch (grain.rs) is the
/// production-shape; this path stays for the e2e script's URLs and is
/// gated behind `DARUDE_PATH_PROXY` (see `path_proxy_enabled`).
async fn route_app_proxy(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((instance_id, rest)): axum::extract::Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    // Off by default: grain content on the shell origin is an account-takeover
    // vector (see path_proxy_enabled). Production uses subdomains.
    if !path_proxy_enabled() {
        return err(StatusCode::NOT_FOUND, "not found");
    }
    // Reserved app-internal namespace. The wave grain (and any future
    // app that follows the same shape) exposes admin endpoints under
    // /_darude/* that are reachable only from sibling processes inside
    // the grain netns. The proxy must never forward an external
    // request into that namespace; the per-app servlet defends in
    // depth, but blocking here keeps the surface unambiguous.
    // ...except the avatar endpoint, which the platform serves itself (the
    // grain never sees the bytes — see serve_grain_avatar). Gated on the
    // shell session like everything else on this origin; without one the
    // neutral placeholder, never a real avatar or a lookup.
    if let Some(seg) = rest.strip_prefix("_darude/avatar/") {
        if session_user(&state, &headers).is_none() {
            return avatar_placeholder_response(seg);
        }
        return serve_grain_avatar(&state, &instance_id, seg);
    }
    if rest.starts_with("_darude/") || rest == "_darude" {
        return err(StatusCode::NOT_FOUND, "not found");
    }
    // Auth via session cookie.
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "auth required");
    };
    let Some(entry) = state.snapshot.get(&instance_id) else {
        return err(StatusCode::NOT_FOUND, "no such instance");
    };
    let watch = sharing::GuestWatch::new(&state, &user, &instance_id);
    // Per-grain access: owner OR share-grantee. Re-checked every request so
    // a post-share revocation takes effect immediately. The granted rights
    // become X-Darude-Permissions verbatim below — the grain declares and
    // interprets its own roles; the proxy never remaps them.
    let Some(rights_json) = darude_platformd_lib::owners::check_app_access(
        &state.broker,
        &state.db,
        &user.id,
        &instance_id,
    )
    .ok()
    .flatten() else {
        return err(StatusCode::FORBIDDEN, "no access to this grain");
    };
    let rights: Vec<String> = serde_json::from_str(&rights_json).unwrap_or_default();
    // The route's rights gate (HttpRoute::require): an app whose web UI
    // cannot enforce a read-only grant declares which rights get HTTP at
    // all; a grant carrying none of them keeps the app's cap surface (the
    // bridge enforces the split there) but is refused the UI. Empty = no
    // gate (today's behavior for the rest of the catalog).
    if !http_route_allows(&rights, &entry.http_require) {
        return err(
            StatusCode::FORBIDDEN,
            "this app's web UI cannot enforce your grant's rights (read-only); \
             use the app's API capability instead",
        );
    }
    let Some(sock) = entry.http_socket else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "instance has no http route");
    };
    // Proxy only while Ready (docs/grain-templates.md). http.sock
    // is a data plane that may bind before provisioning finishes; Ready
    // (= v2 registration for RPC grains) is the gate that means "fully up." A
    // not-Ready instance hibernated or is mid-provisioning — wake it
    // (ensure_running blocks until Ready) before proxying.
    if !matches!(entry.status, darude_platformd_lib::supervisor::InstanceStatus::Ready) {
        if let Err(e) = wake_http_grain(&state, &entry.instance_id).await {
            return err(StatusCode::BAD_GATEWAY, format!("grain wake failed: {e}"));
        }
    }
    if !sock.exists() {
        return err(StatusCode::BAD_GATEWAY, "instance socket missing after wake");
    }
    // Build outbound headers: scrub X-Darude-* and reserved cookies, then
    // inject identity from the authenticated session.
    let mut out_headers = forward_headers(req.headers());
    out_headers.insert("x-darude-user-id", header_or(&user.id, "0"));
    out_headers.insert("x-darude-username", header_or(&user.handle, "u"));
    out_headers.insert("x-darude-display-name", header_or(&user.display_name, "u"));
    // Pass the grant's own rights through verbatim — no remapping. The
    // owner cap carries the grain's owner vocabulary (declared rights +
    // the `owner` marker), so an owner's header is those concrete rights,
    // not a bare `owner` token every grain has to expand itself.
    let perms = rights.join(",");
    out_headers.insert("x-darude-permissions", header_or(&perms, ""));
    if let Err(response) =
        oauth::inject(&state, &req, &rest, &user.id, &instance_id, &rights, &mut out_headers)
    {
        return response;
    }
    inject_acts_as_headers(&state, &instance_id, &mut out_headers);
    let path_and_query =
        format!("/{}{}", rest, req.uri().query().map(|q| format!("?{q}")).unwrap_or_default());
    let result = if is_websocket_upgrade(req.headers()) {
        proxy_ws_to_uds(&sock, &path_and_query, req, out_headers, watch, rights_json).await
    } else {
        proxy_to_uds(&sock, &path_and_query, req, out_headers, watch, rights_json).await
    };
    match result {
        Ok(r) => rewrite_grain_set_cookies(strip_frame_headers(r), &state),
        Err(e) => {
            tracing::warn!("app proxy: {e}");
            err(StatusCode::BAD_GATEWAY, "upstream")
        }
    }
}

// Grains always run inside the shell's iframe, whose origin differs from the
// grain's. An app that sends `X-Frame-Options: DENY`/`SAMEORIGIN` or a CSP
// `frame-ancestors` directive makes the browser refuse to render it in the
// frame ("refused to connect") — even though it loads fine in a first-party
// new tab. Miniflux is the motivating case (it hardcodes
/// The http-route rights gate (HttpRoute::require). Empty requirement =
/// no gate. Otherwise the grant must carry one of the required rights, or
/// the `owner` marker (owner grants also carry the declared rights, but
/// the explicit check keeps the owner path independent of vocabulary).
fn http_route_allows(rights: &[String], require: &[String]) -> bool {
    require.is_empty()
        || rights.iter().any(|r| r == "owner")
        || rights.iter().any(|r| require.iter().any(|q| q == r))
}

// `X-Frame-Options: DENY`). The shell is the platform-controlled parent and
// access is already gated by the session auth above, so normalize framing
// here: drop X-Frame-Options and strip only the frame-ancestors directive
// from any CSP, leaving the rest of the policy intact.
fn strip_frame_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.remove("x-frame-options");
    let csp =
        headers.get("content-security-policy").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    if let Some(csp) = csp {
        if csp.to_ascii_lowercase().contains("frame-ancestors") {
            let rebuilt = csp
                .split(';')
                .map(|d| d.trim())
                .filter(|d| !d.is_empty() && !d.to_ascii_lowercase().starts_with("frame-ancestors"))
                .collect::<Vec<_>>()
                .join("; ");
            headers.remove("content-security-policy");
            if !rebuilt.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&rebuilt) {
                    headers.insert("content-security-policy", hv);
                }
            }
        }
    }
    resp
}

/// True iff the request is a WebSocket protocol-upgrade. Both header
/// checks are required (Connection: upgrade AND Upgrade: websocket);
/// some clients send "Connection: keep-alive, Upgrade" so we match
/// case-insensitively and tokenise the Connection header.
fn is_websocket_upgrade(headers: &axum::http::HeaderMap) -> bool {
    let upgrade_kind = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !upgrade_kind {
        return false;
    }
    headers
        .get(axum::http::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').any(|tok| tok.trim().eq_ignore_ascii_case("upgrade")))
        .unwrap_or(false)
}

/// WebSocket-aware reverse proxy. The HTTP upgrade dance is:
///   client → us:    GET / HTTP/1.1 + Connection: Upgrade + Upgrade: websocket + Sec-WebSocket-Key
///   us → upstream:  same, with the X-Darude-* identity stripped/injected
///   upstream → us:  101 Switching Protocols + Sec-WebSocket-Accept
///   us → client:    forward the 101
/// After the 101 lands at the client, both sides are speaking WS
/// framing on the raw TCP/UDS bytes; we just shovel bytes between
/// them with `tokio::io::copy_bidirectional`. No frame parsing — the
/// proxy stays transparent (binary frames, ping/pong, close codes
/// all pass through unmodified).
async fn proxy_ws_to_uds(
    socket_path: &std::path::Path,
    path_and_query: &str,
    mut req: Request<Body>,
    out_headers: axum::http::HeaderMap,
    watch: Option<sharing::GuestWatch>,
    rights: String,
) -> anyhow::Result<Response> {
    use hyper_util::rt::TokioIo;
    // Pull the OnUpgrade out of the incoming request's extensions
    // BEFORE we consume the request below. axum's hyper integration
    // stashes the handle there; once we have it, the request itself
    // is no longer needed (a WS upgrade has no body).
    let client_upgrade = req
        .extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
        .ok_or_else(|| anyhow::anyhow!("no OnUpgrade on incoming request"))?;
    let method = req.method().clone();

    // Open the upstream connection. .with_upgrades() lets the conn
    // future survive past the 101 response so the raw socket stays
    // bound to the upgrade future we get from upstream_resp.
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    // Build outbound request: copy the upgrade-side headers (Upgrade,
    // Connection, Sec-WebSocket-*) plus our scrubbed/injected identity
    // headers (already in out_headers). WS upgrade requests carry no
    // body; Body::empty().
    let mut out_req = Request::builder().method(method).uri(path_and_query);
    for (k, v) in out_headers.iter() {
        out_req = out_req.header(k, v);
    }
    if !out_headers.contains_key("host") {
        out_req = out_req.header("host", "app.local");
    }
    let out_req = out_req.body(Body::empty())?;

    let upstream_resp = send.send_request(out_req).await?;
    let status = upstream_resp.status();
    let resp_headers = upstream_resp.headers().clone();

    if status != StatusCode::SWITCHING_PROTOCOLS {
        // Upstream refused the upgrade. Forward the body straight
        // through — same shape as the non-upgrade proxy path.
        let (_parts, upstream_body) = upstream_resp.into_parts();
        let mut builder = Response::builder().status(status);
        for (k, v) in resp_headers.iter() {
            builder = builder.header(k, v);
        }
        return Ok(builder.body(Body::new(upstream_body))?);
    }

    // Both sides agreed. Get the upstream's Upgraded future, then
    // spawn a task that joins both upgrades and copies bytes.
    let upstream_upgrade = hyper::upgrade::on(upstream_resp);
    tokio::spawn(async move {
        let (client_up, upstream_up) = match tokio::try_join!(client_upgrade, upstream_upgrade) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("ws upgrade join failed: {e}");
                return;
            }
        };
        // hyper::upgrade::Upgraded implements hyper::rt::{Read, Write};
        // wrap with TokioIo so tokio::io::copy_bidirectional accepts
        // them via the tokio AsyncRead/AsyncWrite traits.
        let mut client_io = TokioIo::new(client_up);
        let mut upstream_io = TokioIo::new(upstream_up);
        let result = tokio::select! {
            biased;
            _ = sharing::GuestWatch::revoked(watch, rights) => return,
            r = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_io) => r,
        };
        if let Err(e) = result {
            // Normal close races land here as a Broken pipe / Connection
            // reset; only worth surfacing at debug level.
            tracing::debug!("ws copy_bidirectional ended: {e}");
        }
    });

    // Send the 101 back to the client. axum forwards it to the
    // underlying hyper server, which then triggers the client_upgrade
    // future above to resolve to the hijacked socket.
    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for (k, v) in resp_headers.iter() {
        builder = builder.header(k, v);
    }
    Ok(builder.body(Body::empty())?)
}

async fn proxy_to_uds(
    socket_path: &std::path::Path,
    path_and_query: &str,
    req: Request<Body>,
    out_headers: axum::http::HeaderMap,
    watch: Option<sharing::GuestWatch>,
    rights: String,
) -> anyhow::Result<Response> {
    use hyper_util::rt::TokioIo;
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    // Drive the client conn task. We keep its JoinHandle implicitly
    // alive by spawning — the response body is bound to this conn,
    // so it must stay running for the duration of the streamed
    // response. tokio::spawn (not spawn_local) because the conn
    // future is Send + axum's request tasks aren't on the LocalSet.
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = sharing::GuestWatch::revoked(watch, rights) => {},
            _ = conn => {},
        }
    });
    let (parts, body) = req.into_parts();
    let mut out_req = Request::builder().method(parts.method).uri(path_and_query);
    for (k, v) in out_headers.iter() {
        out_req = out_req.header(k, v);
    }
    if !out_headers.contains_key("host") {
        out_req = out_req.header("host", "app.local");
    }
    let out_req = out_req.body(body)?;
    let upstream = send.send_request(out_req).await?;
    let (parts, upstream_body) = upstream.into_parts();
    // Stream the upstream body straight through to the client rather
    // than buffering it. The old `collect().await.unwrap_or_default()`
    // silently truncated responses on any upstream read error (the
    // browser then saw 200 + valid headers + zero bytes, which is
    // exactly what the failed atmosphere.js + Wave's profile API
    // calls were). Streaming is also required for Wave's long-poll
    // Atmosphere channel — it never closes the response body cleanly.
    let streamed = Body::new(upstream_body);
    let mut builder = Response::builder().status(parts.status);
    for (k, v) in parts.headers.iter() {
        builder = builder.header(k, v);
    }
    Ok(builder.body(streamed)?)
}

async fn route_api_instances(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    json(StatusCode::OK, instances_payload(&state, &user))
}

/// GET /api/shelf — the user's home, projected from the capability
/// lattice (darude_platformd_lib::shelf). The same entries the shelf.v1 cap returns
/// to grains; this is its HTTP door for the shell. Hidden entries are
/// included (with `hidden: true`) so the UI can offer un-hide.
async fn route_api_shelf(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    json(StatusCode::OK, shelf_payload(&state, &user))
}

/// The /api/shelf view for one user. Shared by the REST handler and
/// the SSE stream.
pub(crate) fn shelf_payload(state: &AppState, user: &UserRow) -> serde_json::Value {
    let entries = match darude_platformd_lib::shelf::list_shelf(&state.db, &state.broker, user) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("shelf list for {}: {e:#}", user.id);
            Vec::new()
        }
    };
    let rows: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "entryId": e.entry_id,
                "kind": e.kind.as_str(),
                "refId": e.ref_id,
                "label": e.label,
                "appId": e.app_id,
                "interface": e.interface,
                "routeHost": e.route_host,
                "routeUrl": e.route_host.as_ref().map(|h| format!(
                    "{}://{}.{}/", state.public_scheme, h, state.public_host
                )),
                "parentId": e.parent_id,
                "status": e.status,
                "ownerId": e.owner_id,
                "hidden": e.hidden,
            })
        })
        .collect();
    serde_json::json!({ "entries": rows })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShelfEntryPatch {
    /// Present and non-empty → set the label override; present and
    /// empty → clear it (back to the derived name); absent → leave.
    label: Option<String>,
    hidden: Option<bool>,
}

/// PATCH /api/shelf/:entry_id — presentation state only (label
/// override, hide/unhide). Authority is untouched: hiding an entry
/// severs nothing.
async fn route_api_shelf_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(entry_id): axum::extract::Path<String>,
    Json(body): Json<ShelfEntryPatch>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (kind, ref_id) = match darude_platformd_lib::shelf::parse_entry_id(&entry_id) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let label = body.label.map(|l| {
        let l = l.trim().to_string();
        (!l.is_empty()).then_some(l)
    });
    if let Err(e) = darude_platformd_lib::shelf::set_entry(
        &state.db,
        &user.id,
        kind,
        ref_id,
        label,
        body.hidden,
    ) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShelfReorderPayload {
    entry_ids: Vec<String>,
}

/// POST /api/shelf/reorder — persist an explicit entry order.
async fn route_api_shelf_reorder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ShelfReorderPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(e) = darude_platformd_lib::shelf::reorder(&state.db, &user.id, &body.entry_ids) {
        return err(StatusCode::BAD_REQUEST, format!("{e:#}"));
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

// --- named shelves ------------------------------------------------------
//
// Distinct from /api/shelf (the derived home): named shelves are
// explicit platform objects (shelves.rs, migration 0038) — curated,
// labeled collections that are shareable like grains. Access THROUGH a
// shelf is evaluated live by the shelf leg of check_app_access_full;
// these routes only mutate the rows and caps that walk reads.

use darude_platformd_lib::shelves;

/// The caller's live grant on the shelf, or an error response. Admins
/// pass with no grant for management routes (`admin_ok`) — mirroring
/// require_instance_manager — but never for item mutation, which needs
/// a real cap for the items to chain their semantics on.
fn require_shelf(
    state: &AppState,
    user: &UserRow,
    shelf_id: &str,
    right: &str,
    admin_ok: bool,
) -> Result<(shelves::ShelfRow, Option<shelves::ShelfGrant>), Response> {
    let Some(shelf) = shelves::get_shelf(&state.db, shelf_id).ok().flatten() else {
        return Err(err(StatusCode::NOT_FOUND, "no such shelf"));
    };
    let grant = shelves::shelf_grant(&state.broker, &state.db, &user.id, shelf_id).ok().flatten();
    match &grant {
        Some(g) if g.can(right) => Ok((shelf, grant)),
        _ if admin_ok && user.is_admin => Ok((shelf, grant)),
        Some(_) => Err(err(StatusCode::FORBIDDEN, format!("shelf grant lacks '{right}'"))),
        None => Err(err(StatusCode::FORBIDDEN, "no access to shelf")),
    }
}

/// One shelf, rendered for its holder: role, live items (with route
/// info so the sidebar can open them), and — for the owner/admin —
/// the share list.
fn shelf_view(
    state: &AppState,
    user: &UserRow,
    shelf: &shelves::ShelfRow,
    grant: Option<&shelves::ShelfGrant>,
) -> serde_json::Value {
    let role = match grant {
        Some(g) if g.is_owner => "owner",
        Some(g) if g.can(shelves::RIGHT_EDIT) => "edit",
        Some(_) => "view",
        None => "admin",
    };
    let items: Vec<serde_json::Value> = shelves::list_items(&state.db, &shelf.id)
        .unwrap_or_default()
        .iter()
        .filter(|i| shelves::item_is_live(&state.broker, &state.db, i))
        .map(|i| {
            let (name, route_host, status): (Option<String>, Option<String>, Option<String>) =
                state
                    .db
                    .with(|c| {
                        c.query_row(
                            "SELECT name, route_host, status FROM app_instances
                         WHERE id = ?1 AND deleted_at IS NULL",
                            rusqlite::params![i.instance_id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .ok()
                    })
                    .map(|(n, h, s): (String, Option<String>, String)| (Some(n), h, Some(s)))
                    .unwrap_or((None, None, None));
            serde_json::json!({
                "id": i.id,
                "instanceId": i.instance_id,
                "label": i.label,
                "rights": shelves::item_effective_rights(&state.broker, i),
                "instanceName": name,
                "routePath": format!("/app/{}/", i.instance_id),
                "routeUrl": route_host.as_ref().map(|h| format!(
                    "{}://{}.{}/", state.public_scheme, h, state.public_host
                )),
                "status": status,
            })
        })
        .collect();
    let owner_handle = darude_platformd_lib::users::get_user_by_id(&state.db, &shelf.owner_id)
        .ok()
        .flatten()
        .map(|u| u.handle);
    let shares: Option<Vec<serde_json::Value>> = (role == "owner" || user.is_admin).then(|| {
        shelves::list_shares(&state.broker, &state.db, &shelf.id)
            .unwrap_or_default()
            .into_iter()
            .map(|(cap_id, subject, rights, _)| {
                // The subject is a user (handle share) or a grain
                // instance (agent-leg share); render whichever it is.
                let handle = darude_platformd_lib::users::get_user_by_id(&state.db, &subject)
                    .ok()
                    .flatten()
                    .map(|u| u.handle);
                let instance_name: Option<String> = handle
                    .is_none()
                    .then(|| {
                        state.db.with(|c| {
                            c.query_row(
                            "SELECT name FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                            rusqlite::params![subject],
                            |r| r.get::<_, String>(0),
                        ).ok()
                        })
                    })
                    .flatten();
                serde_json::json!({
                    "capId": cap_id, "userId": subject, "handle": handle,
                    "instanceName": instance_name, "rights": rights,
                })
            })
            .collect()
    });
    serde_json::json!({
        "id": shelf.id,
        "name": shelf.name,
        "role": role,
        "ownerId": shelf.owner_id,
        "ownerHandle": owner_handle,
        "items": items,
        "shares": shares,
    })
}

// Use the same live grant check for the shell and the Android launcher.
// The launcher serializes a smaller view without share or capability records.
fn user_shelves(
    state: &AppState,
    user: &UserRow,
) -> Result<Vec<(shelves::ShelfRow, shelves::ShelfGrant)>> {
    let shelf_ids: Vec<String> = state.db.with(|c| -> anyhow::Result<Vec<String>> {
        let mut stmt = c.prepare(
            "SELECT DISTINCT s.id FROM shelves s
                   JOIN capabilities cap ON cap.object_id = s.id
                  WHERE cap.subject_id = ?1 AND cap.revoked_at IS NULL
                  ORDER BY s.created_at ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![user.id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut out = Vec::new();
    for id in shelf_ids {
        let Some(shelf) = shelves::get_shelf(&state.db, &id)? else { continue };
        if let Some(grant) = shelves::shelf_grant(&state.broker, &state.db, &user.id, &id)? {
            out.push((shelf, grant));
        }
    }
    Ok(out)
}

/// GET /api/shelves — every named shelf the caller holds a live cap on
/// (owned and shared alike; the owner cap is a cap like any other).
async fn route_api_shelves_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Ok(rows) = user_shelves(&state, &user) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not list shelves.");
    };
    let out: Vec<_> =
        rows.iter().map(|(shelf, grant)| shelf_view(&state, &user, shelf, Some(grant))).collect();
    json(StatusCode::OK, serde_json::json!({ "shelves": out }))
}

#[derive(serde::Deserialize)]
struct ShelfCreatePayload {
    name: String,
}

/// POST /api/shelves — create a named shelf owned by the caller.
async fn route_api_shelves_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ShelfCreatePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if user.is_anonymous {
        return err(StatusCode::FORBIDDEN, "anonymous sessions cannot create shelves");
    }
    match shelves::create_shelf(&state.broker, &state.db, &user, &body.name) {
        Ok(shelf) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
            let grant =
                shelves::shelf_grant(&state.broker, &state.db, &user.id, &shelf.id).ok().flatten();
            json(StatusCode::OK, shelf_view(&state, &user, &shelf, grant.as_ref()))
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct ShelfRenamePayload {
    name: String,
}

/// PATCH /api/shelves/:id — rename (owner or admin).
async fn route_api_shelves_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(shelf_id): axum::extract::Path<String>,
    Json(body): Json<ShelfRenamePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (shelf, grant) = match require_shelf(&state, &user, &shelf_id, shelves::RIGHT_EDIT, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Rename is the owner's (or admin's), not every editor's: an
    // editor curates items; the shelf's own name is its identity.
    if !grant.map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may rename a shelf");
    }
    if let Err(e) = shelves::rename_shelf(&state.db, &shelf.id, &body.name) {
        return err(StatusCode::BAD_REQUEST, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

/// DELETE /api/shelves/:id — owner or admin. Severs the owner cap, so
/// every share (and everything holders delegated onward through their
/// shelf access) cascades.
async fn route_api_shelves_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(shelf_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (shelf, grant) = match require_shelf(&state, &user, &shelf_id, shelves::RIGHT_VIEW, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !grant.map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may delete a shelf");
    }
    if let Err(e) = shelves::delete_shelf(&state.broker, &state.db, &shelf) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShelfItemAddPayload {
    instance_id: String,
    #[serde(default)]
    label: Option<String>,
    /// Grain rights the item conveys. Absent → everything the adder
    /// holds (minus 'owner').
    #[serde(default)]
    rights: Option<Vec<String>>,
}

/// POST /api/shelves/:id/items — add a grain. Requires 'edit' on the
/// shelf and the caller's own live grant on the grain (which becomes
/// the item's authority). NOTE the amplification: adding shares the
/// grain with every holder of the shelf — the UI says so.
async fn route_api_shelf_items_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(shelf_id): axum::extract::Path<String>,
    Json(body): Json<ShelfItemAddPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Same gate as the other curation routes, so a viewer gets the
    // 403 they get everywhere else (add_item re-checks; this is the
    // status code, not the authority).
    if let Err(r) = require_shelf(&state, &user, &shelf_id, shelves::RIGHT_EDIT, false) {
        return r;
    }
    match shelves::add_item(
        &state.broker,
        &state.db,
        &user,
        &shelf_id,
        &body.instance_id,
        body.label.as_deref(),
        body.rights.as_deref(),
    ) {
        Ok(item) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
            json(
                StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "id": item.id,
                    "label": item.label,
                    "rights": item.rights,
                }),
            )
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct ShelfItemPatchPayload {
    label: String,
}

/// PATCH /api/shelves/:id/items/:item_id — relabel (edit right).
async fn route_api_shelf_item_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((shelf_id, item_id)): axum::extract::Path<(String, String)>,
    Json(body): Json<ShelfItemPatchPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(r) = require_shelf(&state, &user, &shelf_id, shelves::RIGHT_EDIT, false) {
        return r;
    }
    if let Err(e) = shelves::relabel_item(&state.db, &shelf_id, &item_id, &body.label) {
        return err(StatusCode::BAD_REQUEST, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

/// DELETE /api/shelves/:id/items/:item_id — remove (edit right).
/// Revokes for every holder on their next request — the walk simply
/// stops finding the row.
async fn route_api_shelf_item_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((shelf_id, item_id)): axum::extract::Path<(String, String)>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(r) = require_shelf(&state, &user, &shelf_id, shelves::RIGHT_EDIT, false) {
        return r;
    }
    match shelves::remove_item(&state.db, &shelf_id, &item_id) {
        Ok(true) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
            json(StatusCode::OK, serde_json::json!({ "ok": true }))
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such item"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShelfItemsReorderPayload {
    item_ids: Vec<String>,
}

/// POST /api/shelves/:id/reorder — persist item order (edit right).
async fn route_api_shelf_items_reorder(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(shelf_id): axum::extract::Path<String>,
    Json(body): Json<ShelfItemsReorderPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(r) = require_shelf(&state, &user, &shelf_id, shelves::RIGHT_EDIT, false) {
        return r;
    }
    if let Err(e) = shelves::reorder_items(&state.db, &shelf_id, &body.item_ids) {
        return err(StatusCode::BAD_REQUEST, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
struct ShelfSharePayload {
    /// Share with a USER: their handle. Exactly one of handle /
    /// instanceId must be set.
    #[serde(default)]
    handle: Option<String>,
    /// Share with a GRAIN (the agent leg, docs/shelves.md): the target
    /// instance id. The grant lands in that grain's Self.held() and
    /// lowers into its tool list as a shelves.v1 cap.
    #[serde(default, rename = "instanceId", alias = "instance_id")]
    instance_id: Option<String>,
    /// Subset of ["view", "edit"]; capped to the granter's own rights.
    rights: Vec<String>,
}

/// POST /api/shelves/:id/share — share by handle. Anyone with a live
/// grant can pass it on (the grain-share rule); the new grant chains
/// under the granter's cap.
async fn route_api_shelf_share_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(shelf_id): axum::extract::Path<String>,
    Json(body): Json<ShelfSharePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Some(shelf) = shelves::get_shelf(&state.db, &shelf_id).ok().flatten() else {
        return err(StatusCode::NOT_FOUND, "no such shelf");
    };
    let shared = match (&body.handle, &body.instance_id) {
        (Some(handle), None) => {
            let target = match darude_platformd_lib::users::get_user_by_handle(&state.db, handle) {
                Ok(Some(u)) => u,
                _ => return err(StatusCode::BAD_REQUEST, "no such user"),
            };
            if target.is_anonymous {
                return err(StatusCode::FORBIDDEN, "Share shelves with a registered account.");
            }
            shelves::share_shelf(&state.broker, &state.db, &user, &shelf_id, &target, &body.rights)
                .map(|cap_id| (cap_id, None))
        }
        (None, Some(instance_id)) => shelves::share_shelf_with_grain(
            &state.broker,
            &state.db,
            &user,
            &shelf,
            instance_id,
            &body.rights,
        )
        .map(|cap_id| (cap_id, Some(instance_id.clone()))),
        _ => return err(StatusCode::BAD_REQUEST, "pass exactly one of handle / instanceId"),
    };
    match shared {
        Ok((cap_id, grain_target)) => {
            // A share to a GRAIN is a direct mint the HTTP layer can't
            // route — hand it to the supervisor to slot-target (bind
            // into a matching declared slot + push the slotBound diff,
            // else wake the grain so its stash pull sees it).
            // Fire-and-forget: the row is already the durable delivery.
            if let (Some(target), Some(tx)) = (grain_target, state.supervisor_tx.as_ref()) {
                let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::SlotTargetGrant {
                    cap_id: cap_id.clone(),
                    target,
                });
            }
            state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
            json(StatusCode::OK, serde_json::json!({ "ok": true, "capabilityId": cap_id }))
        }
        Err(e) => err(StatusCode::FORBIDDEN, e.to_string()),
    }
}

/// DELETE /api/shelves/:id/shares/:cap_id — sever one share (owner or
/// admin). Everything the holder delegated onward through their shelf
/// access severs with it.
async fn route_api_shelf_share_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((shelf_id, cap_id)): axum::extract::Path<(String, String)>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (shelf, grant) = match require_shelf(&state, &user, &shelf_id, shelves::RIGHT_VIEW, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !grant.map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may revoke shares");
    }
    // The cap must actually be a grant on THIS shelf — no severing
    // arbitrary caps through this door.
    let is_ours = state
        .broker
        .get_capability(&cap_id)
        .ok()
        .flatten()
        .map(|c| c.object_id == shelf.id)
        .unwrap_or(false);
    if !is_ours {
        return err(StatusCode::NOT_FOUND, "no such share on this shelf");
    }
    if let Err(e) = state.broker.sever(&cap_id, "shelf unshared") {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

// --- volumes ------------------------------------------------------------
//
// Platform volumes (docs/fs-caps.md, migration 0046): named, shareable
// trees of files, served as fs.v1 platform-side and bind-mounted into
// consumer grains via manifest `mount:` slots. These routes mutate the
// rows and caps; the data plane is the kernel's.

use darude_platformd_lib::volumes;

/// The caller's live grant on the volume, or an error response. Admins
/// pass with no grant for management routes (`admin_ok`), mirroring
/// require_shelf.
fn require_volume(
    state: &AppState,
    user: &UserRow,
    volume_id: &str,
    right: &str,
    admin_ok: bool,
) -> Result<(volumes::VolumeRow, Option<volumes::VolumeGrant>), Response> {
    let Some(vol) = volumes::get_volume(&state.db, volume_id).ok().flatten() else {
        return Err(err(StatusCode::NOT_FOUND, "no such volume"));
    };
    let grant = volumes::volume_grant(&state.broker, &state.db, &user.id, volume_id).ok().flatten();
    match &grant {
        Some(g) if g.can(right) => Ok((vol, grant)),
        _ if admin_ok && user.is_admin => Ok((vol, grant)),
        Some(_) => Err(err(StatusCode::FORBIDDEN, format!("volume grant lacks '{right}'"))),
        None => Err(err(StatusCode::FORBIDDEN, "no access to volume")),
    }
}

/// One volume, rendered for its holder: role, quota, and — for the
/// owner/admin — the share list (user handle or grain name, plus the
/// mount slot when the share binds one).
fn volume_view(
    state: &AppState,
    user: &UserRow,
    vol: &volumes::VolumeRow,
    grant: Option<&volumes::VolumeGrant>,
) -> serde_json::Value {
    let role = match grant {
        Some(g) if g.is_owner => "owner",
        Some(g) if g.can(volumes::RIGHT_WRITE) => "write",
        Some(_) => "read",
        None => "admin",
    };
    let owner_handle = darude_platformd_lib::users::get_user_by_id(&state.db, &vol.owner_id)
        .ok()
        .flatten()
        .map(|u| u.handle);
    let shares: Option<Vec<serde_json::Value>> = (role == "owner" || user.is_admin).then(|| {
        volumes::list_shares(&state.broker, &state.db, &vol.id)
            .unwrap_or_default()
            .into_iter()
            .map(|(cap_id, subject, rights, _, slot)| {
                let handle = darude_platformd_lib::users::get_user_by_id(&state.db, &subject)
                    .ok()
                    .flatten()
                    .map(|u| u.handle);
                let instance_name: Option<String> = handle
                    .is_none()
                    .then(|| {
                        state.db.with(|c| {
                            c.query_row(
                                "SELECT name FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                                rusqlite::params![subject],
                                |r| r.get::<_, String>(0),
                            )
                            .ok()
                        })
                    })
                    .flatten();
                serde_json::json!({
                    "capId": cap_id, "subjectId": subject, "handle": handle,
                    "instanceName": instance_name, "rights": rights, "slot": slot,
                })
            })
            .collect()
    });
    serde_json::json!({
        "id": vol.id,
        "name": vol.name,
        "role": role,
        "ownerId": vol.owner_id,
        "ownerHandle": owner_handle,
        "quotaBytes": vol.quota_bytes,
        "shares": shares,
    })
}

/// GET /api/volumes — every volume the caller holds a live cap on
/// (owned and shared alike).
async fn route_api_volumes_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let vols =
        volumes::list_volumes_for_user(&state.broker, &state.db, &user.id).unwrap_or_default();
    let out: Vec<serde_json::Value> = vols
        .iter()
        .map(|v| {
            let grant =
                volumes::volume_grant(&state.broker, &state.db, &user.id, &v.id).ok().flatten();
            volume_view(&state, &user, v, grant.as_ref())
        })
        .collect();
    json(StatusCode::OK, serde_json::json!({ "volumes": out }))
}

#[derive(serde::Deserialize)]
struct VolumeCreatePayload {
    name: String,
}

/// POST /api/volumes — create a volume owned by the caller.
async fn route_api_volumes_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<VolumeCreatePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if user.is_anonymous {
        return err(StatusCode::FORBIDDEN, "anonymous sessions cannot create volumes");
    }
    match volumes::create_volume(&state.broker, &state.db, &user, &body.name, &state.data_dir) {
        Ok(vol) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Volume);
            let grant =
                volumes::volume_grant(&state.broker, &state.db, &user.id, &vol.id).ok().flatten();
            json(StatusCode::OK, volume_view(&state, &user, &vol, grant.as_ref()))
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct VolumePatchPayload {
    name: Option<String>,
    #[serde(rename = "quotaBytes")]
    quota_bytes: Option<i64>,
}

/// PATCH /api/volumes/:id — rename and/or set quota (owner or admin).
async fn route_api_volumes_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Json(body): Json<VolumePatchPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (vol, grant) = match require_volume(&state, &user, &volume_id, volumes::RIGHT_WRITE, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !grant.as_ref().map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may modify a volume");
    }
    if let Some(name) = &body.name {
        if let Err(e) = volumes::rename_volume(&state.db, &vol.id, name) {
            return err(StatusCode::BAD_REQUEST, e.to_string());
        }
    }
    if let Some(q) = body.quota_bytes {
        if let Err(e) = volumes::set_quota(&state.db, &vol.id, q) {
            return err(StatusCode::BAD_REQUEST, e.to_string());
        }
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Volume);
    let vol = volumes::get_volume(&state.db, &vol.id).ok().flatten().unwrap_or(vol);
    json(StatusCode::OK, volume_view(&state, &user, &vol, grant.as_ref()))
}

/// DELETE /api/volumes/:id — sever + drop rows + REMOVE THE BACKING
/// DIRECTORY (owner or admin). Consumers with a live bind mount keep
/// the kernel mount until their next restart (docs/fs-caps.md).
async fn route_api_volumes_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (vol, grant) = match require_volume(&state, &user, &volume_id, volumes::RIGHT_READ, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !grant.as_ref().map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may delete a volume");
    }
    match volumes::delete_volume(&state.broker, &state.db, &vol, &state.data_dir) {
        Ok(()) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Volume);
            json(StatusCode::OK, serde_json::json!({ "ok": true }))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct VolumeSharePayload {
    /// Share to a user by handle…
    handle: Option<String>,
    /// …or to a grain by instance id (the agent leg + mount plane).
    #[serde(rename = "instanceId")]
    instance_id: Option<String>,
    rights: Vec<String>,
    /// Optional manifest requires slot a grain-share binds (the mount
    /// plane; ignored for user shares).
    slot: Option<String>,
}

/// POST /api/volumes/:id/share — share to a user (handle) or a grain
/// (instanceId, optionally binding a mount slot).
async fn route_api_volume_share_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Json(body): Json<VolumeSharePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Some(vol) = volumes::get_volume(&state.db, &volume_id).ok().flatten() else {
        return err(StatusCode::NOT_FOUND, "no such volume");
    };
    let shared = match (&body.handle, &body.instance_id) {
        (Some(handle), None) => {
            let target = match darude_platformd_lib::users::get_user_by_handle(&state.db, handle) {
                Ok(Some(u)) => u,
                _ => return err(StatusCode::BAD_REQUEST, "no such user"),
            };
            volumes::share_volume(
                &state.broker,
                &state.db,
                &user,
                &volume_id,
                &target,
                &body.rights,
            )
        }
        (None, Some(instance_id)) => volumes::share_volume_with_grain(
            &state.broker,
            &state.db,
            &user,
            &vol,
            instance_id,
            &body.rights,
            body.slot.as_deref(),
        ),
        _ => return err(StatusCode::BAD_REQUEST, "pass exactly one of handle / instanceId"),
    };
    match shared {
        Ok(cap_id) => {
            state.events.send(darude_platformd_lib::events::BusEvent::Volume);
            json(StatusCode::OK, serde_json::json!({ "ok": true, "capabilityId": cap_id }))
        }
        Err(e) => err(StatusCode::FORBIDDEN, e.to_string()),
    }
}

/// DELETE /api/volumes/:id/shares/:cap_id — sever one share (owner or
/// admin). A bind mount backed by the severed grant persists until the
/// consumer's next restart.
async fn route_api_volume_share_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((volume_id, cap_id)): axum::extract::Path<(String, String)>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let (vol, grant) = match require_volume(&state, &user, &volume_id, volumes::RIGHT_READ, true) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !grant.map(|g| g.is_owner).unwrap_or(false) && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "only the owner may revoke shares");
    }
    let is_ours = state
        .broker
        .get_capability(&cap_id)
        .ok()
        .flatten()
        .map(|c| c.object_id == vol.id)
        .unwrap_or(false);
    if !is_ours {
        return err(StatusCode::NOT_FOUND, "no such share on this volume");
    }
    if let Err(e) = state.broker.sever(&cap_id, "volume unshared") {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Volume);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

// --- volume file browser -------------------------------------------------
//
// The shell's file surface over a volume: the same darude-fs engine the
// platform-served fs.v1 uses (confined resolve_beneath, sparse-aware
// listings), spoken over REST for the browser. Deliberately NOT
// admin_ok: reading someone's files takes a real grant, not the admin
// bit — admins manage volumes (rename/delete/unshare), they don't read
// them.

/// Per-request ceiling for a browser download; larger files are for
/// the mount plane (or a future streaming route), not a Vec in RAM.
const VOLUME_DOWNLOAD_MAX: u64 = 64 * 1024 * 1024;
/// Upload ceiling, matching the download's.
const VOLUME_UPLOAD_MAX: usize = 64 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct VolumeFsQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    recursive: Option<bool>,
}

/// Resolve the caller's grant + a confined path, or an error response.
fn volume_fs_target(
    state: &AppState,
    user: &UserRow,
    volume_id: &str,
    right: &str,
    rel: &str,
) -> Result<std::path::PathBuf, Response> {
    let (vol, _grant) = require_volume(state, user, volume_id, right, false)?;
    let root = volumes::volume_dir(&state.data_dir, &vol.id);
    darude_fs::tree::resolve_beneath(&root, rel).map_err(|e| err(StatusCode::BAD_REQUEST, e))
}

/// GET /api/volumes/:id/fs?path= — list one directory.
async fn route_api_volume_fs_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Query(q): Query<VolumeFsQuery>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let path = match volume_fs_target(&state, &user, &volume_id, volumes::RIGHT_READ, &q.path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let entries = match tokio::task::spawn_blocking(move || darude_fs::tree::list_dir(&path)).await
    {
        Ok(Ok(e)) => e,
        Ok(Err(e)) => return err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let out: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "name": e.name, "kind": e.kind, "sizeBytes": e.size_bytes,
                "allocatedBytes": e.allocated_bytes, "modifiedMs": e.modified_ms,
            })
        })
        .collect();
    json(StatusCode::OK, serde_json::json!({ "path": q.path, "entries": out }))
}

/// GET /api/volumes/:id/fs/file?path= — download one file (bounded;
/// the mount plane is the bulk path).
async fn route_api_volume_fs_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Query(q): Query<VolumeFsQuery>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let path = match volume_fs_target(&state, &user, &volume_id, volumes::RIGHT_READ, &q.path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<(Vec<u8>, String)> {
        let meta = std::fs::metadata(&path)?;
        if meta.is_dir() {
            return Err(std::io::Error::other("is a directory"));
        }
        if meta.len() > VOLUME_DOWNLOAD_MAX {
            return Err(std::io::Error::other(format!(
                "{} bytes exceeds the {VOLUME_DOWNLOAD_MAX}-byte download ceiling",
                meta.len()
            )));
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok((std::fs::read(&path)?, name))
    })
    .await;
    let (bytes, name) = match read {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mime = darude_fs::fileio::guess_mime(&name, &bytes);
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", mime)
        // A name is whatever the volume held it under; a control byte in
        // it must degrade to a plain attachment, not panic the handler.
        .header(
            "content-disposition",
            header_or(
                &format!("attachment; filename=\"{}\"", name.replace('"', "_")),
                "attachment",
            ),
        )
        .header("cache-control", "private, no-store")
        .body(Body::from(bytes))
        .unwrap()
}

/// PUT /api/volumes/:id/fs/file?path= — upload (write rights). Raw
/// body, parents created, overwrites.
async fn route_api_volume_fs_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Query(q): Query<VolumeFsQuery>,
    req: Request<Body>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if q.path.is_empty() {
        return err(StatusCode::BAD_REQUEST, "path is required");
    }
    let path = match volume_fs_target(&state, &user, &volume_id, volumes::RIGHT_WRITE, &q.path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let bytes = match axum::body::to_bytes(req.into_body(), VOLUME_UPLOAD_MAX).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "file too large (max 64 MiB)"),
    };
    let wrote = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &bytes)
    })
    .await;
    match wrote {
        Ok(Ok(())) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// DELETE /api/volumes/:id/fs?path=&recursive= — remove a file or
/// directory (write rights).
async fn route_api_volume_fs_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Query(q): Query<VolumeFsQuery>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if q.path.is_empty() {
        return err(StatusCode::BAD_REQUEST, "path is required");
    }
    let path = match volume_fs_target(&state, &user, &volume_id, volumes::RIGHT_WRITE, &q.path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let recursive = q.recursive.unwrap_or(false);
    let removed = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            if recursive {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_dir(&path)
            }
        } else {
            std::fs::remove_file(&path)
        }
    })
    .await;
    match removed {
        Ok(Ok(())) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct VolumeMkdirPayload {
    path: String,
}

/// POST /api/volumes/:id/fs/mkdir {path} — create a directory (write
/// rights).
async fn route_api_volume_fs_mkdir(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(volume_id): axum::extract::Path<String>,
    Json(body): Json<VolumeMkdirPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if body.path.is_empty() {
        return err(StatusCode::BAD_REQUEST, "path is required");
    }
    let path = match volume_fs_target(&state, &user, &volume_id, volumes::RIGHT_WRITE, &body.path) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if path.is_file() {
        return err(StatusCode::BAD_REQUEST, "exists as a file");
    }
    match std::fs::create_dir_all(&path) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// The /api/instances view for one user: live snapshot rows enriched
/// with ownership + manifest data, plus tombstones for name
/// resolution. Shared by the REST handler above and the SSE stream
/// (events.rs), which pushes this same payload whenever the bus says
/// grain state moved.

#[derive(Deserialize)]
struct CreateUserPayload {
    handle: String,
    #[serde(rename = "displayName")]
    display_name: String,
    password: String,
    // Shell's New-User dialog sends isAdmin: bool; default false so
    // the e2e scripts' {handle, displayName, password} payloads still
    // mint regular users.
    #[serde(rename = "isAdmin", default)]
    is_admin: bool,
}

#[derive(Deserialize)]
struct InstallAppPayload {
    #[serde(rename = "appDir")]
    app_dir: String,
    #[serde(rename = "ownerId", default)]
    owner_id: Option<String>,
    #[serde(default)]
    provision: Option<bool>,
}

/// GET /api/apps — list installed packages with manifest metadata.
/// Anyone logged in can see; this is the source of the shell's apps
/// tab. Returns id, name, provides[], requires{} for each package.
async fn route_api_apps_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if session_user(&state, &headers).is_none() {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    }
    let rows: Vec<(String, String, i64)> = match state.db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT id, source_url, created_at FROM app_packages ORDER BY created_at ASC",
        )?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut out = Vec::new();
        for r in it {
            out.push(r?);
        }
        Ok::<_, rusqlite::Error>(out)
    }) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut out: Vec<serde_json::Value> = Vec::new();
    for (id, _source_url, created_at) in rows {
        // Read the manifest off disk — same source of truth as the
        // launch path uses. Skip packages whose manifest is missing
        // or broken (could happen if the source dir was moved); the
        // shell shouldn't render broken entries.
        let Ok(manifest) =
            darude_platformd_lib::rpc::offer::read_manifest_for_package(&state.db, &id)
        else {
            continue;
        };
        let primary = manifest.grain;
        let requires: serde_json::Value = primary
            .requires
            .iter()
            .map(|(logical, req)| {
                let v = match req {
                    darude_platformd_lib::manifest::Requirement::Interface {
                        interface,
                        rights,
                        many,
                        ..
                    } => {
                        // `from` is always null now — install-time
                        // sibling wiring is gone. (Key kept for shell
                        // compat; the shell prompts for every unbound
                        // singular require.)
                        serde_json::json!({
                            "interface": interface,
                            "rights": rights,
                            "from": serde_json::Value::Null,
                            "many": many,
                        })
                    }
                    darude_platformd_lib::manifest::Requirement::Egress { enabled, allow, udp } => {
                        serde_json::json!({ "egress": enabled, "allow": allow, "udp":udp })
                    }
                };
                (logical.clone(), v)
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
        out.push(serde_json::json!({
            "id": id,
            "app_id": manifest.id,
            "name": manifest.name,
            "version": manifest.version,
            // Building-block packages (the bundled provider/enforcer/
            // chat/tool grains) are hidden from the shell's Apps tab;
            // still listed here so tests + the API can launch them.
            "hidden": manifest.hidden,
            "provides": primary.exports(),
            "requires": requires,
            "created_at": created_at,
        }));
    }
    json(StatusCode::OK, out)
}

#[derive(Deserialize, Default)]
struct LaunchPayload {
    /// Display name for the new instance (defaults to the app id).
    /// The only launch input: launch-time wiring is gone — every slot
    /// launches unbound and is wired afterwards through the powerbox.
    #[serde(default)]
    name: Option<String>,
}

/// Build the JSON response for a launched package: an `instances[]`
/// array (one per launched grain) plus top-level fields for the
/// "primary" grain — the one with an HTTP route (the app's public
/// face), falling back to the first launched grain. Shared by the
/// install and launch handlers.
fn launched_response(
    launched: &[darude_platformd_lib::install::LaunchedGrain],
    package_id: &str,
    scheme: &str,
    host: &str,
) -> Response {
    let route_url =
        |rh: &Option<String>| rh.as_ref().map(|h| format!("{}://{}.{}/", scheme, h, host));
    let instances: Vec<serde_json::Value> = launched
        .iter()
        .map(|lg| {
            serde_json::json!({
                "grainId": lg.grain_id,
                "instanceId": lg.instance.instance_id,
                "routeHost": lg.instance.route_host,
                "routeUrl": route_url(&lg.instance.route_host),
            })
        })
        .collect();
    // Primary = the public-facing grain: the routed grain (a package
    // is one grain now, so this is just "the grain, if routed").
    // (`unwrap_or(&launched[0])` would index eagerly, so an empty launch
    // set panicked even though `find` never needed the fallback.)
    let Some(primary) =
        launched.iter().find(|l| l.instance.route_host.is_some()).or_else(|| launched.first())
    else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "package launched no grains");
    };
    json(
        StatusCode::OK,
        serde_json::json!({
            "ok": true,
            "instanceId": primary.instance.instance_id,
            "packageId": package_id,
            "routeHost": primary.instance.route_host,
            "routeUrl": route_url(&primary.instance.route_host),
            "instances": instances,
        }),
    )
}

/// Launches the package's grain. Launch-time wiring is gone
/// (docs/grain-abi-v2.md): the caller owns the launched grain, every
/// slot launches unbound, and wiring happens afterwards through the
/// powerbox — the basic-chat-picks-its-llm flow is a launch followed
/// by slot-targeted offers.
/// Whether `user` may instantiate `package_id` (published ⇒ any real
/// user; restricted ⇒ holds a launch grant; admins always). The gate
/// lives at the HTTP doors only — never inside launch_auto_start_grains,
/// which admin install also runs and must not be blocked.
fn check_launch_allowed(
    state: &AppState,
    user: &darude_platformd_lib::users::UserRow,
    package_id: &str,
) -> Result<(), Response> {
    if darude_platformd_lib::shelf::may_launch_package(&state.broker, user, package_id) {
        Ok(())
    } else {
        Err(err(StatusCode::FORBIDDEN, "not authorized to launch this app"))
    }
}

async fn route_api_apps_launch(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(package_id): axum::extract::Path<String>,
    Json(body): Json<LaunchPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // The one launch pipeline (shelf::spawn_from_package): the same
    // policy check, ownership grant, wiring, and auto-offers as the
    // capnp factory.v1 spawn — this handler is just its HTTP door.
    let launched = match darude_platformd_lib::shelf::spawn_from_package(
        &state.db,
        &state.broker,
        &state.data_dir,
        state.supervisor_tx.as_ref(),
        &user,
        &package_id,
        body.name.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let status =
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            return err(status, e.msg);
        }
    };
    state.events.send(darude_platformd_lib::events::BusEvent::Shelf);
    launched_response(&launched, &package_id, &state.public_scheme, &state.public_host)
}

/// Install a package from an app dir (`external` ⇒ outside the workspace, the
/// uploaded-image path), then create + wire its auto_start grains and
/// (optionally) provision them. Shared by the workspace-dir install and the
/// archive upload.
async fn install_and_launch(
    state: &AppState,
    app_dir_abs: &std::path::Path,
    owner_id: String,
    provision: bool,
    external: bool,
) -> Response {
    let res = if external {
        darude_platformd_lib::install::install_app_external(
            &state.db,
            &state.workspace_root,
            app_dir_abs,
        )
    } else {
        darude_platformd_lib::install::install_app(&state.db, &state.workspace_root, app_dir_abs)
    };
    let pkg = match res {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    // State templates ship pre-built and are cloned at create_instance.
    // Multi-grain orchestration: create + wire every auto_start grain.
    // Single-grain (auto-promoted) packages launch exactly one instance.
    // Templates (auto_start: false) are registered but not started — only the
    // Spawn cap brings them up.
    let launched = match darude_platformd_lib::install::launch_auto_start_grains(
        &state.db,
        &state.broker,
        &pkg,
        &state.data_dir,
        &owner_id,
    )
    .await
    {
        Ok(v) => v,
        // `{e:#}` keeps the anyhow context chain.
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    if launched.is_empty() {
        // Pure library package — nothing auto-starts. Valid install.
        return json(
            StatusCode::OK,
            serde_json::json!({
                "ok": true,
                "packageId": pkg.package_id,
                "instances": [],
                "library": true,
            }),
        );
    }
    if provision {
        if let Some(tx) = &state.supervisor_tx {
            for lg in &launched {
                let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::StartInstance(
                    lg.instance.instance_id.clone(),
                ));
            }
        }
    }
    launched_response(&launched, &pkg.package_id, &state.public_scheme, &state.public_host)
}

/// POST /api/apps — install + provision an app from a workspace dir.
/// Admin-only. Mirrors server.ts:/api/apps in the TS code.
async fn route_install_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InstallAppPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    // app_dir is a path relative to the workspace root.
    let abs = state.workspace_root.join(&body.app_dir);
    let owner_id = body.owner_id.unwrap_or_else(|| user.id.clone());
    let resp =
        install_and_launch(&state, &abs, owner_id, body.provision.unwrap_or(true), false).await;
    state.events.send(darude_platformd_lib::events::BusEvent::Apps);
    resp
}

/// Stream an uploaded package tar to disk and extract it into a directory of
/// its own under the platform's package store, which nothing writes again.
async fn receive_package(
    state: &AppState,
    req: axum::extract::Request,
) -> Result<std::path::PathBuf, Response> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let id = uuid::Uuid::new_v4().to_string();
    let uploads = state.data_dir.join("uploads");
    if let Err(e) = tokio::fs::create_dir_all(&uploads).await {
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir uploads: {e}")));
    }
    let tar_path = uploads.join(format!("{id}.tar"));

    // Stream the request body to the temp tar.
    {
        let mut file = match tokio::fs::File::create(&tar_path).await {
            Ok(f) => f,
            Err(e) => {
                return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("create temp: {e}")))
            }
        };
        let mut stream = req.into_body().into_data_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => {
                    if let Err(e) = file.write_all(&b).await {
                        let _ = tokio::fs::remove_file(&tar_path).await;
                        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")));
                    }
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tar_path).await;
                    return Err(err(StatusCode::BAD_REQUEST, format!("read body: {e}")));
                }
            }
        }
        if let Err(e) = file.flush().await {
            let _ = tokio::fs::remove_file(&tar_path).await;
            return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("flush: {e}")));
        }
    }

    // Extract into the platform-owned package store (data dir). `tar` auto-
    // detects gzip/xz; `--no-same-owner` since platformd may not be root and
    // package files shouldn't carry the archive's uids.
    let dest = state.data_dir.join("packages").join(&id);
    if let Err(e) = tokio::fs::create_dir_all(&dest).await {
        let _ = tokio::fs::remove_file(&tar_path).await;
        return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir dest: {e}")));
    }
    let status = tokio::process::Command::new("tar")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg(&tar_path)
        .arg("-C")
        .arg(&dest)
        .status()
        .await;
    let _ = tokio::fs::remove_file(&tar_path).await;
    match status {
        Ok(s) if s.success() => {}
        _ => {
            let _ = tokio::fs::remove_dir_all(&dest).await;
            return Err(err(
                StatusCode::BAD_REQUEST,
                "tar extract failed (upload a .tar/.tgz of the app dir)",
            ));
        }
    }
    if !dest.join("darude.app.yaml").exists() {
        let _ = tokio::fs::remove_dir_all(&dest).await;
        return Err(err(StatusCode::BAD_REQUEST, "package has no darude.app.yaml at the tar root"));
    }
    let dir = dest.clone();
    let verified =
        tokio::task::spawn_blocking(move || darude_platformd_lib::releases::verify_upload(&dir))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r);
    if let Err(e) = verified {
        let _ = tokio::fs::remove_dir_all(&dest).await;
        return Err(err(StatusCode::BAD_REQUEST, format!("{e:#}")));
    }
    Ok(dest)
}

/// POST /api/apps/:package_id/releases — publish a new version of an
/// uploaded app (the same tar body as /api/apps/upload). Admin-only, and the
/// app is named by the URL: a package that merely claims an app's id can
/// only ever install as an app of its own. Changes no running grain; their
/// owners are offered the update.
async fn route_publish_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(package_id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    use darude_platformd_lib::releases;
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    match releases::current(&state.db, &package_id) {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such app"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
    if releases::updates_itself(&state.db, &package_id).unwrap_or(true) {
        return err(StatusCode::CONFLICT, "this app ships with Darude and updates with it");
    }
    let dest = match receive_package(&state, req).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match publish_release(&state, &package_id, &dest, &user.id) {
        Ok((release, new)) => json(
            StatusCode::OK,
            serde_json::json!({
                "ok": true, "new": new, "releaseId": release.id,
                "version": release.version, "digest": release.digest,
            }),
        ),
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&dest).await;
            err(StatusCode::BAD_REQUEST, format!("{e:#}"))
        }
    }
}

/// Make the package in `dest` the current release of an uploaded app. On
/// success `dest` is the release's to keep, unless it held a release the app
/// already had.
fn publish_release(
    state: &AppState,
    package_id: &str,
    dest: &std::path::Path,
    user_id: &str,
) -> anyhow::Result<(darude_platformd_lib::releases::Release, bool)> {
    use darude_platformd_lib::releases;
    let current =
        releases::current(&state.db, package_id)?.ok_or_else(|| anyhow::anyhow!("no such app"))?;
    if releases::updates_itself(&state.db, package_id)? {
        anyhow::bail!("this app ships with Darude and updates with it");
    }
    let c = releases::read_candidate(dest)?;
    let app = current.manifest()?.id;
    if c.manifest.id != app {
        anyhow::bail!("that package is `{}`, but this app is `{app}`", c.manifest.id);
    }
    if c.image_digest.is_none() {
        anyhow::bail!("the package does not contain its app image");
    }
    let (release, new) = releases::record(&state.db, package_id, dest, &c, Some(user_id))?;
    if !new {
        let _ = std::fs::remove_dir_all(dest);
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Apps);
    state.events.send(darude_platformd_lib::events::BusEvent::Instances);
    Ok((release, new))
}

/// GET /api/publish/requests — packages grains have submitted, for an admin
/// to publish or deny. Empty for anyone else: it isn't theirs to decide.
async fn route_api_publish_requests(State(state): State<AppState>, headers: HeaderMap) -> Response {
    use darude_platformd_lib::submissions;
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return json(StatusCode::OK, serde_json::json!({ "requests": [] }));
    }
    match submissions::pending(&state.db) {
        Ok(rows) => {
            let views: Vec<_> = rows.iter().map(|s| submission_view(&state, s)).collect();
            json(StatusCode::OK, serde_json::json!({ "requests": views }))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

fn submission_view(
    state: &AppState,
    s: &darude_platformd_lib::submissions::Submission,
) -> serde_json::Value {
    use darude_platformd_lib::{releases, submissions};
    let (from, grains): (Option<String>, i64) = state.db.with(|c| {
        let name = "SELECT name FROM app_instances WHERE id = ?1";
        let count =
            "SELECT COUNT(*) FROM app_instances WHERE package_id = ?1 AND deleted_at IS NULL";
        (
            c.query_row(name, [&s.instance_id], |r| r.get(0)).ok(),
            c.query_row(count, [&s.package_id], |r| r.get(0)).unwrap_or(0),
        )
    });
    let mut view = serde_json::json!({
        "id": s.id, "instanceId": s.instance_id, "instanceName": from,
        "appId": s.app_id, "appName": s.app_id, "packageId": s.package_id,
        "note": s.note, "createdAt": s.created_at, "grains": grains,
        "access": [],
    });
    // The files can only have changed by going missing; still show the card,
    // so it can be denied.
    let detail = (|| -> anyhow::Result<()> {
        let c = releases::read_candidate(&submissions::dir(&state.data_dir, &s.id))?;
        let access = match &s.package_id {
            Some(p) => {
                let current = releases::current(&state.db, p)?
                    .ok_or_else(|| anyhow::anyhow!("the app it updates is gone"))?;
                let was = current.manifest()?;
                view["currentName"] = was.name.into();
                view["currentVersion"] = current.version.into();
                releases::added_access(&was.grain, &c.manifest.grain)
            }
            None => releases::all_access(&c.manifest.grain),
        };
        view["appName"] = c.manifest.name.into();
        view["version"] = c.manifest.version.into();
        view["digest"] = c.digest.into();
        view["access"] = serde_json::json!(access);
        Ok(())
    })();
    if let Err(e) = detail {
        view["problem"] = format!("{e:#}").into();
    }
    view
}

/// POST /api/publish/requests/:id/approve — publish it: a release of the app
/// it updates, or a new app with a first grain for the admin, exactly as if
/// they had uploaded the package themselves. Admin-only.
async fn route_api_publish_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    use darude_platformd_lib::submissions;
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let s = match submissions::claim(&state.db, &id) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::CONFLICT, format!("{e:#}")),
    };
    let from = submissions::dir(&state.data_dir, &s.id);
    let packages = state.data_dir.join("packages");
    let dest = packages.join(&s.id);
    let moved = match tokio::fs::create_dir_all(&packages).await {
        Ok(()) => tokio::fs::rename(&from, &dest).await,
        Err(e) => Err(e),
    };
    let resp = match moved {
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("take the package: {e}")),
        Ok(()) => match &s.package_id {
            Some(package_id) => match publish_release(&state, package_id, &dest, &user.id) {
                Ok((r, _)) => json(
                    StatusCode::OK,
                    serde_json::json!({ "ok": true, "packageId": package_id, "version": r.version }),
                ),
                Err(e) => err(StatusCode::BAD_REQUEST, format!("{e:#}")),
            },
            None => install_and_launch(&state, &dest, user.id.clone(), true, true).await,
        },
    };
    let ok = resp.status().is_success();
    // An install that got as far as recording the app keeps its files; the
    // submission is spent either way then.
    let taken = ok || {
        let path = format!("file://{}", dest.display());
        state.db.with(|c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM app_packages WHERE source_url = ?1)",
                [path],
                |r| r.get(0),
            )
            .unwrap_or(false)
        })
    };
    let settled = if taken {
        submissions::resolve(&state.db, &s.id, "published", &user.id)
    } else {
        let _ = tokio::fs::rename(&dest, &from).await;
        submissions::release(&state.db, &s.id)
    };
    if let Err(e) = settled {
        tracing::warn!(id = %s.id, "record a publish decision: {e:#}");
    }
    if ok {
        tracing::info!(id = %s.id, app = %s.app_id, by = %user.handle, "submission published");
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Powerbox);
    state.events.send(darude_platformd_lib::events::BusEvent::Apps);
    resp
}

/// POST /api/publish/requests/:id/deny — turn it down and drop its files.
async fn route_api_publish_deny(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    use darude_platformd_lib::submissions;
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let denied = submissions::claim(&state.db, &id)
        .and_then(|s| submissions::resolve(&state.db, &s.id, "denied", &user.id));
    if let Err(e) = denied {
        return err(StatusCode::CONFLICT, format!("{e:#}"));
    }
    let _ = tokio::fs::remove_dir_all(submissions::dir(&state.data_dir, &id)).await;
    state.events.send(darude_platformd_lib::events::BusEvent::Powerbox);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

/// GET /api/instances/:id/release — the version a grain runs, the update it
/// is offered and what that would newly allow, and whether the last one can
/// be undone. Owner-or-admin.
async fn route_api_instance_release(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) =
        darude_platformd_lib::reqctx::require_instance_manager(&state, &headers, &instance_id)
    {
        return resp;
    }
    match release_view(&state, &instance_id) {
        Ok(Some(v)) => json(StatusCode::OK, v),
        Ok(None) => err(StatusCode::NOT_FOUND, "no version on record for this grain"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}

fn release_view(state: &AppState, instance_id: &str) -> anyhow::Result<Option<serde_json::Value>> {
    let row: Option<(String, String)> = state.db.with(|c| {
        c.query_row(
            "SELECT state_path, package_id FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![instance_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    });
    let Some((state_path, package_id)) = row else { return Ok(None) };
    let view = darude_platformd_lib::supervisor::update::describe(
        &state.db,
        &state.broker,
        instance_id,
        &state_path,
    )?;
    let Some(mut view) = view else { return Ok(None) };
    view["packageId"] = package_id.clone().into();
    view["updatesItself"] =
        darude_platformd_lib::releases::updates_itself(&state.db, &package_id)?.into();
    Ok(Some(view))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateInstancePayload {
    release_id: String,
    /// The `addedAccess` lines the owner was shown and agreed to.
    #[serde(default)]
    accept_access: Vec<String>,
}

/// POST /api/instances/:id/update — move a grain to its app's current
/// release. The caller names the release and the new access it reviewed; if
/// either has moved on since, nothing happens. Owner-or-admin.
async fn route_api_instance_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    Json(body): Json<UpdateInstancePayload>,
) -> Response {
    if let Err(resp) =
        darude_platformd_lib::reqctx::require_instance_manager(&state, &headers, &instance_id)
    {
        return resp;
    }
    let view = match release_view(&state, &instance_id) {
        Ok(Some(v)) => v,
        Ok(None) => return err(StatusCode::NOT_FOUND, "no version on record for this grain"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    let offered = &view["available"];
    if offered["releaseId"].as_str() != Some(&body.release_id) {
        return err(StatusCode::CONFLICT, "that is no longer the current version; look again");
    }
    if offered["addedAccess"] != serde_json::json!(body.accept_access) {
        return err(StatusCode::CONFLICT, "this update asks for new access; review it first");
    }
    supervise(&state, |respond| darude_platformd_lib::state::SupervisorCmd::UpdateInstance {
        instance_id,
        release_id: body.release_id,
        respond,
    })
    .await
}

/// POST /api/instances/:id/rollback — undo the last update, data included.
/// Owner-or-admin.
async fn route_api_instance_rollback(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) =
        darude_platformd_lib::reqctx::require_instance_manager(&state, &headers, &instance_id)
    {
        return resp;
    }
    supervise(&state, |respond| darude_platformd_lib::state::SupervisorCmd::RollbackInstance {
        instance_id,
        respond,
    })
    .await
}

/// Send the supervisor a command and answer with its outcome.
async fn supervise(
    state: &AppState,
    cmd: impl FnOnce(
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ) -> darude_platformd_lib::state::SupervisorCmd,
) -> Response {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if state.supervisor_tx.as_ref().is_none_or(|s| s.send(cmd(tx)).is_err()) {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    }
    match rx.await {
        Ok(Ok(())) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Ok(Err(e)) => err(StatusCode::CONFLICT, e),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

/// POST /api/apps/upload — install a self-contained image package uploaded as
/// a tar(.gz) of its app dir (the `darude.app.yaml` + the `runtime.archive`
/// OCI image + any state templates, at the tar root). Admin-only. The body is
/// streamed to disk (so a multi-GB dev image doesn't buffer in memory),
/// extracted into the platform's data dir, and installed from there — no
/// control-plane registry egress, and the image digest is still verified
/// against the manifest pin at launch.
async fn route_upload_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let dest = match receive_package(&state, req).await {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let resp = install_and_launch(&state, &dest, user.id.clone(), true, true).await;
    state.events.send(darude_platformd_lib::events::BusEvent::Apps);
    resp
}

async fn route_api_users_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let users = match list_users(&state.db) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("list users: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "list users");
        }
    };
    let avatars = darude_platformd_lib::users::avatar_updated_map(&state.db).unwrap_or_default();
    let arr: Vec<serde_json::Value> =
        users.iter().map(|u| sanitize_user(u, avatars.get(&u.id).copied())).collect();
    json(StatusCode::OK, serde_json::Value::Array(arr))
}

async fn route_api_share_links_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    match darude_platformd_lib::share_links::list_share_links_by_creator(&state.broker, &user.id) {
        Ok(rows) => {
            let json_rows: Vec<_> =
                rows.into_iter().map(|s| sharing::link_json(s, &user.id)).collect();
            sharing::private(json(StatusCode::OK, json_rows))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn route_api_share_links_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Owner-of-the-link OR admin. share_links::find tells us who
    // created it; admin can revoke anyone's.
    let row = match darude_platformd_lib::share_links::find_share_token(&state.broker, &token) {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such share link"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !user.is_admin && row.created_by != user.id {
        return err(StatusCode::FORBIDDEN, "not your share link");
    }
    match darude_platformd_lib::share_links::revoke_share_link(&state.broker, &token, &user.handle)
    {
        Ok(true) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such share link"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// POST /api/instances/:id/restart — a REAL restart: stop the grain, then
/// start it. A bare `StartInstance` is a no-op on a running grain
/// (`start_instance` returns early on Ready/Starting), so the "restart"
/// button used to silently do nothing on a live grain — this cycles it
/// (via `restart_instance`, which sends Stop then Start; the command loop
/// awaits the stop inline before the relaunch). To merely wake a
/// hibernated grain without disturbing a running one, use `/wake`.
async fn route_api_instance_restart(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    if state.supervisor_tx.is_none() {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    }
    restart_instance(&state, &instance_id);
    json(StatusCode::OK, serde_json::json!({ "ok": true, "id": instance_id }))
}

/// POST /api/instances/:id/wake — ensure the grain is running: start it if
/// down, no-op if already up. The idempotent "boot a hibernated grain"
/// path (the grain view kicks this when framing a not-yet-ready grain);
/// unlike `/restart`, it never disturbs a running grain.
async fn route_api_instance_wake(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    if let Some(tx) = &state.supervisor_tx {
        let _ =
            tx.send(darude_platformd_lib::state::SupervisorCmd::StartInstance(instance_id.clone()));
        json(StatusCode::OK, serde_json::json!({ "ok": true, "id": instance_id }))
    } else {
        err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running")
    }
}

#[derive(Deserialize)]
struct RenamePayload {
    name: String,
}

/// POST /api/instances/:id/rename — change a grain's display name.
/// Owner-or-admin gated (same as restart/share). Writes the durable
/// DB record and refreshes the read snapshot so the new name shows
/// immediately.
async fn route_api_instance_rename(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    Json(body): Json<RenamePayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    let name = body.name.trim();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name required");
    }
    if name.chars().count() > 100 {
        return err(StatusCode::BAD_REQUEST, "name too long (max 100)");
    }
    if let Err(e) = darude_platformd_lib::install::rename_instance(&state.db, &instance_id, name) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.snapshot.rename(&instance_id, name);
    json(StatusCode::OK, serde_json::json!({ "ok": true, "id": instance_id, "name": name }))
}

// Owner-or-admin gate shared by the stop/delete/restart/rename
// endpoints (require_instance_manager, defined with the instance
// routes). Returns the session user on success, or an error Response
// to short-circuit with.

/// POST /api/instances/:id/stop — terminate the running process
/// (reversible; the grain stays installed and can be restarted).
async fn route_api_instance_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    if let Some(tx) = &state.supervisor_tx {
        let _ =
            tx.send(darude_platformd_lib::state::SupervisorCmd::StopInstance(instance_id.clone()));
        json(StatusCode::OK, serde_json::json!({ "ok": true, "id": instance_id }))
    } else {
        err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running")
    }
}

/// DELETE /api/instances/:id — permanently delete the grain (process,
/// capabilities, control rows, on-disk state) and the subtree nested
/// under it: a package's cluster grains and anything they spawned.
/// Irreversible. The manager check on the named grain covers the
/// descendants too — access already derives down the same `parent_id`
/// tree (`owners::check_app_access_full`).
async fn route_api_instance_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::DeleteInstance {
            instance_id: instance_id.clone(),
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        Ok(Ok(())) => json(StatusCode::OK, serde_json::json!({ "ok": true, "id": instance_id })),
        Ok(Err(msg)) => err(StatusCode::INTERNAL_SERVER_ERROR, &msg),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

async fn route_api_users_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateUserPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let new_user = match create_user(
        &state.db,
        &body.handle,
        &body.display_name,
        &body.password,
        body.is_admin,
    ) {
        Ok(u) => u,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    json(StatusCode::OK, sanitize_user(&new_user, None))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UdpChange {
    instance_id: String,
    slot: String,
    grant: bool,
}

async fn route_admin_udp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UdpChange>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let Some(tx) = &state.supervisor_tx else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor offline");
    };
    let (respond, rx) = tokio::sync::oneshot::channel();
    let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::SetUdp {
        instance_id: body.instance_id.clone(),
        slot: body.slot.clone(),
        grant: body.grant,
        respond,
    });
    match rx.await {
        Ok(Ok(port)) => {
            tracing::info!(actor=%user.id,instance=%body.instance_id,slot=%body.slot,grant=body.grant,"UDP permission changed");
            json(StatusCode::OK, serde_json::json!({"port":port,"restartRequired":body.grant}))
        }
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e),
        Err(_) => err(StatusCode::SERVICE_UNAVAILABLE, "supervisor offline"),
    }
}

// --- admin: isolation tiers (the host-kernel sandbox whitelist) --------
//
// Default isolation is gVisor; an admin opts a package's *content digest*
// into the privileged host-kernel tier. See
// docs/isolation-tiers.md. Admin-only; keyed on digest (never name).

/// GET /api/admin/isolation — packages with their digest + current grant,
/// the server's default-isolation mode, and the privileged-package count.
async fn route_api_admin_isolation_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let rows: Vec<(String, Option<String>, i64, Option<String>)> = match state.db.with(|c| {
        let mut stmt = c.prepare(
            // Every app's current release, plus any older one that still
            // holds a grant: a grain may be running it, or roll back to it.
            "SELECT p.id, p.content_digest, p.created_at, NULL FROM app_packages p
             UNION ALL
             SELECT r.package_id, r.digest, r.created_at, r.version
             FROM app_releases r JOIN app_packages p ON p.id = r.package_id
             WHERE r.id != p.current_release_id AND EXISTS (
               SELECT 1 FROM privileged_isolation g
               WHERE g.content_digest = r.digest AND g.revoked_at IS NULL)
             ORDER BY 3 ASC",
        )?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        it.collect::<Result<Vec<_>, _>>()
    }) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let default_gvisor =
        darude_sandbox::gvisor_default(std::env::var("DARUDE_DEFAULT_ISOLATION").ok().as_deref());
    let mut packages = Vec::new();
    let mut privileged_count = 0;
    for (id, digest, created_at, older_version) in rows {
        let manifest =
            darude_platformd_lib::rpc::offer::read_manifest_for_package(&state.db, &id).ok();
        let name = match &manifest {
            Some(m) => {
                if m.name.is_empty() {
                    m.id.clone()
                } else {
                    m.name.clone()
                }
            }
            None => id.clone(),
        };
        let granted = digest
            .as_deref()
            .and_then(|d| state.broker.privileged_tier_for_digest(Some(d)).ok().flatten());
        if granted.is_some() {
            privileged_count += 1;
        }
        packages.push(serde_json::json!({
            "packageId": id,
            "name": name,
            // Set on a superseded release; null on the current one.
            "olderVersion": older_version,
            "contentDigest": digest,
            "grantedTier": granted,
            "createdAt": created_at,
        }));
    }
    json(
        StatusCode::OK,
        serde_json::json!({
            "defaultIsolation": if default_gvisor { "gvisor" } else { "host-kernel" },
            "privilegedCount": privileged_count,
            "packages": packages,
        }),
    )
}

#[derive(Deserialize)]
struct IsolationGrantPayload {
    #[serde(rename = "contentDigest")]
    content_digest: String,
    tier: String,
    #[serde(default)]
    reason: String,
}

/// POST /api/admin/isolation/grant — opt a digest into a privileged tier.
async fn route_api_admin_isolation_grant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<IsolationGrantPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    // 'host-kernel' is the tier; 'bwrap'/'compose' are legacy spellings of the
    // same thing (TrustClass::from_grant maps all three), still accepted so
    // old scripts keep working.
    if body.tier != "host-kernel" && body.tier != "bwrap" && body.tier != "compose" {
        return err(StatusCode::BAD_REQUEST, "tier must be 'host-kernel'");
    }
    if body.content_digest.is_empty() {
        return err(StatusCode::BAD_REQUEST, "contentDigest required");
    }
    match state.broker.grant_privileged_isolation(
        &body.content_digest,
        &body.tier,
        &body.reason,
        &user.id,
    ) {
        Ok(id) => json(StatusCode::OK, serde_json::json!({ "id": id })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct IsolationRevokePayload {
    #[serde(rename = "contentDigest")]
    content_digest: String,
}

/// POST /api/admin/isolation/revoke — drop a digest back to gVisor.
async fn route_api_admin_isolation_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<IsolationRevokePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    match state.broker.revoke_privileged_isolation(&body.content_digest, &user.id) {
        Ok(n) => json(StatusCode::OK, serde_json::json!({ "revoked": n })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// --- egress: the per-grain view + the admin LAN whitelist ---------------
//
// Per-grain egress (the mode, the domain ledger, approve/block) is the
// grain OWNER's authority — the same rule as every other per-instance
// owner action — so the egress view is available to every user, scoped
// to the instances they manage; admins see all. The one admin-only
// power in here is the private-egress (LAN) grant: the proxy refuses
// private-range targets no matter what a manifest allowlists — a
// manifest is author/installer-controlled, so "any user installs an
// app" must never become "any user reaches the LAN" — and by the same
// logic "owns a grain" must not either. Owners still SEE grants on
// their instances (transparency about what an admin opened), but
// grant/revoke stays admin. See docs/private-egress.md and
// docs/egress-ledger.md.

/// GET /api/egress — the caller's egress view: their egress-capable
/// instances (with modes), those instances' domain ledgers, and any
/// private-egress grants on them. Admins see every instance.
async fn route_api_egress_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let rows: Vec<(String, String, String)> = match state.db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT id, package_id, name FROM app_instances
             WHERE deleted_at IS NULL ORDER BY created_at ASC",
        )?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        it.collect::<Result<Vec<_>, _>>()
    }) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // Ownership scope: everything below — pickers, ledger, grants — is
    // filtered through this set, so a non-admin never sees another
    // user's instances, names, or contacted domains.
    let manages = |instance_id: &str| {
        user.is_admin
            || darude_platformd_lib::owners::get_owner(&state.db, instance_id)
                .ok()
                .flatten()
                .as_deref()
                == Some(&user.id)
    };
    let mut instance_names: HashMap<String, String> = HashMap::new();
    let mut instances = Vec::new();
    // Grains that PROVIDE egress (manifest `egress_provider`) — the
    // "route through…" picker's options.
    let mut providers = Vec::new();
    for (id, package_id, name) in rows {
        if !manages(&id) {
            continue;
        }
        instance_names.insert(id.clone(), name.clone());
        // Only egress-capable grains have an egress surface; keep the
        // pickers to those.
        let Ok(manifest) =
            darude_platformd_lib::rpc::offer::read_manifest_for_package(&state.db, &package_id)
        else {
            continue;
        };
        if manifest.grain.egress_provider {
            providers.push(serde_json::json!({
                "instanceId": id,
                "name": name,
                "appId": manifest.id,
            }));
        }
        if !darude_platformd_lib::manifest::grain_egress(&manifest.grain) {
            continue;
        }
        // The grain's egress CAPABILITY (docs/egress-caps.md) — the only
        // thing the proxy consults. `scope: null` means any host; an
        // absent capability (`hasCap: false`) means no egress at all,
        // which is what a severed cap leaves behind.
        let (has_cap, scope) = match state.broker.egress_authority(&id) {
            Ok(Some(darude_broker::EgressScope::Any)) => (true, serde_json::Value::Null),
            Ok(Some(darude_broker::EgressScope::Hosts(h))) => (true, serde_json::json!(h)),
            _ => (false, serde_json::Value::Null),
        };
        instances.push(serde_json::json!({
            "instanceId": id,
            "name": name,
            "appId": manifest.id,
            "mode": state.broker.egress_mode(&id).unwrap_or_else(|_| "auto".into()),
            "hasCap": has_cap,
            "scope": scope,
            // The transport grain this grain's egress rides, derived from
            // its capabilities' reach (None = the platform's own network).
            "route": state
                .broker
                .egress_transports_for(&id)
                .unwrap_or_default()
                .into_iter()
                .next(),
        }));
    }
    // The "routed through" table, now derived from egress capabilities
    // rather than a side table: a consumer is routed exactly when it holds
    // a capability whose reach names a transport grain.
    let mut routes: Vec<serde_json::Value> = Vec::new();
    for consumer_id in instance_names.keys() {
        for provider_id in state.broker.egress_transports_for(consumer_id).unwrap_or_default() {
            routes.push(serde_json::json!({
                "consumerId": consumer_id,
                "consumerName": instance_names.get(consumer_id),
                "providerId": provider_id,
                "providerName": instance_names.get(&provider_id),
            }));
        }
    }
    // LAN grants, now derived from `reach: lan` capabilities rather than
    // the superseded private_egress table. Owners see grants touching
    // their grains (transparency); only admins grant/revoke.
    let mut grants: Vec<serde_json::Value> = Vec::new();
    for instance_id in instance_names.keys() {
        for (cap_id, scope, reach) in state.broker.held_egress_caps(instance_id).unwrap_or_default()
        {
            if reach != "lan" {
                continue;
            }
            let hosts = match scope {
                darude_broker::EgressScope::Any => vec!["(any)".to_string()],
                darude_broker::EgressScope::Hosts(h) => h,
            };
            for host in hosts {
                grants.push(serde_json::json!({
                    "id": cap_id,
                    "instanceId": instance_id,
                    "instanceName": instance_names.get(instance_id),
                    "host": host,
                }));
            }
        }
    }
    // The domain ledger: every host each grain has contacted (allowed
    // or denied), plus any admin blocks — the proxy's TOFU record.
    let domains = match state.broker.list_egress_domains() {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let domains: Vec<_> = domains
        .into_iter()
        // Ownership scope again; admins keep rows on deleted instances.
        .filter(|d| user.is_admin || instance_names.contains_key(&d.instance_id))
        .map(|d| {
            // "pending" only in prompt mode — a stale pending stamp on
            // an auto-mode grain is inert and shouldn't read as a
            // question waiting on anyone.
            let prompt =
                state.broker.egress_mode(&d.instance_id).map(|m| m == "prompt").unwrap_or(false);
            serde_json::json!({
                "instanceId": d.instance_id,
                "instanceName": instance_names.get(&d.instance_id),
                "host": d.host,
                "firstSeen": d.first_seen,
                "lastSeen": d.last_seen,
                "okCount": d.ok_count,
                "deniedCount": d.denied_count,
                "blocked": d.blocked_at.is_some(),
                "blockedBy": d.blocked_by,
                "approved": d.approved_at.is_some(),
                "approvedBy": d.approved_by,
                "pending": prompt
                    && d.pending_at.is_some()
                    && d.approved_at.is_none()
                    && d.blocked_at.is_none(),
            })
        })
        .collect();
    // The caller's own egress root — the account-wide ceiling every grain
    // of theirs is attenuated under. `null` = any host.
    let root_scope = darude_platformd_lib::users::user_egress_root_cap_id(&state.db, &user.id)
        .ok()
        .flatten()
        .and_then(|root| state.broker.effective_egress_scope(&root).ok().flatten())
        .map(|(scope, _)| match scope {
            darude_broker::EgressScope::Any => serde_json::Value::Null,
            darude_broker::EgressScope::Hosts(h) => serde_json::json!(h),
        })
        .unwrap_or(serde_json::Value::Null);
    json(
        StatusCode::OK,
        serde_json::json!({
            "grants": grants,
            "instances": instances,
            "domains": domains,
            "providers": providers,
            "routes": routes,
            "rootScope": root_scope,
        }),
    )
}

#[derive(Deserialize)]
struct EgressGrantPayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    host: String,
    #[serde(default)]
    reason: String,
}

/// POST /api/admin/egress/grant — authorize an instance to reach one
/// private IP literal.
async fn route_api_admin_egress_grant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressGrantPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    // Grants name a private-range IP literal, nothing else — names
    // would re-open rebinding, public hosts belong in the manifest,
    // and loopback/metadata are never grantable.
    if let Err(reason) = darude_platformd_lib::egress::private_egress_grantable(&body.host) {
        return err(StatusCode::BAD_REQUEST, reason);
    }
    // Store the canonical literal so the proxy's exact-match comparison
    // can't be defeated by formatting ("[fc00::1]" vs "fc00::1").
    let host = body
        .host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| body.host.trim().to_string());
    // The grant must reference a real, live instance.
    let exists: bool = match state.db.with(|c| -> Result<bool> {
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![body.instance_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !exists {
        return err(StatusCode::NOT_FOUND, "no such instance");
    }
    // A LAN grant is an ordinary egress CAPABILITY with `reach: lan`
    // (docs/egress-caps.md): scoped to the literal, rooted under the
    // granting admin's LAN root, severable from the capabilities tab. The
    // admin gate stays exactly where it was — owning a grain must never
    // become a path onto the LAN, and only an operator decides otherwise.
    //
    // A grain holds ONE capability, so this replaces its existing one,
    // carrying the hosts it already had across: `reach: lan` is the
    // platform's own dial with private ranges unlocked for explicitly
    // named literals, so the grain keeps reaching everything it did plus
    // this address.
    let current = state.broker.egress_cap_for(&body.instance_id).unwrap_or(None);
    if current
        .as_ref()
        .map(|(_, scope, reach)| reach == "lan" && scope.contains_host(&host))
        .unwrap_or(false)
    {
        return err(StatusCode::CONFLICT, "already granted");
    }
    let carried = match current.map(|(_, scope, _)| scope) {
        Some(darude_broker::EgressScope::Hosts(h)) => h,
        // An any-host grain narrows to "any public host it could already
        // reach" is not expressible, so carry nothing and let the admin
        // name what it needs. Rare: an any-host grain wanting one LAN box.
        _ => Vec::new(),
    };
    let mut hosts = carried;
    hosts.push(host.clone());
    let minted =
        darude_platformd_lib::users::ensure_lan_egress_root(&state.broker, &state.db, &user.id)
            .and_then(|root| {
                // Widen the admin's own LAN root to cover this host before
                // attenuating under it — the root starts empty so it never
                // grants more than was asked for.
                if let Some((root_scope, _)) = state.broker.effective_egress_scope(&root)? {
                    let widened =
                        root_scope.union(&darude_broker::EgressScope::Hosts(hosts.clone()));
                    state.broker.set_egress_scope(&root, &widened)?;
                }
                state.broker.replace_egress_cap(
                    &root,
                    &body.instance_id,
                    &darude_broker::EgressScope::Hosts(hosts),
                    Some("lan"),
                )
            });
    match minted {
        Ok(id) => json(StatusCode::OK, serde_json::json!({ "id": id })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EgressRevokePayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    /// Omit to revoke every host granted to the instance.
    #[serde(default)]
    host: Option<String>,
}

/// POST /api/admin/egress/revoke — shut the LAN again. Applies to the
/// instance's next proxied connection; no restart needed.
async fn route_api_admin_egress_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressRevokePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    // Sever the LAN capabilities — all of them, or just the one naming
    // `host`. Applies to the instance's next connection, since the proxy
    // resolves authority per connection.
    let caps: Vec<String> = state
        .broker
        .held_egress_caps(&body.instance_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, scope, reach)| {
            reach == "lan" && body.host.as_deref().map(|h| scope.contains_host(h)).unwrap_or(true)
        })
        .map(|(id, _, _)| id)
        .collect();
    let n = caps.len();
    for cap in caps {
        if let Err(e) = state.broker.sever(&cap, "LAN egress revoked") {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    json(StatusCode::OK, serde_json::json!({ "revoked": n }))
}

#[derive(Deserialize)]
struct EgressDomainPayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    host: String,
}

/// POST /api/egress/block — owner/admin blocks one host (exact, IP
/// literal, or `*.wildcard`) for one instance: the "no" answer to a
/// prompt, and the kill switch for an already-approved host. Applies
/// to the instance's next proxied connection. Works pre-emptively: the
/// host need not have been contacted yet.
async fn route_api_egress_block(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressDomainPayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.instance_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    let host = body.host.trim();
    if host.is_empty() {
        return err(StatusCode::BAD_REQUEST, "host is required");
    }
    // A pre-emptive block must reference a real, live instance; a block
    // on an already-contacted host trivially satisfies this too.
    let exists: bool = match state.db.with(|c| -> Result<bool> {
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![body.instance_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !exists {
        return err(StatusCode::NOT_FOUND, "no such instance");
    }
    match state.broker.block_egress_domain(&body.instance_id, host, &user.id) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "blocked": true })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// POST /api/egress/unblock — owner/admin lifts a block; the contact
/// history stays in the ledger.
async fn route_api_egress_unblock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressDomainPayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.instance_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    match state.broker.unblock_egress_domain(&body.instance_id, body.host.trim(), &user.id) {
        Ok(n) => json(StatusCode::OK, serde_json::json!({ "unblocked": n })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// --- egress routing (point a grain's egress at a provider grain) ---
//
// Owner-scoped, NOT admin (docs/egress-providers.md): a route names two of
// the OWNER'S OWN grains and reaches only what the provider reaches, so
// there's no shared-resource / LAN foothold that the admin gate on
// private-egress exists to prevent. The caller must manage BOTH the
// consumer and the provider. Setting/clearing a route restarts the
// consumer so the supervisor re-wires its egress data plane.

#[derive(Deserialize)]
struct EgressRoutePayload {
    #[serde(rename = "consumerId")]
    consumer_id: String,
    #[serde(rename = "providerId")]
    provider_id: String,
}

/// POST /api/egress/route — route `consumerId`'s egress through
/// `providerId` (which must be an egress provider). Owner-of-both gated.
async fn route_api_egress_route_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressRoutePayload>,
) -> Response {
    // The caller must manage both grains — it's routing their own egress
    // through their own provider.
    if let Err(resp) = require_instance_manager(&state, &headers, &body.consumer_id) {
        return resp;
    }
    if let Err(resp) = require_instance_manager(&state, &headers, &body.provider_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    if body.consumer_id == body.provider_id {
        return err(StatusCode::BAD_REQUEST, "a grain cannot route egress through itself");
    }
    // The provider must actually provide egress (manifest `egress_provider`).
    let is_provider =
        darude_platformd_lib::rpc::offer::read_manifest_for_instance(&state.db, &body.provider_id)
            .map(|m| m.grain.egress_provider)
            .unwrap_or(false);
    if !is_provider {
        return err(
            StatusCode::BAD_REQUEST,
            "providerId is not an egress provider (its manifest lacks `egress_provider: true`)",
        );
    }
    // A one-hop cycle guard (the provider's own egress already routed back
    // through the consumer); deeper cycles are the owner's to avoid.
    if state
        .broker
        .egress_transports_for(&body.provider_id)
        .unwrap_or_default()
        .iter()
        .any(|p| p == &body.consumer_id)
    {
        return err(StatusCode::BAD_REQUEST, "that would form an egress routing cycle");
    }
    // Routing is ordinary delegation (docs/egress-caps.md): the consumer
    // gets an egress CAPABILITY whose reach is the provider's network,
    // rooted under the owner's ownership of that provider grain. Sever the
    // ownership and every cap over its network dies; sever this cap and
    // just this consumer loses that network.
    //
    // This REPLACES the consumer's capability rather than adding one — a
    // grain has exactly one, so routing moves it to the transport's
    // network instead of leaving it holding both.
    let minted = darude_platformd_lib::users::ensure_transport_egress_root(
        &state.broker,
        &state.db,
        &user.id,
        &body.provider_id,
    )
    .and_then(|root| {
        state.broker.replace_egress_cap(
            &root,
            &body.consumer_id,
            &darude_broker::EgressScope::Any,
            Some("route"),
        )
    });
    if let Err(e) = minted {
        return err(StatusCode::BAD_REQUEST, e.to_string());
    }
    restart_instance(&state, &body.consumer_id);
    json(StatusCode::OK, serde_json::json!({ "routed": true }))
}

#[derive(Deserialize)]
struct EgressRouteClearPayload {
    #[serde(rename = "consumerId", alias = "instanceId")]
    consumer_id: String,
}

/// POST /api/egress/route/clear — clear a consumer's egress route (revert
/// to direct platform egress). Owner-gated on the consumer.
async fn route_api_egress_route_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressRouteClearPayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.consumer_id) {
        return resp;
    }
    // Severing the transport-reach capabilities IS un-routing. The
    // consumer's platform egress is re-granted from its manifest at the
    // next launch (ensure_instance_egress_cap), which the restart below
    // triggers.
    let caps: Vec<String> = state
        .broker
        .held_egress_caps(&body.consumer_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, _, reach)| reach.starts_with("transport:"))
        .map(|(id, _, _)| id)
        .collect();
    let n = caps.len();
    for cap in caps {
        if let Err(e) = state.broker.sever(&cap, "egress route cleared") {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    if n > 0 {
        restart_instance(&state, &body.consumer_id);
    }
    json(StatusCode::OK, serde_json::json!({ "cleared": n }))
}

/// Ask the supervisor to restart an instance so its launch-time wiring —
/// here, the egress data plane — is rebuilt. A bare `StartInstance` is a
/// no-op on a running grain (`start_instance` returns early on
/// Ready/Starting), so we must STOP then START. The command loop awaits
/// `StopInstance` inline before processing the next command, so the two
/// sends sequence correctly: the grain is fully signalled down before the
/// relaunch. Best-effort (the grain re-reads the route at its next
/// launch regardless).
fn restart_instance(state: &AppState, instance_id: &str) {
    if let Some(tx) = &state.supervisor_tx {
        let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::StopInstance(
            instance_id.to_string(),
        ));
        let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::StartInstance(
            instance_id.to_string(),
        ));
    }
}

// --- spawn ledger (owner-facing: what each grain spawns, and blocks) ---
//
// The egress-ledger surface applied to spawning (docs/spawn-policy.md):
// every package a grain asked to spawn — performed or refused — plus
// per-(grain, package) blocks. Managership is SUBTREE-derived
// (require_subtree_manager), because the spawning grains are usually
// grain-held subagents no user directly owns; the user above the tree
// is who governs it. A block placed on any instance covers everything
// beneath it in the tree — SpawnImpl walks ancestors per call.

/// GET /api/spawn — the caller's spawn-ledger view: every row on
/// instances in trees they own. Admins see all rows, including those
/// on deleted instances.
async fn route_api_spawn_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let rows = match state.broker.list_spawn_ledger() {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let manages = |instance_id: &str| {
        user.is_admin
            || darude_platformd_lib::rpc::spawner::resolve_subtree_owner(
                &state.db,
                &state.broker,
                instance_id,
            )
            .ok()
            .flatten()
            .map(|o| o.id)
            .as_deref()
                == Some(&user.id)
    };
    let name_of = |id: &str| -> Option<String> {
        state.db.with(|c| {
            c.query_row(
                "SELECT name FROM app_instances WHERE id = ?1",
                rusqlite::params![id],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
    };
    let entries: Vec<_> = rows
        .into_iter()
        .filter(|r| manages(&r.instance_id))
        .map(|r| {
            let package_name = darude_platformd_lib::rpc::offer::read_manifest_for_package(
                &state.db,
                &r.package_id,
            )
            .map(|m| m.name)
            .ok();
            serde_json::json!({
                "instanceId": r.instance_id,
                "instanceName": name_of(&r.instance_id),
                "packageId": r.package_id,
                "packageName": package_name,
                "firstAt": r.first_at,
                "lastAt": r.last_at,
                "okCount": r.ok_count,
                "deniedCount": r.denied_count,
                "blocked": r.blocked_at.is_some(),
                "blockedBy": r.blocked_by,
            })
        })
        .collect();
    json(StatusCode::OK, serde_json::json!({ "spawns": entries }))
}

#[derive(Deserialize)]
struct SpawnLedgerPayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    #[serde(rename = "packageId")]
    package_id: String,
}

/// POST /api/spawn/block — owner/admin blocks one package for one
/// instance (and, via the ancestor walk, its whole subtree). Applies
/// to the next spawn call. Works pre-emptively: the package need not
/// have been tried yet.
async fn route_api_spawn_block(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SpawnLedgerPayload>,
) -> Response {
    let user = match require_subtree_manager(&state, &headers, &body.instance_id) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    if body.package_id.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "packageId is required");
    }
    // A pre-emptive block must reference a real, live instance.
    let exists: bool = match state.db.with(|c| -> Result<bool> {
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![body.instance_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if !exists {
        return err(StatusCode::NOT_FOUND, "no such instance");
    }
    match state.broker.block_spawn_package(&body.instance_id, body.package_id.trim(), &user.id) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "blocked": true })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// POST /api/spawn/unblock — owner/admin lifts a block; the spawn
/// history stays in the ledger.
async fn route_api_spawn_unblock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SpawnLedgerPayload>,
) -> Response {
    let user = match require_subtree_manager(&state, &headers, &body.instance_id) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    match state.broker.unblock_spawn_package(&body.instance_id, body.package_id.trim(), &user.id) {
        Ok(n) => json(StatusCode::OK, serde_json::json!({ "unblocked": n })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// --- egress approvals (owner-facing: the prompt-mode consent queue) ----
//
// An instance in prompt mode parks each new any-host domain as pending
// until its OWNER decides. These endpoints are the deciding surface:
// owner-or-admin (require_instance_manager), the same authority rule as
// every other per-instance owner action. Auto mode is the identical
// flow with the approval stamped mechanically — so this queue is empty
// for auto-mode grains by construction.

/// GET /api/egress/pending — domains awaiting approval on instances the
/// caller manages (admins see all). The shell's approval card.
async fn route_api_egress_pending(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let pending = match state.broker.list_pending_egress() {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut rows = Vec::new();
    for (instance_id, host, pending_at) in pending {
        if !user.is_admin
            && darude_platformd_lib::owners::get_owner(&state.db, &instance_id)
                .ok()
                .flatten()
                .as_deref()
                != Some(&user.id)
        {
            continue;
        }
        let name: Option<String> = state
            .db
            .with(|c| -> Result<Option<String>> {
                use rusqlite::OptionalExtension;
                Ok(c.query_row(
                    "SELECT name FROM app_instances WHERE id = ?1",
                    rusqlite::params![instance_id],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .ok()
            .flatten();
        rows.push(serde_json::json!({
            "instanceId": instance_id,
            "instanceName": name,
            "host": host,
            "pendingAt": pending_at,
        }));
    }
    json(StatusCode::OK, serde_json::json!({ "pending": rows }))
}

/// POST /api/egress/approve — owner/admin lets the grain reach the
/// host; the proxy honors it on the next connection. Also usable
/// pre-emptively for a host the grain hasn't asked for yet.
async fn route_api_egress_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressDomainPayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.instance_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    let host = body.host.trim();
    if host.is_empty() {
        return err(StatusCode::BAD_REQUEST, "host is required");
    }
    match state.broker.approve_egress_domain(&body.instance_id, host, &user.id) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "approved": true })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EgressModePayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    mode: String,
}

/// POST /api/egress/mode — owner/admin sets an instance's egress mode:
/// 'auto' (first contact self-approves), 'prompt' (new domains wait on
/// the owner), or 'all' (allowed traffic goes unrecorded — the opt-out
/// for peer-swarm grains; denials still record). Applies to the next
/// connection.
async fn route_api_egress_mode(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressModePayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.instance_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    match state.broker.set_egress_mode(&body.instance_id, body.mode.trim(), &user.id) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "mode": body.mode.trim() })),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `hosts: null` = any host; `hosts: []` = nothing.
#[derive(Deserialize)]
struct EgressScopePayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
    #[serde(default)]
    hosts: Option<Vec<String>>,
}

fn scope_from_payload(hosts: Option<Vec<String>>) -> darude_broker::EgressScope {
    match hosts {
        None => darude_broker::EgressScope::Any,
        Some(h) => darude_broker::EgressScope::Hosts(
            h.into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        ),
    }
}

/// Set a grain's egress scope — the owner-facing narrow/widen.
///
/// Bounded by the owner's egress root, so a grain can be given any host
/// its owner may reach, and never more. If the grain has no capability
/// yet (never launched since the cap layer, or its cap was severed), this
/// mints a fresh one under the owner's root rather than failing — that is
/// what makes this the recovery path for a grain whose egress was cut.
async fn route_api_egress_scope(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressScopePayload>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &body.instance_id) {
        return resp;
    }
    let user = session_user(&state, &headers).expect("checked by require_instance_manager");
    let scope = scope_from_payload(body.hosts);
    // Scope the edit to the OWNER's root, not the caller's: an admin
    // acting on someone else's grain must not silently reparent that
    // grain's egress under their own authority.
    let owner = darude_platformd_lib::owners::get_owner(&state.db, &body.instance_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| user.id.clone());
    let existing = state
        .broker
        .held_egress_caps(&body.instance_id)
        .ok()
        .and_then(|v| v.into_iter().next().map(|(id, _, _)| id));
    let result =
        match existing {
            Some(cap_id) => state.broker.set_egress_scope(&cap_id, &scope).map(|_| cap_id),
            None => darude_platformd_lib::users::ensure_user_egress_root(
                &state.broker,
                &state.db,
                &owner,
            )
            .and_then(|root| {
                state.broker.attenuate_egress_cap(&root, &body.instance_id, &scope, Some("shell"))
            }),
        };
    match result {
        Ok(_) => {
            json(StatusCode::OK, serde_json::json!({ "ok": true, "instanceId": body.instance_id }))
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EgressRootScopePayload {
    #[serde(default)]
    hosts: Option<Vec<String>>,
}

/// Set the caller's OWN egress root scope — the account-wide ceiling.
///
/// Narrowing here narrows every grain derived from it at once, live
/// (effective scope is the intersection down the chain), which is the
/// account-wide equivalent of the kill switch.
async fn route_api_egress_root_scope(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EgressRootScopePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let scope = scope_from_payload(body.hosts);
    let result =
        darude_platformd_lib::users::ensure_user_egress_root(&state.broker, &state.db, &user.id)
            .and_then(|root| state.broker.set_egress_scope(&root, &scope).map(|_| root));
    match result {
        Ok(_) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SharePayload {
    handle: String,
    // Pin a selected invitation. A stale selection must never grant to
    // a replacement account or invitation that reused the username.
    #[serde(default, rename = "inviteId")]
    invite_id: Option<String>,
    #[serde(default)]
    permissions: Vec<String>,
    // The shell HTML posts {handle, permissions, tag}; e2e tests use
    // displayTag. Accept both. Same applies to share-link create.
    #[serde(default, alias = "displayTag")]
    tag: Option<String>,
    // Share *as* one of the caller's agents: the new grant chains under
    // the agent's own capability on this instance (not the caller's),
    // and permissions must be a subset of that capability's rights — so
    // the delegation is an attenuated, severable subtree of the agent's
    // authority (sever the agent's cap and everything it delegated dies
    // with it). Agents can't drive HTTP themselves; this is how their
    // owner delegates on their behalf without widening the chain.
    #[serde(default, rename = "viaAgent")]
    via_agent: Option<String>,
}

#[derive(Deserialize)]
struct ShareLinkPayload {
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default, alias = "displayTag")]
    tag: Option<String>,
    #[serde(rename = "maxUses", default)]
    max_uses: Option<i64>,
    #[serde(rename = "expiresInMs", default)]
    expires_in_ms: Option<i64>,
    #[serde(rename = "allowAnonymous", default)]
    allow_anonymous: bool,
    #[serde(rename = "allowSignup", default)]
    allow_signup: bool,
}

// A recipient can pass along at most the rights in their own grant, whether
// they send a link or share directly with another account.
fn can_delegate(
    user: &UserRow,
    access: Option<&darude_platformd_lib::owners::AccessGrant>,
    permissions: &[String],
) -> bool {
    user.is_admin || access.is_some_and(|grant| grant.can_delegate(permissions, false))
}

async fn route_share_link_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    Json(body): Json<ShareLinkPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Same rule as direct shares: anyone with access can mint a link;
    // the token cap chains under the creator's own cap so revoking
    // their access kills the link and every redemption beneath it.
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &instance_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to instance");
    }
    if body.max_uses.is_some_and(|v| v < 1)
        || body.expires_in_ms.is_some_and(|v| v < 1 || now_millis().checked_add(v).is_none())
    {
        return err(
            StatusCode::BAD_REQUEST,
            "Enter a positive use limit and lifetime, or omit them.",
        );
    }
    if body.permissions.iter().any(|p| p == "owner") {
        return err(StatusCode::BAD_REQUEST, "Ownership cannot be shared by link.");
    }
    if !can_delegate(&user, access.as_ref(), &body.permissions) {
        return err(StatusCode::FORBIDDEN, "You can only share permissions you have.");
    }
    if state
        .snapshot
        .get(&instance_id)
        .is_some_and(|s| !http_route_allows(&body.permissions, &s.http_require))
    {
        return err(StatusCode::BAD_REQUEST, "Select a permission that opens this grain.");
    }
    let (token, _cap_id) = match darude_platformd_lib::share_links::create_share_link(
        &state.broker,
        &darude_platformd_lib::share_links::CreateShareLinkOpts {
            creator_user_id: user.id.clone(),
            instance_id: instance_id.clone(),
            permissions: body.permissions.clone(),
            display_tag: body.tag.clone(),
            expires_in_ms: body.expires_in_ms,
            max_uses: body.max_uses,
            allow_anonymous: body.allow_anonymous,
            allow_signup: body.allow_signup,
            parent_cap_id: access.and_then(|a| a.cap_id),
        },
    ) {
        Ok(v) => v,
        Err(e) if e.is::<darude_platformd_lib::share_links::policy::Restricted>() => {
            return err(StatusCode::FORBIDDEN, e.to_string());
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    sharing::private(json(
        StatusCode::OK,
        serde_json::json!({
            "ok": true,
            "token": token,
            "url": format!("/shared/{token}"),
        }),
    ))
}

async fn route_share_instance(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    Json(body): Json<SharePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Anyone with access (owner OR share-granted) can pass it on —
    // same rule as powerbox offers. The new grant chains under the
    // caller's own cap, so revoking the caller's access transitively
    // severs everything they shared onward. Admin without a cap row
    // shares unparented (a fresh root in the delegation tree).
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &instance_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to instance");
    }
    if body.via_agent.is_none() && !can_delegate(&user, access.as_ref(), &body.permissions) {
        return err(StatusCode::FORBIDDEN, "You can only share permissions you have.");
    }
    // Where the new grant chains: under the caller's own access cap by
    // default, or — viaAgent — under the named agent's cap on this
    // instance, with permissions capped to a subset of that cap's
    // rights. Either way the parent's sever cascades to this share.
    let (parent_id, offerer_handle) = match share_parent_for(
        &state,
        &user,
        &instance_id,
        body.via_agent.as_deref(),
        &body.permissions,
        access.and_then(|a| a.cap_id),
    ) {
        Ok(v) => v,
        Err((code, msg)) => return err(code, &msg),
    };
    let target = match get_user_by_handle(&state.db, &body.handle) {
        Ok(Some(u)) if body.invite_id.is_none() => u,
        Ok(_) => {
            use darude_platformd_lib::users::invites::shares::{queue, NewShare};
            let share = NewShare {
                handle: &body.handle,
                invite_id: body.invite_id.as_deref(),
                instance_id: &instance_id,
                parent_id: parent_id.as_deref(),
                offerer: &offerer_handle,
                permissions: &body.permissions,
                tag: body.tag.as_deref(),
            };
            return sharing::private(match queue(&state.db, &user, share) {
                Ok(Some(id)) => json(StatusCode::OK, serde_json::json!({
                    "ok": true, "pending": true, "pendingShareId": id,
                })),
                Ok(None) if body.invite_id.is_some() => err(StatusCode::CONFLICT,
                    "This invitation is no longer pending. Reopen Share & access to check the recipient."),
                Ok(None) => err(StatusCode::BAD_REQUEST, "no such user"),
                Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t save the pending share."),
            });
        }
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t look up the recipient."),
    };
    if target.is_anonymous {
        return err(StatusCode::FORBIDDEN, "Use a guest link to share with a guest.");
    }
    if target.is_agent() {
        match darude_platformd_lib::users::user_root_cap_id(&state.db, &target.id) {
            Ok(Some(root)) if !state.broker.is_severed(&root) => {}
            _ => return err(StatusCode::BAD_REQUEST, "agent is unavailable or suspended"),
        }
    }
    use darude_broker::GrantParams;
    let cap_id = match state.broker.grant_capability(&GrantParams {
        subject_id: target.id.clone(),
        object_id: instance_id.clone(),
        rights: body.permissions.clone(),
        parent_id,
        logical: None,
        display_tag: body.tag.clone(),
        offerer_username: Some(offerer_handle),
        offer_label: None,
        offer_interface: None,
    }) {
        Ok(id) => id,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // Sharing to an agent isn't just a row — the agent's bound grains
    // receive the cap immediately (powerbox delivery chained under
    // this share, attributed to the agent), so "share to @agent" and
    // "the agent can now use it" are one operation.
    let mut delivered = 0usize;
    let mut delivery_errors: Vec<String> = Vec::new();
    if target.is_agent() {
        let bound = darude_platformd_lib::users::bound_grains_for_agent(
            &state.broker,
            &state.db,
            &target.id,
        )
        .unwrap_or_default();
        for (grain, _) in bound {
            if grain == instance_id {
                continue;
            }
            let rights = delivery_rights_for(&state.db, &instance_id, &body.permissions);
            match deliver_to_bound_grain(
                &state,
                &grain,
                &instance_id,
                Some(cap_id.clone()),
                &target.handle,
                rights,
            )
            .await
            {
                Ok(()) => delivered += 1,
                Err(e) => delivery_errors.push(format!("{grain}: {e}")),
            }
        }
    }
    json(
        StatusCode::OK,
        serde_json::json!({
            "ok": true,
            "capabilityId": cap_id,
            "delivered": delivered,
            "deliveryErrors": delivery_errors,
        }),
    )
}

// --- agent service accounts ---------------------------------------------
//
// Create/list/suspend agent principals (users.kind = 'agent'). Sharing
// a grain WITH a service account is not here — it's the ordinary
// /api/instances/:id/share endpoint, by handle, same as a human. That
// is the point: one share operation for any principal kind; only the
// rooting differs (an agent's root cap is interior to its owner's).

#[derive(serde::Deserialize)]
struct ServiceAccountPayload {
    handle: String,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
}

async fn route_api_service_accounts_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ServiceAccountPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if user.is_anonymous {
        return err(StatusCode::FORBIDDEN, "anonymous users cannot create service accounts");
    }
    let display = body.display_name.clone().unwrap_or_else(|| body.handle.clone());
    match darude_platformd_lib::users::create_service_account(
        &state.broker,
        &user.id,
        &body.handle,
        &display,
    ) {
        Ok(sa) => json(
            StatusCode::OK,
            serde_json::json!({ "ok": true, "serviceAccount": sanitize_user(&sa, None) }),
        ),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn route_api_service_accounts_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let owner = if user.is_admin { None } else { Some(user.id.as_str()) };
    let rows = match darude_platformd_lib::users::list_service_accounts(&state.db, owner) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let out: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(u, root_cap_id)| {
            let owner_id =
                darude_platformd_lib::users::service_account_owner(&state.db, &u.id).ok().flatten();
            let bound: Vec<serde_json::Value> =
                darude_platformd_lib::users::bound_grains_for_agent(&state.broker, &state.db, &u.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(instance_id, cap_id)| {
                        serde_json::json!({ "instance_id": instance_id, "cap_id": cap_id })
                    })
                    .collect();
            // Real avatar_updated_at, not None: agents can carry an
            // owner-uploaded avatar (route_api_service_account_avatar_put)
            // and the tab both gates the <img> and cache-busts on it.
            let av =
                darude_platformd_lib::users::get_avatar_updated_at(&state.db, &u.id).ok().flatten();
            let mut v = sanitize_user(&u, av);
            v["root_cap_id"] = serde_json::json!(root_cap_id);
            v["suspended"] = serde_json::json!(state.broker.is_severed(&root_cap_id));
            v["owner_id"] = serde_json::json!(owner_id);
            v["bound"] = serde_json::json!(bound);
            v["grain_grants"] =
                serde_json::json!(agent_grant_ids(&state, &u.id).unwrap_or_default());
            v
        })
        .collect();
    json(StatusCode::OK, out)
}

/// Resolve + authorize a service-account mutation: the target must be
/// an agent, and the caller its owner or an admin.
fn authorize_sa_action(
    state: &AppState,
    user: &darude_platformd_lib::users::UserRow,
    sa_id: &str,
) -> Result<darude_platformd_lib::users::UserRow, Response> {
    let target = match darude_platformd_lib::users::get_user_by_id(&state.db, sa_id) {
        Ok(Some(u)) => u,
        _ => return Err(err(StatusCode::NOT_FOUND, "no such service account")),
    };
    if !target.is_agent() {
        return Err(err(StatusCode::BAD_REQUEST, "not a service account"));
    }
    let owner = darude_platformd_lib::users::service_account_owner(&state.db, sa_id).ok().flatten();
    if owner.as_deref() != Some(user.id.as_str()) && !user.is_admin {
        return Err(err(StatusCode::FORBIDDEN, "not your service account"));
    }
    Ok(target)
}

async fn route_api_service_account_suspend(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(sa_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(resp) = authorize_sa_action(&state, &user, &sa_id) {
        return resp;
    }
    if let Err(e) = darude_platformd_lib::users::suspend_user(&state.broker, &state.db, &sa_id) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

// Only ordinary direct shares on live grains may be relinquished here.
// Ownership, account roots, other principals' grants and infrastructure
// capabilities remain outside this endpoint, even for an administrator.
fn agent_grant_ids(state: &AppState, agent_id: &str) -> Result<Vec<String>> {
    Ok(darude_platformd_lib::users::agent_instance_shares(&state.broker, &state.db, agent_id)?
        .into_iter()
        .filter(|cap| cap.logical.is_none())
        .map(|cap| cap.id)
        .collect())
}

async fn route_api_service_account_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((agent_id, grant_id)): axum::extract::Path<(String, String)>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(resp) = authorize_sa_action(&state, &user, &agent_id) {
        return resp;
    }
    match agent_grant_ids(&state, &agent_id) {
        Ok(ids) if ids.contains(&grant_id) => {}
        Ok(_) => return err(StatusCode::NOT_FOUND, "no active grain grant for this agent"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    match state.broker.sever(&grant_id, &format!("agent access revoked by {}", user.handle)) {
        Ok(_) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// --- embodiment: bind a grain to act as a service account ---------------

#[derive(serde::Deserialize)]
struct BindPayload {
    #[serde(rename = "instanceId")]
    instance_id: String,
}

/// Resolve where a share chains and who it's attributed to. Default:
/// under the caller's own access cap, offered by the caller. viaAgent:
/// under the named agent's live cap on this instance, offered as the
/// agent — permissions must be a subset of that cap's rights, so a
/// delegation can only attenuate the agent's authority, never widen
/// it, and severing the agent's cap kills the delegation transitively.
/// The caller must own the agent (or be admin); agents can't drive
/// HTTP themselves, so this is how an owner delegates on their behalf.
fn share_parent_for(
    state: &AppState,
    user: &darude_platformd_lib::users::UserRow,
    instance_id: &str,
    via_agent: Option<&str>,
    permissions: &[String],
    caller_parent: Option<String>,
) -> Result<(Option<String>, String), (StatusCode, String)> {
    let Some(via) = via_agent else {
        return Ok((caller_parent, user.handle.clone()));
    };
    let via = via.trim_start_matches('@');
    let agent = match darude_platformd_lib::users::get_user_by_handle(&state.db, via) {
        Ok(Some(u)) if u.is_agent() => u,
        Ok(Some(_)) => {
            return Err((StatusCode::BAD_REQUEST, "viaAgent is not a service account".into()))
        }
        _ => return Err((StatusCode::BAD_REQUEST, "no such agent".into())),
    };
    let owner =
        darude_platformd_lib::users::service_account_owner(&state.db, &agent.id).ok().flatten();
    if owner.as_deref() != Some(user.id.as_str()) && !user.is_admin {
        return Err((StatusCode::FORBIDDEN, "not your service account".into()));
    }
    let held =
        darude_platformd_lib::users::agent_instance_shares(&state.broker, &state.db, &agent.id)
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.object_id == instance_id);
    let Some(held) = held else {
        return Err((StatusCode::FORBIDDEN, "agent holds no capability on this instance".into()));
    };
    let held_rights: Vec<String> = serde_json::from_str(&held.rights_json).unwrap_or_default();
    if let Some(missing) = permissions.iter().find(|p| !held_rights.iter().any(|r| &r == p)) {
        return Err((
            StatusCode::FORBIDDEN,
            format!("permission `{missing}` exceeds the delegating agent's grant"),
        ));
    }
    Ok((Some(held.id), agent.handle.clone()))
}

/// The rights an agent-share delivery carries: the share's permissions
/// intersected with the source grain's declared rights. Share rights and
/// grain rights are one vocabulary now, so this lands cleanly — a
/// read-only share yields a read-only delivered cap. Returns None only
/// when the grain declares no rights (a pure provider/tool: the cap is
/// all-or-nothing, so deliver the interface's full authority).
fn delivery_rights_for(
    db: &darude_broker::Db,
    source_instance: &str,
    share_perms: &[String],
) -> Option<Vec<String>> {
    let manifest =
        darude_platformd_lib::rpc::offer::read_manifest_for_instance(db, source_instance).ok()?;
    let grain = &manifest.grain;
    let declared = darude_platformd_lib::manifest::grain_declared_roles(grain);
    if declared.is_empty() {
        return None;
    }
    Some(declared.into_iter().filter(|r| share_perms.iter().any(|p| p == r)).collect())
}

/// Deliver a cap the agent holds to one of its bound grains via the
/// powerbox machinery. The introduction chains under the agent's own
/// share cap (severing the agent's share kills the delivery,
/// transitively) and carries the agent's handle as the offering
/// principal — the source grain sees the AGENT acting, not the human
/// who created it: actor and authority finally split.
async fn deliver_to_bound_grain(
    state: &AppState,
    target_grain: &str,
    source_instance: &str,
    parent_cap: Option<String>,
    agent_handle: &str,
    rights: Option<Vec<String>>,
) -> Result<(), String> {
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return Err("supervisor not running".into());
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    tx.send(darude_platformd_lib::state::SupervisorCmd::OfferCap {
        target: target_grain.to_string(),
        source: source_instance.to_string(),
        // Default interface (the source's primary). Rights come from
        // delivery_rights_for: the share's permissions where they land
        // in the interface's declared vocabulary, else the legacy full
        // declared set. Either way the whole delivery stays severable
        // via the agent's share cap.
        interface: None,
        // Auto-route to a matching slot or a durable grant the chat
        // discovers through Self.held(). The agent isn't picking a slot.
        slot: None,
        label: None,
        parent_id: parent_cap,
        offerer_username: Some(agent_handle.to_string()),
        rights,
        respond: resp_tx,
    })
    .map_err(|_| "supervisor channel closed".to_string())?;
    match resp_rx.await {
        Ok(r) => r,
        Err(_) => Err("supervisor dropped".into()),
    }
}

async fn route_api_service_account_bind(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(sa_id): axum::extract::Path<String>,
    Json(body): Json<BindPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let target = match authorize_sa_action(&state, &user, &sa_id) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    // The caller must hold the grain they're binding.
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &body.instance_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to instance");
    }
    // Keep the picker and the server's receiving-shape check in sync.
    let accepts =
        darude_platformd_lib::rpc::offer::read_manifest_for_instance(&state.db, &body.instance_id)
            .is_ok_and(|manifest| {
                let (tools, slots) = darude_platformd_lib::reqctx::agent_receiver(
                    &state,
                    &body.instance_id,
                    &manifest.grain,
                );
                tools || !slots.is_empty()
            });
    if !accepts {
        return err(StatusCode::BAD_REQUEST, "this grain cannot receive the agent’s permissions");
    }
    let cap_id = match darude_platformd_lib::users::bind_agent_grain(
        &state.broker,
        &state.db,
        &sa_id,
        &body.instance_id,
    ) {
        Ok(id) => id,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    // Deliver everything the agent already holds (best-effort; the
    // share route covers future grants).
    let mut delivered = 0usize;
    let mut errors: Vec<String> = Vec::new();
    if let Ok(shares) =
        darude_platformd_lib::users::agent_instance_shares(&state.broker, &state.db, &sa_id)
    {
        for s in shares {
            if s.object_id == body.instance_id {
                continue;
            }
            let perms: Vec<String> = serde_json::from_str(&s.rights_json).unwrap_or_default();
            let rights = delivery_rights_for(&state.db, &s.object_id, &perms);
            match deliver_to_bound_grain(
                &state,
                &body.instance_id,
                &s.object_id,
                Some(s.id.clone()),
                &target.handle,
                rights,
            )
            .await
            {
                Ok(()) => delivered += 1,
                Err(e) => errors.push(format!("{}: {e}", s.object_id)),
            }
        }
    }
    json(
        StatusCode::OK,
        serde_json::json!({ "ok": true, "capId": cap_id, "delivered": delivered, "errors": errors }),
    )
}

async fn route_api_service_account_unbind(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(sa_id): axum::extract::Path<String>,
    Json(body): Json<BindPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if let Err(resp) = authorize_sa_action(&state, &user, &sa_id) {
        return resp;
    }
    match darude_platformd_lib::users::unbind_agent_grain(
        &state.broker,
        &state.db,
        &sa_id,
        &body.instance_id,
    ) {
        Ok(true) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Ok(false) => err(StatusCode::NOT_FOUND, "grain is not bound to this agent"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn is_owner(state: &AppState, user_id: &str, instance_id: &str) -> bool {
    darude_platformd_lib::owners::get_owner(&state.db, instance_id).ok().flatten().as_deref()
        == Some(user_id)
}

/// GET /api/instances/:id/profile — the grain principal's persona
/// row, owner-visible (docs/grain-abi-v2.md "Agents under v2": the
/// owner manages the agent from the shell's principal page without
/// entering any grain's UI). `persona` is the owner's field; `notes`
/// is the agent's own, shown read-only here.
async fn route_api_instance_profile_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin && !is_owner(&state, &user.id, &instance_id) {
        return err(StatusCode::FORBIDDEN, "not the owner");
    }
    match state.broker.principal_profile(&instance_id) {
        Ok((persona, notes)) => {
            json(StatusCode::OK, serde_json::json!({ "persona": persona, "notes": notes }))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct ProfileBody {
    persona: String,
}

/// PUT /api/instances/:id/profile — set the OWNER-controlled persona
/// (injected by the grain as a system prompt). The agent's `notes`
/// field is not writable here — that write is the agent's own act,
/// through Principal.updateNotes.
async fn route_api_instance_profile_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    axum::extract::Json(body): axum::extract::Json<ProfileBody>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin && !is_owner(&state, &user.id, &instance_id) {
        return err(StatusCode::FORBIDDEN, "not the owner");
    }
    match state.broker.set_principal_persona(&instance_id, &body.persona) {
        Ok(()) => json(StatusCode::OK, serde_json::json!({ "ok": true })),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// /api/principal — the logged-in USER's principal view, served by
/// the SAME projections the capnp Principal answers an embodied grain
/// with (docs/grain-abi-v2.md, "Principal"): whoami_info, the held
/// discovery walk, granted_edges. A user is a principal whose client
/// happens to be the shell — this endpoint is that sentence as code.
/// /api/capabilities remains the admin's raw-table view.
async fn route_api_principal(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let whoami = darude_platformd_lib::rpc::principal::whoami_info(&state.db, &user.id);
    let held = match darude_platformd_lib::rpc::discovery::enumerate_held(
        &state.db,
        &state.broker,
        &user.id,
        &[],
    ) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("held: {e:#}")),
    };
    let granted = match darude_platformd_lib::rpc::principal::granted_edges(&state.broker, &user.id)
    {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("granted: {e:#}")),
    };
    let desc_json = |c: &darude_broker::CapDetail| {
        serde_json::json!({
            "label": c.label.as_deref().unwrap_or(""),
            "interface": c.interface.as_deref().unwrap_or(""),
            "rights": c.rights,
            "source": match c.source {
                darude_broker::CapSource::Grant => "grant",
                darude_broker::CapSource::Saved => "saved",
            },
            "offerer": c.offerer_username.as_deref().unwrap_or(""),
            "tag": c.display_tag.as_deref().unwrap_or(""),
            "slot": c.logical.as_deref().unwrap_or(""),
            "capId": c.cap_id,
            "object": c.object_id,
        })
    };
    json(
        StatusCode::OK,
        serde_json::json!({
            "whoami": whoami,
            "held": held.iter().map(desc_json).collect::<Vec<_>>(),
            "granted": granted.iter().map(|e| {
                let mut d = desc_json(&e.detail);
                d["subject"] = serde_json::json!(e.holder);
                d
            }).collect::<Vec<_>>(),
        }),
    )
}

async fn route_api_capabilities(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Admin sees the whole capability table; non-admin sees only the
    // caps where they are subject, OR caps for instances they own
    // (so the share-links tab can render the chain for things they
    // own). Same shape the TS server.ts produces.
    let caps = match state.broker.list_capabilities() {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let owned: std::collections::HashSet<String> = if user.is_admin {
        std::collections::HashSet::new()
    } else {
        darude_platformd_lib::owners::list_instances_for_user(&state.broker, &state.db, &user.id)
            .unwrap_or_default()
            .into_iter()
            .collect()
    };
    // A user's view of the membrane includes their agents' authority:
    // caps whose subject is a service account they own (the agents tab
    // renders these as the agent's severable authority list).
    let my_agents: std::collections::HashSet<String> = if user.is_admin {
        std::collections::HashSet::new()
    } else {
        darude_platformd_lib::users::list_service_accounts(&state.db, Some(&user.id))
            .unwrap_or_default()
            .into_iter()
            .map(|(u, _)| u.id)
            .collect()
    };
    let subjects: std::collections::HashMap<_, _> =
        darude_platformd_lib::users::list_users(&state.db)
            .unwrap_or_default()
            .into_iter()
            .map(|u| (u.id, (u.handle, u.is_anonymous)))
            .collect();
    let rows: Vec<_> = caps
        .into_iter()
        .filter(|c| {
            user.is_admin
                || c.subject_id == user.id
                || owned.contains(&c.object_id)
                // Caps HELD by a grain they own (bindings, received
                // offers) — the grain sharing panel lists these.
                || owned.contains(&c.subject_id)
                || my_agents.contains(&c.subject_id)
        })
        .map(|c| {
            // Resolve principal subjects to handles so the shell can
            // render "@bob" in access lists without /api/users (which
            // is admin-only). Grain subjects resolve client-side from
            // the instances list; this is None for them.
            let subject = subjects.get(&c.subject_id);
            serde_json::json!({
                "id": c.id,
                "subject_id": c.subject_id,
                "subject_handle": subject.map(|(handle, _)| handle),
                "subject_is_anonymous": subject.is_some_and(|(_, guest)| *guest),
                "object_id": c.object_id,
                "rights_json": c.rights_json,
                "parent_id": c.parent_id,
                "logical": c.logical,
                "display_tag": c.display_tag,
                "created_at": c.created_at,
                "revoked_at": c.revoked_at,
                // Effective severed state: this row's own revoke OR any
                // ancestor's (transitive sever is computed by walking
                // the parent chain, never written to descendant rows).
                // Lets the capabilities tab dim transitively-dead caps,
                // not just directly-revoked ones.
                "severed": state.broker.is_severed(&c.id),
            })
        })
        .collect();
    json(StatusCode::OK, rows)
}

/// Shape one `audit_events` row (LEFT JOIN capabilities for `display_tag`)
/// into the JSON the shell audit tab consumes. Lifted to a fn so the
/// admin-wide and subtree-scoped queries share one column contract.
fn audit_row_json(r: &rusqlite::Row) -> rusqlite::Result<serde_json::Value> {
    Ok(serde_json::json!({
        "id": r.get::<_, String>(0)?,
        "ts": r.get::<_, i64>(1)?,
        "caretaker_id": r.get::<_, String>(2)?,
        "subject_id": r.get::<_, String>(3)?,
        "session_id": r.get::<_, Option<String>>(4)?,
        "interface": r.get::<_, Option<String>>(5)?,
        "operation": r.get::<_, String>(6)?,
        "status": r.get::<_, String>(7)?,
        "error": r.get::<_, Option<String>>(8)?,
        "display_tag": r.get::<_, Option<String>>(9)?,
        "count": r.get::<_, i64>(10)?,
        "last_ts": r.get::<_, Option<i64>>(11)?,
    }))
}

/// Read audit rows, most-recent first, up to `limit`.
///
/// `allowed_caretakers` is the pull-story read scope (see `docs/audit.md`):
///   - `None`   — unscoped (admin sees the whole node's log).
///   - `Some(s)`— only exercises whose `caretaker_id` is a cap in the set,
///     i.e. under authority the caller rooted. An empty set yields no rows
///     (a principal with no authority sees nothing, never everything — fail
///     closed).
///
/// Scoping on `caretaker_id` (the cap the call went through) rather than
/// `subject_id` (the calling grain) is deliberate: it captures both the
/// caller's own grains' calls *and* exercises by grains they delegated to
/// another principal — those carry a foreign subject but a caretaker cap
/// chained under the caller's root.
fn query_audit_rows(
    db: &darude_broker::Db,
    allowed_caretakers: Option<&std::collections::HashSet<String>>,
    limit: i64,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    use rusqlite::types::Value;
    // LEFT JOIN capabilities so the audit row's display_tag comes along —
    // the tags e2e queries this directly.
    const BASE: &str = "SELECT e.id, e.ts, e.caretaker_id, e.subject_id, e.session_id,
                e.interface, e.operation, e.status, e.error, c.display_tag,
                e.event_count, e.last_ts
         FROM audit_events e
         LEFT JOIN capabilities c ON c.id = e.caretaker_id";
    db.with(|c| {
        let (sql, vals): (String, Vec<Value>) = match allowed_caretakers {
            None => (
                format!("{BASE} ORDER BY e.ts DESC LIMIT ?1"),
                vec![Value::from(limit)],
            ),
            Some(set) => {
                if set.is_empty() {
                    return Ok(Vec::new());
                }
                let placeholders = vec!["?"; set.len()].join(",");
                let mut vals: Vec<Value> = set.iter().cloned().map(Value::from).collect();
                vals.push(Value::from(limit));
                (
                    format!("{BASE} WHERE e.caretaker_id IN ({placeholders}) ORDER BY e.ts DESC LIMIT ?"),
                    vals,
                )
            }
        };
        let mut stmt = c.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), audit_row_json)?;
        rows.collect()
    })
}

async fn route_api_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(200).min(1000);
    // Audit rows are buffered in the broker and flushed on a timer;
    // flush here so the log read is consistent with calls just made.
    if let Err(e) = state.broker.flush_audit() {
        tracing::warn!("audit flush before read: {e}");
    }
    // Pull-story read scope (docs/audit.md): admin reads the whole node's
    // log (unscoped, matching how the shell scopes every other view by
    // is_admin today); every other principal reads only exercises made
    // through caps in their own authority subtree — the set rooted at their
    // root cap. Any failure to resolve that scope fails closed to the empty
    // set rather than leaking the global log.
    let allowed: Option<std::collections::HashSet<String>> = if user.is_admin {
        None
    } else {
        match darude_platformd_lib::users::user_root_cap_id(&state.db, &user.id) {
            Ok(Some(root)) => Some(state.broker.subtree_cap_ids(&root)),
            Ok(None) => Some(std::collections::HashSet::new()),
            Err(e) => {
                tracing::warn!("audit scope lookup for {}: {e}", user.id);
                Some(std::collections::HashSet::new())
            }
        }
    };
    match query_audit_rows(&state.db, allowed.as_ref(), limit) {
        Ok(rows) => json(StatusCode::OK, rows),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn route_sever_capability(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(cap_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    // Slot-bound rows (logical set) feed live consumers; note the
    // holder AND the binding (slot, label) before severing so the
    // handler can push the slotRevoked diff and evict.
    let bound: Option<(String, String, Option<String>)> = state
        .db
        .with(|c| -> Result<Option<(String, String, Option<String>)>> {
            Ok(c.query_row(
                "SELECT subject_id, logical, offer_label
                 FROM capabilities WHERE id = ?1 AND logical IS NOT NULL",
                rusqlite::params![cap_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok())
        })
        .ok()
        .flatten();
    match state.broker.sever(&cap_id, &format!("by user {}", user.handle)) {
        Ok(_) => {
            // A severed slot binding must leave the holder's live view,
            // not just its future ones: push the best-effort
            // slotRevoked diff and evict so the next factory run sees
            // the broker's current truth.
            if let (Some((holder, slot, label)), Some(tx)) = (bound, state.supervisor_tx.as_ref()) {
                let label = label.filter(|l| !l.is_empty()).unwrap_or_else(|| slot.clone());
                let _ = tx.send(darude_platformd_lib::state::SupervisorCmd::EvictSessions {
                    instance_id: holder,
                    revoked_binding: Some((slot, label)),
                });
            }
            json(StatusCode::OK, serde_json::json!({"ok": true}))
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(serde::Deserialize)]
struct AttachObserverBody {
    observer_instance: String,
    /// Include a redacted params/results snapshot in fires (docs/audit.md).
    #[serde(default)]
    capture: bool,
    /// Consult the observer before each forward and refuse on veto.
    #[serde(default)]
    gate: bool,
}

/// Attach an Observer to a capability grant (docs/audit.md): thereafter each
/// exercise of the grant is reported to the named observer grain. Admin-gated
/// for now — wiring observation is platform tooling, and the principal-scoped
/// attach (by the owner of the grant's own subtree) is a later refinement.
/// The work — validating the grain exports `observer.v1`, minting the durable
/// ref chained under the grant, recording the token — runs on the supervisor
/// LocalSet (SessionPool is !Send).
async fn route_api_attach_observer(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(cap_id): axum::extract::Path<String>,
    Json(body): Json<AttachObserverBody>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::AttachObserver {
            cap_id: cap_id.clone(),
            observer_instance: body.observer_instance,
            capture: body.capture,
            gate: body.gate,
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        Ok(Ok(())) => json(StatusCode::OK, serde_json::json!({"ok": true, "cap": cap_id})),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, &msg),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

// --- Handoff dance --------------------------------------------------------
//
// /_handoff (on the shell host) — with the shell session in hand, mint a
// signed handoff token and redirect to the grain's /_handoff_redeem.
// If the user lacks access to the grain, returns 403 directly.

// Verify `user_id` may reach the grain identified by `slug` (its
// route_host) and mint the redeem URL carrying a short-lived handoff
// token (HMAC + exp, replayable within its TTL — see handoff.rs, not
// single-use). Shared by the redirect (/_handoff) and JSON
// (/api/grain-handoff) entry points.
fn build_handoff_url(
    state: &AppState,
    user_id: &str,
    slug: &str,
    tag_override: Option<&str>,
    next: &str,
) -> Result<String, (StatusCode, &'static str)> {
    let Some(entry) = state.snapshot.lookup_route_host(slug) else {
        tracing::warn!(
            target: "darude::routing",
            %slug,
            available = ?state.snapshot.list().iter().map(|e| e.route_host.clone()).collect::<Vec<_>>(),
            "no such grain: handoff slug did not match any route_host (build_handoff_url)"
        );
        return Err((StatusCode::NOT_FOUND, "no such grain"));
    };
    let grant = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        user_id,
        &entry.instance_id,
    )
    .ok()
    .flatten();
    let Some(grant) = grant else {
        return Err((StatusCode::FORBIDDEN, "no access"));
    };
    // Explicit override wins; otherwise inherit the grant's tag.
    let tag = tag_override.map(|s| s.to_string()).or(grant.display_tag.clone());
    let token = darude_platformd_lib::handoff::mint_handoff_token_tagged(
        &state.server_salt,
        user_id,
        &entry.instance_id,
        tag.as_deref(),
    );
    Ok(format!(
        "{}://{}.{}/_handoff_redeem?token={}&next={}",
        state.public_scheme,
        slug,
        state.public_host,
        urlencoding::encode(&token),
        urlencoding::encode(next)
    ))
}

// JSON sibling of /_handoff. Called by the shell from its own (shell-host,
// first-party) origin, where the session cookie is always present, so the
// minted redeem URL can be handed to a cross-site grain iframe without the
// session ever needing to cross origins. Returns { url }.
async fn route_grain_handoff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Some(slug) = q.get("grain") else {
        return err(StatusCode::BAD_REQUEST, "missing grain");
    };
    let next =
        q.get("next").and_then(|s| sanitize_next_path(Some(s))).unwrap_or_else(|| "/".to_string());
    match build_handoff_url(&state, &user.id, slug, q.get("tag").map(|s| s.as_str()), &next) {
        Ok(url) => json(StatusCode::OK, serde_json::json!({ "url": url })),
        Err((code, msg)) => err(code, msg),
    }
}

async fn route_handoff_issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(slug) = q.get("grain") else {
        return err(StatusCode::BAD_REQUEST, "missing grain");
    };
    let next =
        q.get("next").and_then(|s| sanitize_next_path(Some(s))).unwrap_or_else(|| "/".to_string());
    // A launcher tap can arrive after the browser session timed out.
    // Resume the same grain and local path after login, never a bearer URL.
    let Some(user) = session_user(&state, &headers) else {
        let resume = format!(
            "/_handoff?grain={}&next={}",
            urlencoding::encode(slug),
            urlencoding::encode(&next)
        );
        return redirect(&format!("/login?next={}", urlencoding::encode(&resume)));
    };
    match build_handoff_url(&state, &user.id, slug, q.get("tag").map(|s| s.as_str()), &next) {
        Ok(url) => {
            // Browsers get an interstitial instead of a 302 chain. A PWA
            // grain's service worker intercepts every same-origin
            // NAVIGATION — including the /_handoff_redeem hop — so once a
            // SW is installed, the redeem never reaches the server: the
            // cookie is never (re)set and the app renders a literal
            // "_handoff_redeem" page (seen live with silverbullet). A
            // FETCH issued from this shell-origin page, however, is not
            // controlled by the grain's SW (wrong client), so it goes
            // straight to the server, whose Set-Cookie applies (no-cors +
            // credentials; same-site, so the Lax cookie lands). Then
            // navigate; the SW may serve the app shell from cache, and
            // every data fetch now carries the fresh cookie.
            //
            // Non-browser clients (Accept without text/html — curl, the
            // e2e warm_grain pattern) keep the redirect chain, which is
            // what `curl -L` + a cookie jar already speaks.
            let wants_html = headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .map(|a| a.contains("text/html"))
                .unwrap_or(false);
            // On localhost a fetch from the shell sets a cookie in the
            // shell's partition. Redeem as a navigation so top-level grain
            // windows get their own partition after opening from a launcher.
            if !wants_html || grain_cookie_attrs(&state).contains("Partitioned") {
                return redirect(&url);
            }
            let dest = format!("{}://{}.{}{}", state.public_scheme, slug, state.public_host, next);
            let page = format!(
                concat!(
                    "<!doctype html><meta charset=\"utf-8\">",
                    "<title>opening grain\u{2026}</title>",
                    "<script>fetch({u},{{mode:\"no-cors\",credentials:\"include\"}})",
                    ".catch(function(){{}})",
                    ".then(function(){{location.replace({d});}});</script>"
                ),
                u = serde_json::to_string(&url).unwrap(),
                d = serde_json::to_string(&dest).unwrap().replace('<', r"\u003c"),
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/html; charset=utf-8")
                .header("cache-control", "no-store")
                .body(Body::from(page))
                .unwrap()
        }
        Err((code, msg)) => err(code, msg),
    }
}

// /_handoff_redeem — on the grain subdomain. Validates the token,
// sets a grain-scoped cookie, redirects to next.
async fn route_handoff_redeem(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    let shell_hostname =
        state.public_host.split(':').next().unwrap_or("localhost").to_ascii_lowercase();
    let shell_hosts: Vec<&str> = vec![&shell_hostname, "localhost", "127.0.0.1"];
    let Some(slug) = darude_platformd_lib::grain::grain_slug_from_host(host, &shell_hosts) else {
        return err(StatusCode::BAD_REQUEST, "_handoff_redeem must hit a grain subdomain");
    };
    let Some(entry) = state.snapshot.lookup_route_host(&slug) else {
        tracing::warn!(
            target: "darude::routing",
            %host, %slug,
            available = ?state.snapshot.list().iter().map(|e| e.route_host.clone()).collect::<Vec<_>>(),
            "no such grain: host->slug did not match any route_host (handoff redeem)"
        );
        return err(StatusCode::NOT_FOUND, "no such grain");
    };
    let Some(token) = q.get("token") else {
        return err(StatusCode::BAD_REQUEST, "missing token");
    };
    let Some(payload) =
        darude_platformd_lib::handoff::verify_handoff_token(&state.server_salt, token)
    else {
        return err(StatusCode::BAD_REQUEST, "invalid handoff token");
    };
    if payload.grain_id != entry.instance_id {
        return err(StatusCode::BAD_REQUEST, "token grain mismatch");
    }
    let cookie_val = darude_platformd_lib::handoff::mint_grain_cookie_tagged(
        &state.server_salt,
        &payload.user_id,
        &entry.instance_id,
        payload.tag.as_deref(),
    );
    let max_age = 7 * 24 * 3600;
    let set_cookie = format!(
        "{}={}; HttpOnly; {}; Path=/; Max-Age={max_age}",
        darude_platformd_lib::handoff::GRAIN_COOKIE_NAME,
        cookie_val,
        grain_cookie_attrs(&state),
    );
    let next =
        q.get("next").and_then(|s| sanitize_next_path(Some(s))).unwrap_or_else(|| "/".to_string());
    Response::builder()
        .status(StatusCode::FOUND)
        .header("set-cookie", set_cookie)
        .header("location", header_or(&next, "/"))
        .body(Body::empty())
        .unwrap()
}

// Catch-all on grain subdomains. Reads the grain cookie (set by
// /_handoff_redeem). If absent or invalid, bounce to /_handoff. If
// present, check live access (post-sever revocation lands here) and
// proxy to the grain's http.sock.
async fn route_grain_subdomain(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    // The client subtree has a separate authentication path. Never fall back
    // to browser cookies or the anonymous service worker there.
    let device = req.uri().path().starts_with(devices::PREFIX);
    let avatar_seg = req.uri().path().strip_prefix("/_darude/avatar/").map(|s| s.to_string());
    let install = install::reserved(req.uri().path());
    if req.uri().path().starts_with("/_darude/") && avatar_seg.is_none() && !device && !install {
        return err(StatusCode::NOT_FOUND, "not found");
    }
    let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let shell_hostname =
        state.public_host.split(':').next().unwrap_or("localhost").to_ascii_lowercase();
    let shell_hosts: Vec<&str> = vec![&shell_hostname, "localhost", "127.0.0.1"];
    let Some(slug) = darude_platformd_lib::grain::grain_slug_from_host(&host, &shell_hosts) else {
        // Not a grain hostname → no route matches → 404.
        return err(StatusCode::NOT_FOUND, "not found");
    };
    let Some(entry) = state.snapshot.lookup_route_host(&slug) else {
        tracing::warn!(
            target: "darude::routing",
            %host, %slug,
            available = ?state.snapshot.list().iter().map(|e| e.route_host.clone()).collect::<Vec<_>>(),
            "no such grain: host->slug did not match any route_host (subdomain dispatch)"
        );
        return err(StatusCode::NOT_FOUND, "no such grain");
    };
    // Browser verification is a public request with no cookies. Reserve this
    // exact path even with an empty trust list, ahead of workers and wake-up.
    if req.uri().path() == "/.well-known/assetlinks.json" {
        return launcher::asset_links(&state, req.method());
    }
    // Avatar served by the platform; the grain process never receives the
    // request. It is keyed on the global user id or login handle (the old
    // per-instance opaque id is gone), so it is gated on the same grain
    // cookie as the page that embeds it: the browser sends that cookie
    // with the <img> fetch. Without one, a neutral placeholder — the same
    // bytes whether or not the id exists — so an unauthenticated probe of
    // a grain host learns nothing about who has an account, and an
    // uploaded avatar is never served to a stranger.
    if let Some(seg) = avatar_seg {
        let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
        let authed = cookies
            .get(darude_platformd_lib::handoff::GRAIN_COOKIE_NAME)
            .and_then(|c| darude_platformd_lib::handoff::verify_grain_cookie(&state.server_salt, c))
            .is_some_and(|p| p.grain_id == entry.instance_id);
        if !authed {
            return avatar_placeholder_response(&seg);
        }
        return serve_grain_avatar(&state, &entry.instance_id, &seg);
    }
    // Declared service-worker script: served as an anonymous GET, BEFORE
    // the cookie gate. Browsers issue SW script fetches with no cookies at
    // all (observed live: neither Lax nor partitioned cookies ride them),
    // so the gate's 302 always kills registration ("script resource is
    // behind a redirect"). The script is static app code, byte-identical
    // for every instance of the package, so anonymous serving of this ONE
    // exact path exposes nothing instance-private — and every data fetch
    // the page or the installed SW makes still carries the grain cookie.
    // No identity headers are injected; the grain sees an anonymous fetch.
    if !device
        && !install
        && req.method() == axum::http::Method::GET
        && entry.service_worker.as_deref() == Some(req.uri().path())
    {
        let Some(sock) = entry.http_socket else {
            return err(StatusCode::SERVICE_UNAVAILABLE, "no http route");
        };
        if !matches!(entry.status, darude_platformd_lib::supervisor::InstanceStatus::Ready) {
            if let Err(e) = wake_http_grain(&state, &entry.instance_id).await {
                return err(StatusCode::BAD_GATEWAY, format!("grain wake failed: {e}"));
            }
        }
        if !sock.exists() {
            return err(StatusCode::BAD_GATEWAY, "socket missing after wake");
        }
        // Anonymous fetch: no identity injected, but still scrub reserved
        // cookies so the grain never sees the shell session/handoff bearers.
        let out_headers = forward_headers(req.headers());
        let path_and_query = format!(
            "{}{}",
            req.uri().path(),
            req.uri().query().map(|q| format!("?{q}")).unwrap_or_default()
        );
        return match proxy_to_uds(&sock, &path_and_query, req, out_headers, None, String::new())
            .await
        {
            Ok(r) => r,
            Err(e) => err(StatusCode::BAD_GATEWAY, format!("grain proxy: {e}")),
        };
    }
    let (user, rights_json, tag) = if device {
        if headers.contains_key("origin")
            || headers.contains_key("sec-fetch-site")
            || is_websocket_upgrade(&headers)
        {
            return err(StatusCode::FORBIDDEN, "Native clients only");
        }
        let Some(auth) = devices::authenticate(&state, &entry.instance_id, &headers) else {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    "www-authenticate",
                    r#"Basic realm="Darude device password", charset="UTF-8""#,
                )
                .header("cache-control", "no-store")
                .body(Body::empty())
                .unwrap();
        };
        auth
    } else {
        // Read grain cookie.
        let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
        let payload = cookies
            .get(darude_platformd_lib::handoff::GRAIN_COOKIE_NAME)
            .and_then(|c| darude_platformd_lib::handoff::verify_grain_cookie(&state.server_salt, c))
            .filter(|p| p.grain_id == entry.instance_id);
        let Some(payload) = payload else {
            // No grain cookie → bounce via /_handoff. Caller (curl with
            // -L + cookie jar) follows the redirect; libcurl downgrades
            // POST→GET across 302, so the warm_grain pattern is required.
            let next = format!(
                "{}{}",
                req.uri().path(),
                req.uri().query().map(|q| format!("?{q}")).unwrap_or_default()
            );
            let url = format!(
                "{}://{}/_handoff?grain={}&next={}",
                state.public_scheme,
                state.public_host,
                urlencoding::encode(&slug),
                urlencoding::encode(&next)
            );
            return Response::builder()
                .status(StatusCode::FOUND)
                .header("location", url)
                .body(Body::empty())
                .unwrap();
        };
        // Look up the user from the cookie's payload.
        let Some(user) =
            darude_platformd_lib::users::get_user_by_id(&state.db, &payload.user_id).ok().flatten()
        else {
            return err(StatusCode::UNAUTHORIZED, "user gone");
        };

        // Re-verify access on every request — picks up post-sever
        // revocation even if the grain cookie is still alive.
        let access = darude_platformd_lib::owners::check_app_access(
            &state.broker,
            &state.db,
            &user.id,
            &entry.instance_id,
        )
        .ok()
        .flatten();
        let Some(rights_json) = access else {
            // Drop the cookie + bounce back through handoff (which will
            // return 403 to the caller).
            let next = req.uri().path().to_string();
            let url = format!(
                "{}://{}/_handoff?grain={}&next={}",
                state.public_scheme,
                state.public_host,
                urlencoding::encode(&slug),
                urlencoding::encode(&next)
            );
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(
                    "set-cookie",
                    format!(
                        "{}=; HttpOnly; {}; Path=/; Max-Age=0",
                        darude_platformd_lib::handoff::GRAIN_COOKIE_NAME,
                        grain_cookie_attrs(&state),
                    ),
                )
                .header("location", url)
                .body(Body::empty())
                .unwrap();
        };
        (user, rights_json, payload.tag)
    };
    // Convert the broker's rights_json into the comma-joined header
    // form the grain reads. The owner cap carries the grain's owner
    // vocabulary (declared rights + `owner`), so an owner's header is
    // those concrete rights — no bare-`owner` short-circuit.
    let rights: Vec<String> = serde_json::from_str(&rights_json).unwrap_or_default();
    if install {
        if req.method() != axum::http::Method::GET
            || !http_route_allows(&rights, &entry.http_require)
        {
            return err(StatusCode::FORBIDDEN, "No install access");
        }
        return install::serve(&state, &entry, req.uri().path()).await;
    }
    if device && !http_route_allows(&rights, &entry.http_require) {
        return err(StatusCode::FORBIDDEN, "This device lacks HTTP access.");
    }
    let watch = sharing::GuestWatch::new(&state, &user, &entry.instance_id);
    let Some(sock) = entry.http_socket else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "no http route");
    };
    // Proxy only while Ready (same gate as the path-based proxy above):
    // http.sock is a data plane; Ready (= v2 registration for RPC grains) is
    // the readiness signal. A not-Ready instance hibernated or is
    // mid-provisioning — wake it (ensure_running blocks until Ready) first.
    if !matches!(entry.status, darude_platformd_lib::supervisor::InstanceStatus::Ready) {
        if let Err(e) = wake_http_grain(&state, &entry.instance_id).await {
            return err(StatusCode::BAD_GATEWAY, format!("grain wake failed: {e}"));
        }
    }
    if !sock.exists() {
        return err(StatusCode::BAD_GATEWAY, "socket missing after wake");
    }
    // Build the outbound headers — scrub X-Darude-* and reserved cookies,
    // then inject identity from the authenticated session.
    let mut out_headers = forward_headers(req.headers());
    if device {
        out_headers.remove("authorization");
        out_headers.remove("cookie");
    }
    out_headers.insert("x-darude-user-id", header_or(&user.id, "0"));
    out_headers.insert("x-darude-username", header_or(&user.handle, "u"));
    out_headers.insert("x-darude-display-name", header_or(&user.display_name, "u"));
    let perms = rights.join(",");
    out_headers.insert("x-darude-permissions", header_or(&perms, ""));
    if let Some(tag) = &tag {
        if let Ok(v) = tag.parse() {
            out_headers.insert("x-darude-share-tag", v);
        }
    }
    if let Err(response) = oauth::inject(
        &state,
        &req,
        req.uri().path().trim_start_matches('/'),
        &user.id,
        &entry.instance_id,
        &rights,
        &mut out_headers,
    ) {
        return response;
    }
    inject_acts_as_headers(&state, &entry.instance_id, &mut out_headers);
    let path_and_query = format!(
        "{}{}",
        req.uri().path(),
        req.uri().query().map(|q| format!("?{q}")).unwrap_or_default()
    );
    let is_favicon = req.uri().path() == "/favicon.ico";
    let result = if is_websocket_upgrade(req.headers()) {
        proxy_ws_to_uds(&sock, &path_and_query, req, out_headers, watch, rights_json).await
    } else {
        proxy_to_uds(&sock, &path_and_query, req, out_headers, watch, rights_json).await
    };
    match result {
        // Favicons are the grain's business (normal HTTP through the
        // proxy) — but a grain that doesn't serve one gets its app's
        // manifest icon instead of a browser-default blank, so every
        // grain tab wears SOMETHING. Only on 404: a grain that answers
        // /favicon.ico keeps full control.
        Ok(r) if is_favicon && r.status() == StatusCode::NOT_FOUND => {
            icon_response_for_package_of_instance(&state, &entry.instance_id)
        }
        Ok(r) => rewrite_grain_set_cookies(strip_frame_headers(r), &state),
        Err(e) => {
            tracing::warn!("grain proxy: {e}");
            err(StatusCode::BAD_GATEWAY, "upstream")
        }
    }
}

fn instance_package(state: &AppState, instance_id: &str) -> Option<String> {
    state
        .db
        .with(|c| {
            c.query_row(
                "SELECT package_id FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                [instance_id],
                |r| r.get(0),
            )
        })
        .ok()
}

/// The app icon for an instance (via its package) — the grain-favicon
/// fallback and the /api/instances/:id/icon body.
fn icon_response_for_package_of_instance(state: &AppState, instance_id: &str) -> Response {
    match instance_package(state, instance_id) {
        Some(p) => icon_response_for_package(state, &p),
        None => err(StatusCode::NOT_FOUND, "no such instance"),
    }
}

// Helper used by both /_handoff and the grain proxy.
#[allow(dead_code)]
fn err_with_clear_grain_cookie(status: StatusCode, msg: &str) -> Response {
    let mut r = err(status, msg);
    r.headers_mut().insert(
        "set-cookie",
        format!(
            "{}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
            darude_platformd_lib::handoff::GRAIN_COOKIE_NAME
        )
        .parse()
        .unwrap(),
    );
    r
}

/// Top-level middleware: dispatch by Host header. If the request
/// arrives on a grain subdomain, route it to the grain dispatcher;
/// otherwise the normal shell routes match. /_handoff_redeem also
/// must reach the grain side (different cookie scope), so we route
/// it specially here too.
async fn route_by_host(
    State(state): State<AppState>,
    req: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let host = req.headers().get("host").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let shell_hostname =
        state.public_host.split(':').next().unwrap_or("localhost").to_ascii_lowercase();
    let shell_hosts: Vec<&str> = vec![&shell_hostname, "localhost", "127.0.0.1"];
    let is_grain = match darude_platformd_lib::grain::grain_slug_from_host(&host, &shell_hosts) {
        Some(slug) => state.snapshot.lookup_route_host(&slug).is_some(),
        None => false,
    };
    if !is_grain {
        // Shell-origin request. A state-changing one must come from the
        // shell's own origin: grain hosts are `<slug>.<shell-host>`, which
        // is SAME-SITE with the shell on a real domain, so SameSite=Lax on
        // the session cookie does not stop a grain page from POSTing to
        // /api/* with the user's session (a bodyless POST needs no
        // preflight). Browsers always send Origin on cross-origin
        // non-GET requests, and Sec-Fetch-Site on every request; a client
        // sending neither (curl, the e2e scripts) is not a browser and
        // carries no ambient session to ride.
        if !req.method().is_safe() {
            let origin = req.headers().get("origin").and_then(|v| v.to_str().ok());
            let sfs = req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok());
            if !same_origin_request(&state.public_host, origin, sfs) {
                return err(StatusCode::FORBIDDEN, "cross-origin request refused");
            }
        }
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    let (parts, body) = req.into_parts();
    let headers = parts.headers.clone();
    if path == "/_handoff_redeem" {
        let q: HashMap<String, String> = parts
            .uri
            .query()
            .map(|s| url::form_urlencoded::parse(s.as_bytes()).into_owned().collect())
            .unwrap_or_default();
        return route_handoff_redeem(axum::extract::State(state), headers, axum::extract::Query(q))
            .await;
    }
    let rebuilt = Request::from_parts(parts, body);
    route_grain_subdomain(axum::extract::State(state), headers, rebuilt).await
}

// --- Powerbox-offer -------------------------------------------------------

/// Powerbox-offer endpoint. The user, while in the receiver grain's
/// UI, picks a source grain to introduce. The receiver's frontend
/// POSTs here; we validate ownership of both grains, then dispatch
/// the actual capnp work to the supervisor's LocalSet (where
/// ProvidersRegistry is reachable).
#[derive(Deserialize)]
struct PowerboxOfferPayload {
    target: String,
    source: String,
    /// Optional explicit interface to offer. When the source grain
    /// advertises multiple interfaces, the user picks which one
    /// here (the shell's powerbox UI flattens its source picker
    /// to one row per grain×interface so this is filled in).
    /// Missing/empty defaults to the source's first non-acceptCap
    /// interface, which is the typical case.
    #[serde(default)]
    interface: Option<String>,
    /// Optional human-readable name for this offered cap. Lets the
    /// user disambiguate multiple caps of the same interface
    /// (e.g. "lunch plans" vs "groceries" — both wave.v1). Empty
    /// or missing falls back to the source grain's display name.
    #[serde(default)]
    label: Option<String>,
    /// Rights to grant, a subset of the chosen interface's declared
    /// `provides[].rights` (the shell shows them as checkboxes). Missing
    /// = grant the interface's full declared set. offer_cap filters this
    /// to what the interface actually declares.
    #[serde(default)]
    rights: Option<Vec<String>>,
    /// Where the cap lands on the target. Missing/null = auto-route:
    /// bind into the target's matching `many:` requires slot when
    /// exactly one matches and the target has no accept_cap.v1;
    /// otherwise the accept channel; ambiguous (both possible) is a
    /// 400 naming the options. `"<name>"` = bind into that slot
    /// (hard error if it doesn't match). `""` = force the
    /// accept_cap.v1 channel.
    #[serde(default)]
    slot: Option<String>,
}

// A powerbox introduction is an onward share. In particular, omitting the
// picker must not give a recipient every right in the source manifest when
// the offerer only holds a subset (including shelf-derived access).
fn powerbox_rights(
    user: &UserRow,
    access: Option<&darude_platformd_lib::owners::AccessGrant>,
    requested: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, &'static str> {
    if let Some(picked) = &requested {
        if !can_delegate(user, access, picked) {
            return Err("You can only share permissions you have.");
        }
        return Ok(requested);
    }
    if user.is_admin {
        return Ok(None);
    }
    let grant = access.ok_or("no access to source grain")?;
    let held: Vec<String> =
        serde_json::from_str(&grant.rights_json).map_err(|_| "invalid source permissions")?;
    Ok((!held.iter().any(|r| r == "owner")).then_some(held))
}

async fn route_api_powerbox_offer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PowerboxOfferPayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // The user must hold a cap to both grains — anyone with access
    // (owner OR share-granted) can pass it on. check_app_access_full
    // walks owner rows + unrevoked share-grant chains.
    let target_access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &body.target,
    )
    .ok()
    .flatten();
    if target_access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to target grain");
    }
    let source_access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &body.source,
    )
    .ok()
    .flatten();
    if source_access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to source grain");
    }
    // Chain the new introduction grant under the user's source-side
    // grant — the owner cap for owners, the share cap otherwise — so
    // revoking the user's own access transitively severs the
    // introduction. None only for cap-less admin access.
    let rights = match powerbox_rights(&user, source_access.as_ref(), body.rights) {
        Ok(rights) => rights,
        Err(message) => return err(StatusCode::FORBIDDEN, message),
    };
    let parent_id = source_access.and_then(|g| g.cap_id);
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running (test config)");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::OfferCap {
            target: body.target,
            source: body.source,
            interface: body.interface,
            slot: body.slot,
            label: body.label,
            parent_id,
            // Threaded into the caretaker so its first resolve dials
            // a session on the source grain as this principal — the
            // grain returns a cap already scoped to the offerer
            // (e.g. wave's X-Darude-Username) without a per-interface
            // shim on the platform side.
            offerer_username: Some(user.handle.clone()),
            // The rights the user picked (subset of the interface's
            // declared rights); offer_cap filters + records them so the
            // grain's bridge enforces read vs write.
            rights,
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        Ok(Ok(())) => Json(serde_json::json!({"ok": true})).into_response(),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, &msg),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

/// GET /api/powerbox/requests — the consent queue: pending requests
/// from grains the caller OWNS (admins see all). Each row is enriched
/// with the requesting grain's display name for the consent card.
async fn route_api_powerbox_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let decider = if user.is_admin { None } else { Some(user.id.as_str()) };
    let rows = match darude_platformd_lib::powerbox::list_pending(&state.db, decider) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    };
    let name_of = |iid: &str| -> Option<String> {
        state.db.with(|c| {
            c.query_row(
                "SELECT name FROM app_instances WHERE id = ?1",
                rusqlite::params![iid],
                |r| r.get(0),
            )
            .ok()
        })
    };
    let out: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "instanceId": r.instance_id,
                "instanceName": name_of(&r.instance_id),
                "interface": r.interface,
                "reason": r.reason,
                "label": r.label,
                "slot": r.slot,
                "createdAt": r.created_at,
            })
        })
        .collect();
    json(StatusCode::OK, serde_json::json!({ "requests": out }))
}

#[derive(serde::Deserialize)]
struct PowerboxApprovePayload {
    /// The grain the decider picked to satisfy the request.
    source: String,
    /// Optional attenuation — a subset of the interface's declared
    /// rights. None grants the full declared set (offer_cap's default).
    #[serde(default)]
    rights: Option<Vec<String>>,
}

/// POST /api/powerbox/requests/:id/approve — consent. Approval IS a
/// powerbox offer: the same validations, the same broker grant chained
/// under the decider's own access to the source (revoking their access
/// severs the introduction transitively), the same caretaker-wrapped
/// delivery + replay. The request row just records the decision.
async fn route_api_powerbox_request_approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(request_id): axum::extract::Path<String>,
    Json(body): Json<PowerboxApprovePayload>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Some(req) =
        darude_platformd_lib::powerbox::get_request(&state.db, &request_id).ok().flatten()
    else {
        return err(StatusCode::NOT_FOUND, "no such request");
    };
    if req.status != "pending" {
        return err(StatusCode::BAD_REQUEST, "request already resolved");
    }
    if !user.is_admin && !darude_platformd_lib::powerbox::may_decide(&state.db, &user.id, &req) {
        return err(StatusCode::FORBIDDEN, "only the requesting grain's owner decides");
    }
    // The decider must hold the source; the introduction chains under
    // that access. Same rule as the user-driven offer door.
    let source_access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &body.source,
    )
    .ok()
    .flatten();
    if source_access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to source grain");
    }
    // The source must actually provide what was asked for — checked
    // here for a clean 400 (offer_cap would fail later anyway).
    let provides =
        darude_platformd_lib::rpc::offer::read_manifest_for_instance(&state.db, &body.source)
            .ok()
            .map(|m| m.grain.exports().contains(&req.interface))
            .unwrap_or(false);
    if !provides {
        return err(StatusCode::BAD_REQUEST, format!("source does not provide {}", req.interface));
    }
    let rights = match powerbox_rights(&user, source_access.as_ref(), body.rights) {
        Ok(rights) => rights,
        Err(message) => return err(StatusCode::FORBIDDEN, message),
    };
    let parent_id = source_access.and_then(|g| g.cap_id);
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::OfferCap {
            target: req.instance_id.clone(),
            source: body.source.clone(),
            interface: Some(req.interface.clone()),
            // Empty = the accept_cap channel; a named slot was
            // validated against the grain's manifest when filed.
            slot: Some(req.slot.clone()),
            label: Some(req.label.clone()),
            parent_id,
            offerer_username: Some(user.handle.clone()),
            rights,
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => return err(StatusCode::BAD_REQUEST, &msg),
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
    if let Err(e) = darude_platformd_lib::powerbox::resolve_request(
        &state.db,
        &request_id,
        true,
        Some(&body.source),
        &user.id,
    ) {
        // The offer landed but the row race-resolved — surface it.
        return err(StatusCode::CONFLICT, format!("{e:#}"));
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Powerbox);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

/// POST /api/powerbox/requests/:id/deny — record refusal. Grants
/// nothing, severs nothing; the grain may ask again (a fresh row).
async fn route_api_powerbox_request_deny(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(request_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let Some(req) =
        darude_platformd_lib::powerbox::get_request(&state.db, &request_id).ok().flatten()
    else {
        return err(StatusCode::NOT_FOUND, "no such request");
    };
    if !user.is_admin && !darude_platformd_lib::powerbox::may_decide(&state.db, &user.id, &req) {
        return err(StatusCode::FORBIDDEN, "only the requesting grain's owner decides");
    }
    if let Err(e) = darude_platformd_lib::powerbox::resolve_request(
        &state.db,
        &request_id,
        false,
        None,
        &user.id,
    ) {
        return err(StatusCode::BAD_REQUEST, format!("{e:#}"));
    }
    state.events.send(darude_platformd_lib::events::BusEvent::Powerbox);
    json(StatusCode::OK, serde_json::json!({ "ok": true }))
}

/// GET /api/grain/{id}/methods — the introspectable interfaces+methods
/// of a grain the user can access, each method carrying its param JSON
/// Schema (the console's form descriptor). Read-only; gated on access.
async fn route_api_grain_methods(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(user) = session_user(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let grain_id =
        match req.uri().path().strip_prefix("/api/grain/").and_then(|s| s.strip_suffix("/methods"))
        {
            Some(id) => id.to_string(),
            None => return err(StatusCode::BAD_REQUEST, "bad path"),
        };
    // Drop `req` before any await so the handler future stays Send
    // (Request<Body> is held across the supervisor round-trip otherwise).
    drop(req);
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &grain_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to grain");
    }
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::ListMethods {
            grain_id,
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, &msg),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

#[derive(serde::Deserialize)]
struct InvokeReq {
    #[serde(default)]
    interface: String,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
    /// Target a capability RETURNED by a prior invoke (its `cap-stash://…`
    /// ref, echoed back in the previous response's `caps`) instead of a
    /// grain's provided interface. When set, `interface` is ignored (the
    /// cap knows its own), and the path grain id is unused — the stashed
    /// cap is self-authorizing (it was obtained through an access-gated
    /// call), so no grain access check applies.
    #[serde(default, rename = "capRef")]
    cap_ref: Option<String>,
}

/// POST /api/grain/{id}/invoke — invoke one method on a grain's provided
/// cap (or, with `capRef`, a returned cap) with JSON params, returning
/// the result as JSON. The call resolves under the user's principal
/// (audited as them) and wakes the grain.
async fn route_api_grain_invoke(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(user) = session_user(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let path_grain = match req
        .uri()
        .path()
        .strip_prefix("/api/grain/")
        .and_then(|s| s.strip_suffix("/invoke"))
    {
        Some(id) => id.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "bad path"),
    };

    // Read the body into owned bytes and drop the request before the
    // supervisor round-trip, so the handler future stays Send (a live
    // Request/Parts held across the await would make it non-Send).
    let bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::BAD_REQUEST, "body too large"),
    };
    let body: InvokeReq = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad json: {e}")),
    };

    // Target: a stashed returned cap (self-authorizing) or a grain (access
    // checked). The stashed cap already crossed the membrane through a
    // caretaker when it was returned, so a login is the only gate.
    let (grain_id, authority_cap_id, rights) = if let Some(cap_ref) = body.cap_ref {
        (cap_ref, None, Vec::new())
    } else {
        let access = darude_platformd_lib::owners::check_app_access_full(
            &state.broker,
            &state.db,
            &user.id,
            &path_grain,
        )
        .ok()
        .flatten();
        if access.is_none() && !user.is_admin {
            return err(StatusCode::FORBIDDEN, "no access to grain");
        }
        // The access grant's rights scope which interfaces the session
        // returns. The cap_id (None for owners) anchors the audit/sever
        // caretaker.
        let authority_cap_id = access.as_ref().and_then(|a| a.cap_id.clone());
        let rights: Vec<String> =
            access.and_then(|a| serde_json::from_str(&a.rights_json).ok()).unwrap_or_default();
        (path_grain, authority_cap_id, rights)
    };

    let Some(tx) = state.supervisor_tx.as_ref() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running");
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(darude_platformd_lib::state::SupervisorCmd::InvokeMethod {
            grain_id,
            interface: body.interface,
            method: body.method,
            params: body.params,
            principal: darude_platformd_lib::rpc::session_pool::PrincipalKey::for_user(&user),
            rights,
            authority_cap_id,
            user_id: user.id.clone(),
            respond: resp_tx,
        })
        .is_err()
    {
        return err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed");
    }
    match resp_rx.await {
        // invoke_method returns { result, caps }; add ok and pass through.
        Ok(Ok(mut v)) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".into(), serde_json::Value::Bool(true));
            }
            Json(v).into_response()
        }
        Ok(Err(msg)) => err(StatusCode::BAD_REQUEST, &msg),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped"),
    }
}

#[derive(serde::Deserialize)]
struct ScheduleReq {
    interface: String,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
    /// Exactly one of these should be set (millis): an absolute epoch
    /// time, a relative delay, or a repeat period.
    #[serde(default)]
    at_epoch_ms: Option<i64>,
    #[serde(default)]
    after_ms: Option<u64>,
    #[serde(default)]
    every_ms: Option<u64>,
}

/// POST /api/grain/{id}/schedule — record a clock-driven invocation of a
/// grain method. The shell mints the saved-cap token + schedule row
/// directly on the broker (it's trusted, in-process); the row is
/// anchored to the caller's access grant so revoking access prunes it.
async fn route_api_grain_schedule(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(user) = session_user(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let grain_id = match req
        .uri()
        .path()
        .strip_prefix("/api/grain/")
        .and_then(|s| s.strip_suffix("/schedule"))
    {
        Some(id) => id.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "bad path"),
    };
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &grain_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to grain");
    }
    let authority_cap_id = access.as_ref().and_then(|a| a.cap_id.clone());
    let bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::BAD_REQUEST, "body too large"),
    };
    let body: ScheduleReq = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad json: {e}")),
    };
    let when = match (body.at_epoch_ms, body.after_ms, body.every_ms) {
        (Some(ms), None, None) => darude_platformd_lib::rpc::console::When::At(ms),
        (None, Some(ms), None) => darude_platformd_lib::rpc::console::When::After(ms),
        (None, None, Some(ms)) if ms > 0 => darude_platformd_lib::rpc::console::When::Every(ms),
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "set exactly one of at_epoch_ms / after_ms / every_ms (every must be > 0)",
            )
        }
    };
    let now = now_millis();
    match darude_platformd_lib::rpc::console::schedule_invoke(
        &grain_id,
        &body.interface,
        &body.method,
        &body.params,
        when,
        &grain_id,
        authority_cap_id.as_deref(),
        &state.broker,
        now,
    ) {
        Ok(id) => Json(serde_json::json!({ "ok": true, "id": id })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// GET /api/grain/{id}/schedules — list the caller's scheduled
/// invocations targeting this grain.
async fn route_api_grain_schedules(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(user) = session_user(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let grain_id = match req
        .uri()
        .path()
        .strip_prefix("/api/grain/")
        .and_then(|s| s.strip_suffix("/schedules"))
    {
        Some(id) => id.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "bad path"),
    };
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &grain_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to grain");
    }
    // Rows are owned by the target grain id (owner_subject == grain_id).
    let rows = match state.broker.list_scheduled_triggers_for_owner(&grain_id) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let out: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "method": r.method,
                "fire_at": r.fire_at,
                "repeat_ms": r.repeat_ms,
                "last_fired_at": r.last_fired_at,
            })
        })
        .collect();
    Json(out).into_response()
}

/// POST /api/grain/{id}/schedule/{sched_id}/cancel — cancel a scheduled
/// invocation. Scoped to rows owned by this grain.
async fn route_api_grain_schedule_cancel(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Response {
    let Some(user) = session_user(&state, req.headers()) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    // Path: /api/grain/{id}/schedule/{sched_id}/cancel
    let rest = match req.uri().path().strip_prefix("/api/grain/") {
        Some(r) => r,
        None => return err(StatusCode::BAD_REQUEST, "bad path"),
    };
    let parts: Vec<&str> = rest.split('/').collect();
    // [id, "schedule", sched_id, "cancel"]
    if parts.len() != 4 || parts[1] != "schedule" || parts[3] != "cancel" {
        return err(StatusCode::BAD_REQUEST, "bad path");
    }
    let grain_id = parts[0].to_string();
    let sched_id = parts[2].to_string();
    let access = darude_platformd_lib::owners::check_app_access_full(
        &state.broker,
        &state.db,
        &user.id,
        &grain_id,
    )
    .ok()
    .flatten();
    if access.is_none() && !user.is_admin {
        return err(StatusCode::FORBIDDEN, "no access to grain");
    }
    match state.broker.delete_scheduled_trigger(&sched_id, Some(&grain_id)) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        // The shell — index + login flow.
        .route("/", get(route_root))
        .route("/shell", get(route_root))
        .route("/shell/", get(route_root))
        .route("/shell/*rest", get(route_root))
        // The shell's own favicon (grain hosts serve their app's icon
        // via the subdomain proxy's 404 fallback; this is the SHELL
        // origin, which no grain backs). No auth — it's just branding,
        // and the login page needs it too.
        .route("/favicon.ico", get(route_shell_favicon))
        // Auth.
        .route("/login", get(route_login_get).post(route_login_post))
        .route("/logout", post(route_logout))
        .route("/oauth/callback", get(oauth::callback))
        .route("/setup", get(route_setup_get).post(route_setup_post))
        .route("/signup", get(sharing::signup_get).post(sharing::signup_post))
        .route("/invite/:handle", get(invites::page).post(invites::accept))
        .route("/invite/:handle/check", post(invites::check))
        // API.
        .route("/healthz", get(route_healthz))
        // PWA plumbing at root scope (see the handlers' comment).
        .route("/sw.js", get(route_sw_js))
        .route("/manifest.webmanifest", get(route_manifest))
        .route("/icon-192.png", get(route_icon_192))
        .route("/icon-512.png", get(route_icon_512))
        .route("/api/push/vapid-key", get(route_api_push_vapid_key))
        .route("/api/push/preferences", post(route_push_preferences))
        .route("/api/push/grains/:instance_id", axum::routing::put(route_grain_notifications))
        .route("/api/push/subscribe", post(route_api_push_subscribe))
        .route("/api/push/unsubscribe", post(route_api_push_unsubscribe))
        .route("/api/push/test", post(route_api_push_test))
        .route("/api/me", get(route_api_me))
        .route(
            "/api/me/avatar",
            get(route_api_me_avatar_get)
                .put(route_api_me_avatar_put)
                .delete(route_api_me_avatar_delete),
        )
        .route("/api/users/:id/avatar", get(route_api_user_avatar_get))
        .route("/api/instances", get(route_api_instances))
        .route("/api/shelf", get(route_api_shelf))
        .route("/api/shelf/reorder", post(route_api_shelf_reorder))
        .route("/api/shelf/:entry_id", axum::routing::patch(route_api_shelf_patch))
        .route("/api/shelves", get(route_api_shelves_get).post(route_api_shelves_post))
        .route(
            "/api/shelves/:shelf_id",
            axum::routing::patch(route_api_shelves_patch).delete(route_api_shelves_delete),
        )
        .route("/api/shelves/:shelf_id/items", post(route_api_shelf_items_post))
        .route(
            "/api/shelves/:shelf_id/items/:item_id",
            axum::routing::patch(route_api_shelf_item_patch).delete(route_api_shelf_item_delete),
        )
        .route("/android", get(launcher::page))
        .route("/api/launcher/devices", get(launcher::devices).post(launcher::authorize))
        .route(
            "/api/launcher/devices/:id",
            axum::routing::delete(launcher::revoke).post(launcher::settings),
        )
        .route("/api/launcher/calls", get(launcher::calls))
        .route("/api/launcher/calls/:event", post(launcher::respond))
        .route("/api/launcher/signers", post(launcher::trust_signer))
        .route("/api/launcher/signers/:fingerprint", axum::routing::delete(launcher::remove_signer))
        .route("/api/launcher/token", post(launcher::exchange))
        .route("/api/launcher", get(launcher::feed).delete(launcher::disconnect))
        .route("/api/shelves/:shelf_id/reorder", post(route_api_shelf_items_reorder))
        .route("/api/shelves/:shelf_id/share", post(route_api_shelf_share_post))
        .route(
            "/api/shelves/:shelf_id/shares/:cap_id",
            axum::routing::delete(route_api_shelf_share_delete),
        )
        .route("/api/volumes", get(route_api_volumes_get).post(route_api_volumes_post))
        .route(
            "/api/volumes/:volume_id",
            axum::routing::patch(route_api_volumes_patch).delete(route_api_volumes_delete),
        )
        .route("/api/volumes/:volume_id/share", post(route_api_volume_share_post))
        .route(
            "/api/volumes/:volume_id/shares/:cap_id",
            axum::routing::delete(route_api_volume_share_delete),
        )
        .route(
            "/api/volumes/:volume_id/fs",
            get(route_api_volume_fs_list).delete(route_api_volume_fs_delete),
        )
        .route(
            "/api/volumes/:volume_id/fs/file",
            get(route_api_volume_fs_download).put(route_api_volume_fs_upload),
        )
        .route("/api/volumes/:volume_id/fs/mkdir", post(route_api_volume_fs_mkdir))
        .route("/api/principal", get(route_api_principal))
        .route(
            "/api/instances/:id/profile",
            get(route_api_instance_profile_get).put(route_api_instance_profile_put),
        )
        .route("/api/capabilities", get(route_api_capabilities))
        .route("/api/capabilities/:cap_id/sever", post(route_sever_capability))
        .route("/api/audit", get(route_api_audit))
        .route("/api/capabilities/:id/observer", post(route_api_attach_observer))
        .route("/api/users", get(route_api_users_get).post(route_api_users_post))
        .route("/api/invites", get(invites::list).post(invites::issue))
        .route("/api/invites/:id", axum::routing::delete(invites::revoke))
        .route(
            "/api/service-accounts",
            get(route_api_service_accounts_get).post(route_api_service_accounts_post),
        )
        .route("/api/service-accounts/:id/suspend", post(route_api_service_account_suspend))
        .route(
            "/api/service-accounts/:id/grants/:grant_id",
            axum::routing::delete(route_api_service_account_revoke),
        )
        .route("/api/service-accounts/:id/bind", post(route_api_service_account_bind))
        .route("/api/service-accounts/:id/unbind", post(route_api_service_account_unbind))
        .route(
            "/api/service-accounts/:id/avatar",
            axum::routing::put(route_api_service_account_avatar_put)
                .delete(route_api_service_account_avatar_delete),
        )
        .route("/api/admin/udp", post(route_admin_udp))
        .route("/api/admin/isolation", get(route_api_admin_isolation_get))
        .route("/api/admin/isolation/grant", post(route_api_admin_isolation_grant))
        .route("/api/admin/isolation/revoke", post(route_api_admin_isolation_revoke))
        .route("/api/spawn", get(route_api_spawn_get))
        .route("/api/spawn/block", post(route_api_spawn_block))
        .route("/api/spawn/unblock", post(route_api_spawn_unblock))
        .route("/api/egress", get(route_api_egress_get))
        .route("/api/admin/egress/grant", post(route_api_admin_egress_grant))
        .route("/api/admin/egress/revoke", post(route_api_admin_egress_revoke))
        .route("/api/egress/pending", get(route_api_egress_pending))
        .route("/api/egress/approve", post(route_api_egress_approve))
        .route("/api/egress/block", post(route_api_egress_block))
        .route("/api/egress/unblock", post(route_api_egress_unblock))
        .route("/api/egress/mode", post(route_api_egress_mode))
        .route("/api/egress/scope", post(route_api_egress_scope))
        .route("/api/egress/root-scope", post(route_api_egress_root_scope))
        .route("/api/egress/route", post(route_api_egress_route_set))
        .route("/api/egress/route/clear", post(route_api_egress_route_clear))
        .route("/api/apps", get(route_api_apps_list).post(route_install_app))
        .route("/api/apps/upload", post(route_upload_app))
        .route("/api/apps/:package_id/launch", post(route_api_apps_launch))
        .route("/api/apps/:package_id/releases", post(route_publish_release))
        .route("/api/apps/:package_id/icon", get(route_api_app_icon))
        .route("/api/instances/:id/icon", get(route_api_instance_icon))
        .route("/api/share-links", get(route_api_share_links_get))
        .route("/api/share-links/:token", axum::routing::delete(route_api_share_links_delete))
        .route("/api/instances/:instance_id/restart", post(route_api_instance_restart))
        .route("/api/instances/:instance_id/wake", post(route_api_instance_wake))
        .route("/api/instances/:instance_id/rename", post(route_api_instance_rename))
        .route("/api/instances/:instance_id/stop", post(route_api_instance_stop))
        .route("/api/instances/:instance_id/release", get(route_api_instance_release))
        .route("/api/instances/:instance_id/update", post(route_api_instance_update))
        .route("/api/instances/:instance_id/rollback", post(route_api_instance_rollback))
        .route("/api/instances/:instance_id", axum::routing::delete(route_api_instance_delete))
        // Grain backup/restore (backup.rs): download the packed state
        // dir; upload one back into an existing grain.
        .route(
            "/api/instances/:instance_id/backup",
            get(darude_platformd_lib::backup::route_api_instance_backup),
        )
        .route(
            "/api/instances/:instance_id/restore",
            post(darude_platformd_lib::backup::route_api_instance_restore),
        )
        .route(
            "/api/instances/:instance_id/package",
            get(darude_platformd_lib::backup::route_api_instance_package),
        )
        .route(
            "/api/instances/:instance_id/log",
            get(darude_platformd_lib::grain_log::route_api_instance_log),
        )
        // Live updates: one SSE stream per shell tab (events.rs).
        .route("/api/events", get(darude_platformd_lib::events::route_api_events))
        .route(
            "/api/apps/:package_id/download",
            get(darude_platformd_lib::backup::route_api_package_download),
        )
        .route("/api/instances/:instance_id/devices", get(devices::list).post(devices::create))
        .route("/api/instances/:instance_id/devices/:key", axum::routing::delete(devices::revoke))
        .route("/api/instances/:instance_id/share", post(route_share_instance))
        .route("/api/instances/:instance_id/pending-shares", get(invites::pending_shares))
        .route(
            "/api/instances/:instance_id/pending-shares/:id",
            axum::routing::delete(invites::cancel_share),
        )
        .route("/api/instances/:instance_id/share-link", post(route_share_link_create))
        .route("/api/instances/:instance_id/sharing", get(sharing::settings).post(sharing::update))
        .route(
            "/api/instances/:instance_id/sharing/:cap_id",
            axum::routing::delete(sharing::revoke),
        )
        .route("/shared/:token", get(sharing::open).post(sharing::open))
        // Powerbox-offer: the receiver-grain's frontend POSTs here
        // when the user picks a source grain to introduce.
        .route("/api/powerbox/offer", post(route_api_powerbox_offer))
        .route("/api/publish/requests", get(route_api_publish_requests))
        .route("/api/publish/requests/:id/approve", post(route_api_publish_approve))
        .route("/api/publish/requests/:id/deny", post(route_api_publish_deny))
        .route("/api/powerbox/requests", get(route_api_powerbox_requests))
        .route(
            "/api/powerbox/requests/:request_id/approve",
            post(route_api_powerbox_request_approve),
        )
        .route("/api/powerbox/requests/:request_id/deny", post(route_api_powerbox_request_deny))
        // Console: introspect a grain's methods + invoke one live.
        .route("/api/grain/:id/methods", get(route_api_grain_methods))
        .route("/api/grain/:id/invoke", post(route_api_grain_invoke))
        .route("/api/grain/:id/schedule", post(route_api_grain_schedule))
        .route("/api/grain/:id/schedules", get(route_api_grain_schedules))
        .route("/api/grain/:id/schedule/:sched_id/cancel", post(route_api_grain_schedule_cancel))
        // Shell-side handoff issuer (issues a token redirecting to the
        // grain's /_handoff_redeem).
        .route("/api/grain-handoff", get(route_grain_handoff))
        .route("/_handoff", get(route_handoff_issue))
        // Grain-side handoff redeemer (consumes token + sets a per-
        // grain cookie). Lives in the same router because it's matched
        // by Host inside the handler.
        .route("/_handoff_redeem", get(route_handoff_redeem))
        // Path-based grain proxy — legacy /app/<id>/<path>. Also used
        // by the e2e-mvp script.
        .route("/app/:instance_id/*rest", axum::routing::any(route_app_proxy))
        // Catch-all: if Host matches a grain slug, do subdomain grain
        // dispatch; else 404.
        .fallback(route_grain_subdomain)
        .layer(axum::middleware::from_fn_with_state(state.clone(), route_by_host))
        .layer(axum::Extension(oauth::Callbacks::default()))
        .with_state(state)
}

pub async fn serve(state: AppState, addr: SocketAddr) -> Result<()> {
    if let Some(tok) = ensure_setup_token(&state.db)? {
        tracing::info!("platformd: no admin yet. Visit: http://{addr}/setup?token={tok}");
    }
    // Web Push: one shared context (VAPID key + HTTP client) for the
    // routes, and watchers that ping owners about pending powerbox
    // requests and pending egress approvals. Missing VAPID key ⇒
    // ctx.vapid = None ⇒ push routes 503 and the watchers no-op, but
    // the shell still serves.
    let push_ctx = std::sync::Arc::new(darude_platformd_lib::push::PushCtx::init(&state));
    tokio::task::spawn_local(darude_platformd_lib::push::watch_powerbox(
        state.clone(),
        push_ctx.clone(),
    ));
    tokio::task::spawn_local(darude_platformd_lib::push::watch_egress(
        state.clone(),
        push_ctx.clone(),
    ));
    let app = build_router(state).layer(axum::Extension(push_ctx));
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("platformd: http listener {addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use darude_broker::{Broker, Db};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn launch_dialog_skips_exactly_the_platform_served_interfaces() {
        // The shell keeps its own copy of the platform-synth list to decide
        // which requires the launch dialog asks for. When it lagged (no
        // self.v1), every app requiring Self demanded a provider grain that
        // cannot exist.
        let start =
            APP_MAIN_JS.find("const PLATFORM_SYNTH = [").expect("PLATFORM_SYNTH in main.js");
        let body = &APP_MAIN_JS[start..];
        let body = &body[body.find('[').unwrap() + 1..body.find("];").unwrap()];
        let mut js: Vec<&str> =
            body.split(',').map(|s| s.trim().trim_matches('"')).filter(|s| !s.is_empty()).collect();
        let mut rust = darude_platformd_lib::rpc::PLATFORM_SYNTH.to_vec();
        js.sort_unstable();
        rust.sort_unstable();
        assert_eq!(js, rust, "main.js PLATFORM_SYNTH drifted from rpc::PLATFORM_SYNTH");
    }

    #[test]
    fn session_cookie_marks_secure_only_over_https() {
        let insecure = session_cookie("tok", false);
        assert!(!insecure.to_str().unwrap().contains("Secure"));
        let secure = session_cookie("tok", true);
        assert!(secure.to_str().unwrap().contains("; Secure"));
        // Clearing keeps the attribute in sync so a Secure cookie can be
        // cleared by browsers that require it.
        assert!(clear_cookie(true).to_str().unwrap().contains("; Secure"));
        assert!(!clear_cookie(false).to_str().unwrap().contains("Secure"));
    }

    #[test]
    fn login_throttle_locks_after_cap_and_clears_on_success() {
        // Unique handle so the process-global map doesn't collide with other
        // tests.
        let h = "throttle-test-handle-alpha";
        assert!(!login_locked_out(h));
        for _ in 0..LOGIN_MAX_FAILS {
            login_record_failure(h);
        }
        assert!(login_locked_out(h), "locked after {LOGIN_MAX_FAILS} failures");
        login_clear_failures(h);
        assert!(!login_locked_out(h), "a success clears the lockout");
    }

    #[test]
    fn http_route_gate_matches_rights_or_owner() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // No requirement -> no gate (the catalog default).
        assert!(http_route_allows(&v(&["read"]), &v(&[])));
        // Requirement met by a granted right, or by the owner marker.
        assert!(http_route_allows(&v(&["read", "mutate"]), &v(&["mutate"])));
        assert!(http_route_allows(&v(&["owner"]), &v(&["mutate"])));
        // A read-only grant is refused the UI it can't be held to —
        // exact token match, no substring leniency.
        assert!(!http_route_allows(&v(&["read"]), &v(&["mutate"])));
        assert!(!http_route_allows(&v(&["mutate-ish"]), &v(&["mutate"])));
        assert!(!http_route_allows(&v(&[]), &v(&["write"])));
    }

    #[test]
    fn sanitize_cookie_header_strips_reserved() {
        // The shell session bearer is removed; unrelated cookies survive.
        assert_eq!(
            sanitize_cookie_header("darude_session=abc; theme=dark"),
            Some("theme=dark".to_string())
        );
        // Whitespace and ordering don't help the reserved cookie hide.
        assert_eq!(
            sanitize_cookie_header("theme=dark;  darude_grain=xyz ; lang=en"),
            Some("theme=dark; lang=en".to_string())
        );
        // A header carrying only reserved cookies collapses to None so the
        // caller omits the header entirely.
        assert_eq!(sanitize_cookie_header("darude_session=abc; darude_grain=xyz"), None);
        // Prefix/suffix collisions are not stripped (exact name match only).
        assert_eq!(
            sanitize_cookie_header("darude_session_x=keep; xdarude_grain=keep"),
            Some("darude_session_x=keep; xdarude_grain=keep".to_string())
        );
    }

    #[test]
    fn forward_headers_scrubs_session_cookie_and_darude_headers() {
        let mut inbound = axum::http::HeaderMap::new();
        inbound.insert(
            axum::http::header::COOKIE,
            "darude_session=secret; theme=dark".parse().unwrap(),
        );
        // A client-supplied identity header must never survive — identity is
        // injected from the authenticated session, not trusted from the wire.
        inbound.insert("x-darude-user-id", "999".parse().unwrap());
        inbound.insert("accept", "text/html".parse().unwrap());

        let out = forward_headers(&inbound);

        // Session bearer stripped, benign cookie kept.
        assert_eq!(
            out.get(axum::http::header::COOKIE).map(|v| v.to_str().unwrap()),
            Some("theme=dark")
        );
        // Spoofed identity header dropped; ordinary header preserved.
        assert!(out.get("x-darude-user-id").is_none());
        assert_eq!(out.get("accept").map(|v| v.to_str().unwrap()), Some("text/html"));
    }

    #[test]
    fn forward_headers_drops_cookie_when_only_reserved() {
        let mut inbound = axum::http::HeaderMap::new();
        inbound.insert(axum::http::header::COOKIE, "darude_grain=xyz".parse().unwrap());
        let out = forward_headers(&inbound);
        assert!(out.get(axum::http::header::COOKIE).is_none());
    }

    #[test]
    fn header_or_falls_back_on_illegal_bytes() {
        // A clean value round-trips; a newline (illegal in a header) yields
        // the fallback instead of panicking the request task.
        assert_eq!(header_or("user-42", "0").to_str().unwrap(), "user-42");
        assert_eq!(header_or("bad\nvalue", "0").to_str().unwrap(), "0");
    }

    #[test]
    fn sanitize_next_path_keeps_only_same_origin_header_safe_paths() {
        // Ordinary same-origin paths pass through (percent-encoded ones
        // included: they are visible ASCII).
        assert_eq!(sanitize_next_path(Some("/shell/")).as_deref(), Some("/shell/"));
        assert_eq!(sanitize_next_path(Some("/a?b=c%20d#e")).as_deref(), Some("/a?b=c%20d#e"));
        // Off-origin spellings are refused.
        assert_eq!(sanitize_next_path(Some("https://evil.example/")), None);
        assert_eq!(sanitize_next_path(Some("//evil.example/")), None);
        assert_eq!(sanitize_next_path(Some("/\\evil.example/")), None);
        assert_eq!(sanitize_next_path(Some("shell/")), None);
        // Bytes illegal in a `location` header are refused rather than
        // reaching a header builder that would panic the request task.
        assert_eq!(sanitize_next_path(Some("/%0A")).as_deref(), Some("/%0A"));
        assert_eq!(sanitize_next_path(Some("/\n")), None);
        assert_eq!(sanitize_next_path(Some("/a\r\nSet-Cookie: x=y")), None);
        assert_eq!(sanitize_next_path(Some("/a b")), None);
        assert_eq!(sanitize_next_path(Some("/é")), None);
        assert_eq!(sanitize_next_path(None), None);
    }

    #[test]
    fn redirect_with_an_illegal_location_degrades_to_root() {
        let r = redirect("/\nX-Injected: 1");
        assert_eq!(r.status(), StatusCode::FOUND);
        assert_eq!(r.headers().get("location").unwrap(), "/");
    }

    #[test]
    fn same_origin_request_admits_the_shell_and_refuses_grains_and_strangers() {
        let ok = |o: Option<&str>, s: Option<&str>| same_origin_request("darude.example.com", o, s);
        // The shell's own origin, with the implicit https port.
        assert!(ok(Some("https://darude.example.com"), None));
        assert!(ok(Some("https://darude.example.com:443"), Some("same-origin")));
        // A grain subdomain is same-SITE but not same-origin: refused.
        assert!(!ok(Some("https://chat-abc.darude.example.com"), Some("same-site")));
        // Cross-site, opaque, and wrong-port origins: refused.
        assert!(!ok(Some("https://evil.example"), Some("cross-site")));
        assert!(!ok(Some("null"), None));
        assert!(!ok(Some("https://darude.example.com:8443"), None));
        // No Origin: a non-browser (no Sec-Fetch-Site) or a user-initiated
        // navigation passes; a browser reporting another site does not.
        assert!(ok(None, None));
        assert!(ok(None, Some("same-origin")));
        assert!(ok(None, Some("none")));
        assert!(!ok(None, Some("same-site")));
        assert!(!ok(None, Some("cross-site")));
        // Loopback dev: 127.0.0.1 and localhost are one origin, port-matched.
        let dev = |o: &str| same_origin_request("localhost:7777", Some(o), None);
        assert!(dev("http://localhost:7777"));
        assert!(dev("http://127.0.0.1:7777"));
        assert!(!dev("http://localhost:7778"));
        assert!(!dev("http://chat-abc.localhost:7777"));
    }

    #[test]
    fn audit_read_scope_filters_by_caretaker() {
        // The pull-story read scope (docs/audit.md): unscoped for admin,
        // caretaker-subtree-filtered for a principal, empty-set fails closed.
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        let mk = |cid: &str, sid: &str| darude_broker::AuditInput {
            caretaker_id: cid.into(),
            subject_id: sid.into(),
            session_id: None,
            interface: Some("llm.chat.v1".into()),
            operation: "chat".into(),
            status: darude_broker::AuditStatus::Ok,
            error: None,
        };
        // c1/c3 are caps in Alice's subtree; c2 is another principal's. Note
        // c3's subject is a *foreign* grain — a delegate using Alice's share —
        // which caretaker-scoping catches and subject-scoping would miss.
        broker.audit(&mk("c1", "alice-grain")).unwrap();
        broker.audit(&mk("c2", "bob-grain")).unwrap();
        broker.audit(&mk("c3", "carol-grain")).unwrap();
        broker.flush_audit().unwrap();

        // Admin (None) sees the whole node's log.
        assert_eq!(query_audit_rows(&db, None, 100).unwrap().len(), 3);

        // Scoped to Alice's cap subtree {c1, c3}: her two exercises, including
        // the one made by a foreign subject through a cap she rooted.
        let alice: std::collections::HashSet<String> =
            ["c1".to_string(), "c3".to_string()].into_iter().collect();
        let scoped = query_audit_rows(&db, Some(&alice), 100).unwrap();
        assert_eq!(scoped.len(), 2);
        assert!(scoped.iter().all(|r| r["caretaker_id"] != "c2"));

        // A principal with no authority sees nothing — never the global log.
        let empty = std::collections::HashSet::new();
        assert!(query_audit_rows(&db, Some(&empty), 100).unwrap().is_empty());
    }

    /// wake_via round-trips an EnsureRunning command and surfaces
    /// the supervisor's reply. A mock loop stands in for the
    /// supervisor command handler.
    #[tokio::test]
    async fn wake_via_relays_supervisor_result() {
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<darude_platformd_lib::state::SupervisorCmd>();
        // Mock supervisor: reply Ok for "good", Err for anything else.
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                if let darude_platformd_lib::state::SupervisorCmd::EnsureRunning {
                    instance_id,
                    respond,
                } = cmd
                {
                    let r = if instance_id == "good" { Ok(()) } else { Err("boom".to_string()) };
                    let _ = respond.send(r);
                }
            }
        });
        assert!(wake_via(Some(&tx), "good").await.is_ok());
        let err = wake_via(Some(&tx), "bad").await.unwrap_err();
        assert_eq!(err, "boom");
    }

    /// No supervisor channel → immediate, descriptive error rather
    /// than a hang.
    #[tokio::test]
    async fn wake_via_without_supervisor_errs() {
        let err = wake_via(None, "x").await.unwrap_err();
        assert!(err.contains("no supervisor"));
    }

    /// If the supervisor drops the responder without replying, the
    /// caller gets an error (not a hang).
    #[tokio::test]
    async fn wake_via_dropped_responder_errs() {
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<darude_platformd_lib::state::SupervisorCmd>();
        tokio::spawn(async move {
            // Receive and immediately drop the responder.
            while let Some(cmd) = rx.recv().await {
                drop(cmd);
            }
        });
        let err = wake_via(Some(&tx), "x").await.unwrap_err();
        assert!(err.contains("dropped"), "got: {err}");
    }

    /// launched_response surfaces the grain with an HTTP route as
    /// the primary, even when it's not first in manifest order. For
    /// chat-stack (provider, enforcer, chat) the chat grain — last,
    /// but the only one routed — must be what the UI gets back, so
    /// the user lands on the chat UI rather than the routeless
    /// provider.
    #[tokio::test]
    async fn launched_response_surfaces_routed_grain_as_primary() {
        use darude_platformd_lib::install::{InstalledInstance, LaunchedGrain};
        let m = darude_platformd_lib::manifest::parse(
            "id: x\nname: X\nversion: '0'\nruntime: { type: image, image: darude.local/t, command: [/bin/true] }\n",
        )
        .unwrap();
        let mk = |grain: &str, inst: &str, route: Option<&str>| LaunchedGrain {
            grain_id: grain.into(),
            instance: InstalledInstance {
                instance_id: inst.into(),
                package_id: "pkg".into(),
                manifest: m.clone(),
                app_dir_rel: String::new(),
                app_dir_abs: PathBuf::from("/tmp"),
                state_dir: PathBuf::from("/tmp"),
                run_dir: PathBuf::from("/tmp"),
                route_host: route.map(|s| s.into()),
            },
        };
        let launched = vec![
            mk("provider", "i-prov", None),
            mk("enforcer", "i-enf", None),
            mk("chat", "i-chat", Some("chat-abc")),
        ];
        let resp = launched_response(&launched, "pkg", "http", "localhost:7777");
        assert_eq!(resp.status(), 200);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["instanceId"], "i-chat", "routed grain is primary");
        assert_eq!(v["routeUrl"], "http://chat-abc.localhost:7777/");
        assert_eq!(v["instances"].as_array().unwrap().len(), 3);
        // An unrouted-only set falls back to the first grain.
        let resp = launched_response(&launched[..2], "pkg", "http", "localhost:7777");
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["instanceId"], "i-prov");
        // An empty set is an error response, never a panic.
        let resp = launched_response(&[], "pkg", "http", "localhost:7777");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn test_state() -> AppState {
        let db = Db::memory().unwrap();
        let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
        AppState::new(darude_platformd_lib::state::AppStateInner {
            db,
            broker,
            snapshot: darude_platformd_lib::snapshot::SupervisorSnapshot::new(),
            data_dir: PathBuf::from("/tmp"),
            workspace_root: PathBuf::from("/tmp"),
            server_salt: "salt".into(),
            public_host: "localhost:7777".into(),
            public_scheme: "http".into(),
            supervisor_tx: None,
            events: Default::default(),
        })
    }

    #[test]
    fn egress_scope_payload_parses_the_any_vs_nothing_distinction() {
        // `hosts: null` is "any host"; `hosts: []` is a legal scope that
        // reaches nothing (park a grain without severing its capability).
        // Conflating them would make an empty box silently grant
        // everything, which is the wrong direction to be wrong in.
        assert_eq!(scope_from_payload(None), darude_broker::EgressScope::Any);
        assert_eq!(scope_from_payload(Some(vec![])), darude_broker::EgressScope::Hosts(vec![]));
        // Entries are normalized, and blanks dropped rather than becoming
        // an empty pattern that matches nothing useful.
        assert_eq!(
            scope_from_payload(Some(vec![
                "  API.Example.com ".into(),
                "".into(),
                "*.b.com".into()
            ])),
            darude_broker::EgressScope::Hosts(vec!["api.example.com".into(), "*.b.com".into()])
        );
    }

    #[test]
    fn egress_scope_edit_is_bounded_by_the_owners_root() {
        let st = test_state();
        let alice = darude_platformd_lib::users::create_user(
            &st.db,
            "alice",
            "Alice",
            "hunter2hunter2",
            false,
        )
        .unwrap();
        darude_platformd_lib::owners::set_owner(&st.broker, "inst-1", &alice.id, &["owner".into()])
            .unwrap();
        let root =
            darude_platformd_lib::users::ensure_user_egress_root(&st.broker, &st.db, &alice.id)
                .unwrap();
        st.broker
            .set_egress_scope(
                &root,
                &darude_broker::EgressScope::Hosts(vec!["*.example.com".into()]),
            )
            .unwrap();

        // Granting a grain a host inside the ceiling works, and creates the
        // capability if it has none — the recovery path for a severed cap.
        let cap = st
            .broker
            .attenuate_egress_cap(
                &root,
                "inst-1",
                &darude_broker::EgressScope::Hosts(vec!["api.example.com".into()]),
                Some("shell"),
            )
            .unwrap();
        assert_eq!(
            st.broker.egress_authority("inst-1").unwrap(),
            Some(darude_broker::EgressScope::Hosts(vec!["api.example.com".into()]))
        );
        // Past the ceiling is refused: an owner cannot hand a grain more
        // than they hold themselves.
        assert!(st
            .broker
            .set_egress_scope(
                &cap,
                &darude_broker::EgressScope::Hosts(vec!["elsewhere.com".into()])
            )
            .is_err());
    }

    #[test]
    fn launch_gate_published_restricted_admin_anon() {
        let st = test_state();
        // A package, default published.
        st.db
            .with(|c| {
                c.execute(
                    "INSERT INTO app_packages
                       (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                     VALUES ('pkg','u','r','c','{}',0)",
                    [],
                )
            })
            .unwrap();
        let alice = darude_platformd_lib::users::create_user(
            &st.db,
            "alice",
            "Alice",
            "hunter2hunter2",
            false,
        )
        .unwrap();
        let admin = darude_platformd_lib::users::create_user(
            &st.db,
            "boss",
            "Boss",
            "hunter2hunter2",
            true,
        )
        .unwrap();
        let mut anon = alice.clone();
        anon.is_anonymous = true;

        // Published: real user + admin pass; anonymous is refused.
        assert!(check_launch_allowed(&st, &alice, "pkg").is_ok());
        assert!(check_launch_allowed(&st, &admin, "pkg").is_ok());
        assert!(check_launch_allowed(&st, &anon, "pkg").is_err());

        // Restricted: only grant-holders (and admins) pass.
        st.broker.set_launch_policy("pkg", "restricted").unwrap();
        assert!(check_launch_allowed(&st, &alice, "pkg").is_err());
        assert!(check_launch_allowed(&st, &admin, "pkg").is_ok());
        let root =
            darude_platformd_lib::users::user_root_cap_id(&st.db, &alice.id).unwrap().unwrap();
        st.broker.grant_launch(&alice.id, "pkg", &root).unwrap();
        assert!(check_launch_allowed(&st, &alice, "pkg").is_ok());
    }

    fn state_for(scheme: &str, host: &str) -> AppState {
        let db = Db::memory().unwrap();
        let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
        AppState::new(darude_platformd_lib::state::AppStateInner {
            db,
            broker,
            snapshot: darude_platformd_lib::snapshot::SupervisorSnapshot::new(),
            data_dir: PathBuf::from("/tmp"),
            workspace_root: PathBuf::from("/tmp"),
            server_salt: "salt".into(),
            public_host: host.into(),
            public_scheme: scheme.into(),
            supervisor_tx: None,
            events: Default::default(),
        })
    }

    #[test]
    fn grain_cookie_attrs_cross_site_when_framable() {
        // localhost dev: `x.localhost` vs `localhost` are host-only sites,
        // so the shell iframing a grain is genuinely CROSS-site — emit the
        // CHIPS attributes so embedded grains work there.
        assert_eq!(
            grain_cookie_attrs(&state_for("http", "localhost:7777")),
            "SameSite=None; Secure; Partitioned"
        );
        assert_eq!(
            grain_cookie_attrs(&state_for("http", "127.0.0.1:7777")),
            "SameSite=None; Secure; Partitioned"
        );
        // Real domain (any scheme): grain hosts are `<slug>.<shell-host>`,
        // same-site with the shell — Lax reaches the iframe, and unlike
        // Partitioned it also rides service-worker script fetches (Chrome
        // withholds CHIPS cookies from those, which 302-bounced PWA grains'
        // SW registration into /_handoff).
        // ...and Secure whenever the deploy is https: the grain cookie is a
        // seven-day bearer.
        assert_eq!(
            grain_cookie_attrs(&state_for("https", "darude.example.com")),
            "SameSite=Lax; Secure"
        );
        assert_eq!(grain_cookie_attrs(&state_for("http", "darude.example.com")), "SameSite=Lax");
    }

    #[test]
    fn grain_set_cookies_get_cross_site_iframe_attrs() {
        // An upstream grain's own session cookie (HedgeDoc's connect.sid,
        // here SameSite=Lax with no Secure) must be re-stamped so it
        // survives being framed cross-site, while its other attributes
        // (Path, HttpOnly, Max-Age) are preserved. Cross-site framing only
        // happens on localhost (host-only sites), so that's where the CHIPS
        // re-stamp applies.
        let state = state_for("http", "localhost:7777");
        let resp = Response::builder()
            .header("set-cookie", "connect.sid=abc; Path=/; HttpOnly; SameSite=Lax")
            .header("set-cookie", "io=xyz; Path=/; Secure")
            .header("content-type", "text/html")
            .body(Body::empty())
            .unwrap();
        let out = rewrite_grain_set_cookies(resp, &state);
        let cookies: Vec<String> = out
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert_eq!(cookies.len(), 2);
        for c in &cookies {
            assert!(c.ends_with("SameSite=None; Secure; Partitioned"), "{c}");
            // The app's own SameSite/Secure must not survive duplicated.
            assert_eq!(c.matches("SameSite").count(), 1, "{c}");
            assert_eq!(c.to_ascii_lowercase().matches("secure").count(), 1, "{c}");
        }
        assert!(cookies[0].starts_with("connect.sid=abc; Path=/; HttpOnly"));
        assert!(cookies[1].starts_with("io=xyz; Path=/"));
        // Untouched header survives.
        assert_eq!(out.headers().get("content-type").unwrap(), "text/html");
    }

    #[test]
    fn grain_set_cookies_plain_http_stay_lax() {
        // No secure context (plain-http non-loopback): leave cookies as
        // the app effectively intended — just SameSite=Lax.
        let state = state_for("http", "darude.example.com");
        let resp = Response::builder()
            .header("set-cookie", "connect.sid=abc; Path=/; HttpOnly")
            .body(Body::empty())
            .unwrap();
        let out = rewrite_grain_set_cookies(resp, &state);
        let c = out.headers().get("set-cookie").unwrap().to_str().unwrap();
        assert_eq!(c, "connect.sid=abc; Path=/; HttpOnly; SameSite=Lax");
    }

    #[test]
    fn grain_set_cookies_noop_without_cookies() {
        let state = state_for("https", "darude.example.com");
        let resp =
            Response::builder().header("content-type", "text/html").body(Body::empty()).unwrap();
        let out = rewrite_grain_set_cookies(resp, &state);
        assert!(out.headers().get("set-cookie").is_none());
    }

    /// Only an admin sees or decides what grains have submitted.
    #[tokio::test]
    async fn publish_requests_are_for_admins() {
        let state = test_state();
        state
            .db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit,
                                               manifest_json, created_at)
                     VALUES ('ws', 'file:///nonexistent', '', '', '{}', 0);
                     INSERT INTO app_instances (id, package_id, name, state_path, route_path,
                                                status, created_at)
                     VALUES ('me', 'ws', 'Workspace', '', '', 'x', 0);
                     INSERT INTO app_submissions (id, instance_id, app_id, note, status, created_at)
                     VALUES ('s', 'me', 'notes', '', 'pending', 0);",
                )
            })
            .unwrap();
        let call = |cookie: Option<String>, method: &'static str, path: &'static str| {
            let app = build_router(state.clone());
            async move {
                let mut req = Request::builder().method(method).uri(path);
                if let Some(c) = cookie {
                    req = req.header("cookie", c);
                }
                let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let status = resp.status().as_u16();
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let login = |name: &str, admin: bool| {
            let u = create_user(&state.db, name, name, "password1234", admin).unwrap();
            let s = darude_platformd_lib::auth::create_session(&state.db, &u.id, None).unwrap();
            Some(format!("darude_session={}", s.id))
        };
        let (user, admin) = (login("bob", false), login("alice", true));
        let list = "/api/publish/requests";
        assert_eq!(call(None, "GET", list).await.0, 401);
        assert_eq!(call(user.clone(), "GET", list).await.1, r#"{"requests":[]}"#);
        assert!(call(admin.clone(), "GET", list).await.1.contains(r#""appId":"notes""#));
        for act in ["/api/publish/requests/s/approve", "/api/publish/requests/s/deny"] {
            assert_eq!(call(None, "POST", act).await.0, 401);
            assert_eq!(call(user.clone(), "POST", act).await.0, 403);
        }
        // Its files are missing, so it can't be published; it can be denied, once.
        assert_ne!(call(admin.clone(), "POST", "/api/publish/requests/s/approve").await.0, 200);
        assert_eq!(call(admin.clone(), "POST", "/api/publish/requests/s/deny").await.0, 200);
        assert_eq!(call(admin, "POST", "/api/publish/requests/s/deny").await.0, 409);
    }

    #[tokio::test]
    async fn setup_flow_creates_first_admin() {
        let state = test_state();
        let tok = ensure_setup_token(&state.db).unwrap().unwrap();
        let app = build_router(state.clone());

        let req = Request::builder()
            .method("POST")
            .uri("/setup")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "token": tok, "handle": "alice", "displayName": "Alice",
                    "password": "hunter2hunter2"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200, "setup should succeed");
        assert!(resp.headers().contains_key("set-cookie"));
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["user"]["handle"], "alice");
        assert_eq!(v["user"]["is_admin"], true);
    }

    #[tokio::test]
    async fn account_invites_bind_the_handle_and_create_only_a_regular_session() {
        use serde_json::{json, Value};
        let state = test_state();
        create_user(&state.db, "host", "Admin", "password123", true).unwrap();
        let sharer = create_user(&state.db, "peer", "Peer", "password123", false).unwrap();
        stage_instance(&state, "pkg", "inst", FORGE_LIKE);
        let cookie = |name| format!("{SESSION_COOKIE_NAME}={}", login_token(&state, name, ""));
        let admin = cookie("host");
        let peer = cookie("peer");
        let app = build_router(state.clone());
        let request = |method: &str, path: &str, cookie: &str, body: Value| {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let service = app.clone();
            async move { service.oneshot(req).await.unwrap() }
        };
        async fn value(response: Response) -> Value {
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        let issue = json!({"handle":" Maple "});
        let api = "/api/invites";
        assert_eq!(request("POST", api, "", issue.clone()).await.status(), 401);
        assert_eq!(request("POST", api, &peer, issue.clone()).await.status(), 403);
        assert_eq!(request("GET", api, &peer, Value::Null).await.status(), 403);
        let response = request("POST", api, &admin, issue.clone()).await;
        assert_eq!(response.status(), 201);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let issued = value(response).await;
        let (path, token) = issued["path"].as_str().unwrap().split_once('#').unwrap();
        assert_eq!(path, "/invite/maple");
        assert_eq!(request("POST", api, &admin, issue).await.status(), 409);
        let list = value(request("GET", api, &admin, Value::Null).await).await;
        assert_eq!(list, json!([issued["invite"]]));
        assert!(!list.to_string().contains(token));
        let revoke = format!("{api}/{}", list[0]["id"].as_str().unwrap());
        assert_eq!(request("DELETE", &revoke, &peer, Value::Null).await.status(), 403);

        assert!(issued["invite"].get("expiresAt").is_none());
        let share = "/api/instances/inst/share";
        let pending = "/api/instances/inst/pending-shares";
        let data = json!({"handle":"maple","permissions":["read"],"inviteId":list[0]["id"]});
        assert_eq!(request("GET", pending, "", Value::Null).await.status(), 401);
        assert_eq!(request("POST", share, &peer, data.clone()).await.status(), 403);
        let queued = value(request("POST", share, &admin, data.clone()).await).await;
        assert_eq!(queued["pending"], true);
        assert!(queued.get("capabilityId").is_none());
        let id = queued["pendingShareId"].as_str().unwrap();
        let cancel = format!("{pending}/{id}");
        assert_eq!(value(request("GET", pending, &peer, Value::Null).await).await, json!([]));
        assert_eq!(request("DELETE", &cancel, &peer, Value::Null).await.status(), 404);
        assert_eq!(request("DELETE", &cancel, &admin, Value::Null).await.status(), 200);
        assert_eq!(value(request("GET", pending, &admin, Value::Null).await).await, json!([]));

        // A non-admin can share by exact handle, within their own permissions.
        let direct = json!({"handle":"peer","permissions":["read","write"]});
        let parent = value(request("POST", share, &admin, direct).await).await;
        let parent = parent["capabilityId"].as_str().unwrap();
        let over = json!({"handle":"maple","permissions":["owner"]});
        assert_eq!(request("POST", share, &peer, over).await.status(), 403);
        let initial = json!({"handle":"Maple","permissions":["read","write"]});
        let saved = value(request("POST", share, &peer, initial).await).await;
        assert_eq!(saved["pending"], true);
        let edit = json!({"handle":"maple","permissions":["read"],"tag":"review"});
        let saved = value(request("POST", share, &peer, edit).await).await;
        let response = request("GET", pending, &peer, Value::Null).await;
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        assert_eq!(
            value(response).await,
            json!([{
                "id": saved["pendingShareId"], "handle":"maple", "permissions":["read"],
                "tag":"review", "offerer":"peer"
            }])
        );
        let page = request("GET", path, "", Value::Null).await;
        assert_eq!(page.headers()["referrer-policy"], "no-referrer");
        let check = format!("{path}/check");
        assert_eq!(request("POST", &check, "", json!({"token":token})).await.status(), 200);
        assert!(get_user_by_handle(&state.db, "maple").unwrap().is_none());
        let account = json!({"token":token,"displayName":"Maple Grove","password":"new password"});
        assert_eq!(request("POST", path, &peer, account.clone()).await.status(), 409);
        assert_eq!(request("POST", "/invite/different", "", account.clone()).await.status(), 410);
        let mut bad = account.clone();
        bad["isAdmin"] = true.into();
        assert_eq!(request("POST", path, "", bad).await.status(), 422);
        let mut bad = account.clone();
        bad["password"] = "short".into();
        assert_eq!(request("POST", path, "", bad).await.status(), 400);
        let guest = darude_platformd_lib::users::create_anonymous_user(&state.db).unwrap();
        let session = create_session(&state.db, &guest.id, None).unwrap();
        let response = request(
            "POST",
            path,
            &format!("{SESSION_COOKIE_NAME}={}", session.id),
            account.clone(),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert!(darude_platformd_lib::auth::find_session(&state.db, &session.id)
            .unwrap()
            .is_none());
        let cookie = response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let me = value(request("GET", "/api/me", cookie, Value::Null).await).await;
        assert_eq!(me["handle"], "maple");
        assert_eq!(me["display_name"], "Maple Grove");
        assert_eq!(me["is_admin"], false);
        let recipient = get_user_by_handle(&state.db, "maple").unwrap().unwrap();
        let access = || {
            darude_platformd_lib::owners::check_app_access_full(
                &state.broker,
                &state.db,
                &recipient.id,
                "inst",
            )
            .unwrap()
        };
        let grant = access().unwrap();
        assert_eq!(grant.display_tag.as_deref(), Some("review"));
        assert_eq!(grant.rights_json, r#"["read"]"#);
        let cap = state.broker.get_capability(&grant.cap_id.unwrap()).unwrap().unwrap();
        assert_eq!(cap.parent_id.as_deref(), Some(parent));
        assert_eq!(cap.offerer_username.as_deref(), Some(sharer.handle.as_str()));
        assert_eq!(value(request("GET", pending, &admin, Value::Null).await).await, json!([]));
        // A stale selection cannot turn into a direct grant.
        assert_eq!(request("POST", share, &admin, data).await.status(), 409);
        state.broker.sever(parent, "withdraw access").unwrap();
        assert!(access().is_none());
        assert_eq!(request("POST", path, "", account).await.status(), 410);
        assert_eq!(value(request("GET", api, &admin, Value::Null).await).await, json!([]));
        assert_eq!(
            request("POST", "/login", "", json!({"handle":"maple","password":"new password"}))
                .await
                .status(),
            200
        );
    }

    #[tokio::test]
    async fn login_logout_round_trip() {
        let state = test_state();
        create_user(&state.db, "bob", "Bob", "hunter2hunter2", false).unwrap();

        // bad password
        let app = build_router(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({"handle":"bob","password":"wrong"}).to_string()))
            .unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 401);

        // good password
        let app = build_router(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"handle":"bob","password":"hunter2hunter2"}).to_string(),
            ))
            .unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 200);
        let cookie = r.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
        let token = cookie
            .split(';')
            .next()
            .unwrap()
            .trim_start_matches(&format!("{SESSION_COOKIE_NAME}="));

        // /api/me works with the cookie
        let app = build_router(state.clone());
        let req = Request::builder()
            .method("GET")
            .uri("/api/me")
            .header("cookie", format!("{SESSION_COOKIE_NAME}={token}"))
            .body(Body::empty())
            .unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 200);
        let body = to_bytes(r.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["handle"], "bob");

        // /api/me fails without it
        let app = build_router(state.clone());
        let req = Request::builder().uri("/api/me").body(Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 401);
    }

    #[tokio::test]
    async fn root_redirects_to_login_when_unauthed() {
        let state = test_state();
        // Add an admin so /setup isn't the answer.
        create_user(&state.db, "admin", "A", "hunter2hunter2", true).unwrap();
        let app = build_router(state);
        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 302);
        assert_eq!(r.headers().get("location").unwrap(), "/login");
    }

    #[tokio::test]
    async fn login_get_redirects_to_setup_when_no_admin() {
        let state = test_state();
        let app = build_router(state);
        let req = Request::builder().uri("/login").body(Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), 302);
        assert_eq!(r.headers().get("location").unwrap(), "/setup");
    }

    fn login_token(state: &AppState, handle: &str, _password: &str) -> String {
        let s = darude_platformd_lib::auth::create_session(
            &state.db,
            &darude_platformd_lib::users::get_user_by_handle(&state.db, handle)
                .unwrap()
                .unwrap()
                .id,
            None,
        )
        .unwrap();
        // create_session returns the session row; the cookie value is its id.
        s.id
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-fake-png-body-bytes";

    #[tokio::test]
    async fn avatar_upload_serve_and_grain_intercept() {
        let state = test_state();
        let user = create_user(&state.db, "alice", "Alice Wonder", "hunter2hunter2", true).unwrap();
        let token = login_token(&state, "alice", "hunter2hunter2");
        let cookie = format!("{SESSION_COOKIE_NAME}={token}");

        // Before upload, /api/me reports no avatar.
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .uri("/api/me")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(v["avatar_updated_at"].is_null());

        // Upload a PNG.
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/me/avatar")
                    .header("cookie", &cookie)
                    .header("content-type", "image/png")
                    .body(Body::from(PNG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert!(v["avatar_updated_at"].is_i64(), "avatar_updated_at now set");

        // A mislabelled body is rejected (declared jpeg, bytes are png).
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/me/avatar")
                    .header("cookie", &cookie)
                    .header("content-type", "image/jpeg")
                    .body(Body::from(PNG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 400);

        // GET serves the stored bytes with the right content type.
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .uri("/api/me/avatar")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers().get("content-type").unwrap(), "image/png");
        let got = to_bytes(r.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&got[..], PNG);

        // Unauthenticated GET is rejected.
        let app = build_router(state.clone());
        let r = app
            .oneshot(Request::builder().uri("/api/me/avatar").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // The grain-facing serving path: a request keyed on the stable
        // X-Darude-User-Id returns the same bytes, never forwarding to a grain.
        let resp = serve_grain_avatar(&state, "inst-xyz", &format!("{}.webp", user.id));
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
        let got = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&got[..], PNG);

        // An unknown id falls back to a generated SVG, not a 404, so a
        // stale embed never shows a broken image.
        let resp = serve_grain_avatar(&state, "inst-xyz", "totally-unknown.webp");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/svg+xml; charset=utf-8");

        // The handle-keyed form (used by identity-bearing bridge apps like
        // forgejo) resolves by global login handle, independent of instance.
        let resp = serve_grain_avatar(&state, "any-instance", "by-handle/alice.webp");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
        let got = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&got[..], PNG);
        // Unknown handle → generated initials, not a 404.
        let resp = serve_grain_avatar(&state, "any-instance", "by-handle/nobody.webp");
        assert_eq!(resp.status(), 200);
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("image/svg+xml"));

        // DELETE removes it; afterwards a resolvable user with no upload also
        // gets generated initials.
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/me/avatar")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let resp = serve_grain_avatar(&state, "inst-xyz", &format!("{}.webp", user.id));
        assert_eq!(resp.status(), 200);
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("image/svg+xml"));
    }

    #[test]
    fn initials_and_svg_escape() {
        assert_eq!(initials_of("Alice Wonder"), "AW");
        assert_eq!(initials_of("madonna"), "M");
        assert_eq!(initials_of("   "), "?");
        // Display-name metacharacters can't break out of the SVG text node.
        let svg = initials_avatar_svg("<b>& Co", "seed");
        assert!(!svg.contains("<b>"));
        assert!(svg.contains("&lt;") || svg.contains("&amp;"));
        assert!(svg.starts_with("<svg"));
    }

    // Force the Arc-bounds error visible at compile time if we drop a field
    // unintentionally.
    #[allow(dead_code)]
    fn assert_state_clone() {
        fn assert<T: Clone + Send + Sync + 'static>() {}
        assert::<AppState>();
        let _ = Arc::new(());
    }

    /// Stage an installed package (manifest on disk) + a live instance
    /// row, so the manifest-reading paths (delivery_rights_for, the bind
    /// receiving-shape check) have something real to look at.
    fn stage_instance(state: &AppState, pkg: &str, inst: &str, manifest_yaml: &str) {
        let dir = std::env::temp_dir().join(format!("darude-http-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("darude.app.yaml"), manifest_yaml).unwrap();
        state
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO app_packages
                       (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                     VALUES (?1, ?2, 'r', 'c', '{}', 0)",
                    rusqlite::params![pkg, format!("file://{}", dir.display())],
                )?;
                c.execute(
                    "INSERT INTO app_instances (id, package_id, name, state_path, route_path, status, created_at)
                     VALUES (?1, ?2, ?1, '/tmp', ?1, 'running', 0)",
                    rusqlite::params![inst, pkg],
                )
            })
            .unwrap();
    }

    const FORGE_LIKE: &str = "id: forge\nname: Forge\nversion: '0'\n\
        runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
        rights: [read, write]\n\
        api: forge.v1\n";

    #[test]
    fn powerbox_delegation_is_bounded_by_the_source_grant() {
        let state = test_state();
        let user = create_user(&state.db, "peer", "Peer", "hunter2hunter2", false).unwrap();
        let mut grant = darude_platformd_lib::owners::AccessGrant {
            rights_json: r#"["view"]"#.into(),
            cap_id: Some("parent".to_string()),
            display_tag: None,
        };
        let view = Some(vec!["view".to_string()]);
        let edit = Some(vec!["edit".to_string()]);
        assert_eq!(powerbox_rights(&user, Some(&grant), None).unwrap(), view);
        assert_eq!(powerbox_rights(&user, Some(&grant), view.clone()).unwrap(), view);
        assert!(powerbox_rights(&user, Some(&grant), edit.clone()).is_err());
        assert!(powerbox_rights(&user, None, None).is_err());
        grant.rights_json = r#"["owner"]"#.into();
        assert_eq!(powerbox_rights(&user, Some(&grant), None).unwrap(), None);
        assert_eq!(powerbox_rights(&user, Some(&grant), edit.clone()).unwrap(), edit);
    }

    /// An agent-share delivery attenuates to the share's rights ∩ the
    /// grain's declared rights (now one vocabulary). None only when the
    /// grain declares no rights (a pure provider: all-or-nothing cap).
    #[test]
    fn delivery_rights_intersect_declared() {
        let st = test_state();
        stage_instance(&st, "pkg", "inst", FORGE_LIKE); // rights: [read, write]
                                                        // read-only share → read-only delivery.
        assert_eq!(
            delivery_rights_for(&st.db, "inst", &["read".into()]),
            Some(vec!["read".into()])
        );
        // Extras outside the vocabulary are dropped, declared ones kept.
        assert_eq!(
            delivery_rights_for(&st.db, "inst", &["read".into(), "write".into(), "owner".into()]),
            Some(vec!["read".into(), "write".into()])
        );
        // A share of nothing in-vocabulary → an empty (read-nothing) cap.
        assert_eq!(delivery_rights_for(&st.db, "inst", &["view".into()]), Some(vec![]));

        // A grain with no declared rights → None (deliver full authority).
        stage_instance(
            &st,
            "pkg2",
            "prov",
            "id: p\nname: P\nversion: '0'\n\
             runtime: { type: image, image: darude.local/t, command: [/bin/true] }\n\
             api: llm.chat.v1\n",
        );
        assert_eq!(delivery_rights_for(&st.db, "prov", &["complete".into()]), None);
    }

    /// Updating is for whoever manages the grain, and publishing for admins;
    /// an update must name the current release and exactly what it adds.
    #[tokio::test]
    async fn updates_check_who_asks_and_what_they_reviewed() {
        let state = test_state();
        stage_instance(&state, "pkg", "forge", FORGE_LIKE);
        let release = |id: &str, extra: &str| {
            state.db.with(|c| {
                c.execute(
                    "INSERT INTO app_releases (id, package_id, digest, image_digest, manifest_yaml,
                                               version, app_dir, created_at)
                     VALUES (?1, 'pkg', ?1, 'sha256:x', ?2, ?1, '/nonexistent', 0)",
                    rusqlite::params![id, format!("{FORGE_LIKE}{extra}")],
                )
                .unwrap();
            });
        };
        release("r1", "");
        release("r2", "caps: [CAP_CHOWN]\n");
        state.db.with(|c| {
            c.execute_batch(
                "UPDATE app_packages SET current_release_id = 'r2', origin = 'upload';
                 UPDATE app_instances SET release_id = 'r1';",
            )
            .unwrap();
        });
        let user = |n: &str, admin| create_user(&state.db, n, n, "hunter2hunter2", admin).unwrap();
        let (owner, peer, _admin) = (user("owner", false), user("peer", false), user("root", true));
        darude_platformd_lib::owners::set_owner(&state.broker, "forge", &owner.id, &[]).unwrap();
        let call = |who: &UserRow, method: &str, path: &str, body: &str| {
            let session = create_session(&state.db, &who.id, None).unwrap();
            let req = Request::builder()
                .method(method)
                .uri(path.to_string())
                .header("cookie", format!("{SESSION_COOKIE_NAME}={}", session.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            build_router(state.clone()).oneshot(req)
        };
        let at = |what: &str| format!("/api/instances/forge/{what}");
        let good = r#"{"releaseId":"r2","acceptAccess":["Extra privileges inside its sandbox (CAP_CHOWN)"]}"#;

        for (method, what, body) in
            [("GET", "release", ""), ("POST", "update", good), ("POST", "rollback", "")]
        {
            let resp = call(&peer, method, &at(what), body).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{what}");
        }
        let publish = call(&owner, "POST", "/api/apps/pkg/releases", "").await.unwrap();
        assert_eq!(publish.status(), StatusCode::FORBIDDEN, "owning a grain isn't owning its app");

        for stale in [r#"{"releaseId":"r1"}"#, r#"{"releaseId":"r2"}"#] {
            let resp = call(&owner, "POST", &at("update"), stale).await.unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{stale}");
        }
        // Everything in order: it gets as far as the (absent) supervisor.
        let resp = call(&owner, "POST", &at("update"), good).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn agent_owner_can_drop_only_their_agents_direct_grain_share() {
        use darude_platformd_lib::users::{create_service_account, user_root_cap_id};
        let state = test_state();
        stage_instance(&state, "pkg", "forge", FORGE_LIKE);
        let owner = create_user(&state.db, "owner", "Owner", "hunter2hunter2", false).unwrap();
        let peer = create_user(&state.db, "peer", "Peer", "hunter2hunter2", false).unwrap();
        let agent = create_service_account(&state.broker, &owner.id, "reader", "Reader").unwrap();
        let other = create_service_account(&state.broker, &owner.id, "writer", "Writer").unwrap();
        let grant = |subject: &str, parent: Option<String>, logical: Option<&str>| {
            state
                .broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: subject.into(),
                    object_id: "forge".into(),
                    rights: vec!["read".into()],
                    parent_id: parent,
                    logical: logical.map(Into::into),
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap()
        };
        darude_platformd_lib::owners::set_owner(&state.broker, "forge", &owner.id, &[]).unwrap();
        let session = create_session(&state.db, &owner.id, None).unwrap();
        let share_to_agent = || {
            let req = Request::builder()
                .method("POST")
                .uri("/api/instances/forge/share")
                .header("cookie", format!("{SESSION_COOKIE_NAME}={}", session.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"handle":"reader","permissions":["read"]}"#))
                .unwrap();
            build_router(state.clone()).oneshot(req)
        };
        let resp = share_to_agent().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let share = data["capabilityId"].as_str().unwrap().to_string();
        assert_eq!(agent_grant_ids(&state, &agent.id).unwrap(), vec![share.clone()]);
        let delivered = grant("bound-grain", Some(share.clone()), Some("tools"));
        let different = grant(&other.id, None, None);
        let root = user_root_cap_id(&state.db, &agent.id).unwrap().unwrap();
        let own = grant(&agent.id, None, Some("owner"));
        let request = |user: &UserRow, id: &str| {
            let session = create_session(&state.db, &user.id, None).unwrap();
            let req = Request::builder()
                .method("DELETE")
                .uri(format!("/api/service-accounts/{}/grants/{id}", agent.id))
                .header("cookie", format!("{SESSION_COOKIE_NAME}={}", session.id))
                .body(Body::empty())
                .unwrap();
            build_router(state.clone()).oneshot(req)
        };
        assert_eq!(request(&peer, &share).await.unwrap().status(), StatusCode::FORBIDDEN);
        for id in [&different, &root, &own, &delivered] {
            assert_eq!(request(&owner, id).await.unwrap().status(), StatusCode::NOT_FOUND);
            assert!(!state.broker.is_severed(id));
        }
        assert_eq!(request(&owner, &share).await.unwrap().status(), StatusCode::OK);
        assert!(state.broker.is_severed(&share));
        assert!(state.broker.is_severed(&delivered));
        assert!(!state.broker.is_severed(&different));
        assert!(!state.broker.is_severed(&root));
        assert_eq!(request(&owner, &share).await.unwrap().status(), StatusCode::NOT_FOUND);
        darude_platformd_lib::users::suspend_user(&state.broker, &state.db, &agent.id).unwrap();
        assert_eq!(share_to_agent().await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert!(agent_grant_ids(&state, &agent.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_profile_edits_require_grain_ownership_and_preserve_pinned_notes() {
        let state = test_state();
        stage_instance(&state, "chat-pkg", "chat", FORGE_LIKE);
        let owner = create_user(&state.db, "owner", "Owner", "hunter2hunter2", false).unwrap();
        let peer = create_user(&state.db, "peer", "Peer", "hunter2hunter2", false).unwrap();
        darude_platformd_lib::owners::set_owner(&state.broker, "chat", &owner.id, &[]).unwrap();
        state.broker.set_principal_notes("chat", "Pinned by the chat.").unwrap();
        let edit = |user: &UserRow| {
            let session = create_session(&state.db, &user.id, None).unwrap();
            let req = Request::builder()
                .method("PUT")
                .uri("/api/instances/chat/profile")
                .header("cookie", format!("{SESSION_COOKIE_NAME}={}", session.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"persona":"Ask before edits.","notes":"Overwrite"}"#))
                .unwrap();
            build_router(state.clone()).oneshot(req)
        };
        assert_eq!(edit(&peer).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(edit(&owner).await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            state.broker.principal_profile("chat").unwrap(),
            ("Ask before edits.".into(), "Pinned by the chat.".into())
        );
    }

    #[tokio::test]
    async fn agent_binding_accepts_self_and_runtime_slots_but_not_plain_sources() {
        let state = test_state();
        let admin = create_user(&state.db, "admin", "Admin", "hunter2hunter2", true).unwrap();
        let agent = darude_platformd_lib::users::create_service_account(
            &state.broker,
            &admin.id,
            "assistant",
            "Assistant",
        )
        .unwrap();
        let session = create_session(&state.db, &admin.id, None).unwrap();
        stage_instance(
            &state,
            "chat-pkg",
            "chat",
            &format!("{FORGE_LIKE}requires:\n  self: {{ interface: self.v1, rights: [read] }}\n"),
        );
        stage_instance(&state, "forge-pkg", "forge", FORGE_LIKE);
        let bind = |id: &str| {
            let req = Request::builder()
                .method("POST")
                .uri(format!("/api/service-accounts/{}/bind", agent.id))
                .header("cookie", format!("{SESSION_COOKIE_NAME}={}", session.id))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"instanceId": id}).to_string()))
                .unwrap();
            build_router(state.clone()).oneshot(req)
        };
        assert_eq!(bind("chat").await.unwrap().status(), StatusCode::OK);
        assert_eq!(bind("forge").await.unwrap().status(), StatusCode::BAD_REQUEST);
        state
            .broker
            .record_slot_claim(
                "forge",
                &darude_broker::SlotClaim {
                    name: "tools".into(),
                    many: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(bind("forge").await.unwrap().status(), StatusCode::OK);
        assert_eq!(bind("forge").await.unwrap().status(), StatusCode::BAD_REQUEST);
    }

    /// viaAgent chains the share under the AGENT's cap and enforces
    /// subset attenuation; a non-owner caller and a capless agent are
    /// both refused.
    #[test]
    fn share_via_agent_chains_and_attenuates() {
        let st = test_state();
        stage_instance(&st, "pkg", "inst", FORGE_LIKE);
        let alice = darude_platformd_lib::users::create_user(
            &st.db,
            "alice",
            "Alice",
            "hunter2hunter2",
            false,
        )
        .unwrap();
        let mallory = darude_platformd_lib::users::create_user(
            &st.db,
            "mallory",
            "Mallory",
            "hunter2hunter2",
            false,
        )
        .unwrap();
        let agent = darude_platformd_lib::users::create_service_account(
            &st.broker, &alice.id, "coder", "Coder",
        )
        .unwrap();

        // Default (no viaAgent): caller's parent + caller's handle.
        let (p, h) =
            share_parent_for(&st, &alice, "inst", None, &["read".into()], Some("cap-x".into()))
                .unwrap();
        assert_eq!(p.as_deref(), Some("cap-x"));
        assert_eq!(h, "alice");

        // Agent holds nothing on the instance yet → refused.
        let e = share_parent_for(&st, &alice, "inst", Some("@coder"), &["read".into()], None)
            .unwrap_err();
        assert_eq!(e.0, StatusCode::FORBIDDEN);

        // Grant the agent read+write on the instance.
        let agent_cap = st
            .broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: agent.id.clone(),
                object_id: "inst".into(),
                rights: vec!["read".into(), "write".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: Some("alice".into()),
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        // Subset OK: parents under the agent's cap, attributed to it.
        let (p, h) =
            share_parent_for(&st, &alice, "inst", Some("coder"), &["read".into()], None).unwrap();
        assert_eq!(p.as_deref(), Some(agent_cap.as_str()));
        assert_eq!(h, "coder");

        // Exceeding the agent's grant is refused, named right included.
        let e = share_parent_for(&st, &alice, "inst", Some("coder"), &["owner".into()], None)
            .unwrap_err();
        assert_eq!(e.0, StatusCode::FORBIDDEN);
        assert!(e.1.contains("owner"), "got: {}", e.1);

        // Someone else's agent is refused.
        let e = share_parent_for(&st, &mallory, "inst", Some("coder"), &["read".into()], None)
            .unwrap_err();
        assert_eq!(e.0, StatusCode::FORBIDDEN);

        // Severing the agent's cap makes it unusable as a chain parent.
        st.broker.sever(&agent_cap, "test").unwrap();
        let e = share_parent_for(&st, &alice, "inst", Some("coder"), &["read".into()], None)
            .unwrap_err();
        assert_eq!(e.0, StatusCode::FORBIDDEN);
    }

    // The Web Push API surface: PWA plumbing serves unauthenticated,
    // push routes are session-gated, subscribe validates + stores, and
    // a router without a PushCtx extension answers 503 instead of 500.
    #[tokio::test]
    async fn push_routes_gate_store_and_degrade() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
        use base64::Engine;

        let state = test_state();
        let user = create_user(&state.db, "carol", "C", "hunter2hunter2", false).unwrap();
        let session =
            darude_platformd_lib::auth::create_session(&state.db, &user.id, None).unwrap();
        let cookie = format!("{SESSION_COOKIE_NAME}={}", session.id);

        // PWA plumbing is unauthenticated and typed.
        for (path, ct) in [
            ("/sw.js", "text/javascript; charset=utf-8"),
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/icon-192.png", "image/png"),
            ("/icon-512.png", "image/png"),
        ] {
            let app = build_router(state.clone());
            let r = app
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), 200, "{path}");
            assert_eq!(r.headers().get("content-type").unwrap(), ct, "{path}");
        }

        // Without the PushCtx extension (bare router): 503, not a panic.
        let app = build_router(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .uri("/api/push/vapid-key")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 503);

        // With it: key round-trips, subscribe stores, unsubscribe removes.
        let dir = std::env::temp_dir().join(format!("push-http-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ctx = std::sync::Arc::new(darude_platformd_lib::push::PushCtx {
            vapid: Some(darude_platformd_lib::push::Vapid::load_or_create(&dir).unwrap()),
            client: reqwest::Client::new(),
            contact: "http://localhost:7777".into(),
        });
        let with_push = |s: AppState| build_router(s).layer(axum::Extension(ctx.clone()));

        let r = with_push(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/push/vapid-key")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let v: serde_json::Value =
            serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        let key = B64.decode(v["key"].as_str().unwrap()).unwrap();
        assert_eq!(key.len(), 65, "uncompressed P-256 point");
        assert_eq!(key[0], 0x04);

        // A well-formed subscription without a session is refused (the
        // Json extractor 422s malformed bodies before auth — fine).
        let ua_secret = <p256::SecretKey as p256::elliptic_curve::Generate>::generate();
        let payload = serde_json::json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/tok1",
            "expirationTime": null,
            "keys": {
                "p256dh": B64.encode(
                    p256::elliptic_curve::sec1::ToSec1Point::to_sec1_point(
                        &ua_secret.public_key(), false).as_bytes()),
                "auth": B64.encode([3u8; 16]),
            },
        });
        let r = with_push(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/push/subscribe")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // With the session it lands a row for that user.
        let r = with_push(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/push/subscribe")
                    .header("cookie", &cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            darude_platformd_lib::push::subscriptions_for_user(&state.db, &user.id).unwrap().len(),
            1
        );

        // An already-registered browser still works for platform alerts.
        // Registering a device by itself grants no grain consent.
        for (endpoint, expected) in [
            ("https://fcm.googleapis.com/fcm/send/tok1", true),
            ("https://fcm.googleapis.com/fcm/send/other", false),
        ] {
            let r = with_push(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/push/preferences")
                        .header("cookie", &cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::json!({"endpoint":endpoint}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            let v: serde_json::Value =
                serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(v["available"], true);
            assert_eq!(v["registered"], expected);
            assert!(!v["grains"].as_array().unwrap().iter().any(|g| g["enabled"] == true));
        }

        let r = with_push(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/push/unsubscribe")
                    .header("cookie", &cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"endpoint": "https://fcm.googleapis.com/fcm/send/tok1"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(darude_platformd_lib::push::subscriptions_for_user(&state.db, &user.id)
            .unwrap()
            .is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
