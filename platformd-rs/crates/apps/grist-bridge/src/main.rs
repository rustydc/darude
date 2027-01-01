// Grist bridge — capnp-rpc <-> Grist REST.
//
// Runs alongside grist-core inside a grain-per-doc deployment.
// One grain = one Grist instance = one doc. The doc id is set by
// start.sh (created on first launch, persisted to a state file)
// and threaded in via DARUDE_GRIST_DOC_ID.
//
// Auth: grist runs with GRIST_FORWARD_AUTH_HEADER=X-Darude-Username
// — the same header platformd's HTTP proxy already stamps on every
// UI request. The bridge sets it from the session principal on
// every outbound REST call. Grist auto-provisions the user on
// first sight (forward-auth mode is built for proxies like
// Authelia / oauth2-proxy that do exactly this) and stamps every
// user-action with that identity. Trust boundary: the bridge for
// REST, the platform proxy for UI traffic.
//
// Value encoding: cells go on the wire as JSON text per the
// schema's Field.valueJson. We don't try to type them on this
// side — Grist's REST already speaks JSON for fields, and the
// agent on the other end is comfortable with raw values.
//
// Outbound tool socket (Phase 1 of the Grist-as-tool-surface
// design, docs/grist-tool-surface.md): besides *serving* grist.v1
// inbound, the bridge also lets Grist *call out* to the grain's
// tool caps. A `=CALL("web.fetch.v1","fetch",{...})` formula reaches
// the Grist data engine, which (having no network of its own) hands
// the request to the Node doc-worker, which forwards it over a Unix
// socket (DARUDE_GRIST_TOOL_SOCK) to us. We dispatch it generically
// against the caps in the session `requires` set using the same
// `darude_runtime::introspect` machinery code-exec uses — no
// per-method marshalling. Every call still flows through the broker
// membrane (audit + sever), so formula tool use is attributed and
// revocable like any other cap call.

use anyhow::{anyhow, Context as _, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod grist_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/grist_v1_capnp.rs"));
}
use grist_v1_capnp::grist_v1;
const GRIST_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/grist-v1.schema.bin"));
use darude_runtime::introspect::{self, InterfaceInfo, SchemaCache, Value};
use darude_runtime::json_value::{json_to_value, value_to_json};
use darude_runtime::sessions::{SessionContext, SessionProvides};
use darude_runtime::tool_names::{interface_label, HandleAllocator};
use darude_runtime::watch::{Hit, WatchSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

const GRIST_BASE: &str = "http://127.0.0.1:8484";
const AUTH_HEADER: &str = "X-Darude-Username";
const ANON_USER: &str = "anonymous";
/// How often the durable-watch poller checks the doc's `updatedAt` while
/// the grain is awake (one loopback metadata GET per watch; cheap).
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Process-wide state: shared HTTP client and the doc id all
/// calls target. There's exactly one doc per grain, so it lives
/// at process scope rather than per-session.
struct Inner {
    http: reqwest::Client,
    doc_id: String,
    /// Tool caps a `=CALL(...)` formula may reach — a PROJECTION of the
    /// grain's `Self.held()` stash entries (the same pull-primary
    /// sourcing the agent's chat grain uses for its tools;
    /// docs/self-discovery.md step 5). Each pulled entry carries its
    /// interface id (+ CGR schema bytes when the local wire registry
    /// doesn't know the id), so the bridge introspects and dispatches it
    /// generically — nothing about the tool interface is known at
    /// compile or manifest time.
    ///
    /// `stash` is the source of truth, replaced wholesale on every sync
    /// (offered caps appear, severed ones disappear); `registry` is the
    /// introspected view the dispatcher reads, rebuilt on each sync. The
    /// dispatcher clones an `Rc` snapshot before any await so it never
    /// holds the `RefCell` borrow across one.
    stash: RefCell<Vec<StashedTool>>,
    registry: RefCell<Option<Rc<ToolRegistry>>>,
}

/// One offered tool cap, as pulled from a `Self.held()` stash entry.
struct StashedTool {
    interface_id: u64,
    /// Offer label (the per-offer override, else the source grain name)
    /// — the handle derivation input.
    label: String,
    /// Serialized CodeGeneratorRequest for the interface. Empty when the
    /// local wire registry knows the interface id (rebuild_tools falls
    /// back to it); populated via `Self.get(label)` for foreign
    /// interfaces the platform learned at some grain's handshake.
    schema: Vec<u8>,
    hook: Box<dyn ClientHook>,
}

impl Inner {
    fn new(doc_id: String) -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http, doc_id, stash: RefCell::new(Vec::new()), registry: RefCell::new(None) })
    }

    /// Replace the tool stash with a fresh projection of held authority,
    /// then rebuild the registry. Wholesale replacement is the point:
    /// the stash mirrors `Self.held()`, so a severed grant's tool
    /// disappears instead of lingering as a dead hook (mirrors the chat
    /// grain's pull-primary stash).
    fn set_tools(&self, tools: Vec<StashedTool>) {
        *self.stash.borrow_mut() = tools;
        self.rebuild_tools();
    }

    /// Rebuild the introspected `ToolRegistry` from the current stash.
    /// Keyed by **handle** — a Python-identifier-safe form of the offer
    /// label (the per-offer override, else the source grain name). A
    /// formula addresses a cap by handle (`=CALL("notes", "appendText",
    /// …)` / `TOOLS.notes.appendText(…)`), so two caps of the *same*
    /// interface offered under different labels get distinct handles and
    /// no longer collide.
    ///
    /// When several caps *share* a base handle — the common case is one
    /// grain offering several different interfaces, which all carry that
    /// grain's name as their label — we qualify each with its interface
    /// name (`docs_web_fetch_v1` / `docs_grist_v1`) rather than suffixing
    /// numerically (`docs` / `docs2`). That keeps handles stable across
    /// restarts (a pure function of label + interface, not stash order)
    /// and tells the formula author which cap is which. A per-offer
    /// override label remains the clean way to pick your own name.
    fn rebuild_tools(&self) {
        let cache = SchemaCache::new();

        // Load + introspect each stashed cap; drop any whose schema won't
        // load/introspect. Keep what the shared handle allocator needs.
        struct Resolved {
            interface_id: u64,
            interface_name: String,
            label: String,
            iface: InterfaceInfo,
            hook: Box<dyn ClientHook>,
        }
        let mut resolved: Vec<Resolved> = Vec::new();
        for t in self.stash.borrow().iter() {
            // Schema bytes are needed to dispatch; prefer the inline CGR,
            // fall back to the wire registry for built-in interfaces.
            let loaded = if !t.schema.is_empty() {
                cache.load(&t.schema)
            } else if let Some(bytes) = darude_wire::schema_for_interface_id(t.interface_id) {
                cache.load(bytes)
            } else {
                Err(anyhow!("no schema for interface {:#x}", t.interface_id))
            };
            if let Err(e) = loaded {
                tracing::warn!(
                    iface = format!("{:#x}", t.interface_id),
                    "grist-bridge: load tool schema: {e}"
                );
                continue;
            }
            let iface = match cache.interface(t.interface_id) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(
                        iface = format!("{:#x}", t.interface_id),
                        "grist-bridge: introspect tool: {e}"
                    );
                    continue;
                }
            };
            let interface_name = interface_label(&cache, t.interface_id);
            resolved.push(Resolved {
                interface_id: t.interface_id,
                interface_name,
                label: t.label.clone(),
                iface,
                hook: t.hook.add_ref(),
            });
        }

        // Shared, order-independent handle assignment — the same rule the
        // agent (LLM tools) and Monty scripts use, so a given cap is named
        // identically across surfaces. Bases shared by several caps (one
        // grain offering several interfaces) are all qualified by interface.
        let items: Vec<(Option<&str>, u64)> = resolved
            .iter()
            .map(|r| ((!r.label.is_empty()).then_some(r.label.as_str()), r.interface_id))
            .collect();
        let (_alloc, handles) = HandleAllocator::from_batch(&items, &cache);

        let mut by_handle: HashMap<String, ToolEntry> = HashMap::new();
        for (r, handle) in resolved.into_iter().zip(handles) {
            by_handle.insert(
                handle.clone(),
                ToolEntry {
                    handle,
                    interface_id: r.interface_id,
                    interface_name: r.interface_name,
                    label: r.label,
                    iface: r.iface,
                    hook: r.hook,
                },
            );
        }
        tracing::info!(
            tools = ?by_handle.keys().collect::<Vec<_>>(),
            "grist-bridge: tool registry rebuilt"
        );
        *self.registry.borrow_mut() = Some(Rc::new(ToolRegistry { cache, by_handle }));
    }
}

