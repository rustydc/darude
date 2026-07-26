// SilverBullet bridge — capnp-rpc <-> SilverBullet's HTTP file API.
//
// SilverBullet is single-user per space, and a grain IS a space, so
// there is no user provisioning and no attribution header dance (the
// memos/grist bridges' whole job). This bridge has exactly two jobs:
//
//   serve session.sock for capnp silverbullet.v1, translating calls to
//   the /.fs endpoints on loopback; and gate mutations by the session's
//   rights, frozen at handshake (`write`/`owner` unlock writes — the
//   rustpad rule), so a `read` grant is a genuinely read-only view.
//
// HTTP UI traffic doesn't pass through here at all — the manifest
// declares `port: 3000`, so the static ingress bridge forwards
// http.sock to SilverBullet directly.
//
// The /.fs surface (verified against a live v2 instance):
//   GET    /.fs         -> [{name, created, lastModified, contentType,
//                            size, perm}]  (requires X-Sync-Mode: true,
//                            else it redirects to the UI)
//   GET    /.fs/<path>  -> raw bytes + x-created / x-last-modified /
//                            x-permission / content-type headers
//   PUT    /.fs/<path>  -> write body to file
//   DELETE /.fs/<path>  -> delete file

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod silverbullet_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/silverbullet_v1_capnp.rs"));
}
use silverbullet_v1_capnp::silverbullet_v1;
const SILVERBULLET_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/silverbullet-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Duration;

mod pages;

const SB_BASE: &str = "http://127.0.0.1:3000";
/// The listing endpoint redirects to the UI without this header.
const SYNC_HEADER: (&str, &str) = ("X-Sync-Mode", "true");
/// How often the durable-watch poller checks the space while the grain
/// is awake.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Max change events returned per changesSince / fired watch poll.
const CHANGES_LIMIT: u32 = 100;
/// queryPages result cap: default when the request says 0, and hard max.
const DEFAULT_QUERY_LIMIT: u32 = 100;
const HARD_QUERY_LIMIT: u32 = 1000;
/// Matching lines returned per page when the request says 0.
const DEFAULT_MATCHES_PER_PAGE: usize = 5;
/// Concurrent page reads while evaluating one queryPages call.
const QUERY_READ_CONCURRENCY: usize = 8;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }

    async fn fetch_listing(&self) -> Result<Vec<WireFile>, capnp::Error> {
        self.http
            .get(format!("{SB_BASE}/.fs"))
            .header(SYNC_HEADER.0, SYNC_HEADER.1)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("silverbullet list: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("silverbullet list parse: {e}")))
    }

    async fn read_file(&self, path: &str) -> Result<(Vec<u8>, WireFile), capnp::Error> {
        let resp = self
            .http
            .get(format!("{SB_BASE}/.fs/{}", urlencode_path(path)))
            .header(SYNC_HEADER.0, SYNC_HEADER.1)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("silverbullet read {path}: {e}")))?;
        let meta = meta_from_headers(path, resp.headers());
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| capnp::Error::failed(format!("silverbullet read {path} body: {e}")))?;
        Ok((bytes.to_vec(), meta))
    }

    async fn write_file(&self, path: &str, body: Vec<u8>) -> Result<WireFile, capnp::Error> {
        let resp = self
            .http
            .put(format!("{SB_BASE}/.fs/{}", urlencode_path(path)))
            .header(SYNC_HEADER.0, SYNC_HEADER.1)
            .body(body)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("silverbullet write {path}: {e}")))?;
        Ok(meta_from_headers(path, resp.headers()))
    }

    async fn delete_file(&self, path: &str) -> Result<(), capnp::Error> {
        self.http
            .delete(format!("{SB_BASE}/.fs/{}", urlencode_path(path)))
            .header(SYNC_HEADER.0, SYNC_HEADER.1)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("silverbullet delete {path}: {e}")))?;
        Ok(())
    }
}

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop. The space is single-user so a watch needs no per-principal scope.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {}

/// One silverbullet.v1 capability. `can_write` is frozen from the
/// grant's rights at session-handshake time.
struct SilverbulletBridge {
    inner: Rc<Inner>,
    can_write: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl SilverbulletBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        if self.can_write {
            Ok(())
        } else {
            Err(capnp::Error::failed(
                "silverbullet.v1: this cap is read-only (grant lacks `write`)".into(),
            ))
        }
    }
}

