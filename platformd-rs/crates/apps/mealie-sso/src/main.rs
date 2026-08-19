// Mealie SSO shim — the grain's HTTP entrypoint that makes Mealie's web
// UI auto-authenticate from the darude shell, with no Mealie login page
// and no first-time-setup wizard.
//
// The problem: Mealie's frontend is a Nuxt SPA that holds its JWT
// client-side and shows a login page until it finds one. There's no
// trusted-header hook (unlike the patched memos/miniflux), and the
// upstream Python/Vue image isn't rebuilt from source here. So instead
// of patching Mealie, this shim sits in front of Mealie's Caddy and
// maps every accessor onto a Mealie user via Mealie's own REST API:
//
//   1. At boot it logs in as the household admin (the same
//      MEALIE_USERNAME / MEALIE_PASSWORD the bridge uses) and holds the
//      Bearer token. It then retires the default-admin email
//      (changeme@example.com): Mealie's SPA routes every admin to the
//      /admin/setup first-time wizard for as long as a user with that
//      email exists (`startup-info.isFirstLogin`), and the login page
//      shows a "default credentials" banner off the same flag. One
//      admin PUT kills both for good.
//   2. It binds the grain's $DARUDE_HTTP_SOCKET and reverse-proxies
//      every request to Mealie's Caddy on 127.0.0.1:9000.
//   3. Per request it reads the identity the platform proxy injects
//      (X-Darude-Username / -Display-Name / -Permissions, scrubbed from
//      anything client-supplied) and resolves it to a Mealie account in
//      the one household: auto-created on first sight with the darude
//      display name as its Mealie full name, admin iff the grant carries
//      `owner`/`admin`, and re-synced when either drifts. Passwords are
//      derived from a per-instance secret (never shown to anyone), so a
//      restart re-logs-in without state; a user who changed their own
//      password in the UI is healed via Mealie's admin reset-token flow.
//   4. On `/api/*` requests it injects `Authorization: Bearer <token>`
//      for the resolved account (overriding whatever the browser sent) —
//      so the API is authenticated as the accessor regardless of what
//      the SPA holds. A grant without `write` is enforced here too:
//      mutating /api methods are refused with 403 (the read-only story
//      the old single-account shim could not offer).
//   5. On every response it sets the cookie the Nuxt SPA reads its token
//      from — `mealie.access_token` (the AUTH_TOKEN constant in Mealie's
//      nuxt.config) — with the accessor's own token, and seeds the SPA's
//      nuxt-auth localStorage from it on HTML pages. The browser then
//      boots straight into the app as the right user, no login page.
//
// WHO may reach the grain is still the darude shell's job (the platform
// reverse proxy gates access and injects identity upstream of us); this
// shim only maps that identity onto Mealie's own users — the same job
// the trust patches do for memos/miniflux, done from outside the app.
// Everyone lands in the ONE household, so shopping lists and recipes
// stay shared; what's per-user now is attribution (names on recipes,
// "who's logged in"), the admin panel, and read-only enforcement.
//
// A request with no identity headers at all (one that did not cross the
// platform proxy) falls back to the household admin account — the
// pre-per-user behavior.
//
// Token lifetime: start.sh sets TOKEN_TIME high (default 30 days), and
// any 401 from Mealie re-mints the account's token once and retries.

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tower::Service as _;

const DEFAULT_BASE: &str = "http://127.0.0.1:9000";
const DEFAULT_UPSTREAM: &str = "127.0.0.1:9000";
const DEFAULT_USER: &str = "admin";
const DEFAULT_PASSWORD: &str = "MyPassword";
// The cookie Mealie's Nuxt SPA reads its access token from
// (frontend/nuxt.config.ts: `const AUTH_TOKEN = "mealie.access_token"`).
const AUTH_COOKIE: &str = "mealie.access_token";
// Mealie's `settings._DEFAULT_EMAIL` — while any user carries it,
// `/api/app/about/startup-info` reports `isFirstLogin: true` and the SPA
// routes admins into the /admin/setup wizard.
const DEFAULT_EMAIL_SENTINEL: &str = "changeme@example.com";
// What the household admin's email becomes instead. Never used for mail
// (the grain has no SMTP); it only has to be a valid, non-sentinel value.
const ADMIN_EMAIL: &str = "admin@darude.local";
// Synthetic email domain for auto-provisioned accessor users.
const EMAIL_DOMAIN: &str = "darude.local";

