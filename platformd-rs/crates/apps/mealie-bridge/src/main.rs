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
pub mod mealie_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/mealie_v1_capnp.rs"));
}
use mealie_v1_capnp::mealie_v1;
const MEALIE_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mealie-v1.schema.bin"));
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use futures::lock::Mutex;
use reqwest::Method;
use serde::Deserialize;
use std::rc::Rc;

const DEFAULT_BASE: &str = "http://127.0.0.1:9000";
// Mealie's well-known first-run admin (changeable in start.sh / env).
const DEFAULT_USER: &str = "changeme@example.com";
const DEFAULT_PASSWORD: &str = "MyPassword";
const DEFAULT_PER_PAGE: u32 = 50;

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
        if self.can_write {
            None
        } else {
            Some(capnp::Error::failed(
                "mealie: read-only cap — this method needs the `write` right".into(),
            ))
        }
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
            "mealie.v1 subscribe: not implemented yet (Mealie has no push; polling TBD)".into(),
        ))
    }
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
    #[serde(default)]
    description: String,
    #[serde(default, rename = "totalTime")]
    total_time: String,
    #[serde(default, rename = "recipeYield")]
    recipe_yield: String,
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

fn write_recipe(src: &WireRecipe, mut dest: mealie_v1::recipe::Builder) {
    dest.set_id(&src.id);
    dest.set_slug(&src.slug);
    dest.set_name(&src.name);
    dest.set_description(&src.description);
    dest.set_total_time(&src.total_time);
    dest.set_recipe_yield(&src.recipe_yield);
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
                    // Mutating methods require an explicit `write` right;
                    // a `read`-only cap gets a read-only view. "owner"
                    // (the supervisor's owner-session grant) implies write.
                    let can_write = ctx.rights.iter().any(|r| r == "write" || r == "owner");
                    let bridge = MealieBridge {
                        inner: inner.clone(),
                        can_write,
                    };
                    let cap: mealie_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "mealie.v1",
                        cap.into_client_hook(),
                        <mealie_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        MEALIE_V1_SCHEMA.to_vec(),
                    ))
                })
            });
        tracing::info!("mealie-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