impl silverbullet_v1::Server for SilverbulletBridge {
    fn list_pages(
        &mut self,
        _params: silverbullet_v1::ListPagesParams,
        mut results: silverbullet_v1::ListPagesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let mut files = inner.fetch_listing().await?;
            files.retain(|f| is_page(&f.name));
            files.sort_by(|a, b| a.name.cmp(&b.name));
            let mut out = results.get().init_pages(files.len() as u32);
            for (i, f) in files.iter().enumerate() {
                write_meta(f, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn read_page(
        &mut self,
        params: silverbullet_v1::ReadPageParams,
        mut results: silverbullet_v1::ReadPageResults,
    ) -> Promise<(), capnp::Error> {
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        let path = pry!(page_path(&name));
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (bytes, meta) = inner.read_file(&path).await?;
            let text = String::from_utf8(bytes)
                .map_err(|_| capnp::Error::failed(format!("page {name} is not UTF-8")))?;
            let mut out = results.get();
            out.set_text(&text);
            write_meta(&meta, out.init_meta());
            Ok(())
        })
    }

    fn write_page(
        &mut self,
        params: silverbullet_v1::WritePageParams,
        mut results: silverbullet_v1::WritePageResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let p = pry!(params.get());
        let name = pry!(pry!(p.get_name()).to_str()).to_string();
        let text = pry!(pry!(p.get_text()).to_str()).to_string();
        let path = pry!(page_path(&name));
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let meta = inner.write_file(&path, text.into_bytes()).await?;
            write_meta(&meta, results.get().init_meta());
            Ok(())
        })
    }

    fn delete_page(
        &mut self,
        params: silverbullet_v1::DeletePageParams,
        _results: silverbullet_v1::DeletePageResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        let path = pry!(page_path(&name));
        let inner = self.inner.clone();
        Promise::from_future(async move { inner.delete_file(&path).await })
    }

    fn list_files(
        &mut self,
        _params: silverbullet_v1::ListFilesParams,
        mut results: silverbullet_v1::ListFilesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let mut files = inner.fetch_listing().await?;
            files.sort_by(|a, b| a.name.cmp(&b.name));
            let mut out = results.get().init_files(files.len() as u32);
            for (i, f) in files.iter().enumerate() {
                write_meta(f, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn read_file(
        &mut self,
        params: silverbullet_v1::ReadFileParams,
        mut results: silverbullet_v1::ReadFileResults,
    ) -> Promise<(), capnp::Error> {
        let path = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        pry!(check_path(&path));
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (bytes, meta) = inner.read_file(&path).await?;
            let mut out = results.get();
            out.set_data(&bytes);
            write_meta(&meta, out.init_meta());
            Ok(())
        })
    }

    fn write_file(
        &mut self,
        params: silverbullet_v1::WriteFileParams,
        mut results: silverbullet_v1::WriteFileResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let p = pry!(params.get());
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        pry!(check_path(&path));
        let data = pry!(p.get_data()).to_vec();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let meta = inner.write_file(&path, data).await?;
            write_meta(&meta, results.get().init_meta());
            Ok(())
        })
    }

    fn delete_file(
        &mut self,
        params: silverbullet_v1::DeleteFileParams,
        _results: silverbullet_v1::DeleteFileResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let path = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        pry!(check_path(&path));
        let inner = self.inner.clone();
        Promise::from_future(async move { inner.delete_file(&path).await })
    }

    fn changes_since(
        &mut self,
        params: silverbullet_v1::ChangesSinceParams,
        mut results: silverbullet_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (changes, next) = fetch_changes(&inner, since, limit).await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut b = list.reborrow().get(i as u32);
                    b.set_path(&c.file.name);
                    b.set_kind(c.kind);
                    write_meta(&c.file, b.init_meta());
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn query_pages(
        &mut self,
        params: silverbullet_v1::QueryPagesParams,
        mut results: silverbullet_v1::QueryPagesResults,
    ) -> Promise<(), capnp::Error> {
        let (tag, wheres, prefix, limit, pattern, max_matches) = pry!((|| {
            let req = params.get()?.get_req()?;
            let tag = req.get_tag()?.to_str()?.trim_start_matches('#').to_string();
            let wr = req.get_where()?;
            let mut wheres = Vec::with_capacity(wr.len() as usize);
            for i in 0..wr.len() {
                let m = wr.get(i);
                wheres.push((
                    m.get_key()?.to_str()?.to_string(),
                    m.get_value()?.to_str()?.to_string(),
                ));
            }
            let prefix = req.get_prefix()?.to_str()?.to_string();
            let limit = match req.get_limit() {
                0 => DEFAULT_QUERY_LIMIT,
                n => n.min(HARD_QUERY_LIMIT),
            };
            // Content grep is optional; compile up front so a bad
            // pattern fails the call instead of every page read. The
            // engine is linear-time and the size limit bounds compile
            // cost, so caller-supplied patterns can't wedge the bridge.
            let pattern_src = req.get_pattern()?.to_str()?;
            let pattern = if pattern_src.is_empty() {
                None
            } else {
                Some(
                    regex::RegexBuilder::new(pattern_src)
                        .case_insensitive(!req.get_case_sensitive())
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|e| {
                            capnp::Error::failed(format!("queryPages pattern: {e}"))
                        })?,
                )
            };
            let max_matches = match req.get_max_matches_per_page() {
                0 => DEFAULT_MATCHES_PER_PAGE,
                n => n as usize,
            };
            Ok::<_, capnp::Error>((tag, wheres, prefix, limit, pattern, max_matches))
        })());
        let inner = self.inner.clone();
        Promise::from_future(async move {
            // Candidates: visible .md files under the prefix. Tag/attr
            // live in the content, so every candidate is read — O(pages)
            // per call, loopback-cheap at personal-space scale.
            let mut listing = inner.fetch_listing().await?;
            listing.retain(|f| is_page(&f.name) && f.name.starts_with(&prefix));

            let pattern = &pattern;
            let mut kept: Vec<(WireFile, pages::ParsedPage, Vec<pages::LineMatch>)> =
                futures::stream::iter(listing.into_iter().map(|f| {
                    let inner = inner.clone();
                    async move {
                        let text = match inner.read_file(&f.name).await {
                            Ok((bytes, _)) => String::from_utf8(bytes).unwrap_or_default(),
                            Err(e) => {
                                // A page vanishing mid-query (concurrent
                                // delete) shouldn't fail the whole query.
                                tracing::warn!("queryPages: skipping {}: {e}", f.name);
                                return None;
                            }
                        };
                        let parsed = pages::parse_page(&text);
                        // Content grep, ANDed with the parse filters. No
                        // pattern -> no line matches, page passes on
                        // tag/attrs alone.
                        let line_matches = match pattern {
                            Some(re) => {
                                let hits =
                                    pages::collect_line_matches(&text, re, max_matches);
                                if hits.is_empty() {
                                    return None;
                                }
                                hits
                            }
                            None => Vec::new(),
                        };
                        Some((f, parsed, line_matches))
                    }
                }))
                .buffer_unordered(QUERY_READ_CONCURRENCY)
                .filter_map(|x| async { x })
                .filter(|(_, parsed, _)| {
                    let hit = pages::matches(parsed, &tag, &wheres);
                    async move { hit }
                })
                .collect()
                .await;
            kept.sort_by(|a, b| a.0.name.cmp(&b.0.name));

            let truncated = kept.len() > limit as usize;
            kept.truncate(limit as usize);
            let mut out = results.get().init_resp();
            out.set_truncated(truncated);
            let mut list = out.init_pages(kept.len() as u32);
            for (i, (file, parsed, line_matches)) in kept.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_name(file.name.strip_suffix(".md").unwrap_or(&file.name));
                {
                    let mut tags = b.reborrow().init_tags(parsed.tags.len() as u32);
                    for (j, t) in parsed.tags.iter().enumerate() {
                        tags.set(j as u32, t.as_str());
                    }
                }
                {
                    let mut attrs = b.reborrow().init_attributes(parsed.attrs.len() as u32);
                    for (j, (k, v)) in parsed.attrs.iter().enumerate() {
                        let mut a = attrs.reborrow().get(j as u32);
                        a.set_key(k);
                        a.set_value(v);
                    }
                }
                {
                    let mut hits = b.reborrow().init_matches(line_matches.len() as u32);
                    for (j, m) in line_matches.iter().enumerate() {
                        let mut h = hits.reborrow().get(j as u32);
                        h.set_line(m.line);
                        h.set_text(&m.text);
                    }
                }
                write_meta(file, b.init_meta());
            }
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: silverbullet_v1::WatchParams,
        mut results: silverbullet_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let since = req.get_since_millis();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, hook))
        })());
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, WatchScope::default(), cursor).await?;
            let watch_cap: silverbullet_v1::watch::Client =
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