/// One authenticated Mealie account: the precomputed header values every
/// request path needs.
struct Account {
    /// `Bearer <token>` for /api/* injection.
    bearer: HeaderValue,
    /// `mealie.access_token=<token>; ...` for the SPA.
    set_cookie: HeaderValue,
}

impl Account {
    fn new(token: &str) -> Result<Arc<Account>> {
        let bearer = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| anyhow!("bad token for header: {e}"))?;
        // Not HttpOnly: the SPA's JS reads this cookie. SameSite=Lax is
        // enough — the grain is same-origin behind the platform proxy.
        let set_cookie =
            HeaderValue::from_str(&format!("{AUTH_COOKIE}={token}; Path=/; SameSite=Lax"))
                .map_err(|e| anyhow!("bad cookie value: {e}"))?;
        Ok(Arc::new(Account { bearer, set_cookie }))
    }
}

/// Cache entry for a provisioned accessor: the account plus the identity
/// facts it was synced against, so drift (renamed user, upgraded/revoked
/// admin grant) re-provisions on the next request.
struct UserEntry {
    account: Arc<Account>,
    display: String,
    admin: bool,
}

struct AppState {
    /// "127.0.0.1:9000" — Mealie's Caddy.
    upstream: String,
    /// "http://127.0.0.1:9000" — the same, for our own API calls.
    base: String,
    http: reqwest::Client,
    admin_user: String,
    admin_pass: String,
    /// Per-instance secret the deterministic account passwords derive
    /// from. Lives in run/ (never sealed into a template), persists
    /// across this instance's restarts.
    secret: Vec<u8>,
    /// The household admin account (also the no-identity fallback).
    admin: RwLock<Arc<Account>>,
    /// darude handle -> provisioned Mealie account.
    users: RwLock<HashMap<String, UserEntry>>,
    /// Serializes provisioning so concurrent first-sight requests for
    /// the same handle don't race Mealie's user-create.
    provision: Mutex<()>,
}

/// The per-request identity the platform proxy injected. All fields are
/// trusted: the proxy scrubs client-supplied X-Darude-* before stamping
/// its own.
struct Identity {
    handle: Option<String>,
    display: String,
    admin: bool,
    write: bool,
}

fn identity_from(headers: &HeaderMap) -> Identity {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let handle = get("x-darude-username");
    let display = get("x-darude-display-name")
        .or_else(|| handle.clone())
        .unwrap_or_default();
    let perms = headers
        .get("x-darude-permissions")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let toks: Vec<&str> = perms.split(',').map(str::trim).collect();
    // The grant vocabulary is the manifest's rights + the `owner` marker
    // (the proxy passes it verbatim). owner/admin -> Mealie admin, the
    // same mapping the memos trust patch uses.
    let admin = toks
        .iter()
        .any(|t| t.eq_ignore_ascii_case("owner") || t.eq_ignore_ascii_case("admin"));
    // No identity at all = the household-admin fallback, which keeps full
    // access; a stamped identity writes only if its grant says so.
    let write = admin
        || toks.iter().any(|t| t.eq_ignore_ascii_case("write"))
        || handle.is_none();
    Identity {
        handle,
        display,
        admin,
        write,
    }
}

