// Outline bridge — capnp-rpc <-> Outline REST.
//
// Per session the bridge mints an Outline session token by calling the grain's
// own /auth/proxy route with the principal's X-Darude-* headers (the same
// trusted-header path the browser uses — see the `proxy` auth plugin), captures
// the accessToken cookie, and stamps `Authorization: Bearer <token>` on every
// /api/* call. So browser and bridge provision + authenticate the identical
// Outline user; no admin token, no API keys.
//
// The cap's grant rights gate writes: a read-only cap rejects createDocument /
// updateDocument before any REST call, regardless of the principal's Outline
// role.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod outline_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/outline_v1_capnp.rs"));
}
use outline_v1_capnp::outline_v1;
const OUTLINE_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/outline-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const OUTLINE_BASE: &str = "http://127.0.0.1:3000";
const DEFAULT_PAGE_SIZE: u32 = 25;
const HARD_PAGE_CAP: u32 = 100;
/// How often the change-feed poller checks Outline while the grain is awake.
/// Hibernation pauses it; a woken grain re-arms its watches at handshake and
/// resumes (the cursor makes the gap lossless).
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Max events.list rows fetched per watch per poll.
const CHANGES_LIMIT: u32 = 100;

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop; this scope is the app-specific probe context per watch.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone)]
struct WatchScope {
    #[serde(default)]
    collection_id: String,
    // Outline-API identity for polling this watch's events as its subscriber.
    #[serde(default)]
    principal: String,
    #[serde(default)]
    display: String,
    /// Runtime-only cached Outline session token (never persisted; an empty
    /// cell after a reload 401s on first use and re-mints).
    #[serde(skip, default)]
    outline_token: Rc<RefCell<String>>,
}

struct Inner {
    http: reqwest::Client,
    /// Outline's loopback base URL. `OUTLINE_BASE_URL` overrides the
    /// default (the unit tests point it at a scripted server).
    base: String,
}

impl Inner {
    fn new() -> Result<Self> {
        let base = std::env::var("OUTLINE_BASE_URL").unwrap_or_else(|_| OUTLINE_BASE.to_string());
        Self::with_base(base)
    }

    fn with_base(base: String) -> Result<Self> {
        // No redirect-following: signIn returns a 302 whose Set-Cookie carries
        // the accessToken; following it would drop the cookie. /api calls don't
        // redirect, so this is safe for them too.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { http, base })
    }
}

/// One outline.v1 capability, principal-bound at handshake.
struct OutlineBridge {
    inner: Rc<Inner>,
    principal: String,
    display: String,
    can_write: bool,
    token: Rc<RefCell<String>>,
    /// Shared durable-subscription registry (process-global, all sessions).
    watches: Watches,
}

fn has_right(rights: &[String], r: &str) -> bool {
    rights.iter().any(|x| x.eq_ignore_ascii_case(r))
}

/// Pull a cookie value out of a response's Set-Cookie headers without needing
/// reqwest's `cookies` feature.
fn extract_cookie(resp: &reqwest::Response, name: &str) -> Option<String> {
    for v in resp.headers().get_all("set-cookie").iter() {
        let s = v.to_str().ok()?.trim_start();
        if let Some(rest) = s.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Some(rest.split(';').next().unwrap_or("").to_string());
        }
    }
    None
}

/// Mint an Outline session token for `principal` via the grain's /auth/proxy
/// route (the proxy auth plugin find-or-creates the user and signs them in).
async fn mint_token(inner: &Inner, principal: &str, display: &str) -> Result<String, capnp::Error> {
    // No principal => the platform channel's copy of the cap (see the session
    // factory). Fail here with the reason rather than letting the plugin's
    // missing-identity 302 come back as a bare "no accessToken".
    if principal.is_empty() {
        return Err(capnp::Error::failed(
            "outline.v1: no principal to authenticate as — this is the platform \
             channel's capability, which is not user-attributed; Outline calls \
             must come from a user session"
                .to_string(),
        ));
    }
    let resp = inner
        .http
        .get(format!("{}/auth/proxy", inner.base))
        .header("X-Darude-Username", principal)
        .header("X-Darude-Display-Name", display)
        .header("X-Darude-User-Id", principal)
        .send()
        .await
        .map_err(|e| capnp::Error::failed(format!("outline auth/proxy: {e}")))?;
    extract_cookie(&resp, "accessToken").ok_or_else(|| {
        capnp::Error::failed(format!(
            "outline auth/proxy returned no accessToken (status {})",
            resp.status()
        ))
    })
}

