// Memos bridge — capnp-rpc <-> Memos REST.
//
// Trust posture (multi-user-per-grain via darude-trust patch):
// our patched memos binary trusts the X-Darude-Username header
// the supervisor sets and auto-provisions matching users on
// first sight. So this bridge has exactly one job:
//
//   serve capnp memos.v1 grain sessions, and stamp
//   `X-Darude-Username: <session principal>` on every outbound
//   REST call. memos handles auth, user creation, attribution.
//
// HTTP UI traffic doesn't pass through here at all — start.sh
// uses socat to bridge http.sock <-> memos:5230 directly, and
// platformd's reverse proxy already injects X-Darude-Username
// on UI requests.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod memos_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/memos_v1_capnp.rs"));
}
use memos_v1_capnp::memos_v1;
const MEMOS_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memos-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Duration;

const MEMOS_BASE: &str = "http://127.0.0.1:5230";
const AUTH_HEADER: &str = "X-Darude-Username";
const PERMS_HEADER: &str = "X-Darude-Permissions";
const ANON_USER: &str = "anonymous";
const DEFAULT_PAGE_SIZE: u32 = 20;
const HARD_PAGE_CAP: u32 = 100;
/// How often the durable-watch poller checks memos while the grain is awake.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Max memos fetched per watch per poll.
const CHANGES_LIMIT: u32 = 100;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }
}

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop; this scope is the app-specific probe context per watch.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone)]
struct WatchScope {
    #[serde(default)]
    include_others: bool,
    #[serde(default)]
    principal: String,
    #[serde(default)]
    permissions: String,
}

