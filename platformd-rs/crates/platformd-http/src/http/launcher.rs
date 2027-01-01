//! The shell authorizes a phone once. Only this module accepts a launcher
//! credential. It conveys shelf metadata and authorized incoming call alerts.
//! Opening the grain always requires a separate browser session.
use super::*;
use axum::extract::Path;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use darude_platformd_lib::{incoming, notifications, owners, shelf, users};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn secret() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn valid(s: &str) -> bool {
    s.len() == 43 && URL_SAFE_NO_PAD.decode(s).is_ok_and(|bytes| bytes.len() == 32)
}

fn bearer(headers: &HeaderMap) -> Option<Vec<u8>> {
    let token = headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?;
    valid(token).then(|| Sha256::digest(token.as_bytes()).to_vec())
}

fn failed() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "Could not load your shelves.")
}

fn denied() -> Response {
    err(StatusCode::UNAUTHORIZED, "Sign in to the Darude app again.")
}

fn allowed(state: &AppState, user: &UserRow) -> bool {
    !user.is_anonymous
        && !user.is_agent()
        && users::user_root_cap_id(&state.db, &user.id)
            .ok()
            .flatten()
            .is_some_and(|id| !state.broker.is_severed(&id))
}

fn browser_user(state: &AppState, headers: &HeaderMap) -> Option<UserRow> {
    session_user(state, headers).filter(|user| allowed(state, user))
}

fn private(data: Value) -> Response {
    sharing::private(json(StatusCode::OK, data))
}

pub(super) async fn page(State(state): State<AppState>, req: Request<Body>) -> Response {
    let Some(user) = session_user(&state, req.headers()).filter(|u| !u.is_anonymous) else {
        let next = req.uri().path_and_query().map(|pq| pq.as_str()).unwrap_or("/android");
        return redirect(&format!("/login?next={}", urlencoding::encode(next)));
    };
    if !allowed(&state, &user) {
        return denied();
    }
    let mut response = sharing::private(html(include_str!("../shell/android.html")));
    response.headers_mut().insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response.headers_mut().insert("content-security-policy", HeaderValue::from_static(
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'"
    ));
    response
}

// Browser session only. Keep the displayed account bound to the approval,
// even if someone switches accounts in another tab.
#[derive(Deserialize)]
pub(super) struct Approval {
    account: String,
    label: String,
    challenge: String,
    #[serde(default, rename = "includeHome")]
    home: bool,
}

pub(super) async fn authorize(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Response {
    let Some(user) = browser_user(&state, &headers) else { return denied() };
    if state.public_scheme != "https"
        && !matches!(state.public_host.split(':').next(), Some("localhost" | "127.0.0.1"))
    {
        return err(StatusCode::BAD_REQUEST, "Darude requires HTTPS.");
    }
    if body.account != user.id {
        return err(StatusCode::CONFLICT, "Account changed. Sign in from your phone again.");
    }
    let label = body.label.trim();
    if label.is_empty() || label.chars().count() > 50 || !valid(&body.challenge) {
        return err(StatusCode::BAD_REQUEST, "Invalid Android sign-in request.");
    }
    let code = secret();
    let hash = Sha256::digest(code.as_bytes()).to_vec();
    let result = state.db.with(|c| -> rusqlite::Result<_> {
        c.execute("DELETE FROM launcher_devices WHERE expires_at <= unixepoch()", [])?;
        c.execute(
            "INSERT INTO launcher_devices(id,user_id,label,digest,challenge,expires_at,include_home)
             VALUES(?,?,?,?,?,unixepoch()+300,?)",
            params![uuid::Uuid::new_v4().to_string(), user.id, label, hash, body.challenge, body.home],
        )
    });
    if result.is_err() {
        return failed();
    }
    private(json!({"code": code}))
}

pub(super) async fn devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = browser_user(&state, &headers) else { return denied() };
    let result = state.db.with(|c| -> rusqlite::Result<Vec<_>> {
        let mut stmt = c.prepare(
            "SELECT id, label, created_at, expires_at IS NOT NULL, include_home FROM launcher_devices
             WHERE user_id = ? AND (expires_at IS NULL OR expires_at > unixepoch())
             ORDER BY rowid DESC",
        )?;
        let rows = stmt.query_map([&user.id], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?, "label": r.get::<_, String>(1)?,
                "includeHome": r.get::<_,bool>(4)?, "created": r.get::<_, i64>(2)?, "pending": r.get::<_, bool>(3)?,
            }))
        })?;
        rows.collect()
    });
    match result {
        Ok(mut rows) => {
            let Ok(sources) = notifications::preferences(&state.broker, &user.id) else {
                return failed();
            };
            for device in &mut rows {
                let Ok(grants) = state.db.with(|c| {
                    let mut stmt = c.prepare(
                        "SELECT instance_id, grant_id FROM launcher_call_grants WHERE device_id=?",
                    )?;
                    let items = stmt.query_map([device["id"].as_str().unwrap()], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                    items.collect::<rusqlite::Result<Vec<_>>>()
                }) else {
                    return failed();
                };
                device["calls"] = json!(grants
                    .into_iter()
                    .filter_map(|(id, cap)| (!state.broker.is_severed(&cap)).then_some(id))
                    .collect::<Vec<_>>());
            }
            let call_sources: Vec<_> =
                sources.iter().map(|p| json!({"id":p.id, "name":p.name})).collect();
            let mut data = json!({
                "account": user.id, "handle": user.handle, "devices": rows,
                "callSources": call_sources
            });
            if user.is_admin {
                let Ok(keys) = signers(&state) else { return failed() };
                data["signers"] = json!(keys);
            }
            private(data)
        }
        Err(_) => failed(),
    }
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = browser_user(&state, &headers) else { return denied() };
    match state.db.with(|c| {
        c.execute("DELETE FROM launcher_devices WHERE user_id=? AND id=?", params![user.id, id])
    }) {
        Ok(1) => {
            incoming::wake();
            private(json!({"ok":true}))
        }
        Ok(_) => err(StatusCode::NOT_FOUND, "No such device."),
        Err(_) => failed(),
    }
}