impl silverbullet_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: silverbullet_v1::watch::StopParams,
        _results: silverbullet_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// One row of the GET /.fs listing. The same shape doubles as the meta
/// derived from a single file's response headers.
#[derive(Deserialize, Default, Clone)]
struct WireFile {
    #[serde(default)]
    name: String,
    #[serde(default)]
    created: i64,
    #[serde(default, rename = "lastModified")]
    last_modified: i64,
    #[serde(default, rename = "contentType")]
    content_type: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    perm: String,
}

fn write_meta(src: &WireFile, mut dest: silverbullet_v1::file_meta::Builder) {
    dest.set_path(&src.name);
    dest.set_content_type(&src.content_type);
    dest.set_size(src.size);
    dest.set_created_at(src.created);
    dest.set_updated_at(src.last_modified);
    dest.set_read_only(src.perm == "ro");
}

fn meta_from_headers(path: &str, headers: &reqwest::header::HeaderMap) -> WireFile {
    let get_i64 = |name: &str| -> i64 {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let get_str = |name: &str| -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    WireFile {
        name: path.to_string(),
        created: get_i64("x-created"),
        last_modified: get_i64("x-last-modified"),
        content_type: get_str("content-type"),
        size: get_i64("x-content-length").max(0) as u64,
        perm: get_str("x-permission"),
    }
}

/// A page is a non-hidden markdown file. Dotfiles (and files inside dot
/// directories) are SilverBullet-internal.
fn is_page(name: &str) -> bool {
    name.ends_with(".md") && !name.split('/').any(|seg| seg.starts_with('.'))
}

/// Space-relative paths only: no absolute paths, no `.`/`..` segments,
/// no empty segments. Applies to both file paths and (post-".md") page
/// paths — SilverBullet itself resolves these against the space root,
/// but a capnp caller shouldn't get to probe how it handles traversal.
fn check_path(path: &str) -> Result<(), capnp::Error> {
    if path.is_empty()
        || path.starts_with('/')
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(capnp::Error::failed(format!(
            "silverbullet.v1: invalid space path {path:?}"
        )));
    }
    Ok(())
}

