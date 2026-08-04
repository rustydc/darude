// Mealie bridge — capnp-rpc <-> Mealie REST.
//
// Trust posture (single-account-per-grain via a held Bearer token):
// Mealie has no proxy-trust hook like the patched memos/miniflux, and
// its Python image isn't rebuilt from source here, so this bridge holds
// the credential instead of stamping an identity header. It mints a
// Bearer token at boot by logging in as the household account
// (MEALIE_USERNAME / MEALIE_PASSWORD, set by start.sh), caches it, and
// re-logs-in on a 401. So this bridge's job is:
//
//   serve session.sock for capnp mealie.v1, and call Mealie's REST API
//   as the one household account on behalf of every cap-holder.
//
// Grain-per-household: the grain is ONE Mealie instance / household, so
// every cap-holder (you, your partner, a bound agent) operates on the
// same shopping lists — the shared-grocery-list shape. The only per-cap
// authority is the read/write split (`can_write`), taken from the
// grant's rights and enforced here.
//
// HTTP UI traffic doesn't pass through this bridge: the manifest
// declares the Mealie port, so the platform bridges http.sock straight
// to Mealie's web UI. The bridge only speaks loopback REST (no_proxy).

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod mealie_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/mealie_v1_capnp.rs"));
}
use mealie_v1_capnp::mealie_v1;
const MEALIE_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mealie-v1.schema.bin"));
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use futures::lock::Mutex;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Duration;

const DEFAULT_BASE: &str = "http://127.0.0.1:9000";
// Mealie's well-known first-run admin (changeable in start.sh / env).
const DEFAULT_USER: &str = "admin";
const DEFAULT_PASSWORD: &str = "MyPassword";
const DEFAULT_PER_PAGE: u32 = 50;
/// How often the durable-watch poller checks the household's items while
/// the grain is awake (a grocery list moves at human speed; loopback poll
/// is cheap).
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Max items returned per changesSince, and the server-side window the
/// probe fetches per poll.
const CHANGES_LIMIT: u32 = 100;

struct Inner {
    http: reqwest::Client,
    base: String,
    username: String,
    password: String,
    // Cached Bearer token; minted lazily, cleared + re-minted on 401.
    token: Mutex<Option<String>>,
}

impl Inner {
    fn new() -> Result<Self> {
        // no_proxy(): the bridge talks to Mealie on loopback. Only
        // Mealie's *own* fetcher (recipe scraping) should see HTTPS_PROXY,
        // never us.
        let http = reqwest::Client::builder().no_proxy().build()?;
        let base = std::env::var("MEALIE_BASE").unwrap_or_else(|_| DEFAULT_BASE.to_string());
        let username =
            std::env::var("MEALIE_USERNAME").unwrap_or_else(|_| DEFAULT_USER.to_string());
        let password =
            std::env::var("MEALIE_PASSWORD").unwrap_or_else(|_| DEFAULT_PASSWORD.to_string());
        Ok(Self {
            http,
            base,
            username,
            password,
            token: Mutex::new(None),
        })
    }