/// POST a JSON body to an /api/* path as the principal, re-minting the token
/// once on a 401.
async fn api_post<T: DeserializeOwned>(
    inner: &Inner,
    principal: &str,
    display: &str,
    token: &Rc<RefCell<String>>,
    path: &str,
    body: serde_json::Value,
) -> Result<T, capnp::Error> {
    let mut last_status = reqwest::StatusCode::OK;
    for attempt in 0..2 {
        let tok = token.borrow().clone();
        let resp = inner
            .http
            .post(format!("{}{path}", inner.base))
            .header("Authorization", format!("Bearer {tok}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| capnp::Error::failed(format!("outline {path}: {e}")))?;
        last_status = resp.status();
        if last_status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
            *token.borrow_mut() = mint_token(inner, principal, display).await?;
            continue;
        }
        let resp = resp
            .error_for_status()
            .map_err(|e| capnp::Error::failed(format!("outline {path}: {e}")))?;
        return resp
            .json::<T>()
            .await
            .map_err(|e| capnp::Error::failed(format!("outline {path} parse: {e}")));
    }
    Err(capnp::Error::failed(format!(
        "outline {path}: unauthorized after token refresh ({last_status})"
    )))
}

impl outline_v1::Server for OutlineBridge {
    fn list_collections(
        &mut self,
        _params: outline_v1::ListCollectionsParams,
        mut results: outline_v1::ListCollectionsResults,
    ) -> Promise<(), capnp::Error> {
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let resp: DataEnvelope<Vec<WireCollection>> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/collections.list",
                serde_json::json!({}),
            )
            .await?;
            let mut out = results.get().init_collections(resp.data.len() as u32);
            for (i, c) in resp.data.iter().enumerate() {
                let mut b = out.reborrow().get(i as u32);
                b.set_id(&c.id);
                b.set_name(&c.name);
            }
            Ok(())
        })
    }

    fn list_documents(
        &mut self,
        params: outline_v1::ListDocumentsParams,
        mut results: outline_v1::ListDocumentsResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let collection_id = pry!(pry!(req.get_collection_id()).to_str()).to_string();
        let page_size = effective_page_size(req.get_page_size());
        let page_token = pry!(pry!(req.get_page_token()).to_str()).to_string();
        let offset: u32 = page_token.parse().unwrap_or(0);
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::json!({ "limit": page_size, "offset": offset });
            if !collection_id.is_empty() {
                body["collectionId"] = collection_id.into();
            }
            let resp: DataEnvelope<Vec<WireDocument>> =
                api_post(&inner, &principal, &display, &token, "/api/documents.list", body).await?;
            let mut out = results.get().init_resp();
            {
                let mut docs = out.reborrow().init_documents(resp.data.len() as u32);
                for (i, d) in resp.data.iter().enumerate() {
                    write_document(d, docs.reborrow().get(i as u32));
                }
            }
            out.set_next_page_token(&next_page_token(resp.data.len(), page_size, offset));
            Ok(())
        })
    }

    fn get_document(
        &mut self,
        params: outline_v1::GetDocumentParams,
        mut results: outline_v1::GetDocumentResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let resp: DataEnvelope<WireDocument> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.info",
                serde_json::json!({ "id": id }),
            )
            .await?;
            write_document(&resp.data, results.get().init_doc());
            Ok(())
        })
    }

    fn search(
        &mut self,
        params: outline_v1::SearchParams,
        mut results: outline_v1::SearchResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let page_size = effective_page_size(req.get_page_size());
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let resp: DataEnvelope<Vec<WireSearchResult>> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.search",
                serde_json::json!({ "query": query, "limit": page_size }),
            )
            .await?;
            let mut out = results.get().init_resp();
            let mut rs = out.reborrow().init_results(resp.data.len() as u32);
            for (i, r) in resp.data.iter().enumerate() {
                let mut b = rs.reborrow().get(i as u32);
                b.set_document_id(&r.document.id);
                b.set_title(&r.document.title);
                b.set_context(&r.context);
            }
            Ok(())
        })
    }

    fn create_document(
        &mut self,
        params: outline_v1::CreateDocumentParams,
        mut results: outline_v1::CreateDocumentResults,
    ) -> Promise<(), capnp::Error> {
        pry!(write_gate(self.can_write, "createDocument"));
        let req = pry!(pry!(params.get()).get_req());
        let collection_id = pry!(pry!(req.get_collection_id()).to_str()).to_string();
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let text = pry!(pry!(req.get_text()).to_str()).to_string();
        let publish = req.get_publish();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let resp: DataEnvelope<WireDocument> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.create",
                serde_json::json!({
                    "collectionId": collection_id,
                    "title": title,
                    "text": text,
                    "publish": publish,
                }),
            )
            .await?;
            write_document(&resp.data, results.get().init_doc());
            Ok(())
        })
    }

    fn update_document(
        &mut self,
        params: outline_v1::UpdateDocumentParams,
        mut results: outline_v1::UpdateDocumentResults,
    ) -> Promise<(), capnp::Error> {
        pry!(write_gate(self.can_write, "updateDocument"));
        let req = pry!(pry!(params.get()).get_req());
        let id = pry!(pry!(req.get_id()).to_str()).to_string();
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let text = pry!(pry!(req.get_text()).to_str()).to_string();
        let append = req.get_append();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("id".into(), id.into());
            if !title.is_empty() {
                body.insert("title".into(), title.into());
            }
            if !text.is_empty() {
                body.insert("text".into(), text.into());
                body.insert("append".into(), append.into());
            }
            let resp: DataEnvelope<WireDocument> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.update",
                serde_json::Value::Object(body),
            )
            .await?;
            write_document(&resp.data, results.get().init_doc());
            Ok(())
        })
    }

    fn changes_since(
        &mut self,
        params: outline_v1::ChangesSinceParams,
        mut results: outline_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let collection_id = pry!(pry!(req.get_collection_id()).to_str()).to_string();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let (changes, next) =
                fetch_changes(&inner, &principal, &display, &token, &collection_id, since, limit)
                    .await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut b = list.reborrow().get(i as u32);
                    b.set_kind(c.kind);
                    b.set_document_id(&c.document_id);
                    b.set_collection_id(&c.collection_id);
                    b.set_at(c.at);
                    b.set_actor(&c.actor);
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: outline_v1::WatchParams,
        mut results: outline_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        // notifyMe is a bare Capability; read its hook (register() casts it
        // to both persistent — to save() — and trigger — to fire()).
        let (since, collection_id, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let since = req.get_since_millis();
            let collection_id = req.get_collection_id()?.to_str()?.to_string();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, collection_id, hook))
        })());
        let (_, principal, display, token) = self.read_ctx();
        let scope = WatchScope { collection_id, principal, display, outline_token: token };
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, scope, cursor).await?;
            let watch_cap: outline_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl outline_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: outline_v1::watch::StopParams,
        _results: outline_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