fn page_path(name: &str) -> Result<String, capnp::Error> {
    let name = name.strip_suffix(".md").unwrap_or(name);
    let path = format!("{name}.md");
    check_path(&path)?;
    Ok(path)
}

/// Percent-encode a space path for the request URL, keeping `/`
/// separators (page names routinely contain spaces).
fn urlencode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// --- /.fs listing -> Change feed ---

/// A change ready to write into the capnp `ChangeEvent` struct.
struct ChangeData {
    kind: silverbullet_v1::EventKind,
    at: i64,
    file: WireFile,
}

/// Pure core of changesSince: keep files changed after `since`, oldest-first
/// (capped at `limit`), and compute the next cursor (max time kept, or
/// `since` when nothing is newer). A file whose lastModified > created is
/// Modified, else Added. Deletes can't be seen by polling a listing — the
/// row just vanishes.
fn parse_changes(
    files: Vec<WireFile>,
    since: i64,
    limit: u32,
) -> (Vec<ChangeData>, i64) {
    let mut kept: Vec<ChangeData> = files
        .into_iter()
        .filter_map(|f| {
            let at = f.created.max(f.last_modified);
            if at <= since {
                return None;
            }
            let kind = if f.last_modified > f.created {
                silverbullet_v1::EventKind::Modified
            } else {
                silverbullet_v1::EventKind::Added
            };
            Some(ChangeData { kind, at, file: f })
        })
        .collect();
    kept.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.file.name.cmp(&b.file.name)));
    kept.truncate(limit as usize);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// Fetch the file changes since `since`. The cursor (created/lastModified
/// millis) makes polling lossless across hibernation gaps.
async fn fetch_changes(
    inner: &Inner,
    since: i64,
    limit: u32,
) -> Result<(Vec<ChangeData>, i64), capnp::Error> {
    let files = inner.fetch_listing().await?;
    Ok(parse_changes(files, since, limit))
}