    /// Exchange the household credentials for a Bearer token via
    /// Mealie's OAuth2 password endpoint.
    async fn login(&self) -> Result<String, capnp::Error> {
        let resp = self
            .http
            .post(format!("{}/api/auth/token", self.base))
            .form(&[
                ("username", self.username.as_str()),
                ("password", self.password.as_str()),
            ])
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("mealie login: {e}")))?;
        let tok: WireToken = resp
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("mealie login parse: {e}")))?;
        Ok(tok.access_token)
    }

    /// Cached token, minting one on first use.
    async fn token(&self) -> Result<String, capnp::Error> {
        let mut guard = self.token.lock().await;
        if let Some(t) = guard.as_ref() {
            return Ok(t.clone());
        }
        let t = self.login().await?;
        *guard = Some(t.clone());
        Ok(t)
    }

    async fn invalidate(&self) {
        *self.token.lock().await = None;
    }

    /// One authenticated request to Mealie, with a single re-auth retry
    /// if the cached token has expired (401). `body` is an optional JSON
    /// payload. Returns the success Response (status checked).
    async fn exec(
        &self,
        method: Method,
        url: &str,
        body: Option<&serde_json::Value>,
        ctx: &str,
    ) -> Result<reqwest::Response, capnp::Error> {
        let mut last_err: Option<capnp::Error> = None;
        for attempt in 0..2 {
            let token = self.token().await?;
            let mut rb = self.http.request(method.clone(), url).bearer_auth(&token);
            if let Some(b) = body {
                rb = rb.json(b);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("mealie {ctx}: {e}")))?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                // Token likely expired — drop it and log in again once.
                self.invalidate().await;
                last_err = Some(capnp::Error::failed(format!("mealie {ctx}: 401")));
                continue;
            }
            return resp
                .error_for_status()
                .map_err(|e| capnp::Error::failed(format!("mealie {ctx}: {e}")));
        }
        Err(last_err.unwrap_or_else(|| capnp::Error::failed(format!("mealie {ctx}: auth failed"))))
    }

    async fn exec_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        url: &str,
        body: Option<&serde_json::Value>,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        self.exec(method, url, body, ctx)
            .await?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("mealie {ctx} parse: {e}")))
    }
}

/// One mealie.v1 capability. `can_write` is derived from the grant's
/// rights and frozen at session-handshake time: a read-only cap can
/// list/get/search but not mutate.
struct MealieBridge {
    inner: Rc<Inner>,
    can_write: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop. The grain is one household account (no per-principal identity to
/// carry), so the scope is just the optional list filter.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    /// Narrow the probe to one shopping list ("" = any list).
    #[serde(default)]
    list_id: String,
}

impl MealieBridge {
    fn lists_url(&self) -> String {
        format!("{}/api/households/shopping/lists", self.inner.base)
    }
    fn items_url(&self) -> String {
        format!("{}/api/households/shopping/items", self.inner.base)
    }
    /// Reject a mutating call made through a read-only cap.
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("mealie", "write", self.can_write)
    }
}