impl OutlineBridge {
    fn read_ctx(&self) -> (Rc<Inner>, String, String, Rc<RefCell<String>>) {
        (self.inner.clone(), self.principal.clone(), self.display.clone(), self.token.clone())
    }
}

/// The write gate: a cap without the `write` right refuses a mutating
/// method here, before any REST call, whatever the principal's Outline
/// role happens to be.
fn write_gate(can_write: bool, method: &str) -> Result<(), capnp::Error> {
    if can_write {
        Ok(())
    } else {
        Err(capnp::Error::failed(format!(
            "outline.v1 {method}: this capability is read-only (no `write` right)"
        )))
    }
}

/// The page size a request asked for: 0 means the default; anything
/// above the hard cap is clamped, never refused.
fn effective_page_size(requested: u32) -> u32 {
    match requested {
        0 => DEFAULT_PAGE_SIZE,
        n => n.min(HARD_PAGE_CAP),
    }
}

/// Offset paging: a full page implies there may be more; a short page
/// ends the walk (empty token).
fn next_page_token(got: usize, page_size: u32, offset: u32) -> String {
    if got as u32 == page_size {
        (offset + page_size).to_string()
    } else {
        String::new()
    }
}

#[derive(Deserialize, Default)]
struct DataEnvelope<T: Default> {
    #[serde(default)]
    data: T,
}