/// The caps a formula can reach, keyed by **handle** (the offer label,
/// sanitized to a Python identifier). One `SchemaCache` backs every
/// entry's introspected `iface`/struct schemas.
struct ToolRegistry {
    cache: SchemaCache,
    by_handle: HashMap<String, ToolEntry>,
}

struct ToolEntry {
    /// Python-identifier handle the formula addresses this cap by.
    handle: String,
    interface_id: u64,
    /// Darude interface name (e.g. "web.fetch.v1") — for the audit log
    /// and the `describe` catalog; not the dispatch key.
    interface_name: String,
    /// Raw offer label (pre-sanitization) — informational.
    label: String,
    iface: InterfaceInfo,
    hook: Box<dyn ClientHook>,
}

/// PULL-FIRST tool sourcing (docs/self-discovery.md step 5, replacing the
/// retired `accept_cap.v1` inlet): project the grain's `Self.held()` stash
/// entries into the formula tool stash. Grants only (the grain's own saved
/// watch triggers are Source::Saved and must not become tools). Entries
/// whose interface id the local wire registry doesn't know get their CGR
/// schema bytes via `Self.get(label)` — the platform's registry learns
/// foreign interfaces at their grain's handshake, so generic dispatch of
/// never-compiled-here interfaces keeps working. Best-effort: a discovery
/// hiccup keeps the current stash.
async fn sync_tools_from_self(inner: &Rc<Inner>, sc: &darude_runtime::self_::Client) {
    let resp = match sc.held_request().send().promise.await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("grist-bridge: self.held: {e}");
            return;
        }
    };
    let mut tools: Vec<StashedTool> = Vec::new();
    let mut need_schema: Vec<usize> = Vec::new();
    {
        let entries = match resp.get().and_then(|r| r.get_entries()) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("grist-bridge: self.held entries: {e}");
                return;
            }
        };
        for e in entries.iter() {
            use darude_wire::self_v1_capnp::self_::Source;
            if e.get_source().unwrap_or(Source::Saved) != Source::Grant {
                continue;
            }
            let label = e.get_label().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
            let interface_id = e.get_interface_id();
            if label.is_empty() || interface_id == 0 || !e.has_cap() {
                continue;
            }
            // The phantom type is irrelevant — the hook is the real cap.
            let Ok(carrier) = e.get_cap().get_as_capability::<darude_runtime::self_::Client>()
            else {
                continue;
            };
            if darude_wire::schema_for_interface_id(interface_id).is_none() {
                need_schema.push(tools.len());
            }
            tools.push(StashedTool {
                interface_id,
                label: label.to_string(),
                schema: Vec::new(),
                hook: carrier.into_client_hook(),
            });
        }
    }
    for i in need_schema {
        let mut req = sc.get_request();
        req.get().set_label(&tools[i].label);
        let Ok(resp) = req.send().promise.await else { continue };
        let Ok(g) = resp.get() else { continue };
        if g.get_found() {
            if let Ok(s) = g.get_schema() {
                tools[i].schema = s.to_vec();
            }
        }
    }
    tracing::info!(count = tools.len(), "grist-bridge: tool stash synced from Self");
    inner.set_tools(tools);
}

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop. The grain is one doc, so the only probe context a watch needs is
/// who to poll as.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    /// The registering session's principal — the probe reads the doc's
    /// metadata AS this user (same X-Darude-Username stamping as every
    /// other call the cap makes), so Grist's access rules apply to the
    /// change signal too.
    #[serde(default)]
    email: String,
}

/// Per-session capability. `principal` is the value we set on
/// the X-Darude-Username header for every call this cap makes —
/// derived once from the SessionContext and frozen for the
/// session's lifetime.
struct GristBridge {
    inner: Rc<Inner>,
    principal: String,
    rights: Vec<String>,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl GristBridge {
    // Grist's org roles are per user. A single user may hold several
    // different capabilities at once, so never change their org role to
    // implement attenuation. Check this session before any upstream call.
    fn require(&self, right: &str) -> capnp::Result<()> {
        if darude_runtime::rights::allows(&self.rights, right) {
            Ok(())
        } else {
            Err(capnp::Error::failed(format!("Grist requires {right} permission")))
        }
    }

    fn check_table(&self, table: &str) -> capnp::Result<()> {
        // Grist IDs are identifiers, not labels. A table in a REST URL
        // must be a single literal segment, just as in an /apply action.
        if table.is_empty() || !table.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(capnp::Error::failed("Invalid Grist table ID".into()));
        }
        // Internal tables include ACLs, column formulas and automations.
        if table.to_ascii_lowercase().starts_with("_grist_") {
            self.require("owner")?;
        }
        Ok(())
    }

    fn check_action(&self, name: &str, args: &[Json]) -> capnp::Result<()> {
        // Only actions with a known shape can be delegated. In particular,
        // nested/undo actions and future action names are owner-only.
        let right = match name {
            "AddRecord"
            | "BulkAddRecord"
            | "UpdateRecord"
            | "BulkUpdateRecord"
            | "RemoveRecord"
            | "BulkRemoveRecord"
            | "AddOrUpdateRecord"
            | "BulkAddOrUpdateRecord"
            | "ReplaceTableData" => "write",
            "AddColumn" | "AddVisibleColumn" | "ModifyColumn" | "RemoveColumn" | "RenameColumn"
            | "AddTable" | "RemoveTable" | "RenameTable" => "schema",
            _ => return self.require("owner"),
        };
        self.require(right)?;
        let table = |index: usize| {
            let id = args
                .get(index)
                .and_then(Json::as_str)
                .ok_or_else(|| capnp::Error::failed(format!("{name} requires a table ID")))?;
            self.check_table(id)
        };
        table(0)?;
        if name == "RenameTable" {
            table(1)?;
        }
        Ok(())
    }
}

