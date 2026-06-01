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
use capnp::introspect::TypeVariant;
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use capnp_rpc::pry;
use darude_runtime::grist_v1;
use darude_runtime::introspect::{self, InterfaceInfo, SchemaCache, Value};
use darude_runtime::json_value::{json_to_value, value_to_json};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides, SessionRequires};
use darude_runtime::web_fetch_v1;
use serde::Deserialize;
use serde_json::{json, Value as Json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

const GRIST_BASE: &str = "http://127.0.0.1:8484";
const AUTH_HEADER: &str = "X-Darude-Username";
const ANON_USER: &str = "anonymous";

/// Process-wide state: shared HTTP client and the doc id all
/// calls target. There's exactly one doc per grain, so it lives
/// at process scope rather than per-session.
struct Inner {
    http: reqwest::Client,
    doc_id: String,
    /// Tool caps formulas may call, captured from the session
    /// `requires` set. `None` until the first session lands; refreshed
    /// on each session so the hooks track a live RPC connection. Read
    /// by the tool-socket dispatcher; an `Rc` snapshot is cloned out
    /// before any await so we never hold the `RefCell` borrow across one.
    tools: RefCell<Option<Rc<ToolRegistry>>>,
}

impl Inner {
    fn new(doc_id: String) -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            doc_id,
            tools: RefCell::new(None),
        })
    }

    /// (Re)build the tool registry from a session's requires. Phase 1
    /// uses a statically-mapped require set (logical name -> interface),
    /// mirroring code-exec's `StaticCap` list; adding a tool is adding a
    /// row here. The dynamic-powerbox path (enumerating arbitrary
    /// granted caps with their schema bytes off the wire) is future work
    /// and needs `SessionRequires` to carry interface id + schema, the
    /// way `SessionProvides` already does.
    fn refresh_tools(&self, req: &SessionRequires) {
        match build_tool_registry(req) {
            Ok(reg) if !reg.by_name.is_empty() => {
                tracing::info!(
                    tools = ?reg.by_name.keys().collect::<Vec<_>>(),
                    "grist-bridge: tool registry ready"
                );
                *self.tools.borrow_mut() = Some(Rc::new(reg));
            }
            Ok(_) => {} // no tool caps granted to this grain; leave as-is
            Err(e) => tracing::warn!("grist-bridge: building tool registry failed: {e}"),
        }
    }
}

/// The caps a formula can reach, keyed by interface name (e.g.
/// "web.fetch.v1"). One `SchemaCache` backs every entry's introspected
/// `iface`/struct schemas.
struct ToolRegistry {
    cache: SchemaCache,
    by_name: HashMap<String, ToolEntry>,
}

struct ToolEntry {
    interface_id: u64,
    iface: InterfaceInfo,
    hook: Box<dyn ClientHook>,
}

/// Phase 1 static require map: logical require name -> interface name.
/// The grain manifests these under `requires`; platformd fills them
/// (statically wired or via a powerbox grant) and hands them over on
/// each session.
const TOOL_REQUIRES: &[(&str, &str)] = &[("web", "web.fetch.v1")];

fn build_tool_registry(req: &SessionRequires) -> Result<ToolRegistry> {
    let cache = SchemaCache::new();
    let mut by_name = HashMap::new();
    for (logical, interface) in TOOL_REQUIRES {
        // Each tool's typed get; for Phase 1 the only interface is
        // web.fetch.v1. A new interface adds its own typed get + the
        // schema lookup below (the rest is generic).
        let hook: Option<Box<dyn ClientHook>> = match *interface {
            "web.fetch.v1" => req
                .get::<web_fetch_v1::Client>(logical)
                .map(|c| c.into_client_hook()),
            _ => None,
        };
        let Some(hook) = hook else { continue };
        let (interface_id, schema) = darude_wire::schema_for_interface(interface)
            .ok_or_else(|| anyhow!("unknown interface `{interface}`"))?;
        cache.load(schema)?;
        let iface = cache.interface(interface_id)?;
        by_name.insert(
            interface.to_string(),
            ToolEntry {
                interface_id,
                iface,
                hook,
            },
        );
    }
    Ok(ToolRegistry { cache, by_name })
}

/// Per-session capability. `principal` is the value we set on
/// the X-Darude-Username header for every call this cap makes —
/// derived once from the SessionContext and frozen for the
/// session's lifetime.
struct GristBridge {
    inner: Rc<Inner>,
    principal: String,
}