#[derive(Deserialize)]
pub(super) struct Exchange {
    code: String,
    verifier: String,
}

// PKCE S256. The browser sees the challenge and a short-lived code. Only
// the initiating app holds the verifier. Rotate the digest atomically.
pub(super) async fn exchange(
    State(state): State<AppState>,
    Json(input): Json<Exchange>,
) -> Response {
    if !valid(&input.code) || !valid(&input.verifier) {
        return denied();
    }
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(input.verifier.as_bytes()));
    let hash = Sha256::digest(input.code.as_bytes()).to_vec();
    let token = secret();
    let new_hash = Sha256::digest(token.as_bytes()).to_vec();
    let result = state.db.with(|c| {
        c.query_row(
            "UPDATE launcher_devices SET digest=?, challenge=NULL, expires_at=NULL
             WHERE digest=? AND challenge=? AND expires_at>unixepoch() RETURNING user_id",
            params![new_hash, hash, challenge],
            |r| r.get::<_, String>(0),
        )
        .optional()
    });
    match result {
        Ok(Some(id)) => {
            let Ok(Some(user)) = users::get_user_by_id(&state.db, &id) else { return denied() };
            if !allowed(&state, &user) {
                return denied();
            }
            private(json!({"token": token, "handle": user.handle}))
        }
        Ok(None) => denied(),
        Err(_) => failed(),
    }
}

pub(super) async fn disconnect(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hash) = bearer(&headers) else { return denied() };
    match state.db.with(|c| {
        c.execute("DELETE FROM launcher_devices WHERE digest=? AND challenge IS NULL", [hash])
    }) {
        Ok(_) => {
            incoming::wake();
            private(json!({"ok":true}))
        }
        Err(_) => failed(),
    }
}

pub(super) async fn feed(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hash) = bearer(&headers) else { return denied() };
    tokio::task::spawn_blocking(move || feed_for_device(&state, hash, headers.get("if-none-match")))
        .await
        .unwrap_or_else(|_| failed())
}

#[derive(Deserialize)]
#[serde(tag = "setting", rename_all = "camelCase")]
pub(super) enum Setting {
    Home { enabled: bool },
    Calls { instance: String, enabled: bool },
}

pub(super) async fn settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(setting): Json<Setting>,
) -> Response {
    let Some(user) = browser_user(&state, &headers) else { return denied() };
    let ok = match setting {
        Setting::Home { enabled } => state
            .db
            .with(|c| {
                c.execute(
                    "UPDATE launcher_devices SET include_home=?
                 WHERE id=? AND user_id=? AND challenge IS NULL",
                    params![enabled, id, user.id],
                )
            })
            .map(|n| n == 1)
            .map_err(anyhow::Error::from),
        Setting::Calls { instance, enabled } => {
            incoming::configure(&state.broker, &user.id, &id, &instance, enabled)
        }
    };
    match ok {
        Ok(true) => private(json!({"ok":true})),
        Ok(false) => err(StatusCode::NOT_FOUND, "Device or grain unavailable."),
        Err(_) => failed(),
    }
}

struct Device {
    id: String,
    user: UserRow,
    home: bool,
}