impl grist_v1::Server for GristBridge {
    fn list_tables(
        &mut self,
        _params: grist_v1::ListTablesParams,
        mut results: grist_v1::ListTablesResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("read"));
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/tables", inner.doc_id);
            let resp: WireTables = inner
                .http
                .get(&url)
                .header(AUTH_HEADER, &email)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist listTables: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist listTables parse: {e}")))?;
            // Filter out Grist's internal tables — they all start
            // with `_grist_` and the agent has no business there.
            let visible: Vec<&WireTableSummary> =
                resp.tables.iter().filter(|t| !t.id.starts_with("_grist_")).collect();
            let mut out = results.get().init_tables(visible.len() as u32);
            for (i, t) in visible.iter().enumerate() {
                out.set(i as u32, t.id.as_str());
            }
            Ok(())
        })
    }

    fn get_table(
        &mut self,
        params: grist_v1::GetTableParams,
        mut results: grist_v1::GetTableResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("read"));
        let table = pry!(pry!(pry!(params.get()).get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            // Columns + a head row to extract the row count.
            // Grist's REST doesn't expose a dedicated rowCount;
            // we sql-count for it (one query, cheap).
            let cols_url = format!("{GRIST_BASE}/api/docs/{}/tables/{table}/columns", inner.doc_id);
            let cols: WireColumns = inner
                .http
                .get(&cols_url)
                .header(AUTH_HEADER, &email)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist getTable cols: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist getTable cols parse: {e}")))?;

            let sql_url = format!("{GRIST_BASE}/api/docs/{}/sql", inner.doc_id);
            let no_args: [&str; 0] = [];
            let body = serde_json::json!({
                "sql": format!("SELECT COUNT(*) AS n FROM {table}"),
                "args": no_args,
            });
            let count_resp: WireSqlResponse = inner
                .http
                .post(&sql_url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist getTable count: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist getTable count parse: {e}")))?;
            let row_count = count_resp
                .records
                .first()
                .and_then(|r| r.fields.get("n"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            let mut out_schema = results.get().init_schema();
            out_schema.set_name(&table);
            let mut out_cols = out_schema.init_columns(cols.columns.len() as u32);
            for (i, c) in cols.columns.iter().enumerate() {
                let mut dest = out_cols.reborrow().get(i as u32);
                dest.set_id(&c.id);
                dest.set_label(c.fields.label.as_deref().unwrap_or(&c.id));
                dest.set_type(c.fields.r#type.as_deref().unwrap_or(""));
                dest.set_formula(c.fields.formula.as_deref().unwrap_or(""));
                dest.set_is_formula(c.fields.is_formula.unwrap_or(false));
            }
            results.get().set_row_count(row_count);
            Ok(())
        })
    }

    fn list_records(
        &mut self,
        params: grist_v1::ListRecordsParams,
        mut results: grist_v1::ListRecordsResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("read"));
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let filter = pry!(pry!(req.get_filter()).to_str()).to_string();
        let sort = pry!(pry!(req.get_sort()).to_str()).to_string();
        let limit = req.get_limit();
        let offset = req.get_offset();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let mut url = format!("{GRIST_BASE}/api/docs/{}/tables/{table}/records", inner.doc_id);
            let mut params = Vec::<String>::new();
            if !filter.is_empty() {
                params.push(format!("filter={}", urlencode(&filter)));
            }
            if !sort.is_empty() {
                params.push(format!("sort={}", urlencode(&sort)));
            }
            if limit > 0 {
                params.push(format!("limit={limit}"));
            }
            if offset > 0 {
                // Grist's records endpoint doesn't natively page
                // by offset — sort + limit + a `>id` filter is
                // the canonical pattern. For now we accept the
                // limitation and only respect `offset` when the
                // caller has also passed `limit`, by post-slicing
                // a larger fetch.
            }
            if !params.is_empty() {
                url.push('?');
                url.push_str(&params.join("&"));
            }
            let resp: WireRecordsResponse = inner
                .http
                .get(&url)
                .header(AUTH_HEADER, &email)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist listRecords: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist listRecords parse: {e}")))?;
            let take_start = offset as usize;
            let visible: Vec<&WireRecord> = resp.records.iter().skip(take_start).collect();
            let mut out = results.get().init_resp().init_records(visible.len() as u32);
            for (i, r) in visible.iter().enumerate() {
                let mut dest = out.reborrow().get(i as u32);
                dest.set_id(r.id);
                let mut fields = dest.init_fields(r.fields.len() as u32);
                for (j, (k, v)) in r.fields.iter().enumerate() {
                    let mut f = fields.reborrow().get(j as u32);
                    f.set_key(k);
                    f.set_value_json(v.to_string());
                }
            }
            Ok(())
        })
    }

    fn add_records(
        &mut self,
        params: grist_v1::AddRecordsParams,
        mut results: grist_v1::AddRecordsResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("write"));
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let recs_reader = pry!(req.get_records());
        let mut new_records: Vec<serde_json::Value> =
            Vec::with_capacity(recs_reader.len() as usize);
        for i in 0..recs_reader.len() {
            let rec = recs_reader.get(i);
            let fields_reader = pry!(rec.get_fields());
            let mut fields = serde_json::Map::new();
            for j in 0..fields_reader.len() {
                let f = fields_reader.get(j);
                let key = pry!(pry!(f.get_key()).to_str()).to_string();
                let v_json = pry!(pry!(f.get_value_json()).to_str()).to_string();
                let parsed: serde_json::Value = match serde_json::from_str(&v_json) {
                    Ok(v) => v,
                    Err(e) => {
                        return Promise::err(capnp::Error::failed(format!(
                            "addRecords: field {key} not valid JSON: {e}"
                        )));
                    }
                };
                fields.insert(key, parsed);
            }
            new_records.push(serde_json::json!({ "fields": fields }));
        }
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/tables/{table}/records", inner.doc_id);
            let body = serde_json::json!({ "records": new_records });
            let resp: WireRecordsResponse = inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist addRecords: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist addRecords parse: {e}")))?;
            let mut out = results.get().init_resp().init_ids(resp.records.len() as u32);
            for (i, r) in resp.records.iter().enumerate() {
                out.set(i as u32, r.id);
            }
            Ok(())
        })
    }

    fn update_records(
        &mut self,
        params: grist_v1::UpdateRecordsParams,
        _results: grist_v1::UpdateRecordsResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("write"));
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let recs_reader = pry!(req.get_records());
        let mut records: Vec<serde_json::Value> = Vec::with_capacity(recs_reader.len() as usize);
        for i in 0..recs_reader.len() {
            let rec = recs_reader.get(i);
            let fields_reader = pry!(rec.get_fields());
            let mut fields = serde_json::Map::new();
            for j in 0..fields_reader.len() {
                let f = fields_reader.get(j);
                let key = pry!(pry!(f.get_key()).to_str()).to_string();
                let v_json = pry!(pry!(f.get_value_json()).to_str()).to_string();
                let parsed: serde_json::Value = match serde_json::from_str(&v_json) {
                    Ok(v) => v,
                    Err(e) => {
                        return Promise::err(capnp::Error::failed(format!(
                            "updateRecords: field {key} not valid JSON: {e}"
                        )));
                    }
                };
                fields.insert(key, parsed);
            }
            records.push(serde_json::json!({
                "id": rec.get_id(),
                "fields": fields,
            }));
        }
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/tables/{table}/records", inner.doc_id);
            let body = serde_json::json!({ "records": records });
            inner
                .http
                .patch(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist updateRecords: {e}")))?;
            Ok(())
        })
    }

    fn remove_records(
        &mut self,
        params: grist_v1::RemoveRecordsParams,
        _results: grist_v1::RemoveRecordsResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("write"));
        let p = pry!(params.get());
        let table = pry!(pry!(p.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let ids_reader = pry!(p.get_ids());
        let mut ids: Vec<u32> = Vec::with_capacity(ids_reader.len() as usize);
        for i in 0..ids_reader.len() {
            ids.push(ids_reader.get(i));
        }
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            // BulkRemoveRecord action through /apply.
            let url = format!("{GRIST_BASE}/api/docs/{}/apply", inner.doc_id);
            let action = serde_json::json!(["BulkRemoveRecord", table, ids]);
            let body = serde_json::json!([action]);
            inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist removeRecords: {e}")))?;
            Ok(())
        })
    }

    fn sql(
        &mut self,
        params: grist_v1::SqlParams,
        mut results: grist_v1::SqlResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("read"));
        let req = pry!(pry!(params.get()).get_req());
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let args_reader = pry!(req.get_args());
        let mut args: Vec<String> = Vec::with_capacity(args_reader.len() as usize);
        for i in 0..args_reader.len() {
            args.push(pry!(pry!(args_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/sql", inner.doc_id);
            let body = serde_json::json!({ "sql": query, "args": args });
            let resp: WireSqlResponse = inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist sql: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("grist sql parse: {e}")))?;
            // Grist's SQL endpoint returns `records` as
            // `[{fields: {col: val, ...}}]`. The shape doesn't
            // give a column order — we use the first record's
            // keys as the column list, which matches what the
            // UI shows for unordered result sets. Empty result =
            // empty columns; the caller has the query anyway.
            let mut out_resp = results.get().init_resp();
            let cols: Vec<String> = resp
                .records
                .first()
                .map(|r| r.fields.keys().cloned().collect())
                .unwrap_or_default();
            let mut cols_b = out_resp.reborrow().init_cols(cols.len() as u32);
            for (i, c) in cols.iter().enumerate() {
                cols_b.set(i as u32, c.as_str());
            }
            let mut rows_b = out_resp.init_rows(resp.records.len() as u32);
            for (i, r) in resp.records.iter().enumerate() {
                let row = rows_b.reborrow().get(i as u32);
                let mut vals = row.init_values(cols.len() as u32);
                for (j, c) in cols.iter().enumerate() {
                    let v = r.fields.get(c).cloned().unwrap_or(serde_json::Value::Null);
                    vals.set(j as u32, v.to_string().as_str());
                }
            }
            Ok(())
        })
    }

    fn add_column(
        &mut self,
        params: grist_v1::AddColumnParams,
        _results: grist_v1::AddColumnResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("schema"));
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let id = pry!(pry!(req.get_id()).to_str()).to_string();
        let label = pry!(pry!(req.get_label()).to_str()).to_string();
        let typ = pry!(pry!(req.get_type()).to_str()).to_string();
        let formula = pry!(pry!(req.get_formula()).to_str()).to_string();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            // Grist's "add column" action is AddVisibleColumn —
            // it both adds the column and registers it on the
            // primary widget so it shows up in the UI.
            let url = format!("{GRIST_BASE}/api/docs/{}/apply", inner.doc_id);
            let mut col_info = serde_json::Map::new();
            if !label.is_empty() {
                col_info.insert("label".into(), label.into());
            }
            if !typ.is_empty() {
                col_info.insert("type".into(), typ.into());
            }
            if !formula.is_empty() {
                col_info.insert("formula".into(), formula.into());
                col_info.insert("isFormula".into(), true.into());
            }
            let action = serde_json::json!(["AddVisibleColumn", table, id, col_info,]);
            let body = serde_json::json!([action]);
            inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist addColumn: {e}")))?;
            Ok(())
        })
    }

    fn modify_column(
        &mut self,
        params: grist_v1::ModifyColumnParams,
        _results: grist_v1::ModifyColumnResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("schema"));
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let column = pry!(pry!(req.get_column()).to_str()).to_string();
        let new_id = pry!(pry!(req.get_new_id()).to_str()).to_string();
        let new_label = pry!(pry!(req.get_new_label()).to_str()).to_string();
        let new_type = pry!(pry!(req.get_new_type()).to_str()).to_string();
        let new_formula = pry!(pry!(req.get_new_formula()).to_str()).to_string();
        let set_formula = req.get_set_formula();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/apply", inner.doc_id);
            let mut actions: Vec<serde_json::Value> = Vec::new();
            // Rename comes first so subsequent ModifyColumn finds
            // the new id (Grist applies the action list left to
            // right within one envelope).
            let final_col = if !new_id.is_empty() {
                actions.push(serde_json::json!(["RenameColumn", table, column, new_id]));
                new_id.clone()
            } else {
                column.clone()
            };
            let mut col_info = serde_json::Map::new();
            if !new_label.is_empty() {
                col_info.insert("label".into(), new_label.into());
            }
            if !new_type.is_empty() {
                col_info.insert("type".into(), new_type.into());
            }
            if set_formula {
                col_info.insert("formula".into(), new_formula.clone().into());
                col_info.insert("isFormula".into(), (!new_formula.is_empty()).into());
            }
            if !col_info.is_empty() {
                actions.push(serde_json::json!(["ModifyColumn", table, final_col, col_info]));
            }
            if actions.is_empty() {
                return Ok(());
            }
            inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&actions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist modifyColumn: {e}")))?;
            Ok(())
        })
    }

    fn remove_column(
        &mut self,
        params: grist_v1::RemoveColumnParams,
        _results: grist_v1::RemoveColumnResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("schema"));
        let p = pry!(params.get());
        let table = pry!(pry!(p.get_table()).to_str()).to_string();
        pry!(self.check_table(&table));
        let column = pry!(pry!(p.get_column()).to_str()).to_string();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/apply", inner.doc_id);
            let action = serde_json::json!(["RemoveColumn", table, column]);
            let body = serde_json::json!([action]);
            inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist removeColumn: {e}")))?;
            Ok(())
        })
    }

    fn apply_actions(
        &mut self,
        params: grist_v1::ApplyActionsParams,
        _results: grist_v1::ApplyActionsResults,
    ) -> Promise<(), capnp::Error> {
        let actions_reader = pry!(pry!(params.get()).get_actions());
        if actions_reader.is_empty() {
            return Promise::err(capnp::Error::failed("Provide at least one Grist action".into()));
        }
        let mut actions: Vec<serde_json::Value> = Vec::with_capacity(actions_reader.len() as usize);
        for i in 0..actions_reader.len() {
            let a = actions_reader.get(i);
            let name = pry!(pry!(a.get_name()).to_str()).to_string();
            let args_json = pry!(pry!(a.get_args_json()).to_str()).to_string();
            let args: serde_json::Value = match serde_json::from_str(&args_json) {
                Ok(v) => v,
                Err(e) => {
                    return Promise::err(capnp::Error::failed(format!(
                        "applyActions: action {name} argsJson not valid JSON: {e}"
                    )));
                }
            };
            let arr = match args {
                serde_json::Value::Array(a) => a,
                _ => {
                    return Promise::err(capnp::Error::failed(format!(
                        "applyActions: action {name} argsJson must be a JSON array"
                    )))
                }
            };
            // Validate the entire batch before sending any of it.
            pry!(self.check_action(&name, &arr));
            let mut action: Vec<serde_json::Value> = Vec::with_capacity(arr.len() + 1);
            action.push(name.into());
            action.extend(arr);
            actions.push(serde_json::Value::Array(action));
        }
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let url = format!("{GRIST_BASE}/api/docs/{}/apply", inner.doc_id);
            inner
                .http
                .post(&url)
                .header(AUTH_HEADER, &email)
                .json(&actions)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("grist applyActions: {e}")))?;
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: grist_v1::WatchParams,
        mut results: grist_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require("read"));
        let notify_hook = pry!((|| {
            Ok::<_, capnp::Error>(
                params
                    .get()?
                    .get_req()?
                    .get_notify_me()
                    .get_as_capability::<darude_runtime::cap_v1::Client>()?
                    .into_client_hook(),
            )
        })());
        let scope = WatchScope { email: self.principal.clone() };
        let inner = self.inner.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // Seed with the doc's CURRENT updatedAt — read through the same
            // metadata path the poller probes — so a fresh watch fires on
            // the first change AFTER registration, not on its first poll.
            let cursor = fetch_doc_updated_millis(&inner, &scope.email)
                .await
                .map_err(|e| capnp::Error::failed(format!("grist watch: {e}")))?;
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, cursor).await?;
            let watch_cap: grist_v1::watch::Client =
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

