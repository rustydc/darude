// Miniflux bridge — capnp-rpc <-> Miniflux REST.
//
// Trust posture (multi-user-per-grain via the darude-trust patch):
// our patched Miniflux binary trusts the X-Darude-Username header on
// the /v1 API — the same AUTH_PROXY_HEADER the web UI already honors —
// and auto-provisions matching users on first sight
// (apps/miniflux/patches/0001-darude-trust-header.patch). So this
// bridge has exactly one job:
//
//   serve session.sock for capnp miniflux.v1, and stamp
//   `X-Darude-Username: <session principal>` on every outbound REST
//   call. Miniflux handles auth, user creation, and per-user
//   attribution / scoping.
//
// HTTP UI traffic doesn't pass through here at all — start.sh uses
// socat to bridge http.sock <-> miniflux:8080 directly, and platformd's
// reverse proxy already injects X-Darude-Username on UI requests.
//
// Egress note: the bridge's own client is built with `.no_proxy()` so
// its loopback calls to Miniflux never get routed at the HTTPS_PROXY the
// supervisor injects. Miniflux's *own* feed fetches DO ride that proxy
// (its Go fetcher uses http.ProxyFromEnvironment) — that's the point,
// and it happens entirely on the Miniflux side, not here.

use anyhow::{anyhow, Result};
use capnp::capability::Promise;
use capnp::capability::FromClientHook;
use capnp_rpc::pry;
use darude_runtime::miniflux_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde::Deserialize;
use std::rc::Rc;

const MINIFLUX_BASE: &str = "http://127.0.0.1:8080";
const AUTH_HEADER: &str = "X-Darude-Username";
// The grain's single Miniflux account — a constant app-local name,
// pre-created by start.sh (CREATE_ADMIN) and pinned for every session
// by DARUDE_PROXY_USER. Carries no platform identity.
const PINNED_ACCOUNT: &str = "miniflux";
const DEFAULT_LIMIT: u32 = 100;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        // no_proxy(): the bridge talks to Miniflux on loopback. Only
        // Miniflux's *feed fetcher* should see HTTPS_PROXY, never us.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }
}

/// One miniflux.v1 capability. `account` is the value stamped on the
/// X-Darude-Username header for every call — the grain OWNER's handle,
/// NOT the calling session's principal. This grain is one feed list (one
/// Miniflux account, grain-per-feed-list, the grist-per-doc analog), so
/// every cap-holder operates on the owner's subscriptions. `can_write`
/// is derived from the grant's rights: a read-only cap can list/read but
/// not subscribe, refresh, mark-read, or star. Both are frozen at
/// session-handshake time.
struct MinifluxBridge {
    inner: Rc<Inner>,
    account: String,
    can_write: bool,
}

impl MinifluxBridge {
    /// Reject a mutating call made through a read-only cap. Returns the
    /// guard error to hand straight back as the method's Promise.
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        if self.can_write {
            None
        } else {
            Some(capnp::Error::failed(
                "miniflux: read-only cap — this method needs the `write` right".into(),
            ))
        }
    }

    /// A GET with the principal header attached, decoded as JSON.
    async fn get_json<T: for<'de> Deserialize<'de>>(
        inner: &Inner,
        principal: &str,
        url: String,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        inner
            .http
            .get(&url)
            .header(AUTH_HEADER, principal)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("miniflux {ctx}: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("miniflux {ctx} parse: {e}")))
    }
}

impl miniflux_v1::Server for MinifluxBridge {
    fn list_feeds(
        &mut self,
        _params: miniflux_v1::ListFeedsParams,
        mut results: miniflux_v1::ListFeedsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            let feeds: Vec<WireFeed> = MinifluxBridge::get_json(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/feeds"),
                "listFeeds",
            )
            .await?;
            let mut out = results.get().init_feeds(feeds.len() as u32);
            for (i, f) in feeds.iter().enumerate() {
                write_feed(f, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn create_feed(
        &mut self,
        params: miniflux_v1::CreateFeedParams,
        mut results: miniflux_v1::CreateFeedResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let feed_url = pry!(pry!(req.get_feed_url()).to_str()).to_string();
        let category_id = req.get_category_id();
        let crawler = req.get_crawler();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("feed_url".into(), feed_url.into());
            body.insert("crawler".into(), crawler.into());
            if category_id > 0 {
                body.insert("category_id".into(), category_id.into());
            }
            let resp: WireFeedCreated = inner
                .http
                .post(format!("{MINIFLUX_BASE}/v1/feeds"))
                .header(AUTH_HEADER, &principal)
                .json(&serde_json::Value::Object(body))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("miniflux createFeed: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("miniflux createFeed parse: {e}")))?;
            results.get().set_feed_id(resp.feed_id);
            Ok(())
        })
    }

    fn refresh_feed(
        &mut self,
        params: miniflux_v1::RefreshFeedParams,
        _results: miniflux_v1::RefreshFeedResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let feed_id = pry!(params.get()).get_feed_id();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            empty_put(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/feeds/{feed_id}/refresh"),
                "refreshFeed",
            )
            .await
        })
    }

