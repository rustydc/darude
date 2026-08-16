// capscript — persistent, user-editable Python scripts whose namespace
// is the grain's stash (docs/capscript.md).
//
// The skeleton stage: a PROJECT (flat set of .py files in the grain's
// private state) edited through the grain's web UI, run on demand
// against a CapSet built fresh per run from `Self.held()` — every cap
// shared into this grain is a script global under its stash label, and
// every call the script makes is an ordinary audited caretaker
// crossing. The interpreter loop is the shared darude-monty-driver
// (the same executor behind code-exec).
//
// Not here yet, by design (the doc's build order): deployments, the
// synthesized served interface, capability()/forward() (scripted
// delegation), trigger bindings, HtmlService. This stage proves
// stash-as-namespace end to end: share a cap in, reference it by
// label, run, see the audit rows.

mod closures;
mod deploy;
mod synth;
mod ui;

use anyhow::Result;
use capnp::capability::FromClientHook;
use darude_monty_driver::{drive, CapSet};
use darude_runtime::self_;
use darude_runtime::sessions::{SessionContext, SessionProvides};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Latest Self handle, shared between the session factory (which
/// receives it at handshake) and the HTTP UI (which enumerates the
/// stash and runs scripts against it). The platform channel delivers
/// it at boot; later sessions refresh it.
pub type SelfCell = Rc<RefCell<Option<self_::Client>>>;

const PROJECT_DIR: &str = "project";
const RUNS_FILE: &str = "runs.jsonl";
const DEFAULT_MAIN: &str = r#"# CapsScript — the stash is the namespace.
#
# Share a cap into this grain (powerbox) and its label becomes a
# global here: `await fetch.fetch(url=...)`, `await notes.readPage(...)`.
# Files in this project concatenate in name order into one script;
# the final expression is the run's result.

"hello from capscript"
"#;

// ---------------------------------------------------------------------------
// Project store: a flat set of .py files under state/project/.

pub fn project_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(PROJECT_DIR)
}

/// Flat names only: a single path component ending in `.py`, from a
/// conservative charset. This is the write-side gate that keeps the
/// editor API from ever touching anything outside the project dir.
pub fn valid_file_name(name: &str) -> bool {
    if !name.ends_with(".py") || name.len() > 128 {
        return false;
    }
    let stem = &name[..name.len() - 3];
    !stem.is_empty()
        && stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Ensure the project dir exists with a starter main.py on first boot.
pub fn init_project(state_dir: &Path) -> std::io::Result<()> {
    let dir = project_dir(state_dir);
    std::fs::create_dir_all(&dir)?;
    if list_files(state_dir)?.is_empty() {
        std::fs::write(dir.join("main.py"), DEFAULT_MAIN)?;
    }
    Ok(())
}

/// Project file names, sorted — the concatenation order (documented in
/// the starter file: files run in name order, Apps Script style).
pub fn list_files(state_dir: &Path) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    let dir = project_dir(state_dir);
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if valid_file_name(&name) && entry.file_type()?.is_file() {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

pub fn read_file(state_dir: &Path, name: &str) -> Option<String> {
    if !valid_file_name(name) {
        return None;
    }
    std::fs::read_to_string(project_dir(state_dir).join(name)).ok()
}

pub fn write_file(state_dir: &Path, name: &str, content: &str) -> std::io::Result<()> {
    if !valid_file_name(name) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad file name"));
    }
    std::fs::create_dir_all(project_dir(state_dir))?;
    std::fs::write(project_dir(state_dir).join(name), content)
}

pub fn delete_file(state_dir: &Path, name: &str) -> std::io::Result<()> {
    if !valid_file_name(name) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad file name"));
    }
    std::fs::remove_file(project_dir(state_dir).join(name))
}

/// The head script: project files concatenated in name order (one
/// shared namespace, Apps Script's model — see docs/capscript.md,
/// "multiple files").
pub fn assemble(state_dir: &Path) -> std::io::Result<String> {
    let mut script = String::new();
    for name in list_files(state_dir)? {
        if let Some(text) = read_file(state_dir, &name) {
            script.push_str(&text);
            if !script.ends_with('\n') {
                script.push('\n');
            }
        }
    }
    Ok(script)
}

// ---------------------------------------------------------------------------
// Runs log: one JSON line per run, newest last, in private state.

