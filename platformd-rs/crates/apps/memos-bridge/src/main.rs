// Memos bridge — capnp-rpc <-> Memos REST.
//
// Trust posture (multi-user-per-grain via darude-trust patch):
// our patched memos binary trusts the X-Darude-Username header
// the supervisor sets and auto-provisions matching users on
// first sight. So this bridge has exactly one job:
//
//   serve session.sock for capnp memos.v1, and stamp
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
pub mod memos_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/memos_v1_capnp.rs"));
}
use memos_v1_capnp::memos_v1;
const MEMOS_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memos-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde::Deserialize;
use std::rc::Rc;

const MEMOS_BASE: &str = "http://127.0.0.1:5230";
const AUTH_HEADER: &str = "X-Darude-Username";
const PERMS_HEADER: &str = "X-Darude-Permissions";
const ANON_USER: &str = "anonymous";
const DEFAULT_PAGE_SIZE: u32 = 20;
const HARD_PAGE_CAP: u32 = 100;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }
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

    fn subscribe(
        &mut self,
        _params: memos_v1::SubscribeParams,
        _results: memos_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::unimplemented(
            "memos.v1 subscribe: not implemented yet (memos v1 has no push; polling TBD)"
                .into(),
        ))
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
    let mut tags = dest.init_tags(src.tags.len() as u32);
    for (i, t) in src.tags.iter().enumerate() {
        tags.set(i as u32, t.as_str());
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
                    let principal = if !ctx.principal.username.is_empty() {
                        ctx.principal.username.clone()
                    } else {
                        ANON_USER.to_string()
                    };
                    // The session's rights become the
                    // X-Darude-Permissions header value the
                    // patched memos reads to decide ADMIN vs
                    // USER. supervisor's open_owner_session
                    // stamps ["owner"]; powerbox grants pass
                    // through whatever the broker recorded.
                    let permissions = ctx.rights.join(",");
                    let bridge = MemosBridge {
                        inner: inner.clone(),
                        principal,
                        permissions,
                    };
                    let cap: memos_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add_with_schema(
                            "memos.v1",
                            cap.into_client_hook(),
                            <memos_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                            MEMOS_V1_SCHEMA.to_vec(),
                        ))
                })
            });
        tracing::info!("memos-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