/// Deterministic per-accessor password: sha256(secret ‖ 0 ‖ handle) as
/// hex. Never displayed anywhere — it exists only so the shim can
/// re-login after a restart without persisting per-user state.
fn derive_password(secret: &[u8], handle: &str) -> String {
    let mut h = Sha256::new();
    h.update(secret);
    h.update([0u8]);
    h.update(handle.as_bytes());
    hex::encode(h.finalize())
}

/// Synthetic, deterministic, collision-free email for a provisioned
/// user (Mealie requires one; the grain never sends mail). The handle
/// hash keeps two handles that sanitize identically distinct.
fn derive_email(handle: &str) -> String {
    let mut local: String = handle
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    local.truncate(40);
    if local.is_empty() {
        local.push_str("user");
    }
    let tag = hex::encode(Sha256::digest(handle.as_bytes()));
    format!("{local}-{}@{EMAIL_DOMAIN}", &tag[..8])
}

/// Load (or mint on first boot) the password-derivation secret. The path
/// lives in run/ — per-instance, never template-sealed, durable across
/// restarts — so derived passwords stay stable for this instance's life.
fn load_or_create_secret(path: &str) -> Result<Vec<u8>> {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() >= 16 {
            return Ok(bytes);
        }
    }
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    std::fs::write(path, bytes).map_err(|e| anyhow!("write secret {path}: {e}"))?;
    let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    Ok(bytes.to_vec())
}

