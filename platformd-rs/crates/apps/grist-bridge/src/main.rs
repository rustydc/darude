// Grist bridge — capnp-rpc <-> Grist REST.
//
// Runs alongside grist-core inside a grain-per-doc deployment.
// One grain = one Grist instance = one doc. The doc id is set by
// start.sh (created on first launch, persisted to a state file)
// and threaded in via DARUDE_GRIST_DOC_ID.
//
// Auth: grist runs with GRIST_FORWARD_AUTH_HEADER=X-Darude-User
// and treats the header as gospel — no API key, no cookie. The
// bridge sets the header from the session principal on every
// outbound call. Grist auto-provisions the user on first sight
// (forward-auth mode is built for proxies like Authelia /
// oauth2-proxy that do exactly this) and stamps every
// user-action with that identity. Trust boundary: the bridge.
//
// Value encoding: cells go on the wire as JSON text per the
// schema's Field.valueJson. We don't try to type them on this
// side — Grist's REST already speaks JSON for fields, and the
// agent on the other end is comfortable with raw values.

use anyhow::{anyhow, Context as _, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::grist_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde::Deserialize;
use std::rc::Rc;

const GRIST_BASE: &str = "http://127.0.0.1:8484";
const AUTH_HEADER: &str = "X-Darude-User";
const ANON_USER: &str = "anonymous@grain.local";

/// Process-wide state: shared HTTP client and the doc id all
/// calls target. There's exactly one doc per grain, so it lives
/// at process scope rather than per-session.
struct Inner {
    http: reqwest::Client,
    doc_id: String,
}

impl Inner {
    fn new(doc_id: String) -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http, doc_id })
    }
}

/// Per-session capability. `principal_email` is the value we set
/// on the X-Darude-User header for every call this cap makes —
/// derived once from the SessionContext and frozen for the
/// session's lifetime.
struct GristBridge {
    inner: Rc<Inner>,
    principal_email: String,
}

impl grist_v1::Server for GristBridge {
    fn list_tables(
        &mut self,
        _params: grist_v1::ListTablesParams,
        mut results: grist_v1::ListTablesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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
        let email = self.principal_email.clone();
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

        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    let principal_email = if !ctx.principal.username.is_empty() {
                        // Synthesized email scoped to the grain.
                        // grist's forward-auth treats this as the
                        // canonical user identity; the local-part
                        // matches the principal handle, so the UI
                        // shows recognizable names.
                        format!("{}@grain.local", ctx.principal.username)
                    } else {
                        ANON_USER.to_string()
                    };
                    let bridge = GristBridge {
                        inner: inner.clone(),
                        principal_email,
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