#[derive(Serialize, Deserialize, Clone)]
pub struct RunRecord {
    pub ts_millis: u64,
    pub ok: bool,
    pub result: String,
    pub stdout: String,
    pub error: String,
    /// Stash labels that were in scope for this run — "what could it
    /// touch", next to "what happened" (the platform audit log has the
    /// caretaker rows; this is the script-side view).
    pub globals: Vec<String>,
}

pub fn append_run(state_dir: &Path, rec: &RunRecord) {
    let line = match serde_json::to_string(rec) {
        Ok(l) => l,
        Err(_) => return,
    };
    let path = state_dir.join(RUNS_FILE);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// The most recent `limit` runs, newest first.
pub fn read_runs(state_dir: &Path, limit: usize) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(state_dir.join(RUNS_FILE)) else {
        return Vec::new();
    };
    let mut runs: Vec<RunRecord> =
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    runs.reverse();
    runs.truncate(limit);
    runs
}

// ---------------------------------------------------------------------------
// Stash → CapSet: the namespace, enumerated fresh per run.

#[derive(Serialize, Clone)]
pub struct StashInfo {
    pub label: String,
    pub interface: String,
    pub rights: Vec<String>,
    /// The entry's callable surface, introspected from its schema —
    /// what the editor's autocomplete offers after `label.`.
    pub methods: Vec<MethodDoc>,
    /// The interface's own doc comment, read off the schema bytes
    /// (the build step injects source-extracted docs into sourceInfo).
    pub doc: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct MethodDoc {
    pub name: String,
    /// Parameters as the script addresses them: the single-struct
    /// unwrap applied (a `m (req :T)` method lists T's fields), same
    /// as the dispatch path and every other lowering.
    pub params: Vec<FieldDoc>,
    /// Result fields, unwrapped the same way — what the returned dict
    /// carries.
    pub results: Vec<FieldDoc>,
    /// The comment block above the method in the schema source,
    /// carried by the schema bytes' sourceInfo.
    pub doc: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct FieldDoc {
    pub name: String,
    pub ty: String,
    /// The field's own doc comment from the schema, when present.
    pub doc: Option<String>,
}

/// Human-readable capnp type name for autocomplete detail strings.
fn type_name(t: capnp::introspect::TypeVariant) -> String {
    use capnp::introspect::TypeVariant as T;
    match t {
        T::Void => "void".into(),
        T::Bool => "bool".into(),
        T::Int8 | T::Int16 | T::Int32 | T::Int64 => "int".into(),
        T::UInt8 | T::UInt16 | T::UInt32 | T::UInt64 => "uint".into(),
        T::Float32 | T::Float64 => "float".into(),
        T::Text => "text".into(),
        T::Data => "data".into(),
        T::Enum(_) => "enum".into(),
        T::Struct(_) => "struct".into(),
        T::List(_) => "list".into(),
        T::AnyPointer => "any".into(),
        T::Capability => "cap".into(),
    }
}

/// Struct fields as (name, type, doc) docs; field docs read off the
/// loaded schema's sourceInfo via the cache.
fn field_docs(
    cache: &darude_runtime::introspect::SchemaCache,
    schema: capnp::schema::StructSchema,
) -> Vec<FieldDoc> {
    let Ok(fields) = schema.get_fields() else { return Vec::new() };
    let struct_id = schema.get_proto().get_id();
    let mut out = Vec::new();
    for f in fields.iter() {
        let Ok(name) = f.get_proto().get_name().and_then(|n| Ok(n.to_str()?.to_string())) else {
            continue;
        };
        let doc = cache.member_doc(struct_id, &name);
        out.push(FieldDoc { name, ty: type_name(f.get_type().which()), doc });
    }
    out
}

/// Introspect an interface's callable surface from its schema bytes,
/// with the single-struct unwrap applied to params and results — the
/// same shape the driver dispatches and the model's tools see. Docs
/// ride the bytes themselves: the build step injects source-extracted
/// docs into each CGR's sourceInfo (darude-schema-docs), and the
/// SchemaCache surfaces them — so a foreign interface whose schema
/// went through the same pass is documented here too, no registry
/// join needed.
pub fn method_docs(iface_id: u64, schema_bytes: &[u8]) -> (Vec<MethodDoc>, Option<String>) {
    let cache = darude_runtime::introspect::SchemaCache::new();
    if cache.load(schema_bytes).is_err() {
        return (Vec::new(), None);
    }
    let Ok(iface) = cache.interface(iface_id) else { return (Vec::new(), None) };
    let mut out = Vec::new();
    for m in &iface.methods {
        let unwrapped = |type_id: u64| -> Vec<FieldDoc> {
            let Some(schema) = cache.struct_schema(type_id) else { return Vec::new() };
            match darude_monty_driver::single_struct_field(schema) {
                Some((_, inner)) => field_docs(&cache, inner),
                None => field_docs(&cache, schema),
            }
        };
        out.push(MethodDoc {
            name: m.name.clone(),
            params: unwrapped(m.param_type_id),
            results: unwrapped(m.result_type_id),
            doc: m.doc.clone(),
        });
    }
    (out, iface.doc)
}

/// The runtime-declared `many:` slot that IS the stash (docs/
/// grain-abi-v2.md "Slots" — "tools" is convention, not platform
/// magic). Declared at registration; slot-targeted offers land here.
pub const TOOLS_SLOT: &str = "tools";

/// Enumerate the stash from `Self.held()`: the `tools` slot's
/// bindings (slot-targeted offers) plus the loose entries
/// (tool-channel offers, saved caps). Grants and saved caps both
/// count, since the inline cap is lazy either way (a saved cap
/// restores on first call). Schema bytes come from the compiled
/// registry when the interface is known, else from `Self.get(label)`
/// (the platform's registry learns foreign interfaces at their grain's
/// handshake), so a cap of an interface this binary never linked still
/// becomes a callable global.
pub async fn stash_entries(sc: &self_::Client) -> Vec<(StashInfo, Box<dyn capnp::private::capability::ClientHook>, u64, Vec<u8>)> {
    let mut out = Vec::new();
    let resp = match sc.held_request().send().promise.await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("capscript: self.held: {e}");
            return out;
        }
    };
    // Collect the wire rows first (the reader can't stay borrowed
    // across the awaits a schema fallback needs).
    struct Row {
        label: String,
        interface: String,
        rights: Vec<String>,
        hook: Box<dyn capnp::private::capability::ClientHook>,
    }
    fn read_row(e: darude_wire::self_v1_capnp::self_::entry::Reader<'_>) -> Option<Row> {
        let label = e.get_label().ok().and_then(|t| t.to_str().ok()).unwrap_or("").to_string();
        let interface =
            e.get_interface().ok().and_then(|t| t.to_str().ok()).unwrap_or("").to_string();
        if label.is_empty() || !e.has_cap() {
            return None;
        }
        let mut rights = Vec::new();
        if let Ok(rs) = e.get_rights() {
            for r in rs.iter() {
                if let Some(s) = r.ok().and_then(|t| t.to_str().ok()) {
                    rights.push(s.to_string());
                }
            }
        }
        let carrier = e.get_cap().get_as_capability::<self_::Client>().ok()?;
        Some(Row { label, interface, rights, hook: carrier.into_client_hook() })
    }
    let mut rows = Vec::new();
    if let Ok(slots) = resp.get().and_then(|r| r.get_slots()) {
        for s in slots.iter() {
            let name = s.get_name().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
            if name != TOOLS_SLOT {
                continue;
            }
            let Ok(bindings) = s.get_bindings() else { continue };
            rows.extend(bindings.iter().filter_map(read_row));
        }
    }
    if let Ok(entries) = resp.get().and_then(|r| r.get_entries()) {
        rows.extend(entries.iter().filter_map(read_row));
    }
    for row in rows {
        // Schema: compiled registry first, else ask Self.get for the
        // bytes the platform's schema registry holds.
        let compiled = darude_wire::compiled_schema_for_interface(&row.interface)
            .map(|(id, bytes)| (id, bytes.to_vec()));
        let (iface_id, schema) = match compiled {
            Some(x) => x,
            None => {
                let mut req = sc.get_request();
                req.get().set_label(&row.label);
                match req.send().promise.await {
                    Ok(r) => {
                        let Ok(g) = r.get() else { continue };
                        if !g.get_found() {
                            continue;
                        }
                        let id = g.get_interface_id();
                        let Ok(schema) = g.get_schema() else { continue };
                        if schema.is_empty() {
                            tracing::warn!(
                                label = %row.label, interface = %row.interface,
                                "capscript: no schema for stash entry; skipping"
                            );
                            continue;
                        }
                        (id, schema.to_vec())
                    }
                    Err(e) => {
                        tracing::warn!(label = %row.label, "capscript: self.get: {e}");
                        continue;
                    }
                }
            }
        };
        let (methods, doc) = method_docs(iface_id, &schema);
        out.push((
            StashInfo { label: row.label, interface: row.interface, rights: row.rights, methods, doc },
            row.hook,
            iface_id,
            schema,
        ));
    }
    out
}