/// One login attempt against Mealie's token endpoint.
async fn login_once(http: &reqwest::Client, base: &str, user: &str, pass: &str) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct WireToken {
        access_token: String,
    }
    let t: WireToken = http
        .post(format!("{base}/api/auth/token"))
        .form(&[("username", user), ("password", pass)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(t.access_token)
}

/// Log in as the household admin, retrying while Mealie warms up (first
/// boot runs migrations + creates the default user before
/// /api/auth/token will succeed).
async fn login_retry(http: &reqwest::Client, base: &str, user: &str, pass: &str) -> Result<String> {
    let mut last = String::new();
    for attempt in 0..60 {
        match login_once(http, base, user, pass).await {
            Ok(t) => return Ok(t),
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

impl AppState {
    async fn admin_account(&self) -> Arc<Account> {
        self.admin.read().await.clone()
    }

    /// Re-mint the household admin token (expired token, restarted
    /// Mealie).
    async fn refresh_admin(&self) -> Result<Arc<Account>> {
        let token = login_once(&self.http, &self.base, &self.admin_user, &self.admin_pass).await?;
        let account = Account::new(&token)?;
        *self.admin.write().await = account.clone();
        Ok(account)
    }

    /// A Mealie API call authenticated as the household admin, with one
    /// re-login retry on 401. Returns (status, parsed JSON body — Null
    /// when there is none).
    async fn admin_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value)> {
        for attempt in 0..2 {
            let bearer = self.admin.read().await.bearer.clone();
            let mut rb = self
                .http
                .request(method.clone(), format!("{}{path}", self.base))
                .header(header::AUTHORIZATION, bearer);
            if let Some(b) = body {
                rb = rb.json(b);
            }
            let resp = rb.send().await?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && attempt == 0 {
                self.refresh_admin().await?;
                continue;
            }
            let v = resp.json::<Value>().await.unwrap_or(Value::Null);
            return Ok((status, v));
        }
        unreachable!("admin_json retries exhausted");
    }

    /// The admin-side record for a handle, from the (small, in-household)
    /// user list. Mealie's pagination filter DSL isn't worth speaking for
    /// a list this size.
    async fn find_user(&self, handle: &str) -> Result<Option<Value>> {
        let (status, v) = self
            .admin_json(Method::GET, "/api/admin/users?perPage=-1", None)
            .await?;
        if !status.is_success() {
            return Err(anyhow!("list users: {status}"));
        }
        Ok(v.get("items").and_then(Value::as_array).and_then(|items| {
            items
                .iter()
                .find(|u| {
                    u.get("username")
                        .and_then(Value::as_str)
                        .is_some_and(|n| n.eq_ignore_ascii_case(handle))
                })
                .cloned()
        }))
    }
}

/// Resolve the request's identity to an authenticated Mealie account,
/// provisioning / re-syncing through Mealie's admin API as needed.
async fn account_for(st: &AppState, id: &Identity) -> Result<Arc<Account>> {
    let Some(handle) = id.handle.as_deref() else {
        return Ok(st.admin_account().await);
    };
    // The household admin's own handle maps straight onto that account —
    // never provision (or password-reset!) over it.
    if handle.eq_ignore_ascii_case(&st.admin_user) {
        return Ok(st.admin_account().await);
    }
    let fresh = |e: &UserEntry| e.display == id.display && e.admin == id.admin;
    if let Some(e) = st.users.read().await.get(handle) {
        if fresh(e) {
            return Ok(e.account.clone());
        }
    }
    let _serialize = st.provision.lock().await;
    if let Some(e) = st.users.read().await.get(handle) {
        if fresh(e) {
            return Ok(e.account.clone());
        }
    }
    let account = provision_user(st, handle, id).await?;
    st.users.write().await.insert(
        handle.to_string(),
        UserEntry {
            account: account.clone(),
            display: id.display.clone(),
            admin: id.admin,
        },
    );
    Ok(account)
}

/// Slow path: log the accessor's Mealie user in, creating it (first
/// sight), healing its password (user changed it in the UI, or the
/// derivation secret rotated), and syncing full name + admin role.
async fn provision_user(st: &AppState, handle: &str, id: &Identity) -> Result<Arc<Account>> {
    let pass = derive_password(&st.secret, handle);
    let display = if id.display.is_empty() { handle } else { &id.display };

    let token = match login_once(&st.http, &st.base, handle, &pass).await {
        Ok(t) => {
            sync_profile(st, handle, id).await;
            t
        }
        Err(login_err) => {
            // Group/household omitted -> Mealie's defaults, i.e. the one
            // household the admin (and every other accessor) lives in.
            let body = json!({
                "username": handle,
                "fullName": display,
                "email": derive_email(handle),
                "password": pass,
                "admin": id.admin,
            });
            let (status, v) = st
                .admin_json(Method::POST, "/api/admin/users", Some(&body))
                .await?;
            if status == StatusCode::CREATED {
                tracing::info!(user = handle, admin = id.admin, "mealie-sso: provisioned user");
            } else {
                // Most likely: the user exists with a password we don't
                // hold. Reset it through Mealie's admin token flow.
                tracing::info!(
                    user = handle,
                    %status,
                    "mealie-sso: login failed ({login_err}), create answered {v} — resetting password"
                );
                reset_password(st, handle, &pass).await?;
                sync_profile(st, handle, id).await;
            }
            login_once(&st.http, &st.base, handle, &pass).await?
        }
    };
    Account::new(&token)
}

/// Force a user's password back to the derived one: admin mints a reset
/// token, the public reset endpoint consumes it. Unlock first — the
/// failed probe login (and whatever preceded us) counts toward Mealie's
/// lockout threshold.
async fn reset_password(st: &AppState, handle: &str, pass: &str) -> Result<()> {
    let user = st
        .find_user(handle)
        .await?
        .ok_or_else(|| anyhow!("user {handle} exists per login-conflict but not in admin list"))?;
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("user {handle} has no email"))?
        .to_string();
    let _ = st
        .admin_json(Method::POST, "/api/admin/users/unlock?force=true", None)
        .await;
    let (status, v) = st
        .admin_json(
            Method::POST,
            "/api/admin/users/password-reset-token",
            Some(&json!({ "email": email })),
        )
        .await?;
    let token = v
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("reset-token for {handle}: {status} {v}"))?;
    // Unauthenticated by design upstream (it's the emailed-link flow);
    // only the token grants it power, and only we ever saw the token.
    st.http
        .post(format!("{}/api/users/reset-password", st.base))
        .json(&json!({
            "token": token,
            "email": email,
            "password": pass,
            "passwordConfirm": pass,
        }))
        .send()
        .await?
        .error_for_status()
        .map_err(|e| anyhow!("reset-password for {handle}: {e}"))?;
    Ok(())
}

/// Keep an existing user's Mealie profile in step with the darude
/// identity: full name follows the display name, admin follows the
/// grant (so revoking an owner share demotes on the next request).
/// Best-effort — a failed sync logs and serves with the stale profile.
async fn sync_profile(st: &AppState, handle: &str, id: &Identity) {
    let desired_name = if id.display.is_empty() { handle } else { &id.display };
    let result = async {
        let Some(mut user) = st.find_user(handle).await? else {
            return Ok::<_, anyhow::Error>(());
        };
        let name_ok = user.get("fullName").and_then(Value::as_str) == Some(desired_name);
        let admin_ok = user.get("admin").and_then(Value::as_bool) == Some(id.admin);
        if name_ok && admin_ok {
            return Ok(());
        }
        let uid = user
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("no id on user record"))?
            .to_string();
        user["fullName"] = json!(desired_name);
        user["admin"] = json!(id.admin);
        let (status, v) = st
            .admin_json(Method::PUT, &format!("/api/admin/users/{uid}"), Some(&user))
            .await?;
        if !status.is_success() {
            return Err(anyhow!("update answered {status}: {v}"));
        }
        tracing::info!(user = handle, admin = id.admin, "mealie-sso: synced profile");
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(user = handle, "mealie-sso: profile sync failed: {e}");
    }
}