fn authenticate(state: &AppState, hash: &[u8]) -> Option<Device> {
    let (id, user, home) = state
        .db
        .with(|c| {
            c.query_row(
                "SELECT id,user_id,include_home FROM launcher_devices
             WHERE digest=? AND challenge IS NULL",
                [hash],
                |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)),
            )
        })
        .ok()?;
    let user = users::get_user_by_id(&state.db, &user).ok()??;
    allowed(state, &user).then_some(Device { id, user, home })
}

#[derive(Deserialize)]
pub(super) struct Poll {
    after: Option<String>,
}

// A snapshot, never a queue of missed calls. Subscribe before reading to
// avoid a lost wakeup, and never hold a database lock while waiting.
pub(super) async fn calls(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<Poll>,
) -> Response {
    use tokio::time::{timeout_at, Duration, Instant};
    let Some(hash) = bearer(&headers) else { return denied() };
    let mut changed = incoming::subscribe();
    let deadline = Instant::now()
        + Duration::from_secs(if query.after.as_deref() == Some("none") { 20 } else { 2 });
    loop {
        let Some(device) = authenticate(&state, &hash) else { return denied() };
        let Ok(call) = invitation(&state, &device, None) else { return failed() };
        let id = call["id"].as_str().unwrap_or("none");
        if query.after.as_deref() != Some(id) || Instant::now() >= deadline {
            return private(json!({"call":call}));
        }
        let _ = timeout_at(deadline, changed.changed()).await;
    }
}

fn invitation(state: &AppState, device: &Device, event: Option<&str>) -> anyhow::Result<Value> {
    let Some(invite) = incoming::current(&state.broker, &device.id, &device.user.id, event)? else {
        return Ok(Value::Null);
    };
    let Some(entry) = state.snapshot.get(&invite.instance) else { return Ok(Value::Null) };
    let Some(host) = entry.route_host else { return Ok(Value::Null) };
    if !http_route_allows(&invite.rights, &entry.http_require) {
        return Ok(Value::Null);
    }
    let mut data = json!({
        "id": invite.event, "grain": entry.name, "caller": invite.caller,
        "remainingMs": invite.remaining_ms,
    });
    if event.is_some() {
        data["url"] = json!(format!(
            "{}://{}.{}/#call/{}",
            state.public_scheme, host, state.public_host, invite.call
        ));
    }
    Ok(data)
}

pub(super) async fn respond(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(event): Path<String>,
) -> Response {
    let Some(hash) = bearer(&headers) else { return denied() };
    let Some(device) = authenticate(&state, &hash) else { return denied() };
    let Ok(invite) = invitation(&state, &device, Some(&event)) else { return failed() };
    if !invite.is_null() {
        match incoming::consume(&state.db, &device.id, &device.user.id, &event) {
            Ok(true) => return private(invite),
            Err(_) => return failed(),
            Ok(false) => {}
        }
    }
    err(StatusCode::GONE, "Call no longer ringing.")
}