/// One run of head: enumerate the stash, build a fresh CapSet (each
/// run gets its own SchemaCache, like code-exec's per-call sets),
/// drive the assembled script, append to the runs log.
pub async fn run_project(sc: &self_::Client, state_dir: &Path) -> RunRecord {
    let ts_millis = now_millis();
    let script = match assemble(state_dir) {
        Ok(s) => s,
        Err(e) => {
            let rec = RunRecord {
                ts_millis,
                ok: false,
                result: String::new(),
                stdout: String::new(),
                error: format!("read project: {e}"),
                globals: Vec::new(),
            };
            append_run(state_dir, &rec);
            return rec;
        }
    };
    // capability() sites: rewrite to the __capability host call (head
    // runs mint session-scoped closure caps, same as serving).
    let analysis = match closures::analyze(&script) {
        Ok(a) => a,
        Err(e) => {
            let rec = RunRecord {
                ts_millis,
                ok: false,
                result: String::new(),
                stdout: String::new(),
                error: e,
                globals: Vec::new(),
            };
            append_run(state_dir, &rec);
            return rec;
        }
    };
    let set = Rc::new(CapSet::new());
    let mut globals = Vec::new();
    for (info, hook, iface_id, schema) in stash_entries(sc).await {
        match set.add_with_schema(Some(&info.label), iface_id, hook, &schema) {
            Ok(name) => globals.push(name),
            Err(e) => {
                tracing::warn!(label = %info.label, "capscript: stash entry unusable: {e}");
            }
        }
    }
    let sites: std::collections::BTreeMap<String, closures::ClosureSite> =
        analysis.sites.iter().map(|s| (s.path.clone(), s.clone())).collect();
    let host = deploy::capability_host(
        set.clone(),
        Rc::new(sites),
        deploy::load_state(state_dir).key,
        state_dir.to_path_buf(),
        Rc::new(RefCell::new(Some(sc.clone()))),
    );
    let mut hooks = std::collections::HashMap::new();
    hooks.insert(closures::HOST_FN.to_string(), host);
    let out = darude_monty_driver::drive_with_hooks(
        analysis.transformed,
        set,
        Vec::new(),
        Vec::new(),
        hooks,
    )
    .await;
    let rec = RunRecord {
        ts_millis,
        ok: out.ok,
        result: out.result,
        stdout: out.stdout,
        error: out.error,
        globals,
    };
    append_run(state_dir, &rec);
    rec
}

pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        init_project(&state_dir)?;

        let self_cell: SelfCell = Rc::new(RefCell::new(None));
        // The served state: rebuilt on boot from the active deployment
        // and swapped in place on deploy (interface id and ordinals
        // are stable, so live sessions' dispatch picks up the new
        // function bodies without a rewire; only the FIRST deploy
        // needs a re-handshake to publish the provide).
        let served_cell: deploy::ServedCell = Rc::new(RefCell::new(
            deploy::load_served(&state_dir).ok().flatten().map(Rc::new),
        ));
        let factory_cell = self_cell.clone();
        let factory_served = served_cell.clone();
        let factory_state_dir = state_dir.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let self_cell = factory_cell.clone();
                let served_cell = factory_served.clone();
                let state_dir = factory_state_dir.clone();
                Box::pin(async move {
                    let mut ctx = ctx;
                    // The stash is pull-only: keep the freshest Self
                    // handle for the UI's enumerate + run. No provider
                    // slots to merge (fully dynamic — no manifest tool
                    // slots), so no pull_from_self here.
                    if let Some(sc) = ctx.requires.take::<self_::Client>("self") {
                        *self_cell.borrow_mut() = Some(sc);
                    }
                    // restorable.v1: rebuild vended sub-caps (function
                    // caps, closures) from their recreate keys after a
                    // hibernation — the durable half of scripted
                    // delegation (docs/capscript.md bite three).
                    let restorer: darude_wire::restorable_capnp::restorable::Client =
                        capnp_rpc::new_client(deploy::Restorer {
                            state_dir: state_dir.clone(),
                            self_cell: self_cell.clone(),
                            served: served_cell.clone(),
                        });
                    let mut provides = SessionProvides::new().add(
                        "restorable.v1",
                        capnp::capability::FromClientHook::into_client_hook(restorer),
                    );
                    // Serve the synthesized project interface once a
                    // deployment exists.
                    let served = served_cell.borrow().clone();
                    if let Some(s) = served {
                        let server = deploy::ScriptServer {
                            state_dir,
                            self_cell: self_cell.clone(),
                            served: served_cell.clone(),
                        };
                        let hook: Box<dyn capnp::private::capability::ClientHook> =
                            Box::new(capnp_rpc::local::Client::new(server));
                        provides = provides.add_with_schema(
                            s.iface_name.clone(),
                            hook,
                            s.synth.interface_id,
                            s.synth.cgr.clone(),
                        );
                    }
                    Ok(provides)
                })
            });
        // The stash, reified as a declared runtime slot (docs/
        // grain-abi-v2.md "Slots"): an UNTYPED `many:` slot named
        // "tools" — any interface may be offered into it, but only by
        // explicit pick (auto-route never guesses into a catch-all).
        // Scripts keep calling bindings by label out of Self.held().
        let profile = darude_runtime::sessions::GrainProfile {
            slots: vec![darude_runtime::sessions::SlotDecl {
                name: "tools".into(),
                interface: String::new(),
                rights: Vec::new(),
                many: true,
                doc: "capabilities scripts can call by label".into(),
            }],
            ..Default::default()
        };
        tokio::task::spawn_local(async move {
            if let Err(e) = darude_runtime::sessions::serve_grain(factory, profile).await {
                tracing::warn!("capscript: serve_grain ended: {e}");
            }
        });
        tracing::info!("capscript: ready");

        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            ui::serve(socket, self_cell, served_cell, state_dir).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;
    use darude_wire::web_fetch_v1_capnp::web_fetch_v1;

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    fn temp_state() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "capscript-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        // Fresh every time: tests run in one process, so a stale dir
        // from a prior panicked run must not leak files in.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_names_are_gated() {
        assert!(valid_file_name("main.py"));
        assert!(valid_file_name("10-util.py"));
        assert!(!valid_file_name("../evil.py"));
        assert!(!valid_file_name("a/b.py"));
        assert!(!valid_file_name("noext"));
        assert!(!valid_file_name(".py"));
        assert!(!valid_file_name("nul\0.py"));
    }

    #[test]
    fn project_store_round_trips_and_assembles_in_name_order() {
        let state = temp_state();
        init_project(&state).unwrap();
        // First boot seeds main.py.
        assert_eq!(list_files(&state).unwrap(), vec!["main.py".to_string()]);
        write_file(&state, "b.py", "x = 2\n").unwrap();
        write_file(&state, "a.py", "x = 1\n").unwrap();
        write_file(&state, "main.py", "x\n").unwrap();
        assert_eq!(
            list_files(&state).unwrap(),
            vec!["a.py".to_string(), "b.py".to_string(), "main.py".to_string()]
        );
        // Name order: a (x=1), b (x=2), main (x) → 2.
        assert_eq!(assemble(&state).unwrap(), "x = 1\nx = 2\nx\n");
        delete_file(&state, "b.py").unwrap();
        assert_eq!(assemble(&state).unwrap(), "x = 1\nx\n");
        let _ = std::fs::remove_dir_all(&state);
    }

    // Stub web.fetch.v1 the stub Self vends — the same shape the
    // driver's tests use, so a run exercises the real pull → CapSet →
    // drive path.
    struct StubWeb;
    impl darude_wire::persistent_capnp::persistent::Server for StubWeb {}
    impl web_fetch_v1::Server for StubWeb {
        fn fetch(
            &mut self,
            params: web_fetch_v1::FetchParams,
            mut results: web_fetch_v1::FetchResults,
        ) -> Promise<(), capnp::Error> {
            let url = capnp_rpc::pry!(capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_req())
                .get_url())
            .to_str()
            .unwrap_or("")
            .to_string();
            let mut resp = results.get().init_resp();
            resp.set_status(200);
            resp.set_body(format!("fetched {url}"));
            Promise::ok(())
        }
    }

    // A stub self.v1: held() carries one grant-sourced entry labelled
    // `web`, its inline cap a live StubWeb.
    struct StubSelf;
    impl darude_wire::introspectable_capnp::introspectable::Server for StubSelf {
        fn what_am_i(
            &mut self,
            _: darude_wire::introspectable_capnp::introspectable::WhatAmIParams,
            _: darude_wire::introspectable_capnp::introspectable::WhatAmIResults,
        ) -> Promise<(), capnp::Error> {
            Promise::ok(())
        }
    }
    impl self_::Server for StubSelf {
        fn held(
            &mut self,
            _: self_::HeldParams,
            mut results: self_::HeldResults,
        ) -> Promise<(), capnp::Error> {
            let mut list = results.get().init_entries(2);
            {
                let mut e = list.reborrow().get(0);
                e.set_label("web");
                e.set_interface("web.fetch.v1");
                e.set_source(self_::Source::Grant);
                let cap: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
                e.init_cap().set_as_capability(cap.into_client_hook());
            }
            {
                // A label-less entry: skipped by the stash walk.
                let mut e = list.reborrow().get(1);
                e.set_interface("web.fetch.v1");
                let cap: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
                e.init_cap().set_as_capability(cap.into_client_hook());
            }
            Promise::ok(())
        }
    }

    #[test]
    fn run_project_pulls_stash_and_drives_the_script() {
        // The milestone slice in miniature: a cap "shared into the
        // grain" (the stub Self's stash) becomes the `web` global, the
        // project calls it, the result and the run record land.
        let state = temp_state();
        init_project(&state).unwrap();
        write_file(
            &state,
            "main.py",
            "r = await web.fetch(url=\"http://x\")\nr[\"body\"]\n",
        )
        .unwrap();
        block_on(async {
            let sc: self_::Client = capnp_rpc::new_client(StubSelf);
            let rec = run_project(&sc, &state).await;
            assert!(rec.ok, "error: {}", rec.error);
            assert_eq!(rec.result, "fetched http://x");
            assert_eq!(rec.globals, vec!["web".to_string()]);
        });
        let runs = read_runs(&state, 10);
        assert_eq!(runs.len(), 1);
        assert!(runs[0].ok);
        assert_eq!(runs[0].result, "fetched http://x");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn run_project_reports_compile_errors_and_logs_them() {
        let state = temp_state();
        init_project(&state).unwrap();
        write_file(&state, "main.py", "def broken(:\n").unwrap();
        block_on(async {
            let sc: self_::Client = capnp_rpc::new_client(StubSelf);
            let rec = run_project(&sc, &state).await;
            assert!(!rec.ok);
            assert!(rec.error.contains("compile error"), "error: {}", rec.error);
        });
        assert_eq!(read_runs(&state, 10).len(), 1);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn method_docs_unwrap_the_single_struct_shape() {
        // web.fetch.v1's fetch(req: FetchRequest) -> (resp: FetchResponse)
        // must present as fetch(url, maxBytes) -> {status, contentType, ...}
        // — the same unwrapped view the dispatch path uses.
        let (iface_id, schema) =
            darude_wire::compiled_schema_for_interface("web.fetch.v1").expect("registry");
        let (docs, _) = method_docs(iface_id, schema);
        let fetch = docs.iter().find(|m| m.name == "fetch").expect("fetch method");
        let param_names: Vec<&str> = fetch.params.iter().map(|p| p.name.as_str()).collect();
        assert!(param_names.contains(&"url"), "params: {param_names:?}");
        assert!(param_names.contains(&"maxBytes"), "params: {param_names:?}");
        assert_eq!(fetch.params.iter().find(|p| p.name == "url").unwrap().ty, "text");
        let result_names: Vec<&str> = fetch.results.iter().map(|p| p.name.as_str()).collect();
        assert!(result_names.contains(&"status"), "results: {result_names:?}");
        assert!(result_names.contains(&"body"), "results: {result_names:?}");
    }

    #[test]
    fn method_docs_surface_schema_borne_comments() {
        // self.v1's held() carries a schema-source doc block; it must
        // arrive on the MethodDoc off the injected schema bytes.
        let (iface_id, schema) =
            darude_wire::compiled_schema_for_interface("self.v1").expect("registry");
        let (docs, _) = method_docs(iface_id, schema);
        let held = docs.iter().find(|m| m.name == "held").expect("held");
        let doc = held.doc.as_deref().expect("held doc");
        assert!(doc.contains("authority surface"), "doc: {doc}");
    }

    #[test]
    fn runs_log_reads_newest_first_and_truncates() {
        let state = temp_state();
        for i in 0..5u64 {
            append_run(
                &state,
                &RunRecord {
                    ts_millis: i,
                    ok: true,
                    result: format!("r{i}"),
                    stdout: String::new(),
                    error: String::new(),
                    globals: Vec::new(),
                },
            );
        }
        let runs = read_runs(&state, 3);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].result, "r4");
        assert_eq!(runs[2].result, "r2");
        let _ = std::fs::remove_dir_all(&state);
    }
}