impl grist_v1::Server for GristBridge {
    fn list_tables(
        &mut self,
        _params: grist_v1::ListTablesParams,
        mut results: grist_v1::ListTablesResults,
    ) -> Promise<(), capnp::Error> {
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
            let visible: Vec<&WireTableSummary> = resp
                .tables
                .iter()
                .filter(|t| !t.id.starts_with("_grist_"))
                .collect();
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
        let table = pry!(pry!(pry!(params.get()).get_table()).to_str()).to_string();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            // Columns + a head row to extract the row count.
            // Grist's REST doesn't expose a dedicated rowCount;
            // we sql-count for it (one query, cheap).
            let cols_url = format!(
                "{GRIST_BASE}/api/docs/{}/tables/{table}/columns",
                inner.doc_id
            );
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
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        let filter = pry!(pry!(req.get_filter()).to_str()).to_string();
        let sort = pry!(pry!(req.get_sort()).to_str()).to_string();
        let limit = req.get_limit();
        let offset = req.get_offset();
        let inner = self.inner.clone();
        let email = self.principal.clone();
        Promise::from_future(async move {
            let mut url = format!(
                "{GRIST_BASE}/api/docs/{}/tables/{table}/records",
                inner.doc_id
            );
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
            let visible: Vec<&WireRecord> = resp
                .records
                .iter()
                .skip(take_start)
                .collect();
            let mut out = results.get().init_resp().init_records(visible.len() as u32);
            for (i, r) in visible.iter().enumerate() {
                let mut dest = out.reborrow().get(i as u32);
                dest.set_id(r.id);
                let mut fields = dest.init_fields(r.fields.len() as u32);
                for (j, (k, v)) in r.fields.iter().enumerate() {
                    let mut f = fields.reborrow().get(j as u32);
                    f.set_key(k);
                    f.set_value_json(&v.to_string());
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
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
        let recs_reader = pry!(req.get_records());
        let mut new_records: Vec<serde_json::Value> = Vec::with_capacity(recs_reader.len() as usize);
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
            let url = format!(
                "{GRIST_BASE}/api/docs/{}/tables/{table}/records",
                inner.doc_id
            );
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
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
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
            let url = format!(
                "{GRIST_BASE}/api/docs/{}/tables/{table}/records",
                inner.doc_id
            );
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
        let p = pry!(params.get());
        let table = pry!(pry!(p.get_table()).to_str()).to_string();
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
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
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
            let action = serde_json::json!([
                "AddVisibleColumn",
                table,
                id,
                col_info,
            ]);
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
        let req = pry!(pry!(params.get()).get_req());
        let table = pry!(pry!(req.get_table()).to_str()).to_string();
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
                actions.push(serde_json::json!([
                    "RenameColumn", table, column, new_id
                ]));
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
                actions.push(serde_json::json!([
                    "ModifyColumn", table, final_col, col_info
                ]));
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
        let p = pry!(params.get());
        let table = pry!(pry!(p.get_table()).to_str()).to_string();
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
                _ => return Promise::err(capnp::Error::failed(
                    format!("applyActions: action {name} argsJson must be a JSON array")
                )),
            };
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
    iface: String,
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
        .by_name
        .get(&call.iface)
        .ok_or_else(|| anyhow!("tool `{}` not available to this grain", call.iface))?;
    let method = entry
        .iface
        .method(&call.method)
        .ok_or_else(|| anyhow!("`{}` has no method `{}`", call.iface, call.method))?
        .clone();
    let param_schema = reg
        .cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| anyhow!("param schema for `{}` not loaded", call.method))?;
    let result_schema = reg
        .cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| anyhow!("result schema for `{}` not loaded", call.method))?;

    let args = if call.args.is_null() {
        json!({})
    } else {
        call.args.clone()
    };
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
    Ok(value_to_json(&unwrap_result(result_schema, result)))
}

/// Build the param `Value` from a JSON args object. Mirrors code-exec's
/// `build_args`: when the method takes a single inner struct (the
/// `method (req :T)` shape), the args fill that inner struct; otherwise
/// they map onto the param struct's own fields.
fn build_args(param_schema: StructSchema, args: &Json) -> Result<Value> {
    if let Some((field, inner)) = single_struct_field(param_schema) {
        Ok(Value::struct_of([(field, json_to_value(args, inner)?)]))
    } else {
        json_to_value(args, param_schema)
    }
}

/// If `schema` is a struct with exactly one field that is itself a
/// struct (`method (req :T)` / `-> (resp :T)`), return that field's name
/// and inner schema. Lets callers/readers use the inner struct directly.
fn single_struct_field(schema: StructSchema) -> Option<(String, StructSchema)> {
    let fields = schema.get_fields().ok()?;
    if fields.len() != 1 {
        return None;
    }
    let f = fields.get(0);
    if let TypeVariant::Struct(inner) = f.get_type().which() {
        let name = f.get_proto().get_name().ok()?.to_str().ok()?.to_string();
        Some((name, inner.into()))
    } else {
        None
    }
}

/// Unwrap a single-struct-field result (`-> (resp :T)`) to its inner
/// struct, so the formula reads result fields directly.
fn unwrap_result(result_schema: StructSchema, value: Value) -> Value {
    match single_struct_field(result_schema) {
        Some((field, _)) => value.get(&field).cloned().unwrap_or(Value::Null),
        None => value,
    }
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
    let call: ToolCall = match serde_json::from_str(line) {
        Ok(c) => c,
        Err(e) => return json!({ "error": format!("malformed tool call: {e}") }),
    };
    // Snapshot the registry (an Rc clone) and drop the borrow before the
    // await, so a tool call never holds the RefCell across a suspension.
    let reg = match inner.tools.borrow().as_ref() {
        Some(r) => r.clone(),
        None => {
            return json!({ "error": "no tools available yet (no session established)" })
        }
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
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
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

        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    // Capture the grain's tool caps off this session's
                    // requires so formulas can call them (Phase 1).
                    inner.refresh_tools(&ctx.requires);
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
                    let bridge = GristBridge {
                        inner: inner.clone(),
                        principal,
                    };
                    let cap: grist_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new()
                        .add("grist.v1", cap.into_client_hook()))
                })
            });

        tracing::info!("grist-bridge: ready");
        serve_sessions(factory)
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

    // A real web.fetch.v1 cap: echoes the url + maxBytes it received so
    // the test can prove args marshalled in and results marshalled back.
    struct StubWeb;
    impl darude_wire::persistent_capnp::persistent::Server for StubWeb {}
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
            resp.set_body(&format!("fetched {url} (max={max})"));
            resp.set_error("");
            resp.set_truncated(false);
            Promise::ok(())
        }
    }

    // Build a registry holding the stub under its real interface name,
    // the way `refresh_tools` would after a session granted `web`.
    fn registry_with_stub() -> ToolRegistry {
        let (interface_id, schema) =
            darude_wire::schema_for_interface("web.fetch.v1").expect("known interface");
        let cache = SchemaCache::new();
        cache.load(schema).unwrap();
        let iface = cache.interface(interface_id).unwrap();
        let client: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
        let mut by_name = HashMap::new();
        by_name.insert(
            "web.fetch.v1".to_string(),
            ToolEntry {
                interface_id,
                iface,
                hook: client.into_client_hook(),
            },
        );
        ToolRegistry { cache, by_name }
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    #[test]
    fn dispatch_marshals_args_and_results() {
        block_on(async {
            let reg = registry_with_stub();
            // Args are the inner FetchRequest fields; build_args wraps
            // them into the method's `req` param, and unwrap_result peels
            // the single `resp` result field back off.
            let call = ToolCall {
                iface: "web.fetch.v1".into(),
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
            let call = ToolCall {
                iface: "nope.v1".into(),
                method: "x".into(),
                args: json!({}),
            };
            let err = dispatch_tool(&reg, &call).await.unwrap_err();
            assert!(err.to_string().contains("not available"), "got: {err}");
        });
    }

    #[test]
    fn unknown_method_is_an_error() {
        block_on(async {
            let reg = registry_with_stub();
            let call = ToolCall {
                iface: "web.fetch.v1".into(),
                method: "nope".into(),
                args: json!({}),
            };
            let err = dispatch_tool(&reg, &call).await.unwrap_err();
            assert!(err.to_string().contains("no method"), "got: {err}");
        });
    }

    #[test]
    fn tool_socket_round_trip() {
        block_on(async {
            let path = std::env::temp_dir()
                .join(format!("grist-tool-test-{}.sock", std::process::id()));
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            *inner.tools.borrow_mut() = Some(Rc::new(registry_with_stub()));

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
                    b"{\"iface\":\"web.fetch.v1\",\"method\":\"fetch\",\"args\":{\"url\":\"http://x\"}}\n",
                )
                .await
                .unwrap();

            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).await.unwrap();
            let reply: Json = serde_json::from_str(line.trim()).unwrap();
            assert!(reply.get("error").is_none(), "unexpected error: {reply}");
            assert_eq!(reply["result"]["status"].as_u64(), Some(200));
            assert_eq!(
                reply["result"]["body"].as_str(),
                Some("fetched http://x (max=0)")
            );

            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn tool_socket_reports_no_tools() {
        block_on(async {
            // Inner with no tools captured yet → a clear error, not a hang.
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let reply =
                process_tool_line(&inner, r#"{"iface":"web.fetch.v1","method":"fetch","args":{}}"#)
                    .await;
            assert!(
                reply["error"].as_str().unwrap_or("").contains("no tools available"),
                "got: {reply}"
            );
        });
    }

    #[test]
    fn malformed_line_is_reported() {
        block_on(async {
            let inner = Rc::new(Inner::new("doc".into()).unwrap());
            let reply = process_tool_line(&inner, "not json").await;
            assert!(
                reply["error"].as_str().unwrap_or("").contains("malformed"),
                "got: {reply}"
            );
        });
    }
}