    fn refresh_all_feeds(
        &mut self,
        _params: miniflux_v1::RefreshAllFeedsParams,
        _results: miniflux_v1::RefreshAllFeedsResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            empty_put(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/feeds/refresh"),
                "refreshAllFeeds",
            )
            .await
        })
    }

    fn remove_feed(
        &mut self,
        params: miniflux_v1::RemoveFeedParams,
        _results: miniflux_v1::RemoveFeedResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let feed_id = pry!(params.get()).get_feed_id();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            inner
                .http
                .delete(format!("{MINIFLUX_BASE}/v1/feeds/{feed_id}"))
                .header(AUTH_HEADER, &principal)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("miniflux removeFeed: {e}")))?;
            Ok(())
        })
    }

    fn discover(
        &mut self,
        params: miniflux_v1::DiscoverParams,
        mut results: miniflux_v1::DiscoverResults,
    ) -> Promise<(), capnp::Error> {
        let url = pry!(pry!(pry!(params.get()).get_url()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            let subs: Vec<WireSubscription> = inner
                .http
                .post(format!("{MINIFLUX_BASE}/v1/discover"))
                .header(AUTH_HEADER, &principal)
                .json(&serde_json::json!({ "url": url }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("miniflux discover: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("miniflux discover parse: {e}")))?;
            let mut out = results.get().init_subscriptions(subs.len() as u32);
            for (i, s) in subs.iter().enumerate() {
                let mut d = out.reborrow().get(i as u32);
                d.set_title(&s.title);
                d.set_url(&s.url);
                d.set_type(&s.kind);
            }
            Ok(())
        })
    }

    fn list_categories(
        &mut self,
        _params: miniflux_v1::ListCategoriesParams,
        mut results: miniflux_v1::ListCategoriesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            let cats: Vec<WireCategory> = MinifluxBridge::get_json(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/categories"),
                "listCategories",
            )
            .await?;
            let mut out = results.get().init_categories(cats.len() as u32);
            for (i, c) in cats.iter().enumerate() {
                let mut d = out.reborrow().get(i as u32);
                d.set_id(c.id);
                d.set_title(&c.title);
            }
            Ok(())
        })
    }

    fn list_entries(
        &mut self,
        params: miniflux_v1::ListEntriesParams,
        mut results: miniflux_v1::ListEntriesResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let feed_id = req.get_feed_id();
        let category_id = req.get_category_id();
        let status = pry!(pry!(req.get_status()).to_str()).to_string();
        let starred = req.get_starred();
        let limit = match req.get_limit() {
            0 => DEFAULT_LIMIT,
            n => n,
        };
        let offset = req.get_offset();
        let order = pry!(pry!(req.get_order()).to_str()).to_string();
        let direction = pry!(pry!(req.get_direction()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            // Feed/category scoping is a path choice in Miniflux; the
            // remaining filters are query params. feed_id wins over
            // category_id when both are set.
            let base = if feed_id > 0 {
                format!("{MINIFLUX_BASE}/v1/feeds/{feed_id}/entries")
            } else if category_id > 0 {
                format!("{MINIFLUX_BASE}/v1/categories/{category_id}/entries")
            } else {
                format!("{MINIFLUX_BASE}/v1/entries")
            };
            let mut q: Vec<String> = vec![format!("limit={limit}"), format!("offset={offset}")];
            if !status.is_empty() {
                q.push(format!("status={}", urlencode(&status)));
            }
            if starred {
                q.push("starred=true".to_string());
            }
            if !order.is_empty() {
                q.push(format!("order={}", urlencode(&order)));
            }
            if !direction.is_empty() {
                q.push(format!("direction={}", urlencode(&direction)));
            }
            let url = format!("{base}?{}", q.join("&"));
            let resp: WireEntriesResponse =
                MinifluxBridge::get_json(&inner, &principal, url, "listEntries").await?;
            let mut out = results.get().init_resp();
            let mut entries_out = out.reborrow().init_entries(resp.entries.len() as u32);
            for (i, e) in resp.entries.iter().enumerate() {
                write_entry(e, entries_out.reborrow().get(i as u32));
            }
            out.set_total(resp.total);
            Ok(())
        })
    }

    fn get_entry(
        &mut self,
        params: miniflux_v1::GetEntryParams,
        mut results: miniflux_v1::GetEntryResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(params.get()).get_id();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            let entry: WireEntry = MinifluxBridge::get_json(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/entries/{id}"),
                "getEntry",
            )
            .await?;
            write_entry(&entry, results.get().init_entry());
            Ok(())
        })
    }

    fn update_entry_status(
        &mut self,
        params: miniflux_v1::UpdateEntryStatusParams,
        _results: miniflux_v1::UpdateEntryStatusResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let ids_reader = pry!(p.get_ids());
        let mut ids = Vec::with_capacity(ids_reader.len() as usize);
        for i in 0..ids_reader.len() {
            ids.push(ids_reader.get(i));
        }
        let status = pry!(pry!(p.get_status()).to_str()).to_string();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            inner
                .http
                .put(format!("{MINIFLUX_BASE}/v1/entries"))
                .header(AUTH_HEADER, &principal)
                .json(&serde_json::json!({ "entry_ids": ids, "status": status }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("miniflux updateEntryStatus: {e}")))?;
            Ok(())
        })
    }

    fn toggle_bookmark(
        &mut self,
        params: miniflux_v1::ToggleBookmarkParams,
        _results: miniflux_v1::ToggleBookmarkResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let id = pry!(params.get()).get_id();
        let inner = self.inner.clone();
        let principal = self.account.clone();
        Promise::from_future(async move {
            empty_put(
                &inner,
                &principal,
                format!("{MINIFLUX_BASE}/v1/entries/{id}/bookmark"),
                "toggleBookmark",
            )
            .await
        })
    }
}

