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
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;

use crate::auth::{
    consume_setup_token, create_session, delete_session, ensure_setup_token, find_session,
    parse_cookies, verify_password, SESSION_COOKIE_NAME,
};
use crate::state::AppState;
use crate::users::{
    count_admins, create_user, get_password_hash, get_user_by_handle, get_user_by_id, UserRow,
};

// --- Shell asset bundling ---------------------------------------------------

const INDEX_HTML: &str = include_str!("shell/index.html");
const LOGIN_HTML: &str = include_str!("shell/login.html");
const SIGNUP_HTML: &str = include_str!("shell/signup.html");
const SETUP_HTML: &str = include_str!("shell/setup.html");

fn shell_asset(name: &str) -> Option<&'static str> {
    match name {
        "" | "index.html" => Some(INDEX_HTML),
        "login.html" => Some(LOGIN_HTML),
        "signup.html" => Some(SIGNUP_HTML),
        "setup.html" => Some(SETUP_HTML),
        _ => None,
    }
}

fn html(body: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

fn redirect(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header("location", location)
        .body(Body::empty())
        .unwrap()
}

fn json<T: Serialize>(status: StatusCode, body: T) -> Response {
    let mut r = Json(body).into_response();
    *r.status_mut() = status;
    r
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    json(status, serde_json::json!({ "error": msg.into() }))
}

fn session_cookie(token: &str) -> HeaderValue {
    let max_age = 7 * 24 * 3600;
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}"
    ))
    .expect("static cookie")
}

fn clear_cookie() -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
    ))
    .unwrap()
}

// --- Session extraction -----------------------------------------------------

fn session_user(state: &AppState, headers: &HeaderMap) -> Option<UserRow> {
    let cookie = headers.get("cookie").and_then(|v| v.to_str().ok());
    let cookies = parse_cookies(cookie);
    let token = cookies.get(SESSION_COOKIE_NAME)?;
    let session = find_session(&state.db, token).ok().flatten()?;
    get_user_by_id(&state.db, &session.user_id).ok().flatten()
}

fn sanitize_user(u: &UserRow) -> serde_json::Value {
    serde_json::json!({
        "id": u.id,
        "handle": u.handle,
        "displayName": u.display_name,
        "isAdmin": u.is_admin,
        "isAnonymous": u.is_anonymous,
    })
}