#[derive(Deserialize, Default)]
struct WireCollection {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
struct WireDocument {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default, rename = "collectionId")]
    collection_id: Option<String>,
    #[serde(default, rename = "updatedAt")]
    updated_at: String,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize, Default)]
struct WireSearchResult {
    #[serde(default)]
    context: String,
    #[serde(default)]
    document: WireDocument,
}

fn write_document(src: &WireDocument, mut dest: outline_v1::document::Builder) {
    dest.set_id(&src.id);
    dest.set_title(&src.title);
    dest.set_collection_id(src.collection_id.as_deref().unwrap_or(""));
    dest.set_text(&src.text);
    dest.set_url(&src.url);
    dest.set_updated_at(parse_rfc3339_millis(&src.updated_at));
}

/// Parse an ISO-8601/RFC-3339 timestamp's date+time to unix millis (sub-second
/// fraction ignored). Returns 0 if too short to parse.
fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
    };
    let year = parse(0, 4).unwrap_or(0);
    let month = parse(5, 7).unwrap_or(0);
    let day = parse(8, 10).unwrap_or(0);
    let hour = parse(11, 13).unwrap_or(0);
    let min = parse(14, 16).unwrap_or(0);
    let sec = parse(17, 19).unwrap_or(0);
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + hour * 3600 + min * 60 + sec) * 1000
}

// --- Outline events.list -> Change feed ---

#[derive(Deserialize, Default)]
struct WireActor {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
struct WireEvent {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "documentId")]
    document_id: Option<String>,
    #[serde(default, rename = "collectionId")]
    collection_id: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at: String,
    #[serde(default)]
    actor: Option<WireActor>,
}

/// A change ready to write into the capnp `Change` struct.
struct ChangeData {
    kind: outline_v1::ChangeKind,
    document_id: String,
    collection_id: String,
    at: i64,
    actor: String,
}

/// Map an Outline event `name` (e.g. "documents.update") to a ChangeKind.
fn classify(name: &str) -> outline_v1::ChangeKind {
    use outline_v1::ChangeKind::*;
    if name.starts_with("documents.create") {
        Created
    } else if name.starts_with("documents.delete") {
        Deleted
    } else if name.starts_with("documents.") {
        // update / publish / move / archive / restore — all "updated" to a watcher.
        Updated
    } else {
        Other
    }
}