impl mealie_v1::Server for MealieBridge {
    fn list_lists(
        &mut self,
        _params: mealie_v1::ListListsParams,
        mut results: mealie_v1::ListListsResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let url = format!("{}?perPage=100", self.lists_url());
        Promise::from_future(async move {
            let resp: WirePage<WireList> = inner
                .exec_json(Method::GET, &url, None, "listLists")
                .await?;
            let mut out = results.get().init_lists(resp.items.len() as u32);
            for (i, l) in resp.items.iter().enumerate() {
                write_list(l, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_list(
        &mut self,
        params: mealie_v1::GetListParams,
        mut results: mealie_v1::GetListResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = format!("{}/{id}", self.lists_url());
        Promise::from_future(async move {
            let list: WireList = inner.exec_json(Method::GET, &url, None, "getList").await?;
            write_list(&list, results.get().init_list());
            Ok(())
        })
    }

    fn create_list(
        &mut self,
        params: mealie_v1::CreateListParams,
        mut results: mealie_v1::CreateListResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = self.lists_url();
        Promise::from_future(async move {
            let body = serde_json::json!({ "name": name });
            let list: WireList = inner
                .exec_json(Method::POST, &url, Some(&body), "createList")
                .await?;
            write_list(&list, results.get().init_list());
            Ok(())
        })
    }

    fn delete_list(
        &mut self,
        params: mealie_v1::DeleteListParams,
        _results: mealie_v1::DeleteListResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = format!("{}/{id}", self.lists_url());
        Promise::from_future(async move {
            inner.exec(Method::DELETE, &url, None, "deleteList").await?;
            Ok(())
        })
    }

    fn add_item(
        &mut self,
        params: mealie_v1::AddItemParams,
        mut results: mealie_v1::AddItemResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let list_id = pry!(pry!(req.get_list_id()).to_str()).to_string();
        let note = pry!(pry!(req.get_note()).to_str()).to_string();
        let quantity = req.get_quantity();
        let label_id = pry!(pry!(req.get_label_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = self.items_url();
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("shoppingListId".into(), list_id.into());
            body.insert("note".into(), note.into());
            body.insert("isFood".into(), false.into());
            body.insert(
                "quantity".into(),
                serde_json::json!(if quantity > 0.0 { quantity } else { 1.0 }),
            );
            if !label_id.is_empty() {
                body.insert("labelId".into(), label_id.into());
            }
            let coll: WireItemsCollection = inner
                .exec_json(
                    Method::POST,
                    &url,
                    Some(&serde_json::Value::Object(body)),
                    "addItem",
                )
                .await?;
            let item = coll
                .first()
                .ok_or_else(|| capnp::Error::failed("mealie addItem: no item returned".into()))?;
            write_item(&item, results.get().init_item());
            Ok(())
        })
    }

    fn update_item(
        &mut self,
        params: mealie_v1::UpdateItemParams,
        mut results: mealie_v1::UpdateItemResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let id = pry!(pry!(req.get_id()).to_str()).to_string();
        let note = pry!(pry!(req.get_note()).to_str()).to_string();
        let quantity = req.get_quantity();
        let checked = req.get_checked();
        let position = req.get_position();
        let label_id = pry!(pry!(req.get_label_id()).to_str()).to_string();
        let mask_reader = pry!(req.get_update_mask());
        let mut mask = Vec::with_capacity(mask_reader.len() as usize);
        for i in 0..mask_reader.len() {
            mask.push(pry!(pry!(mask_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let url = format!("{}/{id}", self.items_url());
        Promise::from_future(async move {
            let item = update_item_rmw(
                &inner,
                &url,
                &mask,
                &note,
                quantity,
                checked,
                position,
                &label_id,
                "updateItem",
            )
            .await?;
            write_item(&item, results.get().init_item());
            Ok(())
        })
    }

    fn set_item_checked(
        &mut self,
        params: mealie_v1::SetItemCheckedParams,
        mut results: mealie_v1::SetItemCheckedResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let id = pry!(pry!(p.get_id()).to_str()).to_string();
        let checked = p.get_checked();
        let inner = self.inner.clone();
        let url = format!("{}/{id}", self.items_url());
        Promise::from_future(async move {
            let mask = vec!["checked".to_string()];
            let item = update_item_rmw(
                &inner,
                &url,
                &mask,
                "",
                0.0,
                checked,
                0,
                "",
                "setItemChecked",
            )
            .await?;
            write_item(&item, results.get().init_item());
            Ok(())
        })
    }

    fn delete_item(
        &mut self,
        params: mealie_v1::DeleteItemParams,
        _results: mealie_v1::DeleteItemResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = format!("{}/{id}", self.items_url());
        Promise::from_future(async move {
            inner.exec(Method::DELETE, &url, None, "deleteItem").await?;
            Ok(())
        })
    }

    fn add_recipe_to_list(
        &mut self,
        params: mealie_v1::AddRecipeToListParams,
        mut results: mealie_v1::AddRecipeToListResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let list_id = pry!(pry!(req.get_list_id()).to_str()).to_string();
        let recipe_id = pry!(pry!(req.get_recipe_id()).to_str()).to_string();
        let scale = req.get_scale();
        let inner = self.inner.clone();
        let url = format!("{}/{list_id}/recipe/{recipe_id}", self.lists_url());
        Promise::from_future(async move {
            let body = serde_json::json!({
                "recipeIncrementQuantity": if scale > 0.0 { scale } else { 1.0 },
            });
            let list: WireList = inner
                .exec_json(Method::POST, &url, Some(&body), "addRecipeToList")
                .await?;
            write_list(&list, results.get().init_list());
            Ok(())
        })
    }

    fn search_recipes(
        &mut self,
        params: mealie_v1::SearchRecipesParams,
        mut results: mealie_v1::SearchRecipesResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let search = pry!(pry!(req.get_search()).to_str()).to_string();
        let page = match req.get_page() {
            0 => 1,
            n => n,
        };
        let per_page = match req.get_per_page() {
            0 => DEFAULT_PER_PAGE,
            n => n,
        };
        let inner = self.inner.clone();
        let base = inner.base.clone();
        Promise::from_future(async move {
            let mut url = format!("{base}/api/recipes?page={page}&perPage={per_page}");
            if !search.is_empty() {
                url.push_str(&format!("&search={}", urlencode(&search)));
            }
            let resp: WirePage<WireRecipe> = inner
                .exec_json(Method::GET, &url, None, "searchRecipes")
                .await?;
            let mut out = results.get().init_resp();
            let mut recipes = out.reborrow().init_recipes(resp.items.len() as u32);
            for (i, r) in resp.items.iter().enumerate() {
                write_recipe(r, recipes.reborrow().get(i as u32));
            }
            out.set_page(page);
            out.set_total(resp.total);
            Ok(())
        })
    }

    fn get_recipe(
        &mut self,
        params: mealie_v1::GetRecipeParams,
        mut results: mealie_v1::GetRecipeResults,
    ) -> Promise<(), capnp::Error> {
        let slug = pry!(pry!(pry!(params.get()).get_slug()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = format!("{}/api/recipes/{slug}", inner.base);
        Promise::from_future(async move {
            let recipe: WireRecipe = inner
                .exec_json(Method::GET, &url, None, "getRecipe")
                .await?;
            write_recipe(&recipe, results.get().init_recipe());
            Ok(())
        })
    }

    fn import_recipe_url(
        &mut self,
        params: mealie_v1::ImportRecipeUrlParams,
        mut results: mealie_v1::ImportRecipeUrlResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let recipe_url = pry!(pry!(pry!(params.get()).get_url()).to_str()).to_string();
        let inner = self.inner.clone();
        let url = format!("{}/api/recipes/create/url", inner.base);
        Promise::from_future(async move {
            let body = serde_json::json!({ "url": recipe_url, "includeTags": false });
            // Mealie returns the created recipe's slug as a bare JSON string.
            let slug: String = inner
                .exec_json(Method::POST, &url, Some(&body), "importRecipeUrl")
                .await?;
            results.get().set_slug(&slug);
            Ok(())
        })
    }

    fn subscribe(
        &mut self,
        _params: mealie_v1::SubscribeParams,
        _results: mealie_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::unimplemented(
            "mealie.v1 subscribe: live tier not implemented; use watch (durable)".into(),
        ))
    }

    fn changes_since(
        &mut self,
        params: mealie_v1::ChangesSinceParams,
        mut results: mealie_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let list_id = pry!(pry!(req.get_list_id()).to_str()).to_string();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (items, next) = fetch_changes(&inner, &list_id, since, limit).await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(items.len() as u32);
                for (i, it) in items.iter().enumerate() {
                    write_item_change(it, list.reborrow().get(i as u32));
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: mealie_v1::WatchParams,
        mut results: mealie_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, list_id, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let since = req.get_since_millis();
            let list_id = req.get_list_id()?.to_str()?.to_string();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, list_id, hook))
        })());
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches
                .register(notify_hook, WatchScope { list_id }, cursor)
                .await?;
            let watch_cap: mealie_v1::watch::Client =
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

impl mealie_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: mealie_v1::watch::StopParams,
        _results: mealie_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Pure core of changesSince: keep items whose `updateAt` is after `since`
/// (and on `list_id` when set), oldest-first, capped at `limit`, and
/// compute the next cursor (max updateAt of the returned page, or `since`
/// when nothing is newer). Mealie orders the window server-side at its own
/// precision; this re-filters at millis precision client-side — delivery
/// stays at-least-once. Truncating to `limit` keeps the cursor at the last
/// RETURNED item, so the remainder drains on the next call. Deletions are
/// invisible here (the row just vanishes; the live `subscribe` tier would
/// be needed for those).
fn parse_changes(
    items: Vec<WireItem>,
    since: i64,
    list_id: &str,
    limit: usize,
) -> (Vec<WireItem>, i64) {
    let mut kept: Vec<WireItem> = items
        .into_iter()
        .filter(|it| {
            (list_id.is_empty() || it.shopping_list_id == list_id) && item_changed_at(it) > since
        })
        .collect();
    kept.sort_by_key(item_changed_at);
    kept.truncate(limit);
    let next = kept.last().map(item_changed_at).unwrap_or(since);
    (kept, next)
}

/// Fetch the household's most-recently-updated items and reduce them to
/// the changes past `since`. One cross-list call: Mealie's items endpoint
/// pages over EVERY list in the household, so a single window ordered by
/// update_at covers both the one-list and all-lists scopes (the list
/// filter is applied client-side in parse_changes). Same authenticated
/// path addItem/updateItem already use, just GET.
async fn fetch_changes(
    inner: &Inner,
    list_id: &str,
    since: i64,
    limit: u32,
) -> Result<(Vec<WireItem>, i64), capnp::Error> {
    let url = format!(
        "{}/api/households/shopping/items?perPage={CHANGES_LIMIT}&orderBy=update_at&orderDirection=desc",
        inner.base
    );
    let resp: WirePage<WireItem> = inner
        .exec_json(Method::GET, &url, None, "changesSince")
        .await?;
    Ok(parse_changes(resp.items, since, list_id, limit as usize))
}

/// An item's change time: `updateAt` as unix millis (0 when absent).
fn item_changed_at(it: &WireItem) -> i64 {
    parse_rfc3339_millis(it.update_at.as_deref().unwrap_or(""))
}

/// Read-modify-write one shopping-list item: GET the current row, apply
/// the masked fields onto the raw JSON (so Mealie's required-field
/// validation is satisfied without the caller round-tripping a full
/// item), PUT it back, and return the resulting item.
#[allow(clippy::too_many_arguments)]
async fn update_item_rmw(
    inner: &Rc<Inner>,
    url: &str,
    mask: &[String],
    note: &str,
    quantity: f64,
    checked: bool,
    position: i32,
    label_id: &str,
    ctx: &str,
) -> Result<WireItem, capnp::Error> {
    if mask.is_empty() {
        // No-op: just return the current item.
        return inner.exec_json(Method::GET, url, None, ctx).await;
    }
    let mut obj: serde_json::Value = inner.exec_json(Method::GET, url, None, ctx).await?;
    let map = obj
        .as_object_mut()
        .ok_or_else(|| capnp::Error::failed(format!("mealie {ctx}: item not an object")))?;
    for field in mask {
        match field.as_str() {
            "note" => {
                map.insert("note".into(), note.into());
            }
            "quantity" => {
                map.insert("quantity".into(), serde_json::json!(quantity));
            }
            "checked" => {
                map.insert("checked".into(), checked.into());
            }
            "position" => {
                map.insert("position".into(), serde_json::json!(position.max(0)));
            }
            "label" => {
                if label_id.is_empty() {
                    map.insert("labelId".into(), serde_json::Value::Null);
                } else {
                    map.insert("labelId".into(), label_id.into());
                }
            }
            _ => {}
        }
    }
    let coll: WireItemsCollection = inner.exec_json(Method::PUT, url, Some(&obj), ctx).await?;
    coll.first()
        .ok_or_else(|| capnp::Error::failed(format!("mealie {ctx}: no item returned")))
}

// === Wire types (Mealie JSON) ===

#[derive(Deserialize)]
struct WireToken {
    access_token: String,
}

/// Mealie's pagination envelope: `{ items, page, total, ... }`.
#[derive(Deserialize, Default)]
struct WirePage<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
    #[serde(default)]
    total: u32,
}

#[derive(Deserialize, Default)]
struct WireList {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    // ShoppingListOut uses `listItems`; tolerate `items` too.
    #[serde(default, alias = "items", rename = "listItems")]
    list_items: Vec<WireItem>,
}

#[derive(Deserialize, Default)]
struct WireNamed {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
struct WireItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    quantity: f64,
    #[serde(default)]
    unit: Option<WireNamed>,
    #[serde(default)]
    food: Option<WireNamed>,
    #[serde(default, rename = "isFood")]
    is_food: bool,
    #[serde(default)]
    checked: bool,
    #[serde(default)]
    position: i64,
    #[serde(default)]
    label: Option<WireNamed>,
    #[serde(default)]
    display: String,
    // Change-feed fields (changesSince / watch): the owning list and the
    // last-update timestamp Mealie stamps on every row. `updateAt` is
    // Option because Mealie's schema declares it nullable.
    #[serde(default, rename = "shoppingListId")]
    shopping_list_id: String,
    #[serde(default, rename = "updateAt")]
    update_at: Option<String>,
}

/// Mealie's item write responses: `{ createdItems, updatedItems, deletedItems }`.
#[derive(Deserialize, Default)]
struct WireItemsCollection {
    #[serde(default, rename = "createdItems")]
    created_items: Vec<WireItem>,
    #[serde(default, rename = "updatedItems")]
    updated_items: Vec<WireItem>,
}

impl WireItemsCollection {
    /// The item a create/update touched: prefer updated, else created.
    fn first(self) -> Option<WireItem> {
        self.updated_items
            .into_iter()
            .next()
            .or_else(|| self.created_items.into_iter().next())
    }
}

#[derive(Deserialize, Default)]
struct WireRecipe {
    #[serde(default)]
    id: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    name: String,
    // Option, not String: Mealie sends EXPLICIT nulls for unset recipe
    // fields (`"totalTime": null` on any recipe without a time), and
    // `#[serde(default)]` only covers absent keys — a bare String here
    // fails the whole searchRecipes/getRecipe parse on such recipes.
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "totalTime")]
    total_time: Option<String>,
    #[serde(default, rename = "recipeYield")]
    recipe_yield: Option<String>,
}

// === Wire -> capnp writers ===

fn write_list(src: &WireList, mut dest: mealie_v1::shopping_list::Builder) {
    dest.set_id(&src.id);
    dest.set_name(&src.name);
    let mut items = dest.init_items(src.list_items.len() as u32);
    for (i, it) in src.list_items.iter().enumerate() {
        write_item(it, items.reborrow().get(i as u32));
    }
}

fn write_item(src: &WireItem, mut dest: mealie_v1::item::Builder) {
    dest.set_id(&src.id);
    dest.set_note(&src.note);
    dest.set_quantity(src.quantity);
    dest.set_unit(src.unit.as_ref().map(|u| u.name.as_str()).unwrap_or(""));
    dest.set_food(src.food.as_ref().map(|f| f.name.as_str()).unwrap_or(""));
    dest.set_is_food(src.is_food);
    dest.set_checked(src.checked);
    dest.set_position(src.position.max(0) as u32);
    dest.set_label(src.label.as_ref().map(|l| l.name.as_str()).unwrap_or(""));
    dest.set_display(&src.display);
}

fn write_item_change(src: &WireItem, mut dest: mealie_v1::item_change::Builder) {
    dest.set_list_id(&src.shopping_list_id);
    dest.set_item_id(&src.id);
    dest.set_note(&src.note);
    dest.set_quantity(src.quantity);
    dest.set_checked(src.checked);
    dest.set_at(item_changed_at(src));
}

fn write_recipe(src: &WireRecipe, mut dest: mealie_v1::recipe::Builder) {
    dest.set_id(&src.id);
    dest.set_slug(&src.slug);
    dest.set_name(&src.name);
    dest.set_description(src.description.as_deref().unwrap_or(""));
    dest.set_total_time(src.total_time.as_deref().unwrap_or(""));
    dest.set_recipe_yield(src.recipe_yield.as_deref().unwrap_or(""));
}

/// Parse an RFC3339-ish timestamp to unix millis. Reads the leading
/// `YYYY-MM-DDTHH:MM:SS` as civil-UTC fields (any fractional seconds and
/// trailing zone offset are ignored — same approximation the
/// miniflux/memos bridges make; good enough for change-cursor ordering).
/// Too-short or sentinel values map to 0.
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

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. The poller probes the
        // household's items window and fires on a cursor advance, tagging
        // the payload with the watch's list filter when it has one. (The
        // bridge polls only while awake — see the schema note on `watch`.)
        let watches: Watches =
            WatchSet::load("mealie.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let (items, next) =
                            fetch_changes(&inner, &scope.list_id, cursor, CHANGES_LIMIT)
                                .await
                                .map_err(|e| anyhow!("{e}"))?;
                        Ok((!items.is_empty() && next > cursor).then(|| {
                            let hit = Hit::cursor(next);
                            if scope.list_id.is_empty() {
                                hit
                            } else {
                                hit.with_extra("listId", &scope.list_id)
                            }
                        }))
                    }
                },
            ));
        }

