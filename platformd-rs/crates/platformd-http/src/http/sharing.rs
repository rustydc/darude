//! Share URLs are credentials. GET shows the invitation without accepting
//! it. Only a deliberate POST can create an identity or use a grant.
use super::*;
use axum::extract::Path;
use darude_platformd_lib::share_links::{
    self, policy, Claimant, RedeemOutcome, ShareLinkSummary, TokenStatus,
};

use darude_platformd_lib::events::BusEvent;

/// Subscribe before the request's access check so a revocation during
/// upgrade/wake cannot leave a guest's WebSocket or HTTP stream open.
pub(super) struct GuestWatch {
    state: AppState,
    changes: tokio::sync::broadcast::Receiver<BusEvent>,
    guest: String,
    grain: String,
}

impl GuestWatch {
    pub(super) fn new(state: &AppState, user: &UserRow, grain: &str) -> Option<Self> {
        user.is_anonymous.then(|| Self {
            changes: state.events.subscribe(),
            state: state.clone(),
            guest: user.id.clone(),
            grain: grain.to_owned(),
        })
    }

    pub(super) async fn revoked(watch: Option<Self>, rights: String) {
        use tokio::sync::broadcast::error::RecvError;
        let Some(mut watch) = watch else { return std::future::pending().await };
        loop {
            match watch.changes.recv().await {
                Ok(BusEvent::Instances) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
                _ => continue,
            }
            let current = darude_platformd_lib::owners::check_app_access(
                &watch.state.broker,
                &watch.state.db,
                &watch.guest,
                &watch.grain,
            );
            if !matches!(current, Ok(Some(r)) if r == rights) {
                return;
            }
        }
    }
}

pub(super) fn private(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("private, no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    response
}

pub(super) fn link_json(s: ShareLinkSummary, viewer: &str) -> serde_json::Value {
    // A manager needs metadata and the revocation id, never someone else's URL.
    serde_json::json!({
        "token": (s.row.created_by == viewer).then_some(s.row.token),
        "capability_id": s.row.capability_id,
        "created_by": s.row.created_by,
        "expires_at": s.row.expires_at,
        "max_uses": s.row.max_uses,
        "uses": s.row.uses,
        "created_at": s.row.created_at,
        "revoked_at": s.row.revoked_at,
        "allow_anonymous": s.row.allow_anonymous,
        "allow_signup": s.row.allow_signup,
        "status": s.status.as_str(),
        "instance_id": s.instance_id,
        "display_tag": s.display_tag,
        "rights_json": s.rights_json,
    })
}

fn failure() -> Response {
    private(err(StatusCode::INTERNAL_SERVER_ERROR, "Couldn’t process sharing settings."))
}

pub(super) async fn settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(grain): Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "Sign in to continue.");
    };
    let permissions = if user.is_admin {
        None
    } else {
        let Ok(Some(rights)) = darude_platformd_lib::owners::check_app_access(
            &state.broker,
            &state.db,
            &user.id,
            &grain,
        ) else {
            return err(StatusCode::FORBIDDEN, "No access to this grain.");
        };
        let Ok(held) = serde_json::from_str::<Vec<String>>(&rights) else { return failure() };
        (!held.iter().any(|p| p == "owner")).then_some(held)
    };
    let Ok(settings) = policy::settings(&state.broker, &grain, &user) else {
        return failure();
    };
    let creator = (!settings.can_manage).then_some(user.id.as_str());
    let Ok(rows) = share_links::list_links_for_grain(&state.broker, &grain, creator) else {
        return failure();
    };
    let links = rows.into_iter().map(|s| link_json(s, &user.id)).collect::<Vec<_>>();
    private(json(
        StatusCode::OK,
        serde_json::json!({"settings": settings, "links": links, "permissions": permissions}),
    ))
}

pub(super) async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(grain): Path<String>,
    Json(change): Json<policy::Change>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "Sign in to continue.");
    };
    private(match policy::update(&state.broker, &grain, &user, change) {
        Ok(policy::Outcome::Saved) => {
            state.events.send(BusEvent::Instances);
            json(StatusCode::OK, serde_json::json!({"ok": true}))
        }
        Ok(policy::Outcome::Forbidden) => {
            err(StatusCode::FORBIDDEN, "Only the grain owner can change sharing settings.")
        }
        Ok(policy::Outcome::Stale) => err(
            StatusCode::CONFLICT,
            "Access changed. Review the updated guest list and settings, then try again.",
        ),
        Err(_) => failure(),
    })
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((grain, cap_id)): Path<(String, String)>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "Sign in to continue.");
    };
    private(match policy::revoke(&state.broker, &grain, &user, &cap_id) {
        Ok(true) => {
            state.events.send(BusEvent::Instances);
            json(StatusCode::OK, serde_json::json!({"ok": true}))
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "No matching guest grant or share link to revoke."),
        Err(_) => failure(),
    })
}

