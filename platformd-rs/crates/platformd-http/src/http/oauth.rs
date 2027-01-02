//! A stable redirect URI for grains. Only the authenticated owner can start
//! and collect a flow. No user-controlled redirect, no tokens in the shell.
//! The grain keeps its own PKCE verifier and must check the returned state.
use super::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub(super) struct Callbacks(Arc<Mutex<HashMap<String, Flow>>>);
struct Flow {
    user: String,
    grain: String,
    expires: Instant,
    outcome: Option<Outcome>,
}
enum Outcome {
    Code(HeaderValue),
    Denied,
}
const TTL: Duration = Duration::from_secs(600);

impl Callbacks {
    fn start(&self, user: &str, grain: &str) -> Option<String> {
        let mut flows = self.0.lock().ok()?;
        let now = Instant::now();
        flows.retain(|_, f| f.expires > now && (f.user != user || f.grain != grain));
        if flows.len() >= 1024 || flows.values().filter(|f| f.user == user).count() >= 16 {
            return None;
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        flows.insert(
            id.clone(),
            Flow { user: user.into(), grain: grain.into(), expires: now + TTL, outcome: None },
        );
        Some(id)
    }
    fn complete(&self, user: &str, id: &str, outcome: Outcome) -> Option<()> {
        let mut flows = self.0.lock().ok()?;
        let f = flows.get_mut(id)?;
        if f.expires <= Instant::now() || f.user != user || f.outcome.is_some() {
            return None;
        }
        f.outcome = Some(outcome);
        Some(())
    }
    fn take(&self, user: &str, grain: &str) -> Option<(String, Option<Outcome>)> {
        let mut flows = self.0.lock().ok()?;
        let now = Instant::now();
        flows.retain(|_, f| f.expires > now);
        let (id, f) = flows.iter().find(|(_, f)| f.user == user && f.grain == grain)?;
        let id = id.clone();
        let outcome = if f.outcome.is_some() { flows.remove(&id)?.outcome } else { None };
        Some((id, outcome))
    }
}

/// Called after stripping all untrusted X-Darude-* headers. The dedicated
/// paths keep codes away from general-purpose echo or file upload endpoints.
pub(super) fn inject(
    state: &AppState,
    req: &Request<Body>,
    path: &str,
    user: &str,
    grain: &str,
    rights: &[String],
    out: &mut HeaderMap,
) -> Result<(), Response> {
    if !matches!(path, "_oauth/begin" | "_oauth/poll" | "_oauth/config") {
        return Ok(());
    }
    let headers = req.headers();
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or("");
    let origin = headers.get("origin").and_then(|h| h.to_str().ok());
    let site = headers.get("sec-fetch-site").and_then(|h| h.to_str().ok());
    if !rights.iter().any(|r| r == "owner")
        || req.method() != axum::http::Method::POST
        || headers.get("x-oauth-flow").is_none_or(|h| h != "1")
        || !same_origin_request(host, origin, site)
        || is_websocket_upgrade(headers)
    {
        return Err(err(StatusCode::FORBIDDEN, "OAuth requires a same-origin owner request"));
    }
    let redirect = format!("{}://{}/oauth/callback", state.public_scheme, state.public_host);
    out.insert("x-darude-oauth-redirect", header_or(&redirect, ""));
    if path == "_oauth/config" {
        return Ok(());
    }
    let callbacks = req
        .extensions()
        .get::<Callbacks>()
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "OAuth unavailable"))?;
    let id = if path == "_oauth/begin" {
        callbacks
            .start(user, grain)
            .ok_or_else(|| err(StatusCode::TOO_MANY_REQUESTS, "Too many sign-ins"))?
    } else {
        let Some((id, outcome)) = callbacks.take(user, grain) else {
            return Err(err(StatusCode::GONE, "Sign-in expired. Start again."));
        };
        match outcome {
            Some(Outcome::Code(code)) => {
                out.insert("x-darude-oauth-code", code);
            }
            Some(Outcome::Denied) => {
                out.insert("x-darude-oauth-denied", HeaderValue::from_static("1"));
            }
            None => {}
        }
        id
    };
    out.insert("x-darude-oauth-state", header_or(&id, ""));
    Ok(())
}

#[derive(Deserialize)]
pub(super) struct Callback {
    state: String,
    code: Option<String>,
    error: Option<String>,
}
pub(super) async fn callback(
    State(state): State<AppState>,
    axum::Extension(flows): axum::Extension<Callbacks>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Response {
    let finish = || {
        let user = session_user(&state, &headers)?;
        let outcome = match (q.code, q.error) {
            (None, Some(_)) => Outcome::Denied,
            (Some(code), None) if !code.is_empty() && code.len() <= 4096 && code.trim() == code => {
                let mut value = HeaderValue::from_str(&code).ok()?;
                value.set_sensitive(true);
                Outcome::Code(value)
            }
            _ => return None,
        };
        flows.complete(&user.id, &q.state, outcome)
    };
    let (code, msg) = if finish().is_some() {
        (StatusCode::OK, "Sign-in response received. Close this tab and return to your Darude app.")
    } else {
        (StatusCode::BAD_REQUEST, "Invalid or expired sign-in. Return to Darude and try again.")
    };
    (
        code,
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            ("content-security-policy", "default-src 'none'; frame-ancestors 'none'"),
        ],
        msg,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_single_use_and_expiring() {
        let c = Callbacks::default();
        let first = c.start("a", "x").unwrap();
        let id = c.start("a", "x").unwrap();
        assert!(c.complete("a", &first, Outcome::Denied).is_none());
        assert!(c.complete("b", &id, Outcome::Denied).is_none());
        assert!(c.take("a", "x").unwrap().1.is_none());
        c.complete("a", &id, Outcome::Code(HeaderValue::from_static("code"))).unwrap();
        assert!(c.complete("a", &id, Outcome::Denied).is_none());
        assert!(c.take("b", "x").is_none() && c.take("a", "y").is_none());
        assert!(matches!(c.take("a", "x").unwrap().1, Some(Outcome::Code(_))));
        assert!(c.take("a", "x").is_none());
        let expired = c.start("a", "x").unwrap();
        c.0.lock().unwrap().get_mut(&expired).unwrap().expires = Instant::now();
        assert!(c.complete("a", &expired, Outcome::Denied).is_none());
        assert!(c.take("a", "x").is_none());
    }
}
