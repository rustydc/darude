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

/// Largest attachment getAttachment hands back (it rides into a model's
/// context as a blob).
const MAX_FETCH_BYTES: usize = 20 * 1024 * 1024;

/// The attachment id in `s`: an id itself, or a document link
/// (`/api/attachments.redirect?id=<id>`, absolute or not).
fn attachment_id(s: &str) -> String {
    let s = s.trim();
    match s.split_once("id=") {
        Some((_, rest)) => rest.split(['&', ')', ' ', '#']).next().unwrap_or("").to_string(),
        None => s.to_string(),
    }
}

/// `loc` (an upload URL or redirect target) pointed at the local Outline:
/// Outline builds absolute links on its public URL, which the bridge's
/// sandbox can't reach, so keep the path and query and ask loopback.
fn local_url(loc: &str) -> String {
    let path = match loc.split_once("://") {
        Some((_, rest)) => rest.find('/').map(|i| &rest[i..]).unwrap_or("/"),
        None => loc,
    };
    format!("{OUTLINE_BASE}{path}")
}

/// The Markdown that embeds an attachment: an image inline, anything
/// else as a link. Brackets in the label would end it early.
fn attachment_markdown(url: &str, name: &str, content_type: &str, caption: &str) -> String {
    let label: String = if caption.trim().is_empty() { name } else { caption }
        .chars()
        .filter(|c| !matches!(c, '[' | ']'))
        .collect();
    if content_type.starts_with("image/") {
        format!("![{label}]({url})")
    } else {
        format!("[{label}]({url})")
    }
}

/// A multipart/form-data body: the text `fields`, then `data` as the
/// `file` part. Returns (Content-Type header, body).
fn multipart_body(
    fields: &serde_json::Map<String, serde_json::Value>,
    file_name: &str,
    content_type: &str,
    data: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("darude-{:016x}{:08x}", now_millis(), data.len());
    let quoted = |v: &str| v.replace(['"', '\r', '\n'], "_");
    let mut body = Vec::with_capacity(data.len() + 1024);
    for (k, v) in fields {
        let v = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{v}\r\n",
                quoted(k)
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\n\
             Content-Type: {content_type}\r\n\r\n",
            quoted(file_name)
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// Send `make()`'s request with the principal's token, re-minting it once
/// on a 401 (the api_post contract, for requests that aren't JSON posts).
async fn send_authed(
    inner: &Inner,
    principal: &str,
    display: &str,
    token: &Rc<RefCell<String>>,
    what: &str,
    make: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, capnp::Error> {
    for attempt in 0..2 {
        let tok = token.borrow().clone();
        let resp = make(&inner.http)
            .header("Authorization", format!("Bearer {tok}"))
            .send()
            .await
            .map_err(|e| capnp::Error::failed(format!("outline {what}: {e}")))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
            *token.borrow_mut() = mint_token(inner, principal, display).await?;
            continue;
        }
        return Ok(resp);
    }
    Err(capnp::Error::failed(format!("outline {what}: unauthorized after token refresh")))
}

#[derive(Deserialize, Default)]
struct WireUpload {
    #[serde(default, rename = "uploadUrl")]
    upload_url: String,
    #[serde(default)]
    form: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    attachment: WireAttachment,
}

#[derive(Deserialize, Default)]
struct WireAttachment {
    #[serde(default)]
    id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "contentType")]
    content_type: String,
    // A Postgres BIGINT: the driver hands it back as a string.
    #[serde(default, deserialize_with = "u64_or_string")]
    size: u64,
}