/// One memos.v1 capability. `principal` is the value we set on
/// the X-Darude-Username header for every call this cap makes;
/// `permissions` is the comma-joined X-Darude-Permissions value
/// (the session's rights — "owner", "admin", "read,write", etc).
/// Both are frozen at session-handshake time.
struct MemosBridge {
    inner: Rc<Inner>,
    principal: String,
    permissions: String,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl memos_v1::Server for MemosBridge {
    fn list(
        &mut self,
        params: memos_v1::ListParams,
        mut results: memos_v1::ListResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let page_size = match req.get_page_size() {
            0 => DEFAULT_PAGE_SIZE,
            n => n.min(HARD_PAGE_CAP),
        };
        let page_token = pry!(pry!(req.get_page_token()).to_str()).to_string();
        let filter = pry!(pry!(req.get_filter()).to_str()).to_string();
        let _include_others = req.get_include_others();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let mut url = format!("{MEMOS_BASE}/api/v1/memos?pageSize={page_size}");
            if !page_token.is_empty() {
                url.push_str(&format!("&pageToken={}", urlencode(&page_token)));
            }
            if !filter.is_empty() {
                url.push_str(&format!("&filter={}", urlencode(&filter)));
            }
            let resp: WireListResponse = inner
                .http
                .get(&url)
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos list: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos list parse: {e}")))?;
            let mut out = results.get().init_resp();
            let mut memos_out = out.reborrow().init_memos(resp.memos.len() as u32);
            for (i, m) in resp.memos.iter().enumerate() {
                write_memo(m, memos_out.reborrow().get(i as u32));
            }
            out.set_next_page_token(&resp.next_page_token);
            Ok(())
        })
    }

    fn get(
        &mut self,
        params: memos_v1::GetParams,
        mut results: memos_v1::GetResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let memo: WireMemo = inner
                .http
                .get(format!("{MEMOS_BASE}/api/v1/memos/{id}"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos get: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos get parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn tag_list(
        &mut self,
        _params: memos_v1::TagListParams,
        mut results: memos_v1::TagListResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            // No dedicated tag-list endpoint; sweep a first page.
            let resp: WireListResponse = inner
                .http
                .get(format!("{MEMOS_BASE}/api/v1/memos?pageSize=100"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos tagList: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos tagList parse: {e}")))?;
            let mut seen = std::collections::BTreeSet::new();
            for m in &resp.memos {
                for t in &m.tags {
                    seen.insert(t.clone());
                }
            }
            let mut out = results.get().init_tags(seen.len() as u32);
            for (i, t) in seen.iter().enumerate() {
                out.set(i as u32, t.as_str());
            }
            Ok(())
        })
    }

    fn create(
        &mut self,
        params: memos_v1::CreateParams,
        mut results: memos_v1::CreateResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let content = pry!(pry!(req.get_content()).to_str()).to_string();
        let visibility = visibility_to_wire(pry!(req.get_visibility()));
        let pinned = req.get_pinned();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let body = serde_json::json!({
                "content": content,
                "visibility": visibility,
                "pinned": pinned,
            });
            let memo: WireMemo = inner
                .http
                .post(format!("{MEMOS_BASE}/api/v1/memos"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos create: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos create parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn update(
        &mut self,
        params: memos_v1::UpdateParams,
        mut results: memos_v1::UpdateResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let id = pry!(pry!(req.get_id()).to_str()).to_string();
        let content = pry!(pry!(req.get_content()).to_str()).to_string();
        let visibility = visibility_to_wire(pry!(req.get_visibility()));
        let pinned = req.get_pinned();
        let mask_reader = pry!(req.get_update_mask());
        let mut mask = Vec::with_capacity(mask_reader.len() as usize);
        for i in 0..mask_reader.len() {
            mask.push(pry!(pry!(mask_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let mut m = serde_json::Map::new();
            if mask.iter().any(|s| s == "content") {
                m.insert("content".into(), content.into());
            }
            if mask.iter().any(|s| s == "visibility") {
                m.insert("visibility".into(), visibility.into());
            }
            if mask.iter().any(|s| s == "pinned") {
                m.insert("pinned".into(), pinned.into());
            }
            let body = serde_json::Value::Object(m);
            let mut url = format!("{MEMOS_BASE}/api/v1/memos/{id}");
            if !mask.is_empty() {
                url.push_str(&format!("?updateMask={}", mask.join(",")));
            }
            let memo: WireMemo = inner
                .http
                .patch(&url)
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos update: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos update parse: {e}")))?;
            write_memo(&memo, results.get().init_memo());
            Ok(())
        })
    }

    fn delete(
        &mut self,
        params: memos_v1::DeleteParams,
        _results: memos_v1::DeleteResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(format!("{MEMOS_BASE}/api/v1/memos/{id}"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos delete: {e}")))?;
            Ok(())
        })
    }

    fn attach(
        &mut self,
        params: memos_v1::AttachParams,
        mut results: memos_v1::AttachResults,
    ) -> Promise<(), capnp::Error> {
        use base64::Engine;
        let p = pry!(params.get());
        let memo_id = pry!(pry!(p.get_memo_id()).to_str()).trim().to_string();
        let file = pry!(p.get_file());
        let data = pry!(file.get_data()).to_vec();
        let mut mime = pry!(pry!(file.get_mime_type()).to_str()).trim().to_string();
        if mime.is_empty() {
            mime = "application/octet-stream".into();
        }
        let mut filename = pry!(pry!(file.get_file_name()).to_str()).trim().to_string();
        if filename.is_empty() {
            let ext = mime.split(['/', ';']).nth(1).unwrap_or("bin");
            filename = format!("attachment.{ext}");
        }
        if memo_id.is_empty() || data.is_empty() {
            return Promise::err(capnp::Error::failed(
                "memos attach: needs a memo id and a non-empty file".into(),
            ));
        }
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let memo = memo_id.strip_prefix("memos/").unwrap_or(&memo_id).to_string();
            let body = serde_json::json!({
                "filename": filename,
                "content": base64::engine::general_purpose::STANDARD.encode(&data),
                "type": mime,
                "memo": format!("memos/{memo}"),
            });
            let a: WireAttachment = inner
                .http
                .post(format!("{MEMOS_BASE}/api/v1/attachments"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos attach: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("memos attach parse: {e}")))?;
            write_attachment(&a, results.get().init_attachment());
            Ok(())
        })
    }

    fn get_attachment(
        &mut self,
        params: memos_v1::GetAttachmentParams,
        mut results: memos_v1::GetAttachmentResults,
    ) -> Promise<(), capnp::Error> {
        let id = bare_attachment_id(pry!(pry!(pry!(params.get()).get_id()).to_str())).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let fail = |what: &str, e: String| {
                capnp::Error::failed(format!("memos getAttachment {id} ({what}): {e}"))
            };
            let a: WireAttachment = inner
                .http
                .get(format!("{MEMOS_BASE}/api/v1/attachments/{id}"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| fail("info", e.to_string()))?
                .json()
                .await
                .map_err(|e| fail("info", e.to_string()))?;
            // The file route checks a bearer token, not the trust header;
            // the patched RefreshToken mints one for the header's user.
            let tok: serde_json::Value = inner
                .http
                .post(format!("{MEMOS_BASE}/api/v1/auth/refresh"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .json(&serde_json::json!({}))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| fail("token", e.to_string()))?
                .json()
                .await
                .map_err(|e| fail("token", e.to_string()))?;
            let token = tok["accessToken"].as_str().unwrap_or("").to_string();
            if token.is_empty() {
                return Err(fail("token", "no accessToken in the refresh reply".into()));
            }
            let bytes = inner
                .http
                .get(format!("{MEMOS_BASE}/file/attachments/{id}/{}", urlencode(&a.filename)))
                .bearer_auth(&token)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| fail("download", e.to_string()))?
                .bytes()
                .await
                .map_err(|e| fail("download", e.to_string()))?;
            let mut file = results.get().init_file();
            file.set_mime_type(if a.mime.is_empty() {
                "application/octet-stream"
            } else {
                &a.mime
            });
            file.set_file_name(&a.filename);
            file.set_data(&bytes);
            Ok(())
        })
    }

    fn delete_attachment(
        &mut self,
        params: memos_v1::DeleteAttachmentParams,
        _results: memos_v1::DeleteAttachmentResults,
    ) -> Promise<(), capnp::Error> {
        let id = bare_attachment_id(pry!(pry!(pry!(params.get()).get_id()).to_str())).to_string();
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(format!("{MEMOS_BASE}/api/v1/attachments/{id}"))
                .header(AUTH_HEADER, &principal)
                .header(PERMS_HEADER, &permissions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("memos deleteAttachment: {e}")))?;
            Ok(())
        })
    }

    fn subscribe(
        &mut self,
        _params: memos_v1::SubscribeParams,
        _results: memos_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::unimplemented(
            "memos.v1 subscribe: live tier not implemented; use watch (durable)".into(),
        ))
    }

    fn changes_since(
        &mut self,
        params: memos_v1::ChangesSinceParams,
        mut results: memos_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let include_others = req.get_include_others();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let inner = self.inner.clone();
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        Promise::from_future(async move {
            let (changes, next) =
                fetch_changes(&inner, &principal, &permissions, since, include_others, limit)
                    .await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut b = list.reborrow().get(i as u32);
                    b.set_id(&c.id);
                    b.set_kind(c.kind);
                    write_memo(&c.memo, b.init_memo());
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: memos_v1::WatchParams,
        mut results: memos_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, include_others, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let since = req.get_since_millis();
            let include_others = req.get_include_others();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, include_others, hook))
        })());
        let scope = WatchScope {
            include_others,
            principal: self.principal.clone(),
            permissions: self.permissions.clone(),
        };
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, scope, cursor).await?;
            let watch_cap: memos_v1::watch::Client =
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