fn feed_for_device(state: &AppState, hash: Vec<u8>, previous: Option<&HeaderValue>) -> Response {
    let Some(Device { user, home, .. }) = authenticate(state, &hash) else { return denied() };
    let Ok(rows) = user_shelves(state, &user) else { return failed() };
    let mut icons = std::collections::BTreeMap::new();
    let mut shelves = Vec::new();
    if home {
        let Ok(entries) = shelf::list_shelf(&state.db, &state.broker, &user) else {
            return failed();
        };
        let mut items = Vec::new();
        for item in entries {
            if item.hidden || item.kind != shelf::EntryKind::Grain {
                continue;
            }
            let Some(entry) = state.snapshot.get(&item.ref_id) else { continue };
            let Some(host) = entry.route_host else { continue };
            let Ok(Some(rights)) =
                owners::check_app_access(&state.broker, &state.db, &user.id, &item.ref_id)
            else {
                continue;
            };
            let Ok(rights) = serde_json::from_str::<Vec<String>>(&rights) else { continue };
            if rights.is_empty() || !http_route_allows(&rights, &entry.http_require) {
                continue;
            }
            icons
                .entry(item.app_id.clone())
                .or_insert_with(|| STANDARD.encode(install::icon(state, &item.app_id, 96)));
            items.push(json!({
                "id": item.ref_id, "label": item.label, "icon": item.app_id,
                "url": format!("{}://{}.{}/", state.public_scheme, host, state.public_host),
            }));
        }
        shelves.push(json!({"id":"home","name":"My grains","owned":true,"items":items}));
    }
    for (shelf, grant) in rows {
        if !grant.can(shelves::RIGHT_VIEW) {
            continue;
        }
        let Ok(rows) = shelves::list_items(&state.db, &shelf.id) else { return failed() };
        let mut items = Vec::new();
        for item in rows {
            if !shelves::item_is_live(&state.broker, &state.db, &item) {
                continue;
            }
            let Some(entry) = state.snapshot.get(&item.instance_id) else { continue };
            let Some(host) = entry.route_host else { continue };
            let rights = shelves::item_effective_rights(&state.broker, &item);
            if rights.is_empty() || !http_route_allows(&rights, &entry.http_require) {
                continue;
            }
            let Some(pkg) = instance_package(state, &item.instance_id) else { continue };
            icons
                .entry(pkg.clone())
                .or_insert_with(|| STANDARD.encode(install::icon(state, &pkg, 96)));
            // Stable route, never a bearer, handoff URL or share link.
            items.push(json!({
                "id": item.id, "label": item.label, "icon": pkg,
                "url": format!("{}://{}.{}/", state.public_scheme, host, state.public_host),
            }));
        }
        shelves.push(json!({
            "id": shelf.id, "name": shelf.name, "owned": grant.is_owner, "items": items,
        }));
    }
    // Always re-evaluate device consent and live grants before considering a
    // cached snapshot. Keep icon ordering stable across successive polls.
    let data = json!({"handle": user.handle, "shelves": shelves, "icons": icons});
    let Ok(body) = serde_json::to_vec(&data) else { return failed() };
    let tag = format!("\"{}\"", URL_SAFE_NO_PAD.encode(Sha256::digest(&body)));
    let mut response = if previous.is_some_and(|value| value == tag.as_str()) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([("content-type", "application/json")], body).into_response()
    };
    response.headers_mut().insert("etag", HeaderValue::from_str(&tag).expect("base64url tag"));
    sharing::private(response)
}

// Android verifies the actual APK signature against this statement. Nothing
// on this path grants a session, and the grain cannot choose the package or
// supply statements of its own.
fn signers(state: &AppState) -> rusqlite::Result<Vec<String>> {
    state.db.with(|c| {
        let mut stmt = c.prepare("SELECT fingerprint FROM android_signers ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    })
}

pub(super) fn asset_links(state: &AppState, method: &axum::http::Method) -> Response {
    use axum::http::Method;
    if !matches!(*method, Method::GET | Method::HEAD) {
        return err(StatusCode::METHOD_NOT_ALLOWED, "GET or HEAD required");
    }
    let Ok(keys) = signers(state) else { return failed() };
    let statements = if keys.is_empty() {
        json!([])
    } else {
        json!([{
            "relation": ["delegate_permission/common.handle_all_urls"],
            "target": {
                "namespace": "android_app",
                "package_name": "io.darude.shelves",
                "sha256_cert_fingerprints": keys
            }
        }])
    };
    let mut response = json(StatusCode::OK, statements);
    if *method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    response.headers_mut().insert("cache-control", HeaderValue::from_static("public, max-age=300"));
    response
}

fn format_fingerprint(value: &str) -> Option<String> {
    let value = value.trim();
    if value.contains(':') && !value.split(':').all(|pair| pair.len() == 2) {
        return None;
    }
    let hex = value.replace(':', "");
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_uppercase();
    Some((0..64).step_by(2).map(|i| &hex[i..i + 2]).collect::<Vec<_>>().join(":"))
}

#[derive(Deserialize)]
pub(super) struct Signer {
    fingerprint: String,
}

pub(super) async fn trust_signer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Signer>,
) -> Response {
    change_signer(&state, &headers, &body.fingerprint, true)
}

pub(super) async fn remove_signer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(value): Path<String>,
) -> Response {
    change_signer(&state, &headers, &value, false)
}

fn change_signer(state: &AppState, headers: &HeaderMap, value: &str, trust: bool) -> Response {
    let Some(admin) = browser_user(state, headers) else { return denied() };
    if !admin.is_admin {
        return err(StatusCode::FORBIDDEN, "Only administrators can change Android signing keys.");
    }
    let Some(key) = format_fingerprint(value) else {
        return err(StatusCode::BAD_REQUEST, "Enter a SHA-256 certificate fingerprint.");
    };
    let sql = if trust {
        "INSERT OR IGNORE INTO android_signers(fingerprint) VALUES(?)"
    } else {
        "DELETE FROM android_signers WHERE fingerprint=?"
    };
    if state.db.with(|c| c.execute(sql, [&key])).is_err() {
        return failed();
    }
    tracing::info!(admin = %admin.id, fingerprint = %key, trust, "Android signing certificate trust changed");
    match signers(state) {
        Ok(keys) => private(json!({"signers": keys})),
        Err(_) => failed(),
    }
}
