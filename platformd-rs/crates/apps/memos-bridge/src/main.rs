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
use darude_wire::persistent_capnp::persistent;
use darude_wire::trigger_v1_capnp::{trigger, trigger_value};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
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

/// Live durable subscriptions, keyed by the saved Trigger's SturdyRef token.
/// Shared by the session factory (adds/arms watches) and the background poller
/// (fires them). Mirrors outline-bridge.
type Watches = Rc<RefCell<HashMap<String, ActiveWatch>>>;

/// One durable subscription. `fire` is the Trigger to call on a change: the
/// captured live wrapper at watch() time, upgraded to the re-vended durable
/// wrapper at the next handshake; `None` until a handshake re-arms a watch
/// loaded from disk after a restart.
struct ActiveWatch {
    token: String,
    include_others: bool,
    cursor: i64,
    fire: Option<trigger::Client>,
    principal: String,
    permissions: String,
}

/// On-disk form (no live caps — re-vended at handshake), persisted to
/// `$DARUDE_STATE_DIR/run/watches.json` so a watch survives hibernation.
#[derive(Serialize, Deserialize, Clone)]
struct WatchRow {
    token: String,
    #[serde(default)]
    include_others: bool,
    #[serde(default)]
    cursor: i64,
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
    /// `$DARUDE_STATE_DIR/run` — where watches.json lives.
    run_dir: Rc<std::path::PathBuf>,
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
                .get_as_capability::<persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, include_others, hook))
        })());
        let principal = self.principal.clone();
        let permissions = self.permissions.clone();
        let watches = self.watches.clone();
        let run_dir = self.run_dir.clone();
        Promise::from_future(async move {
            // Save the captured Trigger -> a durable token (the caretaker
            // forwards save() to the Sink, which returns its wakeup policy).
            let pclient: persistent::Client = FromClientHook::new(notify_hook.add_ref());
            let saved = pclient.save_request().send().promise.await?;
            let tok = std::str::from_utf8(saved.get()?.get_token()?)
                .map_err(|e| capnp::Error::failed(format!("watch: token not utf8: {e}")))?
                .to_string();
            // Live captured wrapper fires while the Sink is awake; the next
            // handshake upgrades `fire` to the durable wrapper from ctx.restored.
            let fire: trigger::Client = FromClientHook::new(notify_hook);
            watches.borrow_mut().insert(
                tok.clone(),
                ActiveWatch {
                    token: tok.clone(),
                    include_others,
                    cursor: if since > 0 { since } else { now_millis() },
                    fire: Some(fire),
                    principal,
                    permissions,
                },
            );
            persist_watches(&run_dir, &watches);
            let watch_cap: memos_v1::watch::Client = capnp_rpc::new_client(WatchImpl {
                token: tok,
                watches,
                run_dir,
            });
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
    run_dir: Rc<std::path::PathBuf>,
}

impl memos_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: memos_v1::watch::StopParams,
        _results: memos_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let entry = self.watches.borrow_mut().remove(&self.token);
        let watches = self.watches.clone();
        let run_dir = self.run_dir.clone();
        Promise::from_future(async move {
            if let Some(w) = entry {
                if let Some(fire) = w.fire {
                    let p: persistent::Client = FromClientHook::new(fire.into_client_hook());
                    let mut req = p.forget_request();
                    req.get().set_token(w.token.as_bytes());
                    let _ = req.send().promise.await; // idempotent; ignore errors
                }
            }
            persist_watches(&run_dir, &watches);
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

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// --- Watch persistence (survives the bridge grain's hibernation) ---

fn watches_file(run_dir: &std::path::Path) -> std::path::PathBuf {
    run_dir.join("watches.json")
}

fn persist_watches(run_dir: &std::path::Path, watches: &Watches) {
    let rows: Vec<WatchRow> = watches
        .borrow()
        .values()
        .map(|w| WatchRow {
            token: w.token.clone(),
            include_others: w.include_others,
            cursor: w.cursor,
            principal: w.principal.clone(),
            permissions: w.permissions.clone(),
        })
        .collect();
    match serde_json::to_string(&rows) {
        Ok(json) => {
            if let Err(e) = std::fs::write(watches_file(run_dir), json) {
                tracing::warn!("persist watches: {e}");
            }
        }
        Err(e) => tracing::warn!("serialize watches: {e}"),
    }
}

fn load_watch_rows(run_dir: &std::path::Path) -> Vec<WatchRow> {
    std::fs::read_to_string(watches_file(run_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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

/// The edge-triggered change payload fired through a watch's Trigger:
/// `{ kind: "memos.changed", nextCursor }`. The Sink reacts by calling
/// `changesSince(nextCursor)` to drain the actual events.
fn build_change_payload(builder: trigger_value::Builder, next_cursor: i64) {
    let mut obj = builder.init_object(2);
    {
        let mut f = obj.reborrow().get(0);
        f.set_name("kind");
        f.init_value().set_text("memos.changed");
    }
    {
        let mut f = obj.reborrow().get(1);
        f.set_name("nextCursor");
        f.init_value().set_int(next_cursor);
    }
}

/// Background poller: while the grain is awake, check each armed watch's change
/// feed and fire its Trigger (with the new cursor) on a change. The platform's
/// wakeup policy decides whether/when that wakes the Sink.
async fn poll_loop(inner: Rc<Inner>, watches: Watches, run_dir: Rc<std::path::PathBuf>) {
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        struct Job {
            token: String,
            include_others: bool,
            principal: String,
            permissions: String,
            cursor: i64,
            fire: trigger::Client,
        }
        let jobs: Vec<Job> = watches
            .borrow()
            .values()
            .filter_map(|w| {
                w.fire.clone().map(|fire| Job {
                    token: w.token.clone(),
                    include_others: w.include_others,
                    principal: w.principal.clone(),
                    permissions: w.permissions.clone(),
                    cursor: w.cursor,
                    fire,
                })
            })
            .collect();
        for job in jobs {
            let res = fetch_changes(
                &inner,
                &job.principal,
                &job.permissions,
                job.cursor,
                job.include_others,
                CHANGES_LIMIT,
            )
            .await;
            let (changes, next) = match res {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(token = %job.token, "poll memos: {e}");
                    continue;
                }
            };
            if changes.is_empty() || next <= job.cursor {
                continue;
            }
            let mut req = job.fire.trigger_request();
            build_change_payload(req.get().init_payloads(1).get(0), next);
            if let Err(e) = req.send().promise.await {
                tracing::warn!(token = %job.token, "fire watch trigger: {e}");
                continue;
            }
            if let Some(w) = watches.borrow_mut().get_mut(&job.token) {
                w.cursor = next;
            }
            persist_watches(&run_dir, &watches);
        }
    }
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

        // run/ dir for durable-watch state (default relative if unset).
        let run_dir = Rc::new(
            std::path::PathBuf::from(
                std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| ".".into()),
            )
            .join("run"),
        );
        let _ = std::fs::create_dir_all(run_dir.as_path());

        // Restore persisted watches (without live caps — re-armed from
        // ctx.restored at the next handshake).
        let watches: Watches = Rc::new(RefCell::new(HashMap::new()));
        for row in load_watch_rows(run_dir.as_path()) {
            watches.borrow_mut().insert(
                row.token.clone(),
                ActiveWatch {
                    token: row.token,
                    include_others: row.include_others,
                    cursor: row.cursor,
                    fire: None,
                    principal: row.principal,
                    permissions: row.permissions,
                },
            );
        }
        tracing::info!(watches = watches.borrow().len(), "memos-bridge: loaded watches");

        tokio::task::spawn_local(poll_loop(inner.clone(), watches.clone(), run_dir.clone()));

        let factory: darude_runtime::sessions::SessionFactory = {
            let inner = inner.clone();
            let watches = watches.clone();
            let run_dir = run_dir.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let inner = inner.clone();
                let watches = watches.clone();
                let run_dir = run_dir.clone();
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

                    // Re-arm: the platform re-vends a durable Trigger per saved
                    // token (Mechanism 2). Bind each back to its watch.
                    let tokens: Vec<String> = ctx.restored.tokens().map(|s| s.to_string()).collect();
                    for t in tokens {
                        if let Some(cap) = ctx.restored.take::<trigger::Client>(&t) {
                            if let Some(w) = watches.borrow_mut().get_mut(&t) {
                                w.fire = Some(cap);
                            }
                        }
                    }

                    let bridge = MemosBridge {
                        inner: inner.clone(),
                        principal,
                        permissions,
                        watches: watches.clone(),
                        run_dir: run_dir.clone(),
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
            })
        };
        tracing::info!("memos-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn watch_rows_round_trip() {
        let dir = std::env::temp_dir().join(format!("memos-watch-{}", now_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        let watches: Watches = Rc::new(RefCell::new(HashMap::new()));
        watches.borrow_mut().insert(
            "tok-1".into(),
            ActiveWatch {
                token: "tok-1".into(),
                include_others: true,
                cursor: 4242,
                fire: None,
                principal: "alice".into(),
                permissions: "owner".into(),
            },
        );
        persist_watches(&dir, &watches);
        let rows = load_watch_rows(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].token, "tok-1");
        assert!(rows[0].include_others);
        assert_eq!(rows[0].cursor, 4242);
        assert_eq!(rows[0].principal, "alice");
        assert!(load_watch_rows(&dir.join("nope")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn change_payload_round_trips() {
        let mut msg = capnp::message::Builder::new_default();
        build_change_payload(msg.init_root::<trigger_value::Builder>(), 9999);
        let reader = msg.get_root_as_reader::<trigger_value::Reader>().unwrap();
        let v = darude_runtime::trigger::read_trigger_value(reader).unwrap();
        let darude_runtime::introspect::Value::Struct(fields) = v else {
            panic!("expected object payload");
        };
        let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v);
        assert!(matches!(
            get("kind"),
            Some(darude_runtime::introspect::Value::Text(s)) if s == "memos.changed"
        ));
        assert!(matches!(
            get("nextCursor"),
            Some(darude_runtime::introspect::Value::Int(9999))
        ));
    }
}
