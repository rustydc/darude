//! Server account invites are independent of grain share links. The secret
//! travels in the fragment and JSON bodies, never in HTTP request URLs.
use super::*;
use axum::extract::Path;
use darude_platformd_lib::users::{invites, is_valid_handle};
use serde_json::json;
use sharing::private;

fn admin(state: &AppState, headers: &HeaderMap) -> Result<UserRow, Response> {
    match session_user(state, headers) {
        Some(user) if user.is_admin => Ok(user),
        Some(_) => Err(err(StatusCode::FORBIDDEN, "Only admins can manage invitations.")),
        None => Err(err(StatusCode::UNAUTHORIZED, "Sign in to continue.")),
    }
}

fn failed() -> Response {
    private(err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t process the invitation. Try again."))
}

fn unavailable() -> Response {
    private(err(
        StatusCode::GONE,
        "This invitation is invalid, revoked or already used. Ask your admin for a new link.",
    ))
}

pub(super) async fn list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = admin(&state, &headers) {
        return response;
    }
    match invites::pending(&state.db) {
        Ok(rows) => private(json(StatusCode::OK, json!(rows))),
        Err(_) => failed(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Issue {
    handle: String,
}

pub(super) async fn issue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Issue>,
) -> Response {
    let user = match admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let handle = body.handle.trim().to_ascii_lowercase();
    if !is_valid_handle(&handle) {
        return err(StatusCode::BAD_REQUEST, "Use 2–32 letters, digits, hyphens or underscores.");
    }
    match invites::create(&state.db, &user.id, &handle) {
        Ok(Some((invite, token))) => private(json(
            StatusCode::CREATED,
            json!({
                "invite": invite,
                "path": format!("/invite/{handle}#{token}"),
            }),
        )),
        Ok(None) => err(StatusCode::CONFLICT, "That username is taken or already invited."),
        Err(_) => failed(),
    }
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = admin(&state, &headers) {
        return response;
    }
    match invites::revoke(&state.db, &id) {
        Ok(true) => private(json(StatusCode::OK, json!({"ok": true}))),
        Ok(false) => err(StatusCode::NOT_FOUND, "This invitation is no longer pending."),
        Err(_) => failed(),
    }
}

// Grain owners and admins manage all pending shares on the grain. Other
// senders can only see or cancel their own. No invite secrets are exposed.
fn sender_filter(
    state: &AppState,
    headers: &HeaderMap,
    instance: &str,
) -> Result<Option<String>, Response> {
    let Some(user) = session_user(state, headers) else {
        return Err(err(StatusCode::UNAUTHORIZED, "Sign in to continue."));
    };
    if user.is_admin
        || darude_platformd_lib::owners::get_owner(&state.db, instance).ok().flatten().as_deref()
            == Some(&user.id)
    {
        Ok(None)
    } else {
        Ok(Some(user.id))
    }
}

pub(super) async fn pending_shares(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(instance): Path<String>,
) -> Response {
    let sender = match sender_filter(&state, &headers, &instance) {
        Ok(sender) => sender,
        Err(response) => return response,
    };
    match invites::shares::list(&state.broker, &instance, sender.as_deref()) {
        Ok(rows) => private(json(StatusCode::OK, json!(rows))),
        Err(_) => failed(),
    }
}

pub(super) async fn cancel_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((instance, id)): Path<(String, String)>,
) -> Response {
    let sender = match sender_filter(&state, &headers, &instance) {
        Ok(sender) => sender,
        Err(response) => return response,
    };
    match invites::shares::cancel(&state.db, &instance, sender.as_deref(), &id) {
        Ok(true) => private(json(StatusCode::OK, json!({"ok": true}))),
        Ok(false) => err(StatusCode::NOT_FOUND, "This share is no longer pending. Check Access."),
        Err(_) => failed(),
    }
}

pub(super) async fn page() -> Response {
    let mut response = private(html(include_str!("../shell/account-invite.html")));
    response.headers_mut().insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response.headers_mut().insert("content-security-policy", HeaderValue::from_static(
        "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Check {
    token: String,
}

pub(super) async fn check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(handle): Path<String>,
    Json(body): Json<Check>,
) -> Response {
    match invites::valid(&state.db, &handle, &body.token) {
        Ok(true) => {
            let signed_in =
                session_user(&state, &headers).filter(|u| !u.is_anonymous).map(|u| u.handle);
            private(json(StatusCode::OK, json!({"handle":handle, "signedInAs":signed_in})))
        }
        Ok(false) => unavailable(),
        Err(_) => failed(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Accept {
    token: String,
    display_name: String,
    password: String,
}

pub(super) async fn accept(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(handle): Path<String>,
    Json(body): Json<Accept>,
) -> Response {
    if session_user(&state, &headers).is_some_and(|u| !u.is_anonymous) {
        return private(err(StatusCode::CONFLICT, "Sign out before accepting this invitation."));
    }
    if body.display_name.trim().is_empty() || body.display_name.chars().count() > 100 {
        return private(err(StatusCode::BAD_REQUEST, "Choose a display name of 1–100 characters."));
    }
    if body.password.chars().count() < 8 {
        return private(err(
            StatusCode::BAD_REQUEST,
            "Use at least 8 characters for your password.",
        ));
    }
    let broker = state.broker.clone();
    let user = match tokio::task::spawn_blocking(move || {
        invites::redeem(&broker, &handle, &body.token, &body.display_name, &body.password)
    })
    .await
    {
        Ok(Ok(Some(user))) => user,
        Ok(Ok(None)) => return unavailable(),
        _ => return failed(),
    };
    let Ok(session) = create_session(&state.db, &user.id, None) else {
        return private(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Account created. Sign in with your new password.",
        ));
    };
    if end_guest_session(&state, &headers).is_err() {
        return failed();
    }
    let mut response = private(json(StatusCode::OK, json!({"ok":true})));
    response.headers_mut().insert("set-cookie", session_cookie(&session.id, cookie_secure(&state)));
    response
}