impl memos_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: memos_v1::watch::StopParams,
        _results: memos_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

#[derive(Deserialize, Default)]
struct WireListResponse {
    #[serde(default)]
    memos: Vec<WireMemo>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: String,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireMemo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    creator: String,
    #[serde(default, rename = "createTime")]
    create_time: String,
    #[serde(default, rename = "updateTime")]
    update_time: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    visibility: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    attachments: Vec<WireAttachment>,
}

#[derive(Deserialize, Default)]
struct WireAttachment {
    #[serde(default)]
    name: String,
    #[serde(default)]
    filename: String,
    #[serde(default, rename = "type")]
    mime: String,
    // An int64: protojson writes it as a string.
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

fn write_attachment(src: &WireAttachment, mut dest: memos_v1::attachment::Builder) {
    dest.set_id(bare_attachment_id(&src.name));
    dest.set_filename(&src.filename);
    dest.set_content_type(&src.mime);
    dest.set_size(src.size);
}

/// An attachment id without its "attachments/" resource prefix.
fn bare_attachment_id(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix("attachments/").unwrap_or(s)
}

fn write_memo(src: &WireMemo, mut dest: memos_v1::memo::Builder) {
    let id = src.name.strip_prefix("memos/").unwrap_or(&src.name);
    let creator = src.creator.strip_prefix("users/").unwrap_or(&src.creator);
    dest.set_id(id);
    dest.set_creator(creator);
    dest.set_created_at(parse_rfc3339_millis(&src.create_time));
    dest.set_updated_at(parse_rfc3339_millis(&src.update_time));
    dest.set_content(&src.content);
    dest.set_visibility(visibility_from_wire(&src.visibility));
    dest.set_pinned(src.pinned);
    dest.set_snippet(&src.snippet);
    let mut tags = dest.reborrow().init_tags(src.tags.len() as u32);
    for (i, t) in src.tags.iter().enumerate() {
        tags.set(i as u32, t.as_str());
    }
    let mut atts = dest.init_attachments(src.attachments.len() as u32);
    for (i, a) in src.attachments.iter().enumerate() {
        write_attachment(a, atts.reborrow().get(i as u32));
    }
}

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

fn visibility_from_wire(s: &str) -> memos_v1::Visibility {
    match s {
        "PRIVATE" => memos_v1::Visibility::Private,
        "PROTECTED" => memos_v1::Visibility::Protected,
        "PUBLIC" => memos_v1::Visibility::Public,
        _ => memos_v1::Visibility::Unset,
    }
}

fn visibility_to_wire(v: memos_v1::Visibility) -> &'static str {
    match v {
        memos_v1::Visibility::Private => "PRIVATE",
        memos_v1::Visibility::Protected => "PROTECTED",
        memos_v1::Visibility::Public => "PUBLIC",
        memos_v1::Visibility::Unset => "PRIVATE",
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// --- memos list -> Change feed ---

/// A change ready to write into the capnp `ChangeEvent` struct.
struct ChangeData {
    id: String,
    kind: memos_v1::EventKind,
    at: i64,
    memo: WireMemo,
}

/// Pure core of changesSince: keep memos changed after `since`, oldest-first,
/// and compute the next cursor (max time, or `since` when nothing is newer).
/// A memo whose update_time > create_time is Modified, else Added. (Deletes
/// can't be seen by polling a list — the row just vanishes; the live
/// `subscribe` tier would be needed for those.)
fn parse_changes(memos: Vec<WireMemo>, since: i64) -> (Vec<ChangeData>, i64) {
    let mut kept: Vec<ChangeData> = memos
        .into_iter()
        .filter_map(|m| {
            let create = parse_rfc3339_millis(&m.create_time);
            let update = parse_rfc3339_millis(&m.update_time);
            let at = create.max(update);
            if at <= since {
                return None;
            }
            let kind = if update > create {
                memos_v1::EventKind::Modified
            } else {
                memos_v1::EventKind::Added
            };
            let id = m.name.strip_prefix("memos/").unwrap_or(&m.name).to_string();
            Some(ChangeData { id, kind, at, memo: m })
        })
        .collect();
    kept.sort_by_key(|c| c.at);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// Fetch the memo changes since `since` as `principal`. The cursor (create/
/// update millis) makes polling lossless across hibernation gaps.
async fn fetch_changes(
    inner: &Inner,
    principal: &str,
    permissions: &str,
    since: i64,
    _include_others: bool,
    limit: u32,
) -> Result<(Vec<ChangeData>, i64), capnp::Error> {
    let url = format!("{MEMOS_BASE}/api/v1/memos?pageSize={limit}");
    let resp: WireListResponse = inner
        .http
        .get(&url)
        .header(AUTH_HEADER, principal)
        .header(PERMS_HEADER, permissions)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("memos changesSince: {e}")))?
        .json()
        .await
        .map_err(|e| capnp::Error::failed(format!("memos changesSince parse: {e}")))?;
    Ok(parse_changes(resp.memos, since))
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

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // via Self.restore at the next handshake. The poller probes memos
        // per watch and fires on a cursor advance.
        let watches: Watches =
            WatchSet::load("memos.changed", darude_runtime::watch::default_run_dir());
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
                            &scope.permissions,
                            cursor,
                            scope.include_others,
                            CHANGES_LIMIT,
                        )
                        .await
                        .map_err(|e| anyhow!("{e}"))?;
                        Ok((!changes.is_empty() && next > cursor).then(|| Hit::cursor(next)))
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
                    let principal = if !ctx.principal.username.is_empty() {
                        ctx.principal.username.clone()
                    } else {
                        ANON_USER.to_string()
                    };
                    // The session's rights become the
                    // X-Darude-Permissions header value the
                    // patched memos reads to decide ADMIN vs
                    // USER. An owner session carries the grain's
                    // owner vocabulary (declared rights + the
                    // `owner` marker — grain_owner_roles); powerbox
                    // grants pass through whatever the broker
                    // recorded.
                    let permissions = ctx.rights.join(",");

