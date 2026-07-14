// Vikunja bridge — capnp-rpc <-> Vikunja REST.
//
// Trust posture (multi-user-per-grain via patches/0001): the patched
// Vikunja exposes POST /api/v1/darude/token, which trusts the
// X-Darude-Username header and returns a real per-user JWT
// (auto-provisioning the user + their Inbox on first sight). This
// bridge mints such a JWT per session principal, caches it, and
// attaches it to every REST call — so Vikunja sees the actual user
// and its own authorization applies on top of the cap's rights gate.
//
// HTTP UI traffic doesn't pass through here at all — the manifest
// declares `port: 3456`, so the static ingress bridge forwards
// http.sock to Vikunja directly (the platform proxy injects the same
// X-Darude-* headers the frontend auto-login patch consumes).
//
// REST surface used (verified live against the patched v2.3.0):
//   POST /darude/token                     (header -> {token})
//   GET  /tasks?filter=&s=&sort_by=&order_by=&page=&per_page=
//   GET/POST/DELETE /tasks/{id}            (POST = FULL REPLACE ->
//                                           read-merge-write here)
//   PUT  /projects/{id}/tasks              (create)
//   GET  /projects, PUT /projects
//   GET  /labels, PUT /labels
//   PUT  /tasks/{id}/labels {label_id}, DELETE /tasks/{id}/labels/{label}

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
pub mod vikunja_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/vikunja_v1_capnp.rs"));
}
use vikunja_v1_capnp::vikunja_v1;
const VIKUNJA_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/vikunja-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

mod timefmt;
use timefmt::{format_rfc3339_millis, parse_rfc3339_millis};

const VIKUNJA_BASE: &str = "http://127.0.0.1:3456";
const AUTH_HEADER: &str = "X-Darude-Username";
const DISPLAY_HEADER: &str = "X-Darude-Display-Name";
/// Vikunja caps per_page at maxitemsperpage (50 by default).
const DEFAULT_PAGE_SIZE: u32 = 50;
/// How often the durable-watch poller checks while the grain is awake.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Max task events per changesSince / watch poll.
const CHANGES_LIMIT: u32 = 100;

struct Inner {
    http: reqwest::Client,
    /// Per-principal JWT cache: username -> bearer token. Tokens are
    /// re-minted on 401 (expiry), so no TTL bookkeeping is needed.
    tokens: RefCell<HashMap<String, String>>,
}

impl Inner {
    fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder().no_proxy().build()?,
            tokens: RefCell::new(HashMap::new()),
        })
    }

    /// Mint a JWT for `principal` via the patched darude token endpoint.
    /// The bridge is in-grain and trusted, so it stamps the identity
    /// header itself — the same trust the platform proxy exercises for
    /// UI traffic.
    async fn mint_token(
        &self,
        principal: &str,
        display_name: &str,
    ) -> Result<String, capnp::Error> {
        #[derive(Deserialize)]
        struct TokenResp {
            token: String,
        }
        let resp: TokenResp = self
            .http
            .post(format!("{VIKUNJA_BASE}/api/v1/darude/token"))
            .header(AUTH_HEADER, principal)
            .header(DISPLAY_HEADER, display_name)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("vikunja token mint: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("vikunja token parse: {e}")))?;
        self.tokens
            .borrow_mut()
            .insert(principal.to_string(), resp.token.clone());
        Ok(resp.token)
    }

    async fn token_for(
        &self,
        principal: &str,
        display_name: &str,
    ) -> Result<String, capnp::Error> {
        let cached = self.tokens.borrow().get(principal).cloned();
        match cached {
            Some(t) => Ok(t),
            None => self.mint_token(principal, display_name).await,
        }
    }

    /// One authenticated REST call, re-minting the JWT once on 401.
    /// Returns the raw response after error_for_status.
    async fn call(
        &self,
        who: &Who,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response, capnp::Error> {
        for attempt in 0..2 {
            let token = if attempt == 0 {
                self.token_for(&who.principal, &who.display_name).await?
            } else {
                self.mint_token(&who.principal, &who.display_name).await?
            };
            let mut req = self
                .http
                .request(method.clone(), format!("{VIKUNJA_BASE}/api/v1{path}"))
                .bearer_auth(&token);
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("vikunja {path}: {e}")))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                continue; // stale token — re-mint and retry once
            }
            return resp
                .error_for_status()
                .map_err(|e| capnp::Error::failed(format!("vikunja {path}: {e}")));
        }
        unreachable!("loop returns on second attempt");
    }

    async fn get_json(&self, who: &Who, path: &str) -> Result<Value, capnp::Error> {
        self.call(who, reqwest::Method::GET, path, None)
            .await?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("vikunja {path} parse: {e}")))
    }
}