struct Invitation {
    link: ShareLinkSummary,
    name: String,
    slug: String,
    rights: Vec<String>,
}

enum Problem {
    Link(TokenStatus),
    Unavailable,
    Failed,
}

impl Problem {
    fn message(&self) -> (&'static str, &'static str) {
        match self {
            Self::Link(TokenStatus::Restricted) => ("Sharing settings changed", "Reopen the link to see the available sign-in options."),
            Self::Link(TokenStatus::Revoked) => ("Link revoked", "The person who shared this grain has withdrawn access."),
            Self::Link(TokenStatus::Expired) => ("Link expired", "If you already joined, open this grain from your shelf. Otherwise, ask for a new link."),
            Self::Link(TokenStatus::Exhausted) => ("All places taken", "This link has reached its limit. Use the account or browser you joined with, or ask for a new link."),
            Self::Link(_) => ("Link not found", "Check that you copied the entire link or ask for a new one."),
            Self::Unavailable => ("Grain unavailable", "This grain can’t be opened right now. Try the invitation again later."),
            Self::Failed => ("Couldn’t open the link", "Try again in a moment."),
        }
    }
    fn status(&self) -> StatusCode {
        match self {
            Self::Link(TokenStatus::Restricted) => StatusCode::FORBIDDEN,
            Self::Link(_) => StatusCode::BAD_REQUEST,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Failed => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    fn page(&self, token: &str, can_sign_in: bool) -> Response {
        let (title, note) = self.message();
        let link = if can_sign_in && matches!(self, Self::Link(TokenStatus::Exhausted)) {
            format!(r#"<a class="action" href="{}">Sign in</a>"#, login_url(token))
        } else {
            String::new()
        };
        page(
            self.status(),
            title,
            &format!(r#"<p>{note}</p>{link}<a href="/shell/">Go to Darude</a>"#),
        )
    }
    fn json(&self) -> Response {
        let (title, note) = self.message();
        private(err(self.status(), format!("{title}. {note}")))
    }
}

fn page(status: StatusCode, title: &str, content: &str) -> Response {
    let title = xml_escape(title);
    let body = format!(include_str!("../shell/share.html"), title = title, content = content);
    private((status, axum::response::Html(body)).into_response())
}

fn login_url(token: &str) -> String {
    format!(
        "/login?next={}",
        urlencoding::encode(&format!("/shared/{}", urlencoding::encode(token)))
    )
}

fn invitation(
    state: &AppState,
    token: &str,
    user: Option<&UserRow>,
) -> Result<Invitation, Problem> {
    let link = share_links::inspect_share_link(&state.broker, token, user.map(|u| u.id.as_str()))
        .map_err(|_| Problem::Failed)?
        .ok_or(Problem::Link(TokenStatus::Unknown))?;
    if link.status != TokenStatus::Ok {
        return Err(Problem::Link(link.status));
    }
    let snap = state.snapshot.get(&link.instance_id).ok_or(Problem::Unavailable)?;
    let slug = snap.route_host.ok_or(Problem::Unavailable)?;
    let rights: Vec<String> =
        serde_json::from_str(&link.rights_json).map_err(|_| Problem::Failed)?;
    if !http_route_allows(&rights, &snap.http_require) {
        return Err(Problem::Unavailable);
    }
    Ok(Invitation { link, name: snap.name, slug, rights })
}

impl Invitation {
    fn handoff(&self, state: &AppState, user: &UserRow) -> String {
        let handoff = darude_platformd_lib::handoff::mint_handoff_token_tagged(
            &state.server_salt,
            &user.id,
            &self.link.instance_id,
            self.link.display_tag.as_deref(),
        );
        format!(
            "{}://{}.{}/_handoff_redeem?token={}&next=/",
            state.public_scheme,
            self.slug,
            state.public_host,
            urlencoding::encode(&handoff)
        )
    }

    fn grant_html(&self) -> String {
        let permissions = if self.rights.is_empty() {
            "Open this grain".to_owned()
        } else {
            xml_escape(&self.rights.join(", "))
        };
        format!(r#"<div class="grant"><span>Access</span><strong>{permissions}</strong></div>"#)
    }

    fn preview(&self, user: Option<&UserRow>) -> Response {
        let token = &self.link.row.token;
        let mut content = self.grant_html();
        if let Some(account) = user.filter(|u| !u.is_anonymous) {
            content += &format!(
                r#"<p>Open with your Darude account <strong>@{}</strong>.</p>
                  <form method="post"><button>Open grain</button></form>"#,
                xml_escape(&account.handle)
            );
        } else {
            content += r#"<p>Guest access stays in this browser. Sign in if you want to use the same account on other devices.</p>
              <form method="post"><button>Open as guest</button></form>"#;
            content +=
                &format!(r#"<a class="action" href="{}">Sign in instead</a>"#, login_url(token));
            if self.link.row.allow_signup {
                content += &format!(
                    r#"<a href="/signup?token={}">Create an account</a>"#,
                    urlencoding::encode(token)
                );
            }
        }
        page(StatusCode::OK, &self.name, &content)
    }
}

pub(super) async fn open(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
    method: axum::http::Method,
) -> Response {
    let mut user = session_user(&state, &headers);
    let can_sign_in = user.as_ref().is_none_or(|u| u.is_anonymous);
    let invite = match invitation(&state, &token, user.as_ref()) {
        Ok(i) => i,
        Err(e) => return e.page(&token, can_sign_in),
    };
    if !invite.link.row.allow_anonymous && can_sign_in {
        let target = if invite.link.row.allow_signup {
            format!("/signup?token={}", urlencoding::encode(&token))
        } else {
            login_url(&token)
        };
        return private(redirect(&target));
    }
    if method != axum::http::Method::POST {
        return invite.preview(user.as_ref());
    }
    let fresh = user.is_none();
    let outcome = if let Some(u) = &user {
        share_links::redeem_share_token(&state.broker, &token, &u.id)
    } else {
        share_links::claim_share_token(&state.broker, &token, Claimant::NewGuest, || {
            let guest = darude_platformd_lib::users::create_anonymous_user(&state.db)?;
            let id = guest.id.clone();
            user = Some(guest);
            Ok(id)
        })
    };
    match outcome {
        Ok(RedeemOutcome::Ok { .. }) => {}
        Ok(RedeemOutcome::Refused(status)) => {
            return Problem::Link(status).page(&token, can_sign_in)
        }
        Err(_) => return Problem::Failed.page(&token, can_sign_in),
    }
    let Some(user) = user else { return Problem::Failed.page(&token, can_sign_in) };
    let mut response = axum::response::Redirect::to(&invite.handoff(&state, &user)).into_response();
    if fresh {
        let Ok(session) = create_session(&state.db, &user.id, None) else {
            return Problem::Failed.page(&token, can_sign_in);
        };
        response
            .headers_mut()
            .insert("set-cookie", session_cookie(&session.id, cookie_secure(&state)));
    }
    private(response)
}

pub(super) async fn signup_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let token = q.get("token").map(String::as_str).unwrap_or_default();
    if session_user(&state, &headers).is_some_and(|u| !u.is_anonymous) {
        return private(redirect(&format!("/shared/{}", urlencoding::encode(token))));
    }
    match invitation(&state, token, None) {
        Ok(i) if i.link.row.allow_signup => {
            let details = format!(
                "<p>Create an account to open <strong>{}</strong>.</p>{}",
                xml_escape(&i.name),
                i.grant_html()
            );
            let body = SIGNUP_HTML.replace("<!-- invitation -->", &details);
            private(axum::response::Html(body).into_response())
        }
        Ok(_) => private(redirect(&login_url(token))),
        Err(e) => e.page(token, true),
    }
}

#[derive(Deserialize)]
pub(super) struct SignupPayload {
    token: String,
    handle: String,
    #[serde(rename = "displayName")]
    display_name: String,
    password: String,
}

pub(super) async fn signup_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SignupPayload>,
) -> Response {
    if session_user(&state, &headers).is_some_and(|u| !u.is_anonymous) {
        return err(
            StatusCode::CONFLICT,
            "You’re already signed in. Reopen the invitation to continue.",
        );
    }
    let invite = match invitation(&state, &body.token, None) {
        Ok(i) if i.link.row.allow_signup => i,
        Ok(_) => return err(StatusCode::BAD_REQUEST, "This link requires an existing account."),
        Err(e) => return e.json(),
    };
    let db = state.db.clone();
    let prepare = tokio::task::spawn_blocking(move || {
        darude_platformd_lib::users::prepare_user(
            &db,
            &body.handle,
            &body.display_name,
            &body.password,
            false,
        )
    })
    .await;
    let create = match prepare {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => return err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(_) => return Problem::Failed.json(),
    };
    let mut user = None;
    let outcome =
        share_links::claim_share_token(&state.broker, &body.token, Claimant::Signup, || {
            let u = create(&state.db)?;
            let id = u.id.clone();
            user = Some(u);
            Ok(id)
        });
    let user = match (outcome, user) {
        (Ok(RedeemOutcome::Ok { .. }), Some(u)) => u,
        (Ok(RedeemOutcome::Refused(s)), _) => return Problem::Link(s).json(),
        _ => return Problem::Failed.json(),
    };
    let Ok(session) = create_session(&state.db, &user.id, None) else {
        return Problem::Failed.json();
    };
    if end_guest_session(&state, &headers).is_err() {
        return Problem::Failed.json();
    }
    let mut response = json(
        StatusCode::OK,
        serde_json::json!({
            "ok":true,"user":sanitize_user(&user,None),"routeUrl":invite.handoff(&state,&user)
        }),
    );
    response.headers_mut().insert("set-cookie", session_cookie(&session.id, cookie_secure(&state)));
    private(response)
}
