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
pub mod outline_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/outline_v1_capnp.rs"));
}
use outline_v1_capnp::outline_v1;
const OUTLINE_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/outline-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::cell::RefCell;
use std::rc::Rc;

const OUTLINE_BASE: &str = "http://127.0.0.1:3000";
const DEFAULT_PAGE_SIZE: u32 = 25;
const HARD_PAGE_CAP: u32 = 100;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        // No redirect-following: signIn returns a 302 whose Set-Cookie carries
        // the accessToken; following it would drop the cookie. /api calls don't
        // redirect, so this is safe for them too.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { http })
    }
}

/// One outline.v1 capability, principal-bound at handshake.
struct OutlineBridge {
    inner: Rc<Inner>,
    principal: String,
    display: String,
    can_write: bool,
    token: Rc<RefCell<String>>,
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
    let resp = inner
        .http
        .get(format!("{OUTLINE_BASE}/auth/proxy"))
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
            .post(format!("{OUTLINE_BASE}{path}"))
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
        let page_size = match req.get_page_size() {
            0 => DEFAULT_PAGE_SIZE,
            n => n.min(HARD_PAGE_CAP),
        };
        let page_token = pry!(pry!(req.get_page_token()).to_str()).to_string();
        let offset: u32 = page_token.parse().unwrap_or(0);
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::json!({ "limit": page_size, "offset": offset });
            if !collection_id.is_empty() {
                body["collectionId"] = collection_id.into();
            }
            let resp: DataEnvelope<Vec<WireDocument>> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.list",
                body,
            )
            .await?;
            let mut out = results.get().init_resp();
            {
                let mut docs = out.reborrow().init_documents(resp.data.len() as u32);
                for (i, d) in resp.data.iter().enumerate() {
                    write_document(d, docs.reborrow().get(i as u32));
                }
            }
            // Offset paging: a full page implies there may be more.
            let next = if resp.data.len() as u32 == page_size {
                (offset + page_size).to_string()
            } else {
                String::new()
            };
            out.set_next_page_token(&next);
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
        let page_size = match req.get_page_size() {
            0 => DEFAULT_PAGE_SIZE,
            n => n.min(HARD_PAGE_CAP),
        };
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
        if !self.can_write {
            return Promise::err(read_only_err("createDocument"));
        }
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
        if !self.can_write {
            return Promise::err(read_only_err("updateDocument"));
        }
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
}

impl OutlineBridge {
    fn read_ctx(&self) -> (Rc<Inner>, String, String, Rc<RefCell<String>>) {
        (
            self.inner.clone(),
            self.principal.clone(),
            self.display.clone(),
            self.token.clone(),
        )
    }
}

fn read_only_err(method: &str) -> capnp::Error {
    capnp::Error::failed(format!(
        "outline.v1 {method}: this capability is read-only (no `write` right)"
    ))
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

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let inner = Rc::new(Inner::new()?);
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    let principal = ctx.principal.username.clone();
                    let display = ctx.principal.display().to_string();
                    let can_write =
                        has_right(&ctx.rights, "write") || has_right(&ctx.rights, "owner");
                    // Mint the session token at handshake so the first call is
                    // already authenticated.
                    let token = mint_token(&inner, &principal, &display)
                        .await
                        .map_err(|e| anyhow!("mint token for {principal}: {e}"))?;
                    let bridge = OutlineBridge {
                        inner: inner.clone(),
                        principal,
                        display,
                        can_write,
                        token: Rc::new(RefCell::new(token)),
                    };
                    let cap: outline_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "outline.v1",
                        cap.into_client_hook(),
                        <outline_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        OUTLINE_V1_SCHEMA.to_vec(),
                    ))
                })
            });
        tracing::info!("outline-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