/// Retire the default-admin email so `startup-info.isFirstLogin` goes
/// (and stays) false — that flag is what routes every admin into the
/// /admin/setup first-time wizard and puts the default-credentials
/// banner on the login page. Login is by USERNAME everywhere in this
/// grain, so the email is free to change. Best-effort: a failure here
/// logs, the response-side isFirstLogin rewrite still covers the UI,
/// and the next boot retries.
async fn fix_default_admin(st: &AppState) {
    let result = async {
        let (status, me) = st.admin_json(Method::GET, "/api/users/self", None).await?;
        if !status.is_success() {
            return Err(anyhow!("users/self: {status}"));
        }
        if me.get("email").and_then(Value::as_str) != Some(DEFAULT_EMAIL_SENTINEL) {
            return Ok(false);
        }
        let uid = me
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("no id on users/self"))?
            .to_string();
        let path = format!("/api/admin/users/{uid}");
        let (status, mut user) = st.admin_json(Method::GET, &path, None).await?;
        if !status.is_success() {
            return Err(anyhow!("get admin user: {status}"));
        }
        user["email"] = json!(ADMIN_EMAIL);
        // The seeded full name is "Change Me" — as good a time as any to
        // give the household account a sensible display name.
        if user.get("fullName").and_then(Value::as_str) == Some("Change Me") {
            user["fullName"] = json!("Household");
        }
        let (status, v) = st.admin_json(Method::PUT, &path, Some(&user)).await?;
        if !status.is_success() {
            return Err(anyhow!("update answered {status}: {v}"));
        }
        Ok(true)
    }
    .await;
    match result {
        Ok(true) => tracing::info!(
            "mealie-sso: retired default admin email — first-login setup wizard disarmed"
        ),
        Ok(false) => {}
        Err(e) => tracing::warn!("mealie-sso: default-admin email fix failed: {e}"),
    }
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
    let admin_user = std::env::var("MEALIE_USERNAME").unwrap_or_else(|_| DEFAULT_USER.to_string());
    let admin_pass =
        std::env::var("MEALIE_PASSWORD").unwrap_or_else(|_| DEFAULT_PASSWORD.to_string());
    // The derivation secret sits in run/ (next to platform.sock) by default
    // (per-instance, never template-sealed); start.sh sets the var
    // explicitly.
    let secret_path = std::env::var("MEALIE_SSO_SECRET").unwrap_or_else(|_| {
        std::env::var("DARUDE_SESSION_SOCKET")
            .ok()
            .and_then(|p| PathBuf::from(p).parent().map(|d| d.join("sso-secret")))
            .unwrap_or_else(|| PathBuf::from("/darude/run/sso-secret"))
            .to_string_lossy()
            .into_owned()
    });
    let secret = load_or_create_secret(&secret_path)?;

    // no_proxy(): loopback to Mealie; the per-grain HTTPS_PROXY is for
    // Mealie's own recipe-scraping egress, never us.
    let http = reqwest::Client::builder().no_proxy().build()?;
    let token = login_retry(&http, &base, &admin_user, &admin_pass).await?;
    let state = Arc::new(AppState {
        upstream,
        base,
        http,
        admin_user,
        admin_pass,
        secret,
        admin: RwLock::new(Account::new(&token)?),
        users: RwLock::new(HashMap::new()),
        provision: Mutex::new(()),
    });

    fix_default_admin(&state).await;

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