impl grist_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: grist_v1::watch::StopParams,
        _results: grist_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Fetch the doc's `updatedAt` as unix millis, polling as `email` — the
/// watch poller's change signal. `GET /api/docs/{id}` serves the home-DB
/// metadata row; Grist's metadata manager bumps `updatedAt` on every
/// user-action batch (coalesced — the push lands within about a minute
/// of the edit), so a moving timestamp means "the doc changed".
async fn fetch_doc_updated_millis(inner: &Inner, email: &str) -> Result<i64> {
    let url = format!("{GRIST_BASE}/api/docs/{}", inner.doc_id);
    let meta: WireDocMeta = inner
        .http
        .get(&url)
        .header(AUTH_HEADER, email)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("grist doc metadata")?
        .json()
        .await
        .context("grist doc metadata parse")?;
    Ok(parse_rfc3339_millis(&meta.updated_at))
}

/// Parse an RFC3339 timestamp to unix millis. Reads the leading
/// `YYYY-MM-DDTHH:MM:SS` as civil-UTC fields (the trailing zone offset
/// and sub-second fraction are ignored — Grist's home DB serializes
/// `updatedAt` in UTC, and second granularity is plenty for a change
/// cursor). Too-short values map to 0.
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

// --- wire types -------------------------------------------------