/// Pure core of changesSince: filter events newer than `since`, oldest-first,
/// and compute the next cursor (max `at`, or `since` when nothing is newer).
/// Outline returns events newest-first; we keep only `at > since` and reverse.
fn parse_changes(events: Vec<WireEvent>, since: i64) -> (Vec<ChangeData>, i64) {
    let mut kept: Vec<ChangeData> = events
        .into_iter()
        .filter_map(|e| {
            let at = parse_rfc3339_millis(&e.created_at);
            if at <= since {
                return None;
            }
            Some(ChangeData {
                kind: classify(&e.name),
                document_id: e.document_id.unwrap_or_default(),
                collection_id: e.collection_id.unwrap_or_default(),
                at,
                actor: e.actor.map(|a| a.name).unwrap_or_default(),
            })
        })
        .collect();
    kept.sort_by_key(|c| c.at);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// Fetch the changes since `since` for `collection_id` (empty = workspace),
/// as the given principal. The cursor (createdAt millis) makes polling
/// lossless across hibernation gaps.
async fn fetch_changes(
    inner: &Inner,
    principal: &str,
    display: &str,
    token: &Rc<RefCell<String>>,
    collection_id: &str,
    since: i64,
    limit: u32,
) -> Result<(Vec<ChangeData>, i64), capnp::Error> {
    let mut body = serde_json::json!({
        "sort": "createdAt",
        "direction": "DESC",
        "limit": limit,
    });
    if !collection_id.is_empty() {
        body["collectionId"] = collection_id.into();
    }
    let resp: DataEnvelope<Vec<WireEvent>> =
        api_post(inner, principal, display, token, "/api/events.list", body).await?;
    Ok(parse_changes(resp.data, since))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let inner = Rc::new(Inner::new()?);

        // Durable watches: persisted rows reload cap-less (and with an empty
        // Outline-token cell — the first events.list 401s and re-mints); each
        // re-arms via Self.restore at the next handshake. The poller probes
        // events.list per watch and fires on a cursor advance; the platform's
        // wakeup policy — declared by the Sink, applied by the durable
        // wrapper — decides whether/when a fire actually wakes the Sink.
        let watches: Watches =
            WatchSet::load("outline.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let (changes, next) = fetch_changes(
                            &inner,
                            &scope.principal,
                            &scope.display,
                            &scope.outline_token,
                            &scope.collection_id,
                            cursor,
                            CHANGES_LIMIT,
                        )
                        .await
                        .map_err(|e| anyhow!("{e}"))?;
                        Ok((!changes.is_empty() && next > cursor).then(|| {
                            Hit::cursor(next).with_extra("collectionId", &scope.collection_id)
                        }))
                    }
                },
            ));
        }

        let factory: darude_runtime::sessions::SessionFactory = {
            let inner = inner.clone();
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let inner = inner.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    let principal = ctx.principal.username.clone();
                    let display = ctx.principal.display().to_string();
                    let can_write =
                        has_right(&ctx.rights, "write") || has_right(&ctx.rights, "owner");

                    // Re-arm: the platform re-vends a durable Trigger per saved
                    // token (Mechanism 2). Bind each back to its watch so the
                    // poller can fire it (and wake a hibernated Sink).
                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore (the
                    // pushed `restored` re-vend is retired).
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                    }

                    // Mint the session token at handshake so the first call is
                    // already authenticated — for USER sessions only.
                    //
                    // The PLATFORM CHANNEL carries no principal (it is dialed
                    // once per boot with PrincipalInfo::default(); bindings on
                    // it are instance facts, and "background work attributes as
                    // the grain"), so there is nobody to mint for: /auth/proxy
                    // with an empty X-Darude-Username takes the plugin's
                    // missing-identity branch, which 302s to an auth-error
                    // notice WITHOUT a Set-Cookie. Minting there failed the
                    // handshake, and since the platform handshake is what
                    // readiness validates the manifest's `api:` against, the
                    // grain never became ready at all.
                    //
                    // So: export the surface (readiness needs outline.v1 in the
                    // exports) with an empty token cell — the same state a watch
                    // reload leaves behind, which the 401 re-mint path in
                    // api_post already handles. An actual call on the
                    // platform-channel cap is rejected by mint_token's
                    // empty-principal guard rather than looping on 302s.
                    let token = Rc::new(RefCell::new(if ctx.is_platform {
                        String::new()
                    } else {
                        mint_token(&inner, &principal, &display)
                            .await
                            .map_err(|e| anyhow!("mint token for {principal}: {e}"))?
                    }));
                    let bridge = OutlineBridge {
                        inner: inner.clone(),
                        principal,
                        display,
                        can_write,
                        token,
                        watches: watches.clone(),
                    };
                    let cap: outline_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "outline.v1",
                        cap.into_client_hook(),
                        <outline_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        OUTLINE_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tracing::info!("outline-bridge: ready");
        serve_sessions(factory).await.map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use outline_v1_capnp::outline_v1::ChangeKind;

    fn ev(name: &str, doc: &str, at: &str) -> WireEvent {
        WireEvent {
            name: name.into(),
            document_id: Some(doc.into()),
            collection_id: Some("col-1".into()),
            created_at: at.into(),
            actor: Some(WireActor { name: "Alice".into() }),
        }
    }

    #[test]
    fn classify_maps_event_names() {
        assert_eq!(classify("documents.create"), ChangeKind::Created);
        assert_eq!(classify("documents.update"), ChangeKind::Updated);
        assert_eq!(classify("documents.publish"), ChangeKind::Updated);
        assert_eq!(classify("documents.delete"), ChangeKind::Deleted);
        assert_eq!(classify("collections.create"), ChangeKind::Other);
    }

    #[test]
    fn parse_rfc3339_millis_basics() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), 0);
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:01Z"), 1000);
        assert!(parse_rfc3339_millis("bad") == 0);
        assert!(
            parse_rfc3339_millis("2024-06-25T12:00:00Z")
                > parse_rfc3339_millis("2024-06-25T11:59:59Z")
        );
    }

    #[test]
    fn parse_changes_filters_orders_and_cursors() {
        // Outline returns newest-first; we keep at > since, oldest-first.
        let events = vec![
            ev("documents.update", "d3", "2024-01-01T00:00:30Z"),
            ev("documents.create", "d2", "2024-01-01T00:00:20Z"),
            ev("documents.update", "d1", "2024-01-01T00:00:10Z"),
        ];
        let since = parse_rfc3339_millis("2024-01-01T00:00:15Z");
        let (changes, next) = parse_changes(events, since);
        // Only d2 (20s) and d3 (30s) survive; ordered oldest-first.
        let ids: Vec<&str> = changes.iter().map(|c| c.document_id.as_str()).collect();
        assert_eq!(ids, ["d2", "d3"]);
        assert_eq!(changes[0].kind, ChangeKind::Created);
        assert_eq!(changes[0].actor, "Alice");
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:30Z"));
        // Nothing newer than the latest -> cursor unchanged, no changes.
        let (none, n2) = parse_changes(vec![], next);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    #[test]
    fn watch_scope_round_trips_without_the_session_token() {
        // The Outline session token is runtime-only: a persisted scope must
        // come back with an empty cell (first events.list 401s and re-mints).
        let scope = WatchScope {
            collection_id: "col-1".into(),
            principal: "alice".into(),
            display: "Alice".into(),
            outline_token: Rc::new(RefCell::new("secret".into())),
        };
        let json = serde_json::to_string(&scope).unwrap();
        assert!(!json.contains("secret"));
        let back: WatchScope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.collection_id, "col-1");
        assert_eq!(back.principal, "alice");
        assert!(back.outline_token.borrow().is_empty());
    }

    // Watch persistence + the fired {kind, nextCursor, extras} payload are
    // the shared helper's now — covered by darude_runtime::watch's tests.

    #[test]
    fn parse_rfc3339_millis_known_epochs() {
        assert_eq!(parse_rfc3339_millis("2000-03-01T00:00:00Z"), 951_868_800_000);
        // A leap day, mid-day.
        assert_eq!(parse_rfc3339_millis("2024-02-29T12:34:56Z"), 1_709_210_096_000);
        // The sub-second fraction is ignored, not mis-parsed.
        assert_eq!(parse_rfc3339_millis("2024-02-29T12:34:56.789Z"), 1_709_210_096_000);
        assert_eq!(parse_rfc3339_millis(""), 0);
    }

    #[test]
    fn has_right_is_case_insensitive() {
        assert!(has_right(&["Write".into()], "write"));
        assert!(has_right(&["read".into(), "OWNER".into()], "owner"));
        assert!(!has_right(&["read".into()], "write"));
        assert!(!has_right(&[], "read"));
    }

    #[test]
    fn write_gate_refuses_without_the_write_right() {
        assert!(write_gate(true, "createDocument").is_ok());
        let e = write_gate(false, "updateDocument").unwrap_err().to_string();
        assert!(e.contains("updateDocument") && e.contains("read-only"), "{e}");
    }

    #[test]
    fn page_size_defaults_and_clamps() {
        assert_eq!(effective_page_size(0), DEFAULT_PAGE_SIZE);
        assert_eq!(effective_page_size(7), 7);
        assert_eq!(effective_page_size(HARD_PAGE_CAP), HARD_PAGE_CAP);
        assert_eq!(effective_page_size(10_000), HARD_PAGE_CAP);
    }

    #[test]
    fn next_page_token_only_on_a_full_page() {
        assert_eq!(next_page_token(25, 25, 0), "25");
        assert_eq!(next_page_token(25, 25, 50), "75");
        assert_eq!(next_page_token(3, 25, 0), "");
        assert_eq!(next_page_token(0, 25, 75), "");
    }

    #[test]
    fn write_document_defaults_a_missing_collection_and_parses_the_timestamp() {
        let src = WireDocument {
            id: "d1".into(),
            title: "T".into(),
            text: "body".into(),
            collection_id: None,
            updated_at: "2024-02-29T12:34:56.000Z".into(),
            url: "/doc/t-abc".into(),
        };
        let mut msg = capnp::message::Builder::new_default();
        write_document(&src, msg.init_root::<outline_v1::document::Builder>());
        let r = msg.get_root_as_reader::<outline_v1::document::Reader>().unwrap();
        assert_eq!(r.get_id().unwrap().to_str().unwrap(), "d1");
        assert_eq!(r.get_collection_id().unwrap().to_str().unwrap(), "");
        assert_eq!(r.get_url().unwrap().to_str().unwrap(), "/doc/t-abc");
        assert_eq!(r.get_updated_at(), 1_709_210_096_000);
    }

    // --- the auth path, against a scripted loopback Outline ---------

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One scripted HTTP response.
    struct Scripted {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: String,
    }

    fn scripted(status: u16, headers: &[(&'static str, &str)], body: &str) -> Scripted {
        Scripted {
            status,
            headers: headers.iter().map(|(k, v)| (*k, v.to_string())).collect(),
            body: body.to_string(),
        }
    }

    fn head_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
            })
            .unwrap_or(0)
    }

    /// A loopback HTTP/1.1 server that answers each connection with the
    /// next scripted response (closing the connection after it, so every
    /// request is its own accept) and keeps each request it saw, head
    /// and body, in arrival order. Returns an `Inner` pointed at it.
    async fn scripted_outline(script: Vec<Scripted>) -> (Inner, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(script)));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(end) = head_end(&buf) {
                        let want = content_length(&String::from_utf8_lossy(&buf[..end]));
                        if buf.len() >= end + 4 + want {
                            break;
                        }
                    }
                }
                seen2.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                let next = queue.lock().unwrap().pop_front();
                let Some(r) = next else {
                    let _ = sock.shutdown().await;
                    continue;
                };
                let mut out = format!(
                    "HTTP/1.1 {} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n",
                    r.status,
                    r.body.len()
                );
                for (k, v) in &r.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&r.body);
                let _ = sock.write_all(out.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (Inner::with_base(base).unwrap(), seen)
    }

    fn lower(s: &str) -> String {
        s.to_ascii_lowercase()
    }

    /// The error text of a call that must fail (the wire types carry no
    /// Debug, so `unwrap_err` is not available).
    fn err_text<T>(r: Result<T, capnp::Error>) -> String {
        match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => e.to_string(),
        }
    }

    #[tokio::test]
    async fn mint_token_extracts_the_access_token_cookie_and_sends_the_identity() {
        let (inner, seen) = scripted_outline(vec![scripted(
            302,
            &[
                ("Location", "/home"),
                ("Set-Cookie", "other=1; Path=/"),
                ("Set-Cookie", "accessToken=tok-1; Path=/; HttpOnly"),
            ],
            "",
        )])
        .await;
        assert_eq!(mint_token(&inner, "alice", "Alice A").await.unwrap(), "tok-1");
        let head = lower(&seen.lock().unwrap()[0]);
        assert!(head.starts_with("get /auth/proxy "), "{head}");
        assert!(head.contains("x-darude-username: alice"), "{head}");
        assert!(head.contains("x-darude-display-name: alice a"), "{head}");
        assert!(head.contains("x-darude-user-id: alice"), "{head}");
    }

    #[tokio::test]
    async fn mint_token_refuses_an_empty_principal_without_dialing() {
        // The platform channel's cap has no principal; the guard answers
        // with the reason instead of chasing the plugin's notice redirect.
        let (inner, seen) = scripted_outline(vec![]).await;
        let e = mint_token(&inner, "", "").await.unwrap_err().to_string();
        assert!(e.contains("no principal"), "{e}");
        assert!(seen.lock().unwrap().is_empty(), "nothing should have been dialed");
    }

    #[tokio::test]
    async fn mint_token_reports_a_missing_cookie_with_the_status() {
        let (inner, _) =
            scripted_outline(vec![scripted(302, &[("Location", "/?notice=auth-error")], "")]).await;
        let e = mint_token(&inner, "alice", "Alice").await.unwrap_err().to_string();
        assert!(e.contains("no accessToken (status 302"), "{e}");
    }

    #[tokio::test]
    async fn api_post_re_mints_once_on_401_and_retries_with_the_fresh_token() {
        let (inner, seen) = scripted_outline(vec![
            scripted(401, &[], "{}"),
            scripted(302, &[("Set-Cookie", "accessToken=fresh; Path=/")], ""),
            scripted(
                200,
                &[("Content-Type", "application/json")],
                r#"{"data":{"id":"d1","title":"T","collectionId":null}}"#,
            ),
        ])
        .await;
        let token = Rc::new(RefCell::new("stale".to_string()));
        let doc: DataEnvelope<WireDocument> = api_post(
            &inner,
            "alice",
            "Alice",
            &token,
            "/api/documents.info",
            serde_json::json!({ "id": "d1" }),
        )
        .await
        .unwrap();
        assert_eq!(doc.data.id, "d1");
        assert_eq!(doc.data.collection_id, None);
        assert_eq!(*token.borrow(), "fresh", "the fresh token is cached for the next call");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "{seen:?}");
        let first = lower(&seen[0]);
        assert!(first.starts_with("post /api/documents.info "), "{first}");
        assert!(first.contains("authorization: bearer stale"), "{first}");
        assert!(first.ends_with(r#"{"id":"d1"}"#), "{first}");
        assert!(lower(&seen[1]).starts_with("get /auth/proxy "), "{}", seen[1]);
        let third = lower(&seen[2]);
        assert!(third.contains("authorization: bearer fresh"), "{third}");
        assert!(third.ends_with(r#"{"id":"d1"}"#), "the retry carries the same body: {third}");
    }

    #[tokio::test]
    async fn api_post_does_not_re_mint_twice() {
        let (inner, seen) = scripted_outline(vec![
            scripted(401, &[], "{}"),
            scripted(302, &[("Set-Cookie", "accessToken=fresh")], ""),
            scripted(401, &[], "{}"),
        ])
        .await;
        let token = Rc::new(RefCell::new("stale".to_string()));
        let e = err_text(
            api_post::<DataEnvelope<WireDocument>>(
                &inner,
                "alice",
                "Alice",
                &token,
                "/api/documents.info",
                serde_json::json!({}),
            )
            .await,
        );
        assert!(e.contains("401"), "{e}");
        assert_eq!(seen.lock().unwrap().len(), 3, "one re-mint, one retry, then give up");
    }

    #[tokio::test]
    async fn api_post_surfaces_a_server_error_without_re_minting() {
        let (inner, seen) = scripted_outline(vec![scripted(500, &[], "boom")]).await;
        let token = Rc::new(RefCell::new("t".to_string()));
        let e = err_text(
            api_post::<DataEnvelope<WireDocument>>(
                &inner,
                "alice",
                "Alice",
                &token,
                "/api/collections.list",
                serde_json::json!({}),
            )
            .await,
        );
        assert!(e.contains("500"), "{e}");
        assert_eq!(seen.lock().unwrap().len(), 1, "a 500 is not an auth problem");
        assert_eq!(*token.borrow(), "t", "the token is left alone");
    }

    #[tokio::test]
    async fn api_post_rejects_a_non_json_success_body() {
        let (inner, _) = scripted_outline(vec![scripted(200, &[], "<html>login</html>")]).await;
        let token = Rc::new(RefCell::new("t".to_string()));
        let e = err_text(
            api_post::<DataEnvelope<WireDocument>>(
                &inner,
                "alice",
                "Alice",
                &token,
                "/api/collections.list",
                serde_json::json!({}),
            )
            .await,
        );
        assert!(e.contains("parse"), "{e}");
    }
}