fn sanitize_next_path(s: Option<&str>) -> Option<String> {
    let s = s?;
    // Only same-origin paths. Reject anything that could exfiltrate the
    // session via a 302 to an attacker-controlled site.
    if !s.starts_with('/') || s.starts_with("//") {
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
    // /shell/<asset>
    let name = path.trim_start_matches("/shell/");
    match shell_asset(name) {
        Some(body) => html(body),
        None => err(StatusCode::NOT_FOUND, "not found"),
    }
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
    if session_user(&state, req.headers()).is_some() {
        let next = sanitize_next_path(q.next.as_deref()).unwrap_or_else(|| "/shell/".to_string());
        return redirect(&next);
    }
    html(LOGIN_HTML)
}

#[derive(Deserialize)]
struct LoginPayload {
    handle: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

async fn route_login_post(
    State(state): State<AppState>,
    Json(body): Json<LoginPayload>,
) -> Response {
    let u = match get_user_by_handle(&state.db, &body.handle) {
        Ok(Some(u)) => u,
        Ok(None) => return err(StatusCode::UNAUTHORIZED, "invalid credentials"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let hash = match get_password_hash(&state.db, &u.id) {
        Ok(Some(h)) => h,
        _ => return err(StatusCode::UNAUTHORIZED, "invalid credentials"),
    };
    if !verify_password(&body.password, &hash) {
        return err(StatusCode::UNAUTHORIZED, "invalid credentials");
    }
    let session = match create_session(&state.db, &u.id, None) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let next = sanitize_next_path(body.next.as_deref()).unwrap_or_else(|| "/shell/".to_string());
    let mut resp = json(
        StatusCode::OK,
        serde_json::json!({ "ok": true, "user": sanitize_user(&u), "next": next }),
    );
    resp.headers_mut()
        .insert("set-cookie", session_cookie(&session.id));
    resp
}

async fn route_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookies = parse_cookies(headers.get("cookie").and_then(|v| v.to_str().ok()));
    if let Some(tok) = cookies.get(SESSION_COOKIE_NAME) {
        let _ = delete_session(&state.db, tok);
    }
    let mut resp = json(StatusCode::OK, serde_json::json!({ "ok": true }));
    resp.headers_mut().insert("set-cookie", clear_cookie());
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
    let user = match create_user(
        &state.db,
        &body.handle,
        &body.display_name,
        &body.password,
        true,
    ) {
        Ok(u) => u,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let session = match create_session(&state.db, &user.id, None) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut resp = json(
        StatusCode::OK,
        serde_json::json!({ "ok": true, "user": sanitize_user(&user) }),
    );
    resp.headers_mut()
        .insert("set-cookie", session_cookie(&session.id));
    resp
}

// Signup is share-link gated; the route still exists so the form works,
// but the GET refuses without a valid share-link token. The redeem path
// lives in slice 9 (share-links port), so for now we just return 400 —
// the e2e tests that exercise signup don't run yet.
async fn route_signup_get(Query(q): Query<HashMap<String, String>>) -> Response {
    let _ = q.get("token");
    err(
        StatusCode::BAD_REQUEST,
        "signup link redemption lands in a later slice",
    )
}

async fn route_signup_post() -> Response {
    err(
        StatusCode::BAD_REQUEST,
        "signup link redemption lands in a later slice",
    )
}

async fn route_api_me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match session_user(&state, &headers) {
        Some(u) => json(StatusCode::OK, sanitize_user(&u)),
        None => err(StatusCode::UNAUTHORIZED, "not logged in"),
    }
}

// --- App construction --------------------------------------------------------

async fn route_healthz() -> Response {
    json(StatusCode::OK, serde_json::json!({"ok": true}))
}

/// /app/<instance_id>/<rest...> — legacy port-based grain reverse
/// proxy. Mirrors the TS dispatchGrain shape but reached via shell
/// path rather than subdomain. Subdomain dispatch (grain.rs) is the
/// production-shape; this path stays for the e2e script's URLs.
async fn route_app_proxy(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path((instance_id, rest)): axum::extract::Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    // Auth via session cookie.
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "auth required");
    };
    let Some(entry) = state.snapshot.get(&instance_id) else {
        return err(StatusCode::NOT_FOUND, "no such instance");
    };
    let Some(sock) = entry.http_socket else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "instance has no http route");
    };
    if !sock.exists() {
        return err(StatusCode::BAD_GATEWAY, "instance socket missing");
    }
    // Build outbound headers: scrub X-Darude-*, inject identity.
    let mut out_headers = axum::http::HeaderMap::new();
    for (k, v) in req.headers() {
        let n = k.as_str().to_ascii_lowercase();
        if n.starts_with("x-darude-") {
            continue;
        }
        out_headers.insert(k, v.clone());
    }
    let app_uid = crate::users::compute_app_user_id(&state.server_salt, &instance_id, &user.id);
    out_headers.insert("x-darude-user-id", app_uid.parse().unwrap());
    out_headers.insert(
        "x-darude-username",
        user.handle.parse().unwrap_or_else(|_| "u".parse().unwrap()),
    );
    out_headers.insert(
        "x-darude-display-name",
        user.display_name.parse().unwrap_or_else(|_| "u".parse().unwrap()),
    );
    out_headers.insert("x-darude-permissions", "owner".parse().unwrap());
    let path_and_query = format!(
        "/{}{}",
        rest,
        req.uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default()
    );
    match proxy_to_uds(&sock, &path_and_query, req, out_headers).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("app proxy: {e}");
            err(StatusCode::BAD_GATEWAY, "upstream")
        }
    }
}