/// True iff a request under a write-less grant must be refused: mutating
/// /api methods, except the auth plumbing (token mint/refresh/logout
/// are POSTs that mutate no household data and the SPA needs them).
fn write_blocked(id: &Identity, method: &Method, path: &str) -> bool {
    if id.write || !path.starts_with("/api/") {
        return false;
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    !path.starts_with("/api/auth/")
}

fn json_error(status: StatusCode, detail: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({ "detail": detail })).unwrap_or_default(),
        ))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Reverse-proxy every request to Mealie's Caddy as the accessor's own
/// Mealie account: enforce the grant's read/write split, inject the
/// account's Bearer on /api/*, and stamp its SPA auth cookie on the
/// response.
async fn proxy(State(st): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let id = identity_from(req.headers());
    let path = req.uri().path().to_string();
    let pq = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let is_api = path.starts_with("/api/");

    if write_blocked(&id, req.method(), &path) {
        return json_error(
            StatusCode::FORBIDDEN,
            "read-only share: this grant cannot modify the household",
        );
    }

    let account = match account_for(&st, &id).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(user = ?id.handle, "mealie-sso: account resolution failed: {e}");
            return json_error(StatusCode::BAD_GATEWAY, "mealie-sso: identity provisioning failed");
        }
    };

    // Build the upstream request headers: copy the client's, then override
    // Authorization on /api with the accessor's token (drop the client's
    // first so it can't shadow ours).
    let mut out_headers = req.headers().clone();
    // Identity encoding: the HTML injection below edits the body, so a
    // gzipped upstream response would be garbage. Loopback — free.
    out_headers.remove(header::ACCEPT_ENCODING);
    if is_api {
        out_headers.remove(header::AUTHORIZATION);
        out_headers.insert(header::AUTHORIZATION, account.bearer.clone());
    }

    let result = if is_websocket_upgrade(req.headers()) {
        proxy_ws(&st, &pq, req, out_headers).await
    } else if is_api {
        proxy_api(&st, &id, account, &pq, req, out_headers).await
    } else {
        proxy_page(&st, &account, &pq, req, out_headers).await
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

/// Open a fresh upstream connection and forward one request, returning
/// the streamed upstream response.
async fn send_upstream(
    upstream: &str,
    pq: &str,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Result<hyper::Response<Incoming>> {
    let stream = tokio::net::TcpStream::connect(upstream).await?;
    let io = TokioIo::new(stream);
    let (mut send, conn) = hyper::client::conn::http1::handshake(io).await?;
    // Keep the connection task alive for the streamed response body.
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut out_req = Request::builder().method(method.clone()).uri(pq);
    for (k, v) in headers.iter() {
        out_req = out_req.header(k, v);
    }
    if !headers.contains_key(header::HOST) {
        out_req = out_req.header(header::HOST, "localhost");
    }
    Ok(send.send_request(out_req.body(body)?).await?)
}

/// /api/* request: buffer the (small) body so a stale account token can
/// be re-minted and the request replayed once on 401, then stream the
/// response back with the accessor's SPA cookie appended.
async fn proxy_api(
    st: &AppState,
    id: &Identity,
    mut account: Arc<Account>,
    pq: &str,
    req: Request<Body>,
    mut out_headers: HeaderMap,
) -> Result<Response> {
    let (parts, body) = req.into_parts();
    let bytes = http_body_util::BodyExt::collect(body).await?.to_bytes();

    let mut retried = false;
    loop {
        let upstream = send_upstream(
            &st.upstream,
            pq,
            &parts.method,
            &out_headers,
            Body::from(bytes.clone()),
        )
        .await?;
        // A 401 through our own injected Bearer means the cached token
        // went stale (token lifetime, Mealie restart, healed password):
        // re-resolve the account once and replay.
        if upstream.status() == StatusCode::UNAUTHORIZED && !retried {
            retried = true;
            account = match id.handle.as_deref() {
                Some(h) if !h.eq_ignore_ascii_case(&st.admin_user) => {
                    st.users.write().await.remove(h);
                    account_for(st, id).await?
                }
                _ => st.refresh_admin().await?,
            };
            out_headers.remove(header::AUTHORIZATION);
            out_headers.insert(header::AUTHORIZATION, account.bearer.clone());
            continue;
        }

        let (mut rparts, rbody) = upstream.into_parts();
        // Stamp the cookie the SPA reads its token from, so it boots
        // logged-in as this accessor. append (not insert) to coexist
        // with any Set-Cookie Mealie sent.
        rparts
            .headers
            .append(header::SET_COOKIE, account.set_cookie.clone());

        // Belt-and-suspenders for the setup wizard: even if the boot-time
        // email fix could not run (e.g. Mealie hiccuped), never let the
        // SPA see isFirstLogin=true — it would bounce every admin to
        // /admin/setup.
        if path_is(pq, "/api/app/about/startup-info") && rparts.status.is_success() {
            let collected = http_body_util::BodyExt::collect(rbody).await?.to_bytes();
            let body = match serde_json::from_slice::<Value>(&collected) {
                Ok(mut v) if v.get("isFirstLogin").is_some() => {
                    v["isFirstLogin"] = json!(false);
                    serde_json::to_vec(&v)?.into()
                }
                _ => collected,
            };
            rparts.headers.remove(header::TRANSFER_ENCODING);
            rparts.headers.remove(header::CONTENT_LENGTH);
            rparts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
            return Ok(Response::from_parts(rparts, Body::from(body)));
        }

        return Ok(Response::from_parts(rparts, Body::new(rbody)));
    }
}

/// True iff the request path (ignoring any query) is exactly `path`.
fn path_is(pq: &str, path: &str) -> bool {
    pq.split('?').next() == Some(path)
}

/// Non-API request (the SPA shell + assets): forward, stream the
/// response back, append the accessor's SPA auth cookie, and seed the
/// SPA's localStorage on HTML pages.
async fn proxy_page(
    st: &AppState,
    account: &Account,
    pq: &str,
    req: Request<Body>,
    out_headers: HeaderMap,
) -> Result<Response> {
    let (parts, body) = req.into_parts();
    let upstream = send_upstream(&st.upstream, pq, &parts.method, &out_headers, body).await?;
    let (mut rparts, upstream_body) = upstream.into_parts();
    // Stamp the cookie the SPA reads its token from, so it boots logged-in.
    // append (not insert) to coexist with any Set-Cookie Mealie sent.
    rparts
        .headers
        .append(header::SET_COOKIE, account.set_cookie.clone());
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
    // cookie before the app starts. It runs on every page load, so a
    // browser that last saw a different accessor's token reseeds too.
    let is_html = rparts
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
        rparts.headers.remove(header::TRANSFER_ENCODING);
        rparts.headers.remove(header::CONTENT_LENGTH);
        rparts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(injected.len()));
        return Ok(Response::from_parts(rparts, Body::from(injected)));
    }
    Ok(Response::from_parts(rparts, Body::new(upstream_body)))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn identity_maps_grants_to_roles() {
        // Owner: concrete rights + the `owner` marker, verbatim from the proxy.
        let id = identity_from(&headers(&[
            ("x-darude-username", "rusty"),
            ("x-darude-display-name", "Rusty M"),
            ("x-darude-permissions", "read,write,owner"),
        ]));
        assert_eq!(id.handle.as_deref(), Some("rusty"));
        assert_eq!(id.display, "Rusty M");
        assert!(id.admin && id.write);

        // Write share: member, not admin.
        let id = identity_from(&headers(&[
            ("x-darude-username", "partner"),
            ("x-darude-permissions", "read,write"),
        ]));
        assert!(!id.admin && id.write);
        // Display name falls back to the handle.
        assert_eq!(id.display, "partner");

        // Read share: neither.
        let id = identity_from(&headers(&[
            ("x-darude-username", "kid"),
            ("x-darude-permissions", "read"),
        ]));
        assert!(!id.admin && !id.write);

        // No identity headers at all: household fallback keeps full access.
        let id = identity_from(&headers(&[]));
        assert!(id.handle.is_none() && id.write && !id.admin);
    }

    #[test]
    fn read_only_gate_blocks_mutations_only() {
        let ro = identity_from(&headers(&[
            ("x-darude-username", "kid"),
            ("x-darude-permissions", "read"),
        ]));
        let rw = identity_from(&headers(&[
            ("x-darude-username", "partner"),
            ("x-darude-permissions", "read,write"),
        ]));
        assert!(write_blocked(&ro, &Method::POST, "/api/households/shopping/items"));
        assert!(write_blocked(&ro, &Method::DELETE, "/api/recipes/x"));
        assert!(!write_blocked(&ro, &Method::GET, "/api/recipes"));
        // Auth plumbing stays open — token mint/refresh mutate nothing.
        assert!(!write_blocked(&ro, &Method::POST, "/api/auth/refresh"));
        // The SPA shell + assets are not the API.
        assert!(!write_blocked(&ro, &Method::POST, "/g/home"));
        assert!(!write_blocked(&rw, &Method::POST, "/api/households/shopping/items"));
    }

    #[test]
    fn derived_credentials_are_stable_and_distinct() {
        let a = derive_password(b"secret", "rusty");
        assert_eq!(a, derive_password(b"secret", "rusty"));
        assert_ne!(a, derive_password(b"secret", "partner"));
        assert_ne!(a, derive_password(b"other", "rusty"));
        // Mealie's minimum is 8 chars; sha256 hex is 64.
        assert_eq!(a.len(), 64);

        // Emails: sanitized but still distinct for handles that collide
        // after sanitization.
        let e1 = derive_email("Rüsty!");
        let e2 = derive_email("rusty-");
        assert!(e1.ends_with("@darude.local"), "{e1}");
        assert!(e1.starts_with("r-sty--"), "{e1}");
        assert_ne!(e1, e2);
        assert_eq!(e1, derive_email("Rüsty!"));
    }

    #[test]
    fn path_matching_ignores_query() {
        assert!(path_is(
            "/api/app/about/startup-info?x=1",
            "/api/app/about/startup-info"
        ));
        assert!(path_is("/api/app/about/startup-info", "/api/app/about/startup-info"));
        assert!(!path_is("/api/app/about/startup-info2", "/api/app/about/startup-info"));
    }
}
