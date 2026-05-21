// Per-grain HTTP routing — direct port of dispatchGrain / proxyToSocket
// in packages/platformd/src/server.ts.
//
// One TCP listener handles both the shell and every grain by inspecting
// the Host header. Grain hostnames are <slug>.<shellHost> where slug
// matches app_instances.route_host. The grain dispatch proxies the
// request to the grain's <run_dir>/http.sock, with X-Darude-User /
// X-Darude-Display-Name / X-Darude-Share-Tag identity headers
// injected from the caller's session.
//
// MVP cuts: no handoff-token dance, no per-grain cookies, no share-tag
// resolution (slice 9). Identity comes straight from the shell session
// cookie on every grain request. Cookie isolation between grains will
// be reintroduced when share-links land.

use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper::Method;
use hyper_util::rt::TokioIo;
use std::path::Path;
use std::sync::Arc;

use crate::auth::{find_session, parse_cookies, SESSION_COOKIE_NAME};
use crate::state::AppState;
use crate::supervisor::Supervisor;
use crate::users::{compute_app_user_id, get_user_by_id};

/// Given a Host header, return the grain slug if this looks like a
/// `<slug>.<shellHost>` (or `<slug>.localhost`) — otherwise None,
/// meaning "treat as shell host."
pub fn grain_slug_from_host(host: &str, shell_hosts: &[&str]) -> Option<String> {
    let raw = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    if shell_hosts.iter().any(|h| *h == raw) {
        return None;
    }
    // The first label is the slug.
    let slug = raw.split('.').next()?.to_string();
    if slug.is_empty() {
        return None;
    }
    Some(slug)
}

pub async fn dispatch_grain(
    state: AppState,
    supervisor: Arc<Supervisor>,
    instance_id: String,
    req: Request<Body>,
) -> Response<Body> {
    // 1. Authenticate via shell session cookie. MVP: shell cookie is
    //    accepted directly. The handoff dance + per-grain cookies
    //    come back with share-links in slice 9.
    let cookies = parse_cookies(
        req.headers()
            .get("cookie")
            .and_then(|v| v.to_str().ok()),
    );
    let session = cookies.get(SESSION_COOKIE_NAME).and_then(|tok| {
        find_session(&state.db, tok).ok().flatten()
    });
    let Some(session) = session else {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "/login")
            .body(Body::empty())
            .unwrap();
    };
    let user = match get_user_by_id(&state.db, &session.user_id) {
        Ok(Some(u)) => u,
        _ => {
            return err_response(StatusCode::UNAUTHORIZED, "no such user");
        }
    };

    let Some(socket) = supervisor.http_socket(&instance_id) else {
        return err_response(StatusCode::SERVICE_UNAVAILABLE, "grain not running");
    };
    if !socket.exists() {
        return err_response(StatusCode::BAD_GATEWAY, "grain socket missing");
    }

    // 2. Build outbound headers: scrub anything X-Darude-* the
    //    caller might have spoofed, then inject identity.
    let mut headers = HeaderMap::new();
    for (k, v) in req.headers() {
        let name = k.as_str().to_ascii_lowercase();
        if name.starts_with("x-darude-") {
            continue;
        }
        headers.insert(k, v.clone());
    }
    let app_user_id = compute_app_user_id(&state.server_salt, &instance_id, &user.id);
    headers.insert("x-darude-user-id", app_user_id.parse().unwrap());
    headers.insert(
        "x-darude-username",
        user.handle.parse().unwrap_or_else(|_| "anon".parse().unwrap()),
    );
    headers.insert(
        "x-darude-display-name",
        user.display_name
            .parse()
            .unwrap_or_else(|_| "anon".parse().unwrap()),
    );
    headers.insert(
        "x-darude-permissions",
        "owner".parse().unwrap(), // MVP: owner gets all rights; slice 9 plumbs share-link rights
    );

    // 3. Proxy via UDS.
    match proxy_via_uds(&socket, req, headers).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("grain proxy: {e}");
            err_response(StatusCode::BAD_GATEWAY, "upstream")
        }
    }
}

async fn proxy_via_uds(
    socket_path: &Path,
    req: Request<Body>,
    headers: HeaderMap,
) -> Result<Response<Body>> {
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect {}", socket_path.display()))?;
    let io = TokioIo::new(stream);
    let (mut send_request, conn) = http1::handshake(io).await?;
    tokio::task::spawn_local(async move {
        if let Err(e) = conn.await {
            tracing::debug!("uds proxy conn closed: {e}");
        }
    });

    let (parts, body) = req.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let mut out_req = Request::builder()
        .method(parts.method.clone())
        .uri(path_and_query);
    for (k, v) in headers.iter() {
        out_req = out_req.header(k, v);
    }
    // Preserve Host so the app's self-URLs target the same browser host.
    if !headers.contains_key("host") {
        out_req = out_req.header("host", "app.local");
    }
    let out_req = out_req.body(body)?;
    let _ = parts.method; // already consumed; silence rust-analyzer

    let _ = Method::GET; // touch the import so it isn't dead

    let upstream_resp = send_request.send_request(out_req).await?;
    let (parts, body) = upstream_resp.into_parts();
    let body = body
        .collect()
        .await
        .map_err(|e| anyhow::anyhow!("upstream body: {e}"))?
        .to_bytes();
    let mut builder = Response::builder().status(parts.status);
    for (k, v) in parts.headers.iter() {
        builder = builder.header(k, v);
    }
    Ok(builder.body(Body::from(body))?)
}

fn err_response(status: StatusCode, msg: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(format!("{{\"error\":\"{msg}\"}}")))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_shell_match() {
        let hosts = vec!["localhost", "darude.example.com"];
        assert_eq!(grain_slug_from_host("localhost", &hosts), None);
        assert_eq!(grain_slug_from_host("localhost:7777", &hosts), None);
        assert_eq!(grain_slug_from_host("darude.example.com", &hosts), None);
        assert_eq!(
            grain_slug_from_host("wave-abc.localhost", &hosts).as_deref(),
            Some("wave-abc")
        );
        assert_eq!(
            grain_slug_from_host("wave-abc.localhost:7777", &hosts).as_deref(),
            Some("wave-abc")
        );
        assert_eq!(
            grain_slug_from_host("BASIC-CHAT-DEF.darude.example.com", &hosts).as_deref(),
            Some("basic-chat-def")
        );
    }
}