                    // Re-arm: the platform re-vends a durable Trigger per saved
                    // token (Mechanism 2). Bind each back to its watch.
                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore (the
                    // pushed `restored` re-vend is retired).
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                    }

                    let bridge = MemosBridge {
                        inner: inner.clone(),
                        principal,
                        permissions,
                        watches: watches.clone(),
                    };
                    let cap: memos_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "memos.v1",
                        cap.into_client_hook(),
                        <memos_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        MEMOS_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tracing::info!("memos-bridge: ready");
        serve_sessions(factory).await.map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn memos_attachments_parse_with_a_string_size() {
        let m: WireMemo = serde_json::from_str(
            r#"{"name":"memos/m1","content":"x","attachments":[
                {"name":"attachments/a1","filename":"p.jpg","type":"image/jpeg","size":"2048"}]}"#,
        )
        .unwrap();
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].size, 2048);
        assert_eq!(bare_attachment_id(&m.attachments[0].name), "a1");
        assert_eq!(bare_attachment_id("a1"), "a1");
    }

    use super::*;

    fn wm(name: &str, create: &str, update: &str) -> WireMemo {
        WireMemo {
            name: name.into(),
            create_time: create.into(),
            update_time: update.into(),
            ..Default::default()
        }
    }

    #[test]
    fn parse_changes_filters_orders_and_classifies() {
        // Memos: m3 modified (update>create), m2 added, m1 too old.
        let memos = vec![
            wm("memos/m3", "2024-01-01T00:00:10Z", "2024-01-01T00:00:30Z"),
            wm("memos/m2", "2024-01-01T00:00:20Z", "2024-01-01T00:00:20Z"),
            wm("memos/m1", "2024-01-01T00:00:05Z", "2024-01-01T00:00:05Z"),
        ];
        let since = parse_rfc3339_millis("2024-01-01T00:00:15Z");
        let (changes, next) = parse_changes(memos, since);
        let ids: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
        // m2 (at=20) then m3 (at=30); m1 (at=5) filtered out.
        assert_eq!(ids, ["m2", "m3"]);
        assert_eq!(changes[0].kind, memos_v1::EventKind::Added);
        assert_eq!(changes[1].kind, memos_v1::EventKind::Modified);
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:30Z"));
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(vec![], next);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    // Watch persistence + the fired {kind, nextCursor} payload are the
    // shared helper's now — covered by darude_runtime::watch's own tests.
}