/// A bodyless PUT carrying just the principal header — Miniflux's
/// refresh/bookmark endpoints take no payload and answer 204.
async fn empty_put(
    inner: &Inner,
    principal: &str,
    url: String,
    ctx: &str,
) -> Result<(), capnp::Error> {
    inner
        .http
        .put(&url)
        .header(AUTH_HEADER, principal)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("miniflux {ctx}: {e}")))?;
    Ok(())
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireFeed {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    feed_url: String,
    #[serde(default)]
    site_url: String,
    #[serde(default)]
    checked_at: String,
    #[serde(default)]
    parsing_error_message: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    category: Option<WireCategory>,
}

#[derive(Deserialize, Default)]
struct WireCategory {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize, Default)]
struct WireFeedCreated {
    #[serde(default)]
    feed_id: i64,
}

#[derive(Deserialize, Default)]
struct WireSubscription {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "type")]
    kind: String,
}

#[derive(Deserialize, Default)]
struct WireEntriesResponse {
    #[serde(default)]
    total: u32,
    #[serde(default)]
    entries: Vec<WireEntry>,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireEntry {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    feed_id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    starred: bool,
    #[serde(default)]
    reading_time: i32,
    #[serde(default)]
    feed: Option<WireEntryFeed>,
}

#[derive(Deserialize, Default)]
struct WireEntryFeed {
    #[serde(default)]
    title: String,
}

fn write_feed(src: &WireFeed, mut dest: miniflux_v1::feed::Builder) {
    dest.set_id(src.id);
    dest.set_title(&src.title);
    dest.set_feed_url(&src.feed_url);
    dest.set_site_url(&src.site_url);
    let (cat_id, cat_title) = match &src.category {
        Some(c) => (c.id, c.title.as_str()),
        None => (0, ""),
    };
    dest.set_category_id(cat_id);
    dest.set_category_title(cat_title);
    dest.set_checked_at(parse_rfc3339_millis(&src.checked_at));
    dest.set_parsing_error_message(&src.parsing_error_message);
    dest.set_disabled(src.disabled);
}

fn write_entry(src: &WireEntry, mut dest: miniflux_v1::entry::Builder) {
    dest.set_id(src.id);
    dest.set_feed_id(src.feed_id);
    dest.set_feed_title(src.feed.as_ref().map(|f| f.title.as_str()).unwrap_or(""));
    dest.set_title(&src.title);
    dest.set_url(&src.url);
    dest.set_author(&src.author);
    dest.set_content(&src.content);
    dest.set_published_at(parse_rfc3339_millis(&src.published_at));
    dest.set_status(&src.status);
    dest.set_starred(src.starred);
    dest.set_reading_time(src.reading_time);
}

/// Parse an RFC3339 timestamp to unix millis. Reads the leading
/// `YYYY-MM-DDTHH:MM:SS` as civil-UTC fields (the trailing zone offset
/// is ignored — same approximation the memos bridge makes; good enough
/// for list ordering / display). Miniflux's "never" sentinel
/// (`0001-...`) and any too-short value map to 0.
fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || s.starts_with("0001") {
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
        // Grain-per-feed-list: this grain is ONE Miniflux account, the
        // constant app-local "miniflux" account start.sh pre-creates.
        // Grains are owner-agnostic — no platform identity reaches the
        // grain; every session acts on the grain's one feed list, and
        // per-cap authority is the read/write distinction below, not a
        // separate identity.
        tracing::info!(account = PINNED_ACCOUNT, "miniflux-bridge: ready");
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    // Mutating methods require an explicit `write` right;
                    // a `read`-only cap gets a read-only view. "owner"
                    // (the supervisor's owner-session grant) implies write.
                    let can_write = ctx
                        .rights
                        .iter()
                        .any(|r| r == "write" || r == "owner");
                    let bridge = MinifluxBridge {
                        inner: inner.clone(),
                        account: PINNED_ACCOUNT.to_string(),
                        can_write,
                    };
                    let cap: miniflux_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add("miniflux.v1", cap.into_client_hook()))
                })
            });
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