        let factory: darude_runtime::sessions::SessionFactory = {
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let inner = inner.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    // Mutating methods require an explicit `write` right;
                    // a `read`-only cap gets a read-only view. "owner"
                    // (the supervisor's owner-session grant) implies write.
                    let can_write = rights::allow_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2). Bind each back to its watch.
                    // PULL-FIRST re-arm (docs/self-discovery.md step 5):
                    // re-derive each saved token's durable Trigger via
                    // Self.restore. The pushed `restored` re-vend below
                    // stays as the fallback until every consumer is
                    // migrated and the push arm is deleted.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        watches.rearm_from_self(&sc).await;
                    }
                    watches.rearm(&mut ctx.restored);

                    let bridge = MealieBridge {
                        inner: inner.clone(),
                        can_write,
                        watches: watches.clone(),
                    };
                    let cap: mealie_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "mealie.v1",
                        cap.into_client_hook(),
                        <mealie_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        MEALIE_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tracing::info!("mealie-bridge: ready");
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

    fn item(id: &str, list: &str, update_at: &str) -> WireItem {
        WireItem {
            id: id.into(),
            shopping_list_id: list.into(),
            update_at: Some(update_at.into()),
            ..Default::default()
        }
    }

    fn sample() -> Vec<WireItem> {
        vec![
            item("c", "l1", "2024-01-01T00:00:30"),
            item("a", "l1", "2024-01-01T00:00:05"), // at cursor boundary: excluded
            item("b", "l2", "2024-01-01T00:00:20"),
        ]
    }

    #[test]
    fn parse_changes_filters_orders_and_cursors() {
        let since = parse_rfc3339_millis("2024-01-01T00:00:05");
        let (changes, next) = parse_changes(sample(), since, "", 100);
        let ids: Vec<&str> = changes.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]); // oldest-first, boundary excluded
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:30"));
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(vec![], next, "", 100);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }

    #[test]
    fn parse_changes_scopes_to_one_list() {
        let (changes, next) = parse_changes(sample(), 0, "l2", 100);
        let ids: Vec<&str> = changes.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b"]);
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:20"));
    }

    #[test]
    fn parse_changes_truncation_holds_cursor_at_last_returned() {
        // limit=1 returns only the oldest change; the cursor stays there
        // so the next drain picks up the rest (lossless).
        let since = parse_rfc3339_millis("2024-01-01T00:00:05");
        let (changes, next) = parse_changes(sample(), since, "", 1);
        let ids: Vec<&str> = changes.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b"]);
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:20"));
        // Items with no updateAt parse to 0 and never pass a real cursor.
        let bare = vec![WireItem::default()];
        let (none, n2) = parse_changes(bare, since, "", 100);
        assert!(none.is_empty());
        assert_eq!(n2, since);
    }
}