async fn proxy_to_uds(
    socket_path: &std::path::Path,
    path_and_query: &str,
    req: Request<Body>,
    out_headers: axum::http::HeaderMap,
) -> anyhow::Result<Response> {
    use http_body_util::BodyExt;
    use hyper_util::rt::TokioIo;
    let stream = tokio::net::UnixStream::connect(socket_path).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    // The HTTP/1 client conn future is Send (TokioIo<UnixStream> is
    // Send), so we drive it on the main runtime — no LocalSet needed.
    // axum's accept loop puts request handlers on regular tokio tasks
    // (not the LocalSet), so spawn_local in here would panic.
    tokio::spawn(async move {
        let _ = conn.await;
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
    let (parts, body) = upstream.into_parts();
    let bytes = body.collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    let mut builder = Response::builder().status(parts.status);
    for (k, v) in parts.headers.iter() {
        builder = builder.header(k, v);
    }
    Ok(builder.body(Body::from(bytes))?)
}

async fn route_api_instances(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    let snap = state.snapshot.list();
    let rows: Vec<serde_json::Value> = snap
        .iter()
        .filter(|e| {
            // Admin sees all; users see their owned instances. Owner
            // lookup is on the instance_owners table.
            user.is_admin || is_owner(&state, &user.id, &e.instance_id)
        })
        .map(|e| {
            serde_json::json!({
                "id": e.instance_id,
                "name": e.name,
                "app_id": e.app_id,
                "status": e.status.as_str(),
                "route_host": e.route_host,
                "route_url": e.route_host.as_ref().map(|h| format!(
                    "http://{}.{}", h, state.public_host
                )),
            })
        })
        .collect();
    json(StatusCode::OK, rows)
}

fn is_owner(state: &AppState, user_id: &str, instance_id: &str) -> bool {
    state.db.with(|c| {
        c.query_row(
            "SELECT 1 FROM instance_owners WHERE user_id = ?1 AND instance_id = ?2",
            rusqlite::params![user_id, instance_id],
            |_| Ok(true),
        )
        .unwrap_or(false)
    })
}

async fn route_api_capabilities(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    match state.broker.list_capabilities() {
        Ok(caps) => {
            let rows: Vec<_> = caps
                .into_iter()
                .map(|c| {
                    serde_json::json!({
                        "id": c.id,
                        "subject_id": c.subject_id,
                        "object_id": c.object_id,
                        "interface": c.interface,
                        "parent_id": c.parent_id,
                        "logical": c.logical,
                        "display_tag": c.display_tag,
                        "created_at": c.created_at,
                        "revoked_at": c.revoked_at,
                    })
                })
                .collect();
            json(StatusCode::OK, rows)
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn route_api_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let limit: i64 = q
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(200)
        .min(1000);
    let rows: Result<Vec<serde_json::Value>, _> = state.db.with(|c| {
        let mut stmt = c.prepare(
            "SELECT id, ts, caretaker_id, subject_id, session_id, interface,
                    operation, model, input_tokens, output_tokens, status, error
             FROM audit_events
             ORDER BY ts DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(rusqlite::params![limit], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "caretaker_id": r.get::<_, String>(2)?,
                "subject_id": r.get::<_, String>(3)?,
                "session_id": r.get::<_, Option<String>>(4)?,
                "interface": r.get::<_, Option<String>>(5)?,
                "operation": r.get::<_, String>(6)?,
                "model": r.get::<_, Option<String>>(7)?,
                "input_tokens": r.get::<_, Option<i64>>(8)?,
                "output_tokens": r.get::<_, Option<i64>>(9)?,
                "status": r.get::<_, String>(10)?,
                "error": r.get::<_, Option<String>>(11)?,
            }))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok::<_, rusqlite::Error>(out)
    });
    match rows {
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
    match state.broker.sever(&cap_id, &format!("by user {}", user.handle)) {
        Ok(_) => json(StatusCode::OK, serde_json::json!({"ok": true})),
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
        // Auth.
        .route("/login", get(route_login_get).post(route_login_post))
        .route("/logout", post(route_logout))
        .route("/setup", get(route_setup_get).post(route_setup_post))
        .route("/signup", get(route_signup_get).post(route_signup_post))
        // API.
        .route("/healthz", get(route_healthz))
        .route("/api/me", get(route_api_me))
        .route("/api/instances", get(route_api_instances))
        .route("/api/capabilities", get(route_api_capabilities))
        .route(
            "/api/capabilities/:cap_id/sever",
            post(route_sever_capability),
        )
        .route("/api/audit", get(route_api_audit))
        .route("/app/:instance_id/*rest", axum::routing::any(route_app_proxy))
        .with_state(state)
}

pub async fn serve(state: AppState, addr: SocketAddr) -> Result<()> {
    if let Some(tok) = ensure_setup_token(&state.db)? {
        tracing::info!(
            "platformd: no admin yet. Visit: http://{addr}/setup?token={tok}"
        );
    }
    let app = build_router(state);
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

    fn test_state() -> AppState {
        let db = Db::memory().unwrap();
        let broker = std::sync::Arc::new(Broker::new(db.clone()).unwrap());
        AppState::new(crate::state::AppStateInner {
            db,
            broker,
            snapshot: crate::snapshot::SupervisorSnapshot::new(),
            data_dir: PathBuf::from("/tmp"),
            workspace_root: PathBuf::from("/tmp"),
            server_salt: "salt".into(),
            public_host: "localhost:7777".into(),
            public_scheme: "http".into(),
            trust_proxy: false,
        })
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
        assert_eq!(v["user"]["isAdmin"], true);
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
            .body(Body::from(
                serde_json::json!({"handle":"bob","password":"wrong"}).to_string(),
            ))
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
        let req = Request::builder()
            .uri("/api/me")
            .body(Body::empty())
            .unwrap();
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

    // Force the Arc-bounds error visible at compile time if we drop a field
    // unintentionally.
    #[allow(dead_code)]
    fn assert_state_clone() {
        fn assert<T: Clone + Send + Sync + 'static>() {}
        assert::<AppState>();
        let _ = Arc::new(());
    }
}