/// Whether a grant's rights allow space mutation. "owner" (the
/// supervisor's owner-session grant) implies write.
fn rights_allow_write<S: AsRef<str>>(rights: &[S]) -> bool {
    rights.iter().any(|r| r.as_ref() == "write" || r.as_ref() == "owner")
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

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. The poller probes the
        // space listing per watch and fires on a cursor advance.
        let watches: Watches =
            WatchSet::load("silverbullet.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |_scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let (changes, next) = fetch_changes(&inner, cursor, CHANGES_LIMIT)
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
                    // The one per-session fact: whether the grant's rights
                    // allow mutation. A `read`-only powerbox grant gets a
                    // read-only view; "owner" implies write.
                    let can_write = rights_allow_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per saved
                    // token (Mechanism 2). Bind each back to its watch.
                    watches.rearm(&mut ctx.restored);

                    let bridge = SilverbulletBridge {
                        inner: inner.clone(),
                        can_write,
                        watches: watches.clone(),
                    };
                    let cap: silverbullet_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add_with_schema(
                            "silverbullet.v1",
                            cap.into_client_hook(),
                            <silverbullet_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                            SILVERBULLET_V1_SCHEMA.to_vec(),
                        ))
                })
            })
        };
        tracing::info!("silverbullet-bridge: ready");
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

    fn wf(name: &str, created: i64, modified: i64) -> WireFile {
        WireFile {
            name: name.into(),
            created,
            last_modified: modified,
            ..Default::default()
        }
    }

    #[test]
    fn parse_changes_filters_orders_and_classifies() {
        // f3 modified (lastModified > created), f2 added, f1 too old.
        let files = vec![
            wf("f3.md", 10_000, 30_000),
            wf("f2.md", 20_000, 20_000),
            wf("f1.md", 5_000, 5_000),
        ];
        let (changes, next) = parse_changes(files, 15_000, CHANGES_LIMIT);
        let names: Vec<&str> = changes.iter().map(|c| c.file.name.as_str()).collect();
        // f2 (at=20s) then f3 (at=30s); f1 (at=5s) filtered out.
        assert_eq!(names, ["f2.md", "f3.md"]);
        assert_eq!(changes[0].kind, silverbullet_v1::EventKind::Added);
        assert_eq!(changes[1].kind, silverbullet_v1::EventKind::Modified);
        assert_eq!(next, 30_000);
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(vec![], next, CHANGES_LIMIT);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    #[test]
    fn parse_changes_truncates_at_limit_and_advances_cursor_to_kept_max() {
        let files = vec![
            wf("a.md", 10_000, 10_000),
            wf("b.md", 20_000, 20_000),
            wf("c.md", 30_000, 30_000),
        ];
        let (changes, next) = parse_changes(files, 0, 2);
        // Oldest-first, capped at 2; the cursor stops at the last KEPT
        // event so the next drain picks up c.md — no lost changes.
        let names: Vec<&str> = changes.iter().map(|c| c.file.name.as_str()).collect();
        assert_eq!(names, ["a.md", "b.md"]);
        assert_eq!(next, 20_000);
    }

    #[test]
    fn rights_allow_write_needs_write_or_owner() {
        assert!(rights_allow_write(&["write"]));
        assert!(rights_allow_write(&["owner"]));
        assert!(rights_allow_write(&["read", "write"]));
        assert!(!rights_allow_write(&["read"]));
        assert!(!rights_allow_write::<&str>(&[]));
        // No substring/prefix leniency: rights match exactly.
        assert!(!rights_allow_write(&["writer", "read-write"]));
    }

    #[test]
    fn page_paths_normalize_and_reject_traversal() {
        // Page name -> file path, ".md" idempotent.
        assert_eq!(page_path("journal/today").unwrap(), "journal/today.md");
        assert_eq!(page_path("journal/today.md").unwrap(), "journal/today.md");
        // Traversal / absolute / empty segments refused.
        assert!(page_path("../etc/passwd").is_err());
        assert!(page_path("/abs").is_err());
        assert!(check_path("a//b.md").is_err());
        assert!(check_path("a/./b.md").is_err());
        assert!(check_path("").is_err());
        assert!(check_path("ok/sub dir/file name.md").is_ok());
    }

    #[test]
    fn pages_are_visible_markdown_only() {
        assert!(is_page("index.md"));
        assert!(is_page("journal/2026-07-13.md"));
        assert!(!is_page("photo.jpg"));
        assert!(!is_page(".silverbullet.db"));
        assert!(!is_page(".sb/internal.md"));
    }

    #[test]
    fn urlencode_keeps_separators_encodes_spaces() {
        assert_eq!(urlencode_path("a b/c.md"), "a%20b/c.md");
        assert_eq!(urlencode_path("plain/path.md"), "plain/path.md");
    }
}