/// A count that may arrive as a JSON number or as a numeric string.
fn u64_or_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => Ok(n.as_u64().unwrap_or(0)),
        serde_json::Value::String(s) => Ok(s.trim().parse().unwrap_or(0)),
        _ => Ok(0),
    }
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
                write_collection(c, out.reborrow().get(i as u32));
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
            let resp: DataEnvelope<Vec<WireDocument>> =
                api_post(&inner, &principal, &display, &token, "/api/documents.list", body).await?;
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
        let parent = pry!(pry!(req.get_parent_document_id()).to_str()).to_string();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::json!({
                "collectionId": collection_id,
                "title": title,
                "text": text,
                "publish": publish,
            });
            if !parent.is_empty() {
                body["parentDocumentId"] = parent.into();
            }
            let resp: DataEnvelope<WireDocument> =
                api_post(&inner, &principal, &display, &token, "/api/documents.create", body)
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

    fn delete_document(
        &mut self,
        params: outline_v1::DeleteDocumentParams,
        _results: outline_v1::DeleteDocumentResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("deleteDocument"));
        }
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_id()).to_str()).to_string();
        let permanent = p.get_permanent();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let _: serde_json::Value = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/documents.delete",
                serde_json::json!({ "id": id, "permanent": permanent }),
            )
            .await?;
            Ok(())
        })
    }

    fn move_document(
        &mut self,
        params: outline_v1::MoveDocumentParams,
        mut results: outline_v1::MoveDocumentResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("moveDocument"));
        }
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_id()).to_str()).to_string();
        let collection_id = pry!(pry!(p.get_collection_id()).to_str()).to_string();
        let parent = pry!(pry!(p.get_parent_document_id()).to_str()).to_string();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            // An empty parent means the collection's top level (null),
            // not "leave the parent alone": that's what a move is for.
            let mut body = serde_json::json!({
                "id": id,
                "parentDocumentId": if parent.is_empty() { serde_json::Value::Null } else { parent.into() },
            });
            if !collection_id.is_empty() {
                body["collectionId"] = collection_id.into();
            }
            let _: serde_json::Value =
                api_post(&inner, &principal, &display, &token, "/api/documents.move", body).await?;
            // documents.move answers with the whole moved subtree; the
            // caller wants the document itself, as it now stands.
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

    fn create_collection(
        &mut self,
        params: outline_v1::CreateCollectionParams,
        mut results: outline_v1::CreateCollectionResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("createCollection"));
        }
        let p = pry!(params.get());
        let name = pry!(pry!(p.get_name()).to_str()).trim().to_string();
        let description = pry!(pry!(p.get_description()).to_str()).to_string();
        if name.is_empty() {
            return Promise::err(capnp::Error::failed(
                "outline.v1 createCollection: a collection needs a name".into(),
            ));
        }
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::json!({ "name": name });
            if !description.is_empty() {
                body["description"] = description.into();
            }
            let resp: DataEnvelope<WireCollection> =
                api_post(&inner, &principal, &display, &token, "/api/collections.create", body)
                    .await?;
            write_collection(&resp.data, results.get().init_collection());
            Ok(())
        })
    }

    fn update_collection(
        &mut self,
        params: outline_v1::UpdateCollectionParams,
        mut results: outline_v1::UpdateCollectionResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("updateCollection"));
        }
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_id()).to_str()).to_string();
        let name = pry!(pry!(p.get_name()).to_str()).trim().to_string();
        let description = pry!(pry!(p.get_description()).to_str()).to_string();
        if name.is_empty() && description.is_empty() {
            return Promise::err(capnp::Error::failed(
                "outline.v1 updateCollection: nothing to change (name and description empty)"
                    .into(),
            ));
        }
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let mut body = serde_json::json!({ "id": id });
            if !name.is_empty() {
                body["name"] = name.into();
            }
            if !description.is_empty() {
                body["description"] = description.into();
            }
            let resp: DataEnvelope<WireCollection> =
                api_post(&inner, &principal, &display, &token, "/api/collections.update", body)
                    .await?;
            write_collection(&resp.data, results.get().init_collection());
            Ok(())
        })
    }

    fn delete_collection(
        &mut self,
        params: outline_v1::DeleteCollectionParams,
        _results: outline_v1::DeleteCollectionResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("deleteCollection"));
        }
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            let _: serde_json::Value = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/collections.delete",
                serde_json::json!({ "id": id }),
            )
            .await?;
            Ok(())
        })
    }

    fn upload_attachment(
        &mut self,
        params: outline_v1::UploadAttachmentParams,
        mut results: outline_v1::UploadAttachmentResults,
    ) -> Promise<(), capnp::Error> {
        if !self.can_write {
            return Promise::err(read_only_err("uploadAttachment"));
        }
        let p = pry!(params.get());
        let document_id = pry!(pry!(p.get_document_id()).to_str()).to_string();
        let embed = p.get_embed();
        let caption = pry!(pry!(p.get_caption()).to_str()).to_string();
        let file = pry!(p.get_file());
        let data = pry!(file.get_data()).to_vec();
        let mut content_type = pry!(pry!(file.get_mime_type()).to_str()).trim().to_string();
        if content_type.is_empty() {
            content_type = "application/octet-stream".into();
        }
        let mut name = pry!(pry!(file.get_file_name()).to_str()).trim().to_string();
        if name.is_empty() {
            let ext = content_type.split(['/', ';']).nth(1).unwrap_or("bin");
            name = format!("attachment.{ext}");
        }
        if data.is_empty() {
            return Promise::err(capnp::Error::failed(
                "outline.v1 uploadAttachment: the file is empty".into(),
            ));
        }
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            // 1. Register it: Outline answers with where to send the bytes
            //    and the form fields that authorize that upload.
            let created: DataEnvelope<WireUpload> = api_post(
                &inner,
                &principal,
                &display,
                &token,
                "/api/attachments.create",
                serde_json::json!({
                    "name": name,
                    "documentId": document_id,
                    "contentType": content_type,
                    "size": data.len(),
                    "preset": "documentAttachment",
                }),
            )
            .await?;
            let up = created.data;
            // 2. Send the bytes (local storage: POST /api/files.create).
            let (ctype, body) = multipart_body(&up.form, &name, &content_type, &data);
            let url = local_url(&up.upload_url);
            let resp = send_authed(&inner, &principal, &display, &token, "upload", |http| {
                http.post(&url).header("Content-Type", ctype.clone()).body(body.clone())
            })
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(capnp::Error::failed(format!(
                    "outline upload: {status}: {}",
                    text.chars().take(300).collect::<String>()
                )));
            }
            let a = up.attachment;
            let content_type =
                if a.content_type.is_empty() { content_type } else { a.content_type.clone() };
            let markdown = attachment_markdown(&a.url, &a.name, &content_type, &caption);
            // 3. Optionally place it at the end of the document.
            if embed {
                let _: DataEnvelope<WireDocument> = api_post(
                    &inner,
                    &principal,
                    &display,
                    &token,
                    "/api/documents.update",
                    serde_json::json!({
                        "id": document_id,
                        "text": format!("\n\n{markdown}\n"),
                        "append": true,
                    }),
                )
                .await?;
            }
            let mut out = results.get().init_attachment();
            out.set_id(&a.id);
            out.set_url(&a.url);
            out.set_name(&a.name);
            out.set_content_type(&content_type);
            out.set_size(if a.size > 0 { a.size } else { data.len() as u64 });
            out.set_markdown(&markdown);
            Ok(())
        })
    }

    fn get_attachment(
        &mut self,
        params: outline_v1::GetAttachmentParams,
        mut results: outline_v1::GetAttachmentResults,
    ) -> Promise<(), capnp::Error> {
        let id = attachment_id(pry!(pry!(pry!(params.get()).get_id()).to_str()));
        if id.is_empty() {
            return Promise::err(capnp::Error::failed(
                "outline.v1 getAttachment: no attachment id".into(),
            ));
        }
        let (inner, principal, display, token) = self.read_ctx();
        Promise::from_future(async move {
            // The redirect route answers 302 to the stored file (the client
            // follows no redirects, so take the hop by hand, same origin).
            let first = format!("{OUTLINE_BASE}/api/attachments.redirect?id={id}");
            let mut resp =
                send_authed(&inner, &principal, &display, &token, "attachment", |http| {
                    http.get(&first)
                })
                .await?;
            if resp.status().is_redirection() {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let next = local_url(&loc);
                resp = send_authed(&inner, &principal, &display, &token, "attachment", |http| {
                    http.get(&next)
                })
                .await?;
            }
            if !resp.status().is_success() {
                return Err(capnp::Error::failed(format!(
                    "outline attachment {id}: {}",
                    resp.status()
                )));
            }
            let mime = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let file_name = resp
                .headers()
                .get("content-disposition")
                .and_then(|v| v.to_str().ok())
                .and_then(|d| d.split("filename=").nth(1))
                .map(|f| f.trim_matches(['"', ';', ' ']).to_string())
                .unwrap_or_default();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| capnp::Error::failed(format!("outline attachment {id}: {e}")))?;
            if bytes.len() > MAX_FETCH_BYTES {
                return Err(capnp::Error::failed(format!(
                    "outline attachment {id}: {} bytes is over the {MAX_FETCH_BYTES}-byte limit",
                    bytes.len()
                )));
            }
            let mut b = results.get().init_file();
            b.set_mime_type(&mime);
            b.set_file_name(&file_name);
            b.set_data(&bytes);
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
    #[serde(default)]
    description: Option<String>,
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
    #[serde(default, rename = "parentDocumentId")]
    parent_document_id: Option<String>,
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
    // An absolute link: a bare /doc/… path in an agent's chat reply would
    // resolve against the chat's host.
    dest.set_url(darude_runtime::links::grain_url(&src.url));
    dest.set_updated_at(parse_rfc3339_millis(&src.updated_at));
    dest.set_parent_document_id(src.parent_document_id.as_deref().unwrap_or(""));
}

fn write_collection(src: &WireCollection, mut dest: outline_v1::collection::Builder) {
    dest.set_id(&src.id);
    dest.set_name(&src.name);
    dest.set_description(src.description.as_deref().unwrap_or(""));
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

    #[test]
    fn attachments_create_reply_parses_with_a_string_size() {
        // Shaped like Outline 1.8.1's answer: size is a BIGINT string.
        let reply = r#"{"data":{"uploadUrl":"/api/files.create",
            "form":{"Cache-Control":"max-age=31557600","Content-Type":"image/png",
                    "key":"uploads/u/a/red.png","acl":"private","maxUploadSize":"262144000"},
            "attachment":{"id":"a1","name":"red.png","contentType":"image/png",
                          "size":"70","url":"/api/attachments.redirect?id=a1"}}}"#;
        let up: DataEnvelope<WireUpload> = serde_json::from_str(reply).unwrap();
        assert_eq!(up.data.upload_url, "/api/files.create");
        assert_eq!(up.data.attachment.size, 70);
        assert_eq!(up.data.form["key"], "uploads/u/a/red.png");
    }

    #[test]
    fn redirects_stay_on_the_local_outline() {
        assert_eq!(
            local_url("https://outline-b8e25701.darude.rmel.io/api/files.get?sig=x.y.z"),
            format!("{OUTLINE_BASE}/api/files.get?sig=x.y.z")
        );
        assert_eq!(local_url("/api/files.create"), format!("{OUTLINE_BASE}/api/files.create"));
    }

    #[test]
    fn attachment_ids_come_from_ids_or_document_links() {
        let id = "8f0a9d1e-3b2c-4c5d-9e6f-7a8b9c0d1e2f";
        assert_eq!(attachment_id(id), id);
        assert_eq!(attachment_id(&format!("/api/attachments.redirect?id={id}")), id);
        assert_eq!(
            attachment_id(&format!("https://outline.example/api/attachments.redirect?id={id}&x=1")),
            id
        );
    }

    #[test]
    fn images_embed_inline_and_other_files_link() {
        let u = "/api/attachments.redirect?id=a";
        assert_eq!(
            attachment_markdown(u, "p.jpg", "image/jpeg", "Panel [left]"),
            format!("![Panel left]({u})")
        );
        assert_eq!(
            attachment_markdown(u, "manual.pdf", "application/pdf", ""),
            format!("[manual.pdf]({u})")
        );
    }

    #[test]
    fn multipart_carries_the_fields_then_the_file() {
        let mut f = serde_json::Map::new();
        f.insert("key".into(), "uploads/u/a/p.jpg".into());
        f.insert("maxUploadSize".into(), "100".into());
        let (ct, body) = multipart_body(&f, "p.jpg", "image/jpeg", b"\xff\xd8bytes");
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"key\"\r\n\r\nuploads/u/a/p.jpg\r\n"), "{text}");
        assert!(
            text.contains("name=\"file\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n")
        );
        assert!(body.windows(7).any(|w| w == b"\xff\xd8bytes"));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
    }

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
}