/// The identity a call runs as — frozen from the session handshake.
#[derive(Serialize, Deserialize, Clone, Default)]
struct Who {
    principal: String,
    #[serde(default)]
    display_name: String,
}

/// Durable subscriptions: scope is the principal the poll runs as
/// (task visibility is per-user).
type Watches = WatchSet<Who>;

/// One vikunja.v1 capability. `can_write` is frozen from the grant's
/// rights at handshake; `who` is the principal every REST call runs as.
struct VikunjaBridge {
    inner: Rc<Inner>,
    who: Who,
    can_write: bool,
    watches: Watches,
}

impl VikunjaBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        if self.can_write {
            Ok(())
        } else {
            Err(capnp::Error::failed(
                "vikunja.v1: this cap is read-only (grant lacks `write`)".into(),
            ))
        }
    }
}

impl vikunja_v1::Server for VikunjaBridge {
    fn list_tasks(
        &mut self,
        params: vikunja_v1::ListTasksParams,
        mut results: vikunja_v1::ListTasksResults,
    ) -> Promise<(), capnp::Error> {
        let (filter, search, sort_by, descending, page, page_size) = pry!((|| {
            let req = params.get()?.get_req()?;
            Ok::<_, capnp::Error>((
                req.get_filter()?.to_str()?.to_string(),
                req.get_search()?.to_str()?.to_string(),
                req.get_sort_by()?.to_str()?.to_string(),
                req.get_descending(),
                req.get_page().max(1),
                match req.get_page_size() {
                    0 => DEFAULT_PAGE_SIZE,
                    n => n,
                },
            ))
        })());
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let mut path = format!("/tasks?page={page}&per_page={page_size}");
            if !filter.is_empty() {
                path.push_str(&format!("&filter={}", urlencode(&filter)));
            }
            if !search.is_empty() {
                path.push_str(&format!("&s={}", urlencode(&search)));
            }
            if !sort_by.is_empty() {
                path.push_str(&format!(
                    "&sort_by={}&order_by={}",
                    urlencode(&sort_by),
                    if descending { "desc" } else { "asc" }
                ));
            }
            let resp = inner.call(&who, reqwest::Method::GET, &path, None).await?;
            let total_pages: u32 = resp
                .headers()
                .get("x-pagination-total-pages")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            let tasks: Vec<Value> = resp
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("vikunja tasks parse: {e}")))?;
            let mut out = results.get().init_resp();
            out.set_total_pages(total_pages);
            let mut list = out.init_tasks(tasks.len() as u32);
            for (i, t) in tasks.iter().enumerate() {
                write_task(t, list.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_task(
        &mut self,
        params: vikunja_v1::GetTaskParams,
        mut results: vikunja_v1::GetTaskResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(params.get()).get_id();
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let task = inner.get_json(&who, &format!("/tasks/{id}")).await?;
            write_task(&task, results.get().init_task());
            Ok(())
        })
    }

    fn list_projects(
        &mut self,
        _params: vikunja_v1::ListProjectsParams,
        mut results: vikunja_v1::ListProjectsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let projects = fetch_projects(&inner, &who).await?;
            let mut list = results.get().init_projects(projects.len() as u32);
            for (i, p) in projects.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_id(i64_of(p, "id"));
                b.set_title(str_of(p, "title"));
                b.set_description(str_of(p, "description"));
                b.set_is_archived(p["is_archived"].as_bool().unwrap_or(false));
            }
            Ok(())
        })
    }

    fn list_labels(
        &mut self,
        _params: vikunja_v1::ListLabelsParams,
        mut results: vikunja_v1::ListLabelsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let labels = fetch_labels(&inner, &who).await?;
            let mut list = results.get().init_labels(labels.len() as u32);
            for (i, l) in labels.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_id(i64_of(l, "id"));
                b.set_title(str_of(l, "title"));
                b.set_hex_color(str_of(l, "hex_color"));
            }
            Ok(())
        })
    }

    fn create_task(
        &mut self,
        params: vikunja_v1::CreateTaskParams,
        mut results: vikunja_v1::CreateTaskResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (project_id, title, description, due_date, priority, labels) = pry!((|| {
            let req = params.get()?.get_req()?;
            let lr = req.get_labels()?;
            let mut labels = Vec::with_capacity(lr.len() as usize);
            for i in 0..lr.len() {
                labels.push(lr.get(i)?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((
                req.get_project_id(),
                req.get_title()?.to_str()?.to_string(),
                req.get_description()?.to_str()?.to_string(),
                req.get_due_date(),
                req.get_priority(),
                labels,
            ))
        })());
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let project_id = if project_id != 0 {
                project_id
            } else {
                default_project(&inner, &who).await?
            };
            let body = json!({
                "title": title,
                "description": description,
                "due_date": format_rfc3339_millis(due_date),
                "priority": priority,
            });
            let task: Value = inner
                .call(
                    &who,
                    reqwest::Method::PUT,
                    &format!("/projects/{project_id}/tasks"),
                    Some(&body),
                )
                .await?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("vikunja create parse: {e}")))?;
            let id = i64_of(&task, "id");
            if !labels.is_empty() {
                set_labels(&inner, &who, id, &labels).await?;
            }
            // Re-read so the returned Task carries the labels.
            let task = inner.get_json(&who, &format!("/tasks/{id}")).await?;
            write_task(&task, results.get().init_task());
            Ok(())
        })
    }

    fn update_task(
        &mut self,
        params: vikunja_v1::UpdateTaskParams,
        mut results: vikunja_v1::UpdateTaskResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (id, title, description, done, due_date, priority, labels, mask) = pry!((|| {
            let req = params.get()?.get_req()?;
            let lr = req.get_labels()?;
            let mut labels = Vec::with_capacity(lr.len() as usize);
            for i in 0..lr.len() {
                labels.push(lr.get(i)?.to_str()?.to_string());
            }
            let mr = req.get_update_mask()?;
            let mut mask = Vec::with_capacity(mr.len() as usize);
            for i in 0..mr.len() {
                mask.push(mr.get(i)?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((
                req.get_id(),
                req.get_title()?.to_str()?.to_string(),
                req.get_description()?.to_str()?.to_string(),
                req.get_done(),
                req.get_due_date(),
                req.get_priority(),
                labels,
                mask,
            ))
        })());
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            // Vikunja's POST /tasks/{id} is a FULL REPLACE (verified:
            // omitted fields are zeroed). Read-merge-write keeps
            // unmasked fields genuinely untouched.
            let mut task = inner.get_json(&who, &format!("/tasks/{id}")).await?;
            let obj = task.as_object_mut().ok_or_else(|| {
                capnp::Error::failed("vikunja update: task is not an object".into())
            })?;
            let has = |k: &str| mask.iter().any(|m| m == k);
            if has("title") {
                obj.insert("title".into(), title.into());
            }
            if has("description") {
                obj.insert("description".into(), description.into());
            }
            if has("done") {
                obj.insert("done".into(), done.into());
            }
            if has("dueDate") {
                obj.insert("due_date".into(), format_rfc3339_millis(due_date).into());
            }
            if has("priority") {
                obj.insert("priority".into(), priority.into());
            }
            let body = Value::Object(obj.clone());
            inner
                .call(&who, reqwest::Method::POST, &format!("/tasks/{id}"), Some(&body))
                .await?;
            if has("labels") {
                set_labels(&inner, &who, id, &labels).await?;
            }
            let task = inner.get_json(&who, &format!("/tasks/{id}")).await?;
            write_task(&task, results.get().init_task());
            Ok(())
        })
    }

    fn delete_task(
        &mut self,
        params: vikunja_v1::DeleteTaskParams,
        _results: vikunja_v1::DeleteTaskResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let id = pry!(params.get()).get_id();
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            inner
                .call(&who, reqwest::Method::DELETE, &format!("/tasks/{id}"), None)
                .await?;
            Ok(())
        })
    }

    fn create_project(
        &mut self,
        params: vikunja_v1::CreateProjectParams,
        mut results: vikunja_v1::CreateProjectResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let title = pry!(pry!(pry!(params.get()).get_title()).to_str()).to_string();
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let body = json!({ "title": title });
            let p: Value = inner
                .call(&who, reqwest::Method::PUT, "/projects", Some(&body))
                .await?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("vikunja project parse: {e}")))?;
            let mut b = results.get().init_project();
            b.set_id(i64_of(&p, "id"));
            b.set_title(str_of(&p, "title"));
            b.set_description(str_of(&p, "description"));
            b.set_is_archived(p["is_archived"].as_bool().unwrap_or(false));
            Ok(())
        })
    }

    fn changes_since(
        &mut self,
        params: vikunja_v1::ChangesSinceParams,
        mut results: vikunja_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let inner = self.inner.clone();
        let who = self.who.clone();
        Promise::from_future(async move {
            let (changes, next) = fetch_changes(&inner, &who, since, limit).await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut b = list.reborrow().get(i as u32);
                    b.set_id(c.id);
                    b.set_kind(c.kind);
                    write_task(&c.task, b.init_task());
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: vikunja_v1::WatchParams,
        mut results: vikunja_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((req.get_since_millis(), hook))
        })());
        let scope = self.who.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, scope, cursor).await?;
            let watch_cap: vikunja_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved
/// Trigger and drops the watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl vikunja_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: vikunja_v1::watch::StopParams,
        _results: vikunja_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

// --- REST helpers (all JSON handled as serde_json::Value: the bridge
// only projects the fields vikunja.v1 exposes and never round-trips a
// hand-rolled struct through Vikunja's full-replace update) ---

fn i64_of(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap_or(0)
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

fn write_task(src: &Value, mut dest: vikunja_v1::task::Builder) {
    dest.set_id(i64_of(src, "id"));
    dest.set_project_id(i64_of(src, "project_id"));
    dest.set_title(str_of(src, "title"));
    dest.set_description(str_of(src, "description"));
    dest.set_done(src["done"].as_bool().unwrap_or(false));
    dest.set_done_at(parse_rfc3339_millis(str_of(src, "done_at")));
    dest.set_due_date(parse_rfc3339_millis(str_of(src, "due_date")));
    dest.set_priority(i64_of(src, "priority") as i32);
    dest.set_identifier(str_of(src, "identifier"));
    dest.set_created_at(parse_rfc3339_millis(str_of(src, "created")));
    dest.set_updated_at(parse_rfc3339_millis(str_of(src, "updated")));
    let labels: Vec<&str> = src["labels"]
        .as_array()
        .map(|a| a.iter().map(|l| str_of(l, "title")).collect())
        .unwrap_or_default();
    let mut lb = dest.init_labels(labels.len() as u32);
    for (i, l) in labels.iter().enumerate() {
        lb.set(i as u32, *l);
    }
}

async fn fetch_projects(inner: &Inner, who: &Who) -> Result<Vec<Value>, capnp::Error> {
    let v = inner.get_json(who, "/projects").await?;
    let mut projects = v.as_array().cloned().unwrap_or_default();
    projects.sort_by_key(|p| i64_of(p, "id"));
    Ok(projects)
}

/// projectId 0 -> the principal's first (lowest-id) project: their
/// auto-provisioned Inbox unless they deleted it.
async fn default_project(inner: &Inner, who: &Who) -> Result<i64, capnp::Error> {
    let projects = fetch_projects(inner, who).await?;
    projects
        .iter()
        .map(|p| i64_of(p, "id"))
        .next()
        .ok_or_else(|| capnp::Error::failed("vikunja: principal has no projects".into()))
}

async fn fetch_labels(inner: &Inner, who: &Who) -> Result<Vec<Value>, capnp::Error> {
    let v = inner.get_json(who, "/labels").await?;
    // GET /labels returns null (not []) when the user has none.
    Ok(v.as_array().cloned().unwrap_or_default())
}

/// Make the task's label set exactly `titles`: resolve each title to a
/// label id (creating missing labels), attach what's absent, detach
/// what's no longer wanted. Verified flow: labels attach by id via
/// PUT /tasks/{id}/labels, never by title.
async fn set_labels(
    inner: &Inner,
    who: &Who,
    task_id: i64,
    titles: &[String],
) -> Result<(), capnp::Error> {
    let existing = fetch_labels(inner, who).await?;
    let mut by_title: HashMap<String, i64> = existing
        .iter()
        .map(|l| (str_of(l, "title").to_string(), i64_of(l, "id")))
        .collect();

    let mut want_ids = Vec::with_capacity(titles.len());
    for t in titles {
        let id = match by_title.get(t) {
            Some(id) => *id,
            None => {
                let body = json!({ "title": t });
                let created: Value = inner
                    .call(who, reqwest::Method::PUT, "/labels", Some(&body))
                    .await?
                    .json()
                    .await
                    .map_err(|e| capnp::Error::failed(format!("vikunja label parse: {e}")))?;
                let id = i64_of(&created, "id");
                by_title.insert(t.clone(), id);
                id
            }
        };
        want_ids.push(id);
    }

    let task = inner.get_json(who, &format!("/tasks/{task_id}")).await?;
    let current_ids: Vec<i64> = task["labels"]
        .as_array()
        .map(|a| a.iter().map(|l| i64_of(l, "id")).collect())
        .unwrap_or_default();

    for id in &want_ids {
        if !current_ids.contains(id) {
            let body = json!({ "label_id": id });
            inner
                .call(
                    who,
                    reqwest::Method::PUT,
                    &format!("/tasks/{task_id}/labels"),
                    Some(&body),
                )
                .await?;
        }
    }
    for id in &current_ids {
        if !want_ids.contains(id) {
            inner
                .call(
                    who,
                    reqwest::Method::DELETE,
                    &format!("/tasks/{task_id}/labels/{id}"),
                    None,
                )
                .await?;
        }
    }
    Ok(())
}

// --- task list -> Change feed ---

struct ChangeData {
    id: i64,
    kind: vikunja_v1::EventKind,
    at: i64,
    task: Value,
}

/// Pure core of changesSince: keep tasks changed after `since`,
/// oldest-first, capped at `limit`; next cursor = max time KEPT (so a
/// truncated drain resumes losslessly). updated > created => Modified.
fn parse_changes(tasks: Vec<Value>, since: i64, limit: u32) -> (Vec<ChangeData>, i64) {
    let mut kept: Vec<ChangeData> = tasks
        .into_iter()
        .filter_map(|t| {
            let created = parse_rfc3339_millis(str_of(&t, "created"));
            let updated = parse_rfc3339_millis(str_of(&t, "updated"));
            let at = created.max(updated);
            if at <= since {
                return None;
            }
            let kind = if updated > created {
                vikunja_v1::EventKind::Modified
            } else {
                vikunja_v1::EventKind::Added
            };
            Some(ChangeData { id: i64_of(&t, "id"), kind, at, task: t })
        })
        .collect();
    kept.sort_by(|a, b| a.at.cmp(&b.at).then(a.id.cmp(&b.id)));
    kept.truncate(limit as usize);
    let next = kept.last().map(|c| c.at).unwrap_or(since);
    (kept, next)
}

/// Fetch task changes since `since` as the scope principal, newest
/// window first from the API, filtered client-side by the cursor.
async fn fetch_changes(
    inner: &Inner,
    who: &Who,
    since: i64,
    limit: u32,
) -> Result<(Vec<ChangeData>, i64), capnp::Error> {
    let path = format!("/tasks?sort_by=updated&order_by=desc&per_page={limit}");
    let tasks: Vec<Value> = inner
        .call(who, reqwest::Method::GET, &path, None)
        .await?
        .json()
        .await
        .map_err(|e| capnp::Error::failed(format!("vikunja changes parse: {e}")))?;
    Ok(parse_changes(tasks, since, limit))
}

/// Whether a grant's rights allow mutation. "owner" (the supervisor's
/// owner-session grant) implies write.
fn rights_allow_write<S: AsRef<str>>(rights: &[S]) -> bool {
    rights.iter().any(|r| r.as_ref() == "write" || r.as_ref() == "owner")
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

const ANON_USER: &str = "anonymous";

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

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed from ctx.restored at the next handshake. The poller
        // probes the task list as the watch's principal and fires on a
        // cursor advance.
        let watches: Watches =
            WatchSet::load("vikunja.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |scope: Who, cursor| {
                    let inner = inner.clone();
                    async move {
                        let (changes, next) =
                            fetch_changes(&inner, &scope, cursor, CHANGES_LIMIT)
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
                    let who = Who {
                        principal: if ctx.principal.username.is_empty() {
                            ANON_USER.to_string()
                        } else {
                            ctx.principal.username.clone()
                        },
                        display_name: ctx.principal.display_name.clone(),
                    };
                    let can_write = rights_allow_write(&ctx.rights);

                    watches.rearm(&mut ctx.restored);

                    let bridge = VikunjaBridge {
                        inner: inner.clone(),
                        who,
                        can_write,
                        watches: watches.clone(),
                    };
                    let cap: vikunja_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add_with_schema(
                            "vikunja.v1",
                            cap.into_client_hook(),
                            <vikunja_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                            VIKUNJA_V1_SCHEMA.to_vec(),
                        ))
                })
            })
        };
        tracing::info!("vikunja-bridge: ready");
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

    fn task(id: i64, created: &str, updated: &str) -> Value {
        json!({"id": id, "created": created, "updated": updated})
    }

    #[test]
    fn parse_changes_filters_orders_classifies_and_truncates() {
        let tasks = vec![
            task(3, "2026-01-01T00:00:10Z", "2026-01-01T00:00:30Z"), // modified @30s
            task(2, "2026-01-01T00:00:20Z", "2026-01-01T00:00:20Z"), // added @20s
            task(1, "2026-01-01T00:00:05Z", "2026-01-01T00:00:05Z"), // too old
        ];
        let since = parse_rfc3339_millis("2026-01-01T00:00:15Z");
        let (changes, next) = parse_changes(tasks, since, CHANGES_LIMIT);
        assert_eq!(changes.iter().map(|c| c.id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(changes[0].kind, vikunja_v1::EventKind::Added);
        assert_eq!(changes[1].kind, vikunja_v1::EventKind::Modified);
        assert_eq!(next, parse_rfc3339_millis("2026-01-01T00:00:30Z"));
        // Truncation advances the cursor only to the last KEPT event.
        let tasks = vec![
            task(1, "2026-01-01T00:00:10Z", "2026-01-01T00:00:10Z"),
            task(2, "2026-01-01T00:00:20Z", "2026-01-01T00:00:20Z"),
            task(3, "2026-01-01T00:00:30Z", "2026-01-01T00:00:30Z"),
        ];
        let (changes, next) = parse_changes(tasks, 0, 2);
        assert_eq!(changes.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(next, parse_rfc3339_millis("2026-01-01T00:00:20Z"));
        // Nothing newer -> cursor held.
        let (none, n2) = parse_changes(vec![], next, CHANGES_LIMIT);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    #[test]
    fn rights_allow_write_needs_write_or_owner() {
        assert!(rights_allow_write(&["write"]));
        assert!(rights_allow_write(&["owner"]));
        assert!(!rights_allow_write(&["read"]));
        assert!(!rights_allow_write::<&str>(&[]));
        assert!(!rights_allow_write(&["writer", "read-write"]));
    }

    #[test]
    fn task_projection_maps_fields_and_null_labels() {
        let src = json!({
            "id": 7, "project_id": 1, "title": "t", "description": "d",
            "done": true, "done_at": "2026-07-14T05:12:57.799177056Z",
            "due_date": "0001-01-01T00:00:00Z", "priority": 3,
            "identifier": "#7", "labels": null,
            "created": "2026-07-14T05:12:57Z", "updated": "2026-07-14T05:13:57Z",
        });
        let mut msg = capnp::message::Builder::new_default();
        let mut b = msg.init_root::<vikunja_v1::task::Builder>();
        write_task(&src, b.reborrow());
        let r = b.into_reader();
        assert_eq!(r.get_id(), 7);
        assert!(r.get_done());
        assert_eq!(r.get_due_date(), 0); // unset maps to 0
        assert_eq!(r.get_priority(), 3);
        assert_eq!(r.get_labels().unwrap().len(), 0); // null tolerated
        assert!(r.get_done_at() > 0);
    }
}