#[derive(Deserialize)]
struct WireTables {
    #[serde(default)]
    tables: Vec<WireTableSummary>,
}

#[derive(Deserialize)]
struct WireTableSummary {
    id: String,
}

#[derive(Deserialize)]
struct WireColumns {
    #[serde(default)]
    columns: Vec<WireColumn>,
}

#[derive(Deserialize)]
struct WireColumn {
    id: String,
    #[serde(default)]
    fields: WireColumnFields,
}

#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct WireColumnFields {
    label: Option<String>,
    r#type: Option<String>,
    formula: Option<String>,
    #[serde(rename = "isFormula")]
    is_formula: Option<bool>,
}

#[derive(Deserialize)]
struct WireRecordsResponse {
    #[serde(default)]
    records: Vec<WireRecord>,
}

#[derive(Deserialize)]
struct WireRecord {
    id: u32,
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
}

/// The slice of `GET /api/docs/{id}` the watch probe reads. Grist
/// serializes `updatedAt` as an ISO-8601 string (home-DB Date column).
#[derive(Deserialize)]
struct WireDocMeta {
    #[serde(rename = "updatedAt", default)]
    updated_at: String,
}

#[derive(Deserialize)]
struct WireSqlResponse {
    #[serde(default)]
    records: Vec<WireSqlRecord>,
}

