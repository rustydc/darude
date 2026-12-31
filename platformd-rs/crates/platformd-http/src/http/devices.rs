//! Native clients cannot follow a browser handoff. Authenticate a dedicated,
//! opt-in subtree with an opaque per-device password. No account passwords,
//! ambient browser credentials, or credentials forwarded into the sandbox.
use super::*;
use axum::extract::Path;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use darude_platformd_lib::{owners, rpc::offer::read_manifest_for_instance, users};
use rusqlite::params;
use sha2::{Digest, Sha256};

pub(super) const PREFIX: &str = "/_darude/client/";

fn available(state: &AppState, id: &str) -> bool {
    (state.public_scheme == "https"
        || matches!(state.public_host.split(':').next(), Some("localhost" | "127.0.0.1")))
        && read_manifest_for_instance(&state.db, id).is_ok_and(|m| m.grain.device_access)
}

#[derive(Deserialize)]
pub(super) struct Create {
    label: String,
}

pub(super) async fn create(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Create>,
) -> Response {
    let Some(user) = session_user(&state, &headers).filter(|u| !u.is_anonymous && !u.is_agent())
    else {
        return err(StatusCode::FORBIDDEN, "A signed-in account is required.");
    };
    if !available(&state, &id) {
        return err(
            StatusCode::FORBIDDEN,
            "Device passwords require HTTPS and an app that supports them.",
        );
    }
    let Some(grant) =
        owners::check_app_access_full(&state.broker, &state.db, &user.id, &id).ok().flatten()
    else {
        return err(StatusCode::FORBIDDEN, "No grain access");
    };
    let Some(cap) = grant.cap_id else { return err(StatusCode::FORBIDDEN, "Missing access grant") };
    let label = input.label.trim();
    if label.is_empty() || label.len() > 100 {
        return err(StatusCode::BAD_REQUEST, "Give this device a short name.");
    }
    let secret = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let digest = Sha256::digest(secret.as_bytes()).to_vec();
    let key = uuid::Uuid::new_v4().to_string();
    let insert = state.db.with(|c| {
        c.execute(
            "INSERT INTO device_passwords
              (id, digest, user_id, instance_id, cap_id, rights_json, label)
              VALUES (?,?,?,?,?,?,?)",
            params![key, digest, user.id, id, cap, grant.rights_json, label],
        )
    });
    if insert.is_err() {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not create a device password.");
    }
    let mut r = json(
        StatusCode::CREATED,
        serde_json::json!({"id": key, "username":user.handle, "password":secret}),
    );
    r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    r
}

pub(super) async fn list(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "Sign in first");
    };
    let rows = state.db.with(|c| -> rusqlite::Result<Vec<_>> {
        let mut stmt = c.prepare(
            "SELECT id, label FROM device_passwords
             WHERE instance_id=? AND user_id=? ORDER BY rowid",
        )?;
        let items = stmt.query_map(params![id, user.id], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "label": r.get::<_,String>(1)?}))
        })?;
        items.collect()
    });
    match rows {
        Ok(items) => json(StatusCode::OK, items),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Could not list devices."),
    }
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    Path((id, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "Sign in first");
    };
    match state.db.with(|c| {
        c.execute(
            "DELETE FROM device_passwords WHERE instance_id=? AND user_id=? AND id=?",
            params![id, user.id, key],
        )
    }) {
        Ok(1) => json(StatusCode::OK, serde_json::json!({"ok":true})),
        _ => err(StatusCode::NOT_FOUND, "Device not found."),
    }
}

pub(super) fn authenticate(
    state: &AppState,
    id: &str,
    headers: &HeaderMap,
) -> Option<(UserRow, String, Option<String>)> {
    let (scheme, value) = headers.get("authorization")?.to_str().ok()?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let plain = String::from_utf8(STANDARD.decode(value).ok()?).ok()?;
    let (name, secret) = plain.split_once(':')?;
    let digest = Sha256::digest(secret.as_bytes()).to_vec();
    let (uid, cap, rights): (String, String, String) = state
        .db
        .with(|c| {
            c.query_row(
                "SELECT user_id, cap_id, rights_json FROM device_passwords
             WHERE instance_id=? AND digest=?",
                params![id, digest],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .ok()?;
    let user = users::get_user_by_id(&state.db, &uid).ok()??;
    if name != user.handle || user.is_anonymous || user.is_agent() || !available(state, id) {
        return None;
    }
    // Fail closed even on a rights change or a replacement share.
    let grant = owners::check_app_access_full(&state.broker, &state.db, &uid, id).ok()??;
    if grant.cap_id.as_ref() != Some(&cap) || grant.rights_json != rights {
        return None;
    }
    Some((user, rights, grant.display_tag))
}
