//! Android launcher projections. Browser sessions manage pairings. Neither
//! pairing codes nor widget tokens are session cookies or shelf capabilities.
use super::*;
use axum::extract::Path;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn secret() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn digest(headers: &HeaderMap) -> Option<Vec<u8>> {
    let token = headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?;
    (token.len() == 43).then(|| Sha256::digest(token.as_bytes()).to_vec())
}

fn private(status: StatusCode, data: Value) -> Response {
    let mut response = json(status, data);
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

fn failed() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "Could not update shelf widgets.")
}
fn denied() -> Response {
    err(StatusCode::UNAUTHORIZED, "Pair this shelf again.")
}

#[derive(Deserialize)]
pub(super) struct Create {
    label: String,
}

pub(super) async fn create(
    State(state): State<AppState>,
    Path(shelf): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Create>,
) -> Response {
    let Some(user) = session_user(&state, &headers).filter(|u| !u.is_anonymous && !u.is_agent())
    else {
        return denied();
    };
    if state.public_scheme != "https"
        && !matches!(state.public_host.split(':').next(), Some("localhost" | "127.0.0.1"))
    {
        return err(StatusCode::BAD_REQUEST, "Android widgets require HTTPS.");
    }
    let grant = match require_shelf(&state, &user, &shelf, shelves::RIGHT_VIEW, false) {
        Ok((_, Some(g))) => g,
        Err(e) => return e,
        _ => return denied(),
    };
    let label = body.label.trim();
    if label.is_empty() || label.len() > 100 {
        return err(StatusCode::BAD_REQUEST, "Choose a short device name.");
    }
    let id = uuid::Uuid::new_v4().to_string();
    let code = secret();
    let hash = Sha256::digest(code.as_bytes()).to_vec();
    let result = state.db.with(|c| -> rusqlite::Result<_> {
        c.execute("DELETE FROM shelf_widgets WHERE pair_until <= unixepoch()", [])?;
        c.execute(
            "INSERT INTO shelf_widgets(id,user_id,shelf_id,cap_id,label,digest,pair_until)
            VALUES(?,?,?,?,?,?,unixepoch()+300)",
            params![id, user.id, shelf, grant.cap_id, label, hash],
        )
    });
    if result.is_err() {
        return failed();
    }
    private(StatusCode::CREATED, json!({"id":id,"code":code}))
}

pub(super) async fn list(
    State(state): State<AppState>,
    Path(shelf): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else { return denied() };
    let result = state.db.with(|c| -> rusqlite::Result<Vec<_>> {
        let mut stmt = c.prepare(
            "SELECT id, label, pair_until IS NOT NULL FROM shelf_widgets
             WHERE user_id = ? AND shelf_id = ?
               AND (pair_until IS NULL OR pair_until > unixepoch()) ORDER BY rowid",
        )?;
        let rows = stmt.query_map(params![user.id, shelf], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "label": r.get::<_, String>(1)?,
                "pending": r.get::<_, bool>(2)?,
            }))
        })?;
        rows.collect()
    });
    match result {
        Ok(devices) => private(StatusCode::OK, json!(devices)),
        Err(_) => failed(),
    }
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    Path((shelf, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else { return denied() };
    match state.db.with(|c| {
        c.execute(
            "DELETE FROM shelf_widgets WHERE user_id=? AND shelf_id=? AND id=?",
            params![user.id, shelf, id],
        )
    }) {
        Ok(1) => private(StatusCode::OK, json!({"ok":true})),
        Ok(_) => err(StatusCode::NOT_FOUND, "No such widget."),
        Err(_) => failed(),
    }
}

pub(super) async fn disconnect(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hash) = digest(&headers) else { return denied() };
    match state.db.with(|c| {
        c.execute("DELETE FROM shelf_widgets WHERE digest=? AND pair_until IS NULL", [hash])
    }) {
        Ok(_) => private(StatusCode::OK, json!({"ok":true})),
        Err(_) => failed(),
    }
}

// A replacement share must never revive an old widget.
fn authorized(state: &AppState, hash: &[u8], pending: bool) -> Option<shelves::ShelfRow> {
    let (user, id, cap): (String, String, String) = state
        .db
        .with(|c| {
            c.query_row(
                "SELECT user_id,shelf_id,cap_id FROM shelf_widgets WHERE digest=? AND
                 (pair_until IS NOT NULL) = ? AND (pair_until IS NULL OR pair_until>unixepoch())",
                params![hash, pending],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .ok()?;
    let grant = shelves::shelf_grant_by_id(&state.broker, &state.db, &user, &id, &cap).ok()??;
    if !grant.can(shelves::RIGHT_VIEW) {
        return None;
    }
    shelves::get_shelf(&state.db, &id).ok()?
}

pub(super) async fn pair(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hash) = digest(&headers) else { return denied() };
    let Some(shelf) = authorized(&state, &hash, true) else { return denied() };
    let token = secret();
    let new_hash = Sha256::digest(token.as_bytes()).to_vec();
    // Compare and replace in one statement, even for concurrent attempts.
    match state.db.with(|c| {
        c.execute(
            "UPDATE shelf_widgets SET digest=?,pair_until=NULL
             WHERE digest = ? AND pair_until > unixepoch()",
            params![new_hash, hash],
        )
    }) {
        Ok(1) => private(StatusCode::OK, json!({"token":token,"id":shelf.id,"name":shelf.name})),
        Ok(_) => denied(),
        Err(_) => failed(),
    }
}

pub(super) async fn feed(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hash) = digest(&headers) else { return denied() };
    let Some(shelf) = authorized(&state, &hash, false) else { return denied() };
    tokio::task::spawn_blocking(move || {
        let Ok(rows) = shelves::list_items(&state.db, &shelf.id) else { return failed() };
        let mut icons = HashMap::new();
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
            let Some(pkg) = instance_package(&state, &item.instance_id) else { continue };
            icons
                .entry(pkg.clone())
                .or_insert_with(|| STANDARD.encode(install::icon(&state, &pkg, 96)));
            // Stable route, never a bearer, handoff URL or share link.
            items.push(json!({
                "id": item.id, "label": item.label, "icon": pkg,
                "url": format!("{}://{}.{}/", state.public_scheme, host, state.public_host),
            }));
        }
        private(
            StatusCode::OK,
            json!({"id":shelf.id,"name":shelf.name,"items":items,"icons":icons}),
        )
    })
    .await
    .unwrap_or_else(|_| failed())
}