#[derive(Deserialize)]
struct WireSqlRecord {
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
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

// ---------------------------------------------------------------------
// Outbound tool socket
// ---------------------------------------------------------------------

/// One request line on the tool socket: which cap, which method, and
/// the args as a JSON object. Schema-directed coercion (int vs uint vs
/// float, nested structs) happens in `json_to_value` against the
/// method's param schema, so the engine doesn't need to know capnp.
#[derive(Deserialize)]
struct ToolCall {
    /// The handle the formula addressed (`TOOLS.<handle>`); the dispatch
    /// key into the registry.
    handle: String,
    method: String,
    #[serde(default)]
    args: Json,
}

/// Dispatch one tool call against the registry and return the result as
/// JSON. Generic over the interface: looks the method up in the
/// introspected schema, marshals args in, calls through the live cap
/// (which traverses the broker membrane), marshals the result back.
async fn dispatch_tool(reg: &ToolRegistry, call: &ToolCall) -> Result<Json> {
    let entry = reg
        .by_handle
        .get(&call.handle)
        .ok_or_else(|| anyhow!("tool `{}` not available to this grain", call.handle))?;
    let method = entry
        .iface
        .method(&call.method)
        .ok_or_else(|| anyhow!("`{}` has no method `{}`", call.handle, call.method))?
        .clone();
    let param_schema = reg
        .cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{}` not loaded", call.method))?;
    let result_schema = reg
        .cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| anyhow!("result schema for `{}` not loaded", call.method))?;

    let args = if call.args.is_null() { json!({}) } else { call.args.clone() };
    let arg_value = build_args(param_schema, &args)?;
    let hook = entry.hook.add_ref();
    let result = introspect::dynamic_call(
        &*hook,
        entry.interface_id,
        &method,
        param_schema,
        result_schema,
        &arg_value,
    )
    .await?;
    Ok(value_to_json(&darude_runtime::call_shape::unwrap_result(result_schema, result)))
}

/// Catalog of available tools, for the `describe` op the sandbox calls
/// to build the `TOOLS.<handle>.<method>(...)` namespace (and its
/// autocomplete). One entry per offered cap; `params` are the kwarg
/// names a formula passes, mirroring `build_args`' arg shape.
fn describe_tools(reg: &ToolRegistry) -> Vec<Json> {
    let mut out: Vec<Json> = reg
        .by_handle
        .values()
        .map(|entry| {
            let methods: Vec<Json> = entry
                .iface
                .methods
                .iter()
                .map(|m| json!({ "name": m.name, "params": method_param_names(reg, m) }))
                .collect();
            json!({
                "handle": entry.handle,
                "iface": entry.interface_name,
                "label": entry.label,
                "methods": methods,
            })
        })
        .collect();
    // Stable order so the namespace / autocomplete don't churn.
    out.sort_by(|a, b| a["handle"].as_str().cmp(&b["handle"].as_str()));
    out
}

/// The kwarg names a formula passes for `method`, matching `build_args`:
/// for the `method (req :T)` shape the names are `T`'s fields; otherwise
/// they're the param struct's own fields.
fn method_param_names(reg: &ToolRegistry, method: &introspect::MethodInfo) -> Vec<String> {
    reg.cache
        .struct_schema(method.param_type_id)
        .map(darude_runtime::call_shape::param_names)
        .unwrap_or_default()
}

/// Build the param `Value` from a JSON args object. Mirrors code-exec's
/// `build_args`: when the method takes a single inner struct (the
/// `method (req :T)` shape), the args fill that inner struct; otherwise
/// they map onto the param struct's own fields.
fn build_args(param_schema: StructSchema, args: &Json) -> Result<Value> {
    use darude_runtime::call_shape::{visible_params, wrap_args};
    Ok(wrap_args(param_schema, json_to_value(args, visible_params(param_schema))?))
}

/// Serve the tool socket: newline-delimited JSON, one `ToolCall` per
/// line, one `{"result":…}` or `{"error":…}` reply per line. Lives on
/// the LocalSet alongside `serve_sessions`, so cap calls (which are
/// `!Send`) dispatch on the same thread that owns them.
async fn serve_tool_socket(inner: Rc<Inner>, path: PathBuf) -> Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("bind tool socket at {}", path.display()))?;
    tracing::info!("grist-bridge: tool socket listening at {}", path.display());
    loop {
        let (stream, _) = listener.accept().await?;
        let inner = inner.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = handle_tool_conn(inner, stream).await {
                tracing::warn!("grist-bridge: tool connection ended: {e}");
            }
        });
    }
}

async fn handle_tool_conn(inner: Rc<Inner>, stream: tokio::net::UnixStream) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = process_tool_line(&inner, &line).await;
        let mut buf = serde_json::to_vec(&reply)?;
        buf.push(b'\n');
        write_half.write_all(&buf).await?;
        write_half.flush().await?;
    }
    Ok(())
}

async fn process_tool_line(inner: &Inner, line: &str) -> Json {
    let v: Json = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return json!({ "error": format!("malformed tool line: {e}") }),
    };
    // Snapshot the registry (an Rc clone) and drop the borrow before any
    // await, so a tool call never holds the RefCell across a suspension.
    // `describe` is answered even with an empty registry (it lists none).
    let reg = inner.registry.borrow().as_ref().cloned();
    if v.get("op").and_then(Json::as_str) == Some("describe") {
        let tools = reg.as_deref().map(describe_tools).unwrap_or_default();
        return json!({ "tools": tools });
    }
    let Some(reg) = reg else {
        return json!({ "error": "no tools available yet (offer a cap into this grain)" });
    };
    let call: ToolCall = match serde_json::from_value(v) {
        Ok(c) => c,
        Err(e) => return json!({ "error": format!("malformed tool call: {e}") }),
    };
    match dispatch_tool(&reg, &call).await {
        Ok(result) => json!({ "result": result }),
        Err(e) => json!({ "error": e.to_string() }),
    }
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
        let doc_id = std::env::var("DARUDE_GRIST_DOC_ID").map_err(|_| {
            anyhow!("DARUDE_GRIST_DOC_ID not set (start.sh creates the doc + stages this)")
        })?;
        let inner = Rc::new(Inner::new(doc_id).context("init grist-bridge state")?);

        // Outbound tool socket (optional; start.sh sets the path). Spawned
        // on the LocalSet so cap dispatch shares the bridge's single
        // thread with serve_sessions. Tool caps are filled in lazily as
        // sessions arrive (see refresh_tools below).
        if let Ok(sock) = std::env::var("DARUDE_GRIST_TOOL_SOCK") {
            let inner = inner.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = serve_tool_socket(inner, PathBuf::from(sock)).await {
                    tracing::error!("grist-bridge: tool socket failed: {e}");
                }
            });
        }

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // via Self.restore at the next handshake. The poller probes the
        // doc's updatedAt (as each watch's registering principal) and fires
        // on a cursor advance. (Grist coalesces edits into the metadata
        // timestamp, and we only poll while awake — see the schema note on
        // `watch`.)
        let watches: Watches =
            WatchSet::load("grist.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let updated = fetch_doc_updated_millis(&inner, &scope.email).await?;
                        Ok((updated > cursor).then(|| Hit::cursor(updated)))
                    }
                },
            ));
        }

        // Freshest Self handle, for the slot-diff callback's re-sync
        // (Self.watch's successor — graveyard stage 2).
        let self_cell: Rc<RefCell<Option<darude_runtime::self_::Client>>> =
            Rc::new(RefCell::new(None));
        let factory_inner = inner.clone();
        let factory_self = self_cell.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |mut ctx: SessionContext| {
                let inner = factory_inner.clone();
                let self_cell = factory_self.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    // Same shape platformd's proxy uses on UI
                    // traffic: bare handle on X-Darude-Username.
                    // grist's forward-auth treats it as the user
                    // identity and auto-creates the row on first
                    // sight.
                    let principal = if !ctx.principal.username.is_empty() {
                        ctx.principal.username.clone()
                    } else {
                        ANON_USER.to_string()
                    };

                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore (the
                    // pushed `restored` re-vend is retired).
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                        // (Self.watch is graveyard — slotBound/slotRevoked
                        // diffs arrive through the profile's
                        // on_slots_changed; keep the freshest Self for it.)
                        *self_cell.borrow_mut() = Some(sc.clone());
                        // Prime the tool stash before the handshake
                        // completes — the pull replaces the accept-push
                        // delivery, so it must be just as prompt.
                        sync_tools_from_self(&inner, &sc).await;
                    }

                    let bridge = GristBridge {
                        inner: inner.clone(),
                        principal,
                        rights: ctx.rights,
                        watches: watches.clone(),
                    };
                    let grist: grist_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "grist.v1",
                        grist.into_client_hook(),
                        <grist_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        GRIST_V1_SCHEMA.to_vec(),
                    ))
                })
            });

        tracing::info!("grist-bridge: ready");
        let cb_inner = inner.clone();
        let cb_self = self_cell.clone();
        let profile = darude_runtime::sessions::GrainProfile {
            on_slots_changed: Some(Rc::new(move |ev: darude_runtime::sessions::SlotEvent| {
                tracing::info!(slot = %ev.slot, label = %ev.label, bound = ev.bound,
                    "grist-bridge: wiring changed");
                let inner = cb_inner.clone();
                let sc = cb_self.borrow().clone();
                tokio::task::spawn_local(async move {
                    if let Some(sc) = sc {
                        sync_tools_from_self(&inner, &sc).await;
                    }
                });
            })),
            ..Default::default()
        };
        darude_runtime::sessions::serve_grain(factory, profile)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

// ---------------------------------------------------------------------
// Offline harness for the outbound tool path
// ---------------------------------------------------------------------
//
// Exercises the dispatch path without a built grist-core or a running
// platformd: a real `web.fetch.v1` server stands in for a granted tool
// cap, and we drive calls both directly (`dispatch_tool`) and over the
// wire (`serve_tool_socket` + a UnixStream client), asserting the JSON
// the engine would see. Mirrors `introspect`'s dynamic-dispatch test.
#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;
    use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn session(rights: &[&str]) -> GristBridge {
        GristBridge {
            inner: Rc::new(Inner::new("doc".into()).unwrap()),
            principal: "alice".into(),
            rights: rights.iter().map(|r| r.to_string()).collect(),
            watches: WatchSet::load(
                "grist.changed",
                std::env::temp_dir().join(format!("grist-test-{}", std::process::id())),
            ),
        }
    }

    #[test]
    fn grist_checks_each_method_before_contacting_the_document() {
        block_on(async {
            let client: grist_v1::Client = capnp_rpc::new_client(session(&[]));
            macro_rules! denied {
                ($right:literal, $($method:ident),+) => {
                    $(
                        let error = client.$method().send().promise.await.err().expect(stringify!($method));
                        assert!(error.to_string().contains(concat!($right," permission")), "{error}");
                    )+
                };
            }
            denied!(
                "read",
                list_tables_request,
                get_table_request,
                list_records_request,
                sql_request,
                watch_request
            );
            denied!("write", add_records_request, update_records_request, remove_records_request);
            denied!("schema", add_column_request, modify_column_request, remove_column_request);
        });
    }

    #[test]
    fn grist_checks_every_action_in_a_batch_before_dispatch() {
        block_on(async {
            let client: grist_v1::Client = capnp_rpc::new_client(session(&["write"]));
            let mut request = client.apply_actions_request();
            let mut actions = request.get().init_actions(2);
            let mut first = actions.reborrow().get(0);
            first.set_name("AddRecord");
            first.set_args_json(r#"["Table1",null,{"A":"x"}]"#);
            let mut second = actions.get(1);
            second.set_name("RemoveColumn");
            second.set_args_json(r#"["Table1","A"]"#);
            let error = request.send().promise.await.err().expect("accepted a mixed batch");
            assert!(error.to_string().contains("schema permission"), "{error}");
        });
    }

    #[test]
    fn grist_action_rights_are_independent_and_default_to_owner_only() {
        block_on(async {
            let table = [Json::from("Table1")];
            let read = session(&["read"]);
            let write = session(&["write"]);
            let schema = session(&["schema"]);
            for name in ["AddRecord", "BulkRemoveRecord", "UpdateRecord"] {
                write.check_action(name, &table).unwrap();
                assert!(read.check_action(name, &table).is_err());
                assert!(schema.check_action(name, &table).is_err());
            }
            schema.check_action("AddColumn", &table).unwrap();
            assert!(write.check_action("AddColumn", &table).is_err());
            let all = session(&["read", "write", "schema"]);
            let owner = session(&["owner"]);
            for name in ["ApplyUndoActions", "Unknown"] {
                assert!(all.check_action(name, &table).is_err());
                owner.check_action(name, &table).unwrap();
            }
            assert!(all.check_action("AddRecord", &[]).is_err());
            let metadata = Json::from("_grist_Tables");
            assert!(all.check_action("UpdateRecord", std::slice::from_ref(&metadata)).is_err());
            assert!(all.check_action("RenameTable", &[table[0].clone(), metadata]).is_err());
            assert!(all.check_table("Table1/records").is_err());
        });
    }

    // A real web.fetch.v1 cap: echoes the url + maxBytes it received so
    // the test can prove args marshalled in and results marshalled back.
    struct StubWeb;
    impl web_fetch_v1::Server for StubWeb {
        fn fetch(
            &mut self,
            params: web_fetch_v1::FetchParams,
            mut results: web_fetch_v1::FetchResults,
        ) -> Promise<(), capnp::Error> {
            let req = pry!(pry!(params.get()).get_req());
            let url = pry!(req.get_url()).to_str().unwrap_or("").to_string();
            let max = req.get_max_bytes();
            let mut resp = results.get().init_resp();
            resp.set_status(200);
            resp.set_content_type("text/plain");
            resp.set_body(format!("fetched {url} (max={max})"));
            resp.set_error("");
            resp.set_truncated(false);
            Promise::ok(())
        }
    }

    // Build a registry holding the stub under the handle "web", the way
    // `rebuild_tools` would after a web.fetch cap was offered in labelled
    // "web".
    fn registry_with_stub() -> ToolRegistry {
        let (interface_id, schema) =
            darude_wire::schema_for_interface("web.fetch.v1").expect("known interface");
        let cache = SchemaCache::new();
        cache.load(schema).unwrap();
        let iface = cache.interface(interface_id).unwrap();
        let client: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
        let mut by_handle = HashMap::new();
        by_handle.insert(
            "web".to_string(),
            ToolEntry {
                handle: "web".to_string(),
                interface_id,
                interface_name: "web.fetch.v1".to_string(),
                label: "web".to_string(),
                iface,
                hook: client.into_client_hook(),
            },
        );
        ToolRegistry { cache, by_handle }
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    #[test]
    fn set_tools_registers_by_handle() {
        // The dynamic path: a pulled cap (carrying its CGR schema bytes,
        // or just an id the wire registry knows) becomes callable by the
        // handle derived from its offer label, with nothing tool-specific
        // known ahead of time.
        block_on(async {
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let (interface_id, schema) =
                darude_wire::schema_for_interface("web.fetch.v1").expect("known interface");
            let client: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            // Label "My Notes" sanitizes to the handle "my_notes"; empty
            // schema exercises the wire-registry fallback (the pull path
            // sends bytes only for locally-unknown interfaces).
            let client3: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            inner.set_tools(vec![
                StashedTool {
                    interface_id,
                    label: "My Notes".into(),
                    schema: Vec::new(),
                    hook: client.into_client_hook(),
                },
                // A *different* label of the same interface gets its own
                // handle (no collision) — the multiple-same-interface case.
                StashedTool {
                    interface_id,
                    label: "scratch".into(),
                    schema: schema.to_vec(),
                    hook: client3.into_client_hook(),
                },
            ]);
            let reg = inner.registry.borrow().as_ref().expect("registry built").clone();
            let mut handles: Vec<_> = reg.by_handle.keys().cloned().collect();
            handles.sort();
            assert_eq!(handles, vec!["my_notes".to_string(), "scratch".to_string()]);

            // A re-sync REPLACES the stash — a severed grant's tool
            // disappears instead of lingering.
            let client4: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            inner.set_tools(vec![StashedTool {
                interface_id,
                label: "scratch".into(),
                schema: schema.to_vec(),
                hook: client4.into_client_hook(),
            }]);
            let reg = inner.registry.borrow().as_ref().expect("registry built").clone();
            assert!(
                !reg.by_handle.contains_key("my_notes"),
                "a dropped grant's tool must leave the registry"
            );

            // describe surfaces the handle, interface, and fetch's params.
            let tools = describe_tools(&reg);
            let web = tools.iter().find(|t| t["handle"] == "scratch").expect("scratch in catalog");
            assert_eq!(web["iface"], "web.fetch.v1");
            let fetch = web["methods"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["name"] == "fetch")
                .expect("fetch method");
            let params: Vec<&str> =
                fetch["params"].as_array().unwrap().iter().filter_map(|p| p.as_str()).collect();
            assert!(params.contains(&"url"), "fetch params should include url; got {params:?}");
        });
    }

    #[test]
    fn same_grain_multiple_interfaces_qualify_by_iface() {
        // One grain offering two *different* interfaces carries the same
        // label on both. They must not collapse or get opaque numeric
        // suffixes — each is qualified by interface, stable + distinct.
        block_on(async {
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let (web_id, web_schema) =
                darude_wire::schema_for_interface("web.fetch.v1").expect("web schema");
            // grist.v1 lives in this crate now, not compiled into wire. In
            // production the platform learns it at handshake; register it
            // here so interface_label resolves it to "grist.v1" too.
            let grist_id = <grist_v1::Client as capnp::traits::HasTypeId>::TYPE_ID;
            let grist_schema = GRIST_V1_SCHEMA;
            darude_wire::register_schema("grist.v1", grist_id, grist_schema.to_vec());
            // Hooks aren't dispatched in this test; reuse a stub for both.
            let h1: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            let h2: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            inner.set_tools(vec![
                StashedTool {
                    interface_id: web_id,
                    label: "Docs".into(),
                    schema: web_schema.to_vec(),
                    hook: h1.into_client_hook(),
                },
                StashedTool {
                    interface_id: grist_id,
                    label: "Docs".into(),
                    schema: grist_schema.to_vec(),
                    hook: h2.into_client_hook(),
                },
            ]);

            let reg = inner.registry.borrow().as_ref().expect("registry").clone();
            let mut handles: Vec<_> = reg.by_handle.keys().cloned().collect();
            handles.sort();
            assert_eq!(handles.len(), 2, "expected two distinct handles; got {handles:?}");
            // Both qualified by interface — neither is the bare "docs" nor a
            // bare numeric suffix.
            assert!(
                handles.iter().all(|h| h.starts_with("docs_") && !h.ends_with('2')),
                "handles should be interface-qualified; got {handles:?}"
            );
            assert!(reg.by_handle.values().any(|e| e.interface_name == "web.fetch.v1"));
            assert!(reg.by_handle.values().any(|e| e.interface_name == "grist.v1"));
        });
    }

    #[test]
    fn dispatch_marshals_args_and_results() {
        block_on(async {
            let reg = registry_with_stub();
            // Args are the inner FetchRequest fields; build_args wraps
            // them into the method's `req` param, and unwrap_result peels
            // the single `resp` result field back off.
            let call = ToolCall {
                handle: "web".into(),
                method: "fetch".into(),
                args: json!({ "url": "http://example.com", "maxBytes": 1024 }),
            };
            let out = dispatch_tool(&reg, &call).await.expect("dispatch ok");
            assert_eq!(out.get("status").and_then(Json::as_u64), Some(200));
            assert_eq!(
                out.get("body").and_then(Json::as_str),
                Some("fetched http://example.com (max=1024)")
            );
            assert_eq!(out.get("truncated").and_then(Json::as_bool), Some(false));
        });
    }

    #[test]
    fn unknown_tool_is_an_error() {
        block_on(async {
            let reg = registry_with_stub();
            let call = ToolCall { handle: "nope".into(), method: "x".into(), args: json!({}) };
            let err = dispatch_tool(&reg, &call).await.unwrap_err();
            assert!(err.to_string().contains("not available"), "got: {err}");
        });
    }

    #[test]
    fn unknown_method_is_an_error() {
        block_on(async {
            let reg = registry_with_stub();
            let call = ToolCall { handle: "web".into(), method: "nope".into(), args: json!({}) };
            let err = dispatch_tool(&reg, &call).await.unwrap_err();
            assert!(err.to_string().contains("no method"), "got: {err}");
        });
    }

    #[test]
    fn tool_socket_round_trip() {
        block_on(async {
            let path =
                std::env::temp_dir().join(format!("grist-tool-test-{}.sock", std::process::id()));
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            *inner.registry.borrow_mut() = Some(Rc::new(registry_with_stub()));

            let srv = inner.clone();
            let srv_path = path.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_tool_socket(srv, srv_path).await;
            });
            // Wait for the listener to bind.
            for _ in 0..200 {
                if path.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
            stream
                .write_all(
                    b"{\"handle\":\"web\",\"method\":\"fetch\",\"args\":{\"url\":\"http://x\"}}\n",
                )
                .await
                .unwrap();

            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).await.unwrap();
            let reply: Json = serde_json::from_str(line.trim()).unwrap();
            assert!(reply.get("error").is_none(), "unexpected error: {reply}");
            assert_eq!(reply["result"]["status"].as_u64(), Some(200));
            assert_eq!(reply["result"]["body"].as_str(), Some("fetched http://x (max=0)"));

            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn tool_socket_reports_no_tools() {
        block_on(async {
            // Inner with no tools captured yet → a clear error, not a hang.
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let reply =
                process_tool_line(&inner, r#"{"handle":"web","method":"fetch","args":{}}"#).await;
            assert!(
                reply["error"].as_str().unwrap_or("").contains("no tools available"),
                "got: {reply}"
            );
        });
    }

    #[test]
    fn parse_rfc3339_millis_basics() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00.000Z"), 0);
        assert_eq!(parse_rfc3339_millis("2024-01-01T00:00:30Z"), 1_704_067_230_000);
        // Sub-second fraction is ignored (second granularity cursor).
        assert_eq!(
            parse_rfc3339_millis("2024-01-01T00:00:30.500Z"),
            parse_rfc3339_millis("2024-01-01T00:00:30Z"),
        );
        // Too short to parse -> 0.
        assert_eq!(parse_rfc3339_millis(""), 0);
        assert_eq!(parse_rfc3339_millis("2024-01-01"), 0);
    }

    #[test]
    fn doc_meta_updated_at_round_trips() {
        // The exact shape GET /api/docs/{id} answers with (extra fields
        // ignored): updatedAt as a millisecond-precision ISO string.
        let meta: WireDocMeta = serde_json::from_str(
            r#"{"id":"abc123","name":"default","access":"owners",
                "createdAt":"2024-01-01T00:00:00.000Z",
                "updatedAt":"2024-01-01T00:00:30.250Z"}"#,
        )
        .unwrap();
        assert_eq!(parse_rfc3339_millis(&meta.updated_at), 1_704_067_230_000);
        // Watch persistence + the fired {kind, nextCursor} payload are the
        // shared helper's — covered by darude_runtime::watch's own tests.
    }

    #[test]
    fn malformed_line_is_reported() {
        block_on(async {
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let reply = process_tool_line(&inner, "not json").await;
            assert!(reply["error"].as_str().unwrap_or("").contains("malformed"), "got: {reply}");
        });
    }
}
