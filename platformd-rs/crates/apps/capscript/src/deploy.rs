// Deployments + the served interface (docs/capscript.md, stage two).
//
// A DEPLOY freezes head into `state/deployments/<v>/`, synthesizes the
// project's capnp interface from its functions (synth.rs), and swaps
// the active version atomically (deploy.json rewrite). Triggers and
// the served cap execute the ACTIVE deployment; the editor keeps
// running head. The ordinal ledger and the project key persist in
// deploy.json so the interface id and method ordinals stay stable
// across deploys — the consumer contract.
//
// SERVING is the bridges' generic dispatch in reverse: a raw
// `capnp::capability::Server` receives (interface_id, ordinal), reads
// the params off the wire via the synthesized schema, assembles the
// active deployment's source plus a generated call line, runs it
// through the shared Monty driver against the stash (the same CapSet a
// head run gets), and marshals the returned value into the typed
// result struct. Every serving run lands in the runs log like an
// editor run, tagged with the entry function.

use crate::synth::{self, FnSig, PyTy, Synthesized};
use crate::SelfCell;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const DEPLOY_FILE: &str = "deploy.json";
const DEPLOYMENTS_DIR: &str = "deployments";

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct DeployState {
    /// Stable id-derivation root, minted at first deploy.
    pub key: String,
    /// Platform-facing dotted interface name, minted with the key.
    pub iface_name: String,
    /// Active version (1-based); None before the first deploy.
    pub active: Option<u32>,
    /// Method name → ordinal, append-only across deploys.
    pub ledger: BTreeMap<String, u16>,
    pub history: Vec<VersionRow>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VersionRow {
    pub version: u32,
    pub ts_millis: u64,
    pub functions: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn load_state(state_dir: &Path) -> DeployState {
    std::fs::read_to_string(state_dir.join(DEPLOY_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(state_dir: &Path, st: &DeployState) -> Result<()> {
    let tmp = state_dir.join(format!("{DEPLOY_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
    std::fs::rename(&tmp, state_dir.join(DEPLOY_FILE))?;
    Ok(())
}

fn version_dir(state_dir: &Path, v: u32) -> PathBuf {
    state_dir.join(DEPLOYMENTS_DIR).join(v.to_string())
}

/// The active deployment's assembled source (files in name order,
/// same rule as head).
pub fn assemble_active(state_dir: &Path, st: &DeployState) -> Result<String> {
    let v = st.active.ok_or_else(|| anyhow!("no active deployment"))?;
    let dir = version_dir(state_dir, v);
    let mut names: Vec<String> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| crate::valid_file_name(n))
        .collect();
    names.sort();
    let mut script = String::new();
    for n in names {
        script.push_str(&std::fs::read_to_string(dir.join(n))?);
        if !script.ends_with('\n') {
            script.push('\n');
        }
    }
    Ok(script)
}

pub struct DeployOutcome {
    pub version: u32,
    pub functions: Vec<String>,
    pub warnings: Vec<String>,
    pub iface_name: String,
    pub first_deploy: bool,
}

/// Deploy head: enumerate, lint against the active version, synthesize
/// (extending the ledger), freeze the file-set, swap.
pub fn deploy(state_dir: &Path) -> Result<DeployOutcome> {
    let head = crate::assemble(state_dir)?;
    let fns = synth::enumerate_functions(&head);
    if fns.is_empty() {
        return Err(anyhow!(
            "no entry points: a deployment serves the project's top-level \
             functions, and this project declares none"
        ));
    }
    let mut st = load_state(state_dir);
    let first_deploy = st.active.is_none();
    if st.key.is_empty() {
        // Mint the stable identity once. The short key doubles as the
        // interface-name disambiguator (two script grains must not
        // collide in the platform registry).
        let mut seed = [0u8; 8];
        getrandom_fallback(&mut seed);
        st.key = hex(&seed);
        st.iface_name = format!("script.{}.v1", &st.key[..8]);
    }
    let old_fns = match st.active {
        Some(_) => synth::enumerate_functions(&assemble_active(state_dir, &st)?),
        None => Vec::new(),
    };
    let warnings = synth::evolution_lint(&st.ledger, &old_fns, &fns);
    // Closure analysis: author errors (bad capability() usage) fail
    // the deploy with the analyzer's message.
    let analysis = crate::closures::analyze(&head).map_err(|e| anyhow!("{e}"))?;
    let s = synth::synthesize(&st.key, &st.ledger, &fns, &analysis.sites)?;
    st.ledger = s.ordinals;

    let version = st.history.last().map(|r| r.version + 1).unwrap_or(1);
    let dir = version_dir(state_dir, version);
    std::fs::create_dir_all(&dir)?;
    for name in crate::list_files(state_dir)? {
        if let Some(content) = crate::read_file(state_dir, &name) {
            std::fs::write(dir.join(&name), content)?;
        }
    }
    let functions: Vec<String> = fns.iter().map(|f| f.name.clone()).collect();
    st.history.push(VersionRow {
        version,
        ts_millis: crate::now_millis(),
        functions: functions.clone(),
        warnings: warnings.clone(),
    });
    st.active = Some(version);
    save_state(state_dir, &st)?;
    Ok(DeployOutcome { version, functions, warnings, iface_name: st.iface_name, first_deploy })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Random-ish bytes without a rand dependency: time + pid mixed
/// through FNV. Uniqueness matters (registry names), not secrecy.
fn getrandom_fallback(out: &mut [u8]) {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in crate::now_millis()
        .to_le_bytes()
        .iter()
        .chain(std::process::id().to_le_bytes().iter())
    {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for (i, o) in out.iter_mut().enumerate() {
        h = h.wrapping_mul(0x100000001b3) ^ (i as u64);
        *o = (h >> 24) as u8;
    }
}

// ---------------------------------------------------------------------------
// Serving: the raw dynamic server for the synthesized interface.

/// Everything a dispatch needs about the active deployment, rebuilt on
/// (re)load: the synthesized schema in a cache, and the signatures by
/// ordinal.
pub struct Served {
    pub synth: Synthesized,
    pub cache: darude_runtime::introspect::SchemaCache,
    /// ordinal → signature; None = placeholder (deleted function).
    pub by_ordinal: Vec<Option<FnSig>>,
    pub iface_name: String,
    /// The reserved delegation vend's ordinal (synth::GET_FUNCTION).
    pub get_function_ordinal: u16,
}

/// Build the serving state from the active deployment, or None before
/// the first deploy.
pub fn load_served(state_dir: &Path) -> Result<Option<Served>> {
    let st = load_state(state_dir);
    if st.active.is_none() {
        return Ok(None);
    }
    let src = assemble_active(state_dir, &st)?;
    let fns = synth::enumerate_functions(&src);
    let analysis = crate::closures::analyze(&src).map_err(|e| anyhow!("{e}"))?;
    let synth = synth::synthesize(&st.key, &st.ledger, &fns, &analysis.sites)?;
    let cache = darude_runtime::introspect::SchemaCache::new();
    cache.load(&synth.cgr).map_err(|e| anyhow!("load synthesized schema: {e}"))?;
    let count = synth.ordinals.values().copied().max().map(|m| m as usize + 1).unwrap_or(0);
    let mut by_ordinal: Vec<Option<FnSig>> = vec![None; count];
    for f in &fns {
        by_ordinal[synth.ordinals[&f.name] as usize] = Some(f.clone());
    }
    // From synth.ordinals, not st.ledger: synthesize reserves the vend
    // even on a ledger persisted before it existed.
    let get_function_ordinal = synth.ordinals[synth::GET_FUNCTION];
    Ok(Some(Served { synth, cache, by_ordinal, iface_name: st.iface_name, get_function_ordinal }))
}

/// The raw capnp server: dispatches synthesized-interface calls into
/// deployed function bodies via the Monty driver.
/// Shared, swappable serving state: None before the first deploy.
pub type ServedCell = Rc<RefCell<Option<Rc<Served>>>>;

pub struct ScriptServer {
    pub state_dir: PathBuf,
    pub self_cell: SelfCell,
    pub served: ServedCell,
}

impl capnp::capability::Server for ScriptServer {
    fn dispatch_call(
        &mut self,
        interface_id: u64,
        method_id: u16,
        params: capnp::capability::Params<capnp::any_pointer::Owned>,
        results: capnp::capability::Results<capnp::any_pointer::Owned>,
    ) -> capnp::capability::DispatchCallResult {
        use capnp::capability::{DispatchCallResult, Promise};
        let Some(served) = self.served.borrow().clone() else {
            return DispatchCallResult::new(
                Promise::err(capnp::Error::failed("no active deployment".into())),
                false,
            );
        };
        if interface_id != served.synth.interface_id {
            return DispatchCallResult::new(
                Promise::err(capnp::Error::unimplemented(format!(
                    "interface {interface_id:#x} not served"
                ))),
                false,
            );
        }
        if method_id == served.get_function_ordinal {
            let promise = get_function(
                served,
                self.state_dir.clone(),
                self.self_cell.clone(),
                self.served.clone(),
                params,
                results,
            );
            return DispatchCallResult::new(promise, false);
        }
        let Some(Some(sig)) = served.by_ordinal.get(method_id as usize).cloned() else {
            return DispatchCallResult::new(
                Promise::err(capnp::Error::unimplemented(
                    "method removed from this project (placeholder slot)".into(),
                )),
                false,
            );
        };
        let promise =
            serve_function_call(served, sig, self.state_dir.clone(), self.self_cell.clone(), params, results);
        DispatchCallResult::new(promise, false)
    }
}

/// A vended single-function cap (docs/capscript.md, "scripted
/// delegation" bite one): serves ONE live function under its own
/// single-method interface id. Holds the shared ServedCell, so a live
/// redeploy applies immediately — the new body serves, and a function
/// deleted from the project answers with the placeholder error, same
/// contract as the project interface.
pub struct FunctionServer {
    pub state_dir: PathBuf,
    pub self_cell: SelfCell,
    pub served: ServedCell,
    pub fn_name: String,
}

impl capnp::capability::Server for FunctionServer {
    fn dispatch_call(
        &mut self,
        interface_id: u64,
        method_id: u16,
        params: capnp::capability::Params<capnp::any_pointer::Owned>,
        results: capnp::capability::Results<capnp::any_pointer::Owned>,
    ) -> capnp::capability::DispatchCallResult {
        use capnp::capability::{DispatchCallResult, Promise};
        let fail = |e: capnp::Error| DispatchCallResult::new(Promise::err(e), false);
        // Recreatable.key (the membrane's eager durability probe): a
        // function cap's recreate key is just its name — everything
        // else re-derives from the active deployment on restore.
        if interface_id == recreatable_type_id() {
            if method_id != 0 {
                return fail(capnp::Error::unimplemented("only key is served".into()));
            }
            let r = answer_key(results, &format!("fn:{}", self.fn_name), &self.fn_name);
            return DispatchCallResult::new(
                match r {
                    Ok(()) => Promise::ok(()),
                    Err(e) => Promise::err(e),
                },
                false,
            );
        }
        let Some(served) = self.served.borrow().clone() else {
            return fail(capnp::Error::failed("no active deployment".into()));
        };
        let Some(&fid) = served.synth.fn_ifaces.get(&self.fn_name) else {
            return fail(capnp::Error::unimplemented(format!(
                "function `{}` was removed from this project (placeholder slot)",
                self.fn_name
            )));
        };
        if interface_id != fid || method_id != 0 {
            return fail(capnp::Error::unimplemented(format!(
                "this cap serves exactly one function (`{}`)",
                self.fn_name
            )));
        }
        let ord = served.synth.ordinals[&self.fn_name] as usize;
        let Some(Some(sig)) = served.by_ordinal.get(ord).cloned() else {
            return fail(capnp::Error::failed("function not in serving state".into()));
        };
        let promise =
            serve_function_call(served, sig, self.state_dir.clone(), self.self_cell.clone(), params, results);
        capnp::capability::DispatchCallResult::new(promise, false)
    }
}

/// The getFunction vend: look the name up among LIVE functions, mint a
/// FunctionServer cap, and answer with the OpaqueCap triple (+found) —
/// the same shape Self.get returns, which the Monty driver reifies
/// into a callable object. The schema shipped is the project CGR (it
/// already contains the function's interface node).
fn get_function(
    served: Rc<Served>,
    state_dir: PathBuf,
    self_cell: SelfCell,
    served_cell: ServedCell,
    params: capnp::capability::Params<capnp::any_pointer::Owned>,
    mut results: capnp::capability::Results<capnp::any_pointer::Owned>,
) -> capnp::capability::Promise<(), capnp::Error> {
    use darude_runtime::introspect::{CapRef, Value};
    capnp::capability::Promise::from_future(async move {
        let (param_schema, result_schema) =
            method_schemas(&served, synth::GET_FUNCTION)?;
        let name = {
            let p = params.get()?;
            let dyn_reader = p.get_dynamic(param_schema)?;
            darude_runtime::introspect::struct_to_value(dyn_reader)
                .map_err(|e| capnp::Error::failed(e.to_string()))?
                .get("name")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default()
        };
        let out = match served.synth.fn_ifaces.get(&name) {
            Some(&fid) => {
                let hook: Box<dyn capnp::private::capability::ClientHook> =
                    Box::new(capnp_rpc::local::Client::new(FunctionServer {
                        state_dir,
                        self_cell,
                        served: served_cell,
                        fn_name: name.clone(),
                    }));
                Value::struct_of([
                    ("fn".to_string(), Value::Cap(CapRef::new(hook, fid))),
                    ("interfaceId".to_string(), Value::UInt(fid)),
                    ("schema".to_string(), Value::Data(served.synth.cgr.clone())),
                    ("found".to_string(), Value::Bool(true)),
                ])
            }
            None => Value::struct_of([("found".to_string(), Value::Bool(false))]),
        };
        let mut builder = results.get().init_dynamic(result_schema)?;
        darude_runtime::introspect::value_to_struct(&mut builder, &out)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        Ok(())
    })
}

/// One captured environment entry held by a vended closure cap
/// (closures.rs): a data value frozen at mint, or a live cap plus the
/// schema bytes needed to re-inject it into a later run's CapSet.
pub enum EnvEntry {
    Data(darude_runtime::introspect::Value),
    Cap {
        iface_id: u64,
        schema: Vec<u8>,
        hook: Box<dyn capnp::private::capability::ClientHook>,
    },
}

/// A vended closure cap (capability() — docs/capscript.md, scripted
/// delegation bite two). Holds the closure's DESCRIPTION, not a heap:
/// the site path and the frozen env. Each call re-extracts the inner
/// def from the ACTIVE deployment (code is late-bound; captures are
/// not), materializes the env as globals, and drives the shared
/// executor — so a redeploy upgrades every outstanding closure, and a
/// factory whose function vanished answers a clean error.
pub struct ClosureServer {
    pub state_dir: PathBuf,
    pub self_cell: SelfCell,
    pub path: String,
    pub env: Rc<Vec<(String, EnvEntry)>>,
}

impl capnp::capability::Server for ClosureServer {
    fn dispatch_call(
        &mut self,
        interface_id: u64,
        method_id: u16,
        params: capnp::capability::Params<capnp::any_pointer::Owned>,
        results: capnp::capability::Results<capnp::any_pointer::Owned>,
    ) -> capnp::capability::DispatchCallResult {
        use capnp::capability::{DispatchCallResult, Promise};
        let fail = |e: capnp::Error| DispatchCallResult::new(Promise::err(e), false);
        // Recreatable.key (the membrane's eager durability probe):
        // persist the description, save every captured cap durably,
        // answer with the recreate key.
        if interface_id == recreatable_type_id() {
            if method_id != 0 {
                return fail(capnp::Error::unimplemented("only key is served".into()));
            }
            let env = self.env.clone();
            let state_dir = self.state_dir.clone();
            let path = self.path.clone();
            let promise = Promise::from_future(async move {
                let name = path.rsplit('.').next().unwrap_or("").to_string();
                let key = save_closure(&state_dir, &path, &env)
                    .await
                    .map_err(|e| capnp::Error::failed(e.to_string()))?;
                answer_key(results, &key, &name)
            });
            return DispatchCallResult::new(promise, false);
        }
        if method_id != 0 {
            return fail(capnp::Error::unimplemented(
                "a closure cap serves exactly one function".into(),
            ));
        }
        let st = load_state(&self.state_dir);
        let src = match assemble_active(&self.state_dir, &st) {
            Ok(s) => s,
            Err(e) => return fail(capnp::Error::failed(format!("active deployment: {e}"))),
        };
        let analysis = match crate::closures::analyze(&src) {
            Ok(a) => a,
            Err(e) => return fail(capnp::Error::failed(e)),
        };
        let Some(site) = analysis.sites.iter().find(|s| s.path == self.path).cloned() else {
            return fail(capnp::Error::unimplemented(format!(
                "closure `{}` is no longer in the active deployment",
                self.path
            )));
        };
        let promise = serve_closure_call(
            site,
            analysis.transformed,
            st.key,
            self.state_dir.clone(),
            self.self_cell.clone(),
            self.env.clone(),
            params,
            results,
        );
        DispatchCallResult::new(promise, false)
    }
}

/// Run one closure call: the transformed active source + the inner def
/// re-declared at module level + the generated call line, driven with
/// the env materialized as globals (data via extra_globals, caps into
/// the CapSet — env names shadow stash labels, per lexical capture).
#[allow(clippy::too_many_arguments)]
fn serve_closure_call(
    site: crate::closures::ClosureSite,
    transformed_src: String,
    key: String,
    state_dir: PathBuf,
    self_cell: SelfCell,
    env: Rc<Vec<(String, EnvEntry)>>,
    params: capnp::capability::Params<capnp::any_pointer::Owned>,
    mut results: capnp::capability::Results<capnp::any_pointer::Owned>,
) -> capnp::capability::Promise<(), capnp::Error> {
    capnp::capability::Promise::from_future(async move {
        let (iface_id, bytes) =
            synth::synthesize_closure(&key, &site).map_err(|e| capnp::Error::failed(e.to_string()))?;
        let cache = darude_runtime::introspect::SchemaCache::new();
        cache.load(&bytes).map_err(|e| capnp::Error::failed(e.to_string()))?;
        let iface = cache.interface(iface_id).map_err(|e| capnp::Error::failed(e.to_string()))?;
        let m = iface
            .method(&site.sig.name)
            .ok_or_else(|| capnp::Error::failed("closure method not in schema".into()))?;
        let param_schema = cache
            .struct_schema(m.param_type_id)
            .ok_or_else(|| capnp::Error::failed("param schema".into()))?;
        let result_schema = cache
            .struct_schema(m.result_type_id)
            .ok_or_else(|| capnp::Error::failed("result schema".into()))?;
        let args = {
            let p = params.get()?;
            let dyn_reader = p.get_dynamic(param_schema)?;
            darude_runtime::introspect::struct_to_value(dyn_reader)
                .map_err(|e| capnp::Error::failed(e.to_string()))?
        };

        let kwargs: Vec<String> =
            site.sig.params.iter().map(|(n, _)| format!("{n}=__args[\"{n}\"]")).collect();
        let script = format!(
            "{transformed_src}\n{inner}\n__capscript_result = {await_kw}{name}({kwargs})\n__capscript_result\n",
            inner = site.inner_src,
            await_kw = if site.sig.is_async { "await " } else { "" },
            name = site.sig.name,
            kwargs = kwargs.join(", ")
        );

        let set = darude_monty_driver::CapSet::new();
        let mut extra = vec![("__args".to_string(), args)];
        // Env FIRST: captured names shadow stash labels, as lexical
        // capture demands.
        for (name, e) in env.iter() {
            match e {
                EnvEntry::Data(v) => extra.push((name.clone(), v.clone())),
                EnvEntry::Cap { iface_id, schema, hook } => {
                    if let Err(e) =
                        set.add_with_schema(Some(name), *iface_id, hook.add_ref(), schema)
                    {
                        tracing::warn!(name = %name, "closure env cap unusable: {e}");
                    }
                }
            }
        }
        let mut globals = Vec::new();
        // Plain `let` so the RefCell borrow ends before the awaits below.
        let sc = self_cell.borrow().clone();
        if let Some(sc) = sc {
            for (info, hook, iface_id, schema) in crate::stash_entries(&sc).await {
                match set.add_with_schema(Some(&info.label), iface_id, hook, &schema) {
                    Ok(name) => globals.push(name),
                    Err(e) => tracing::warn!(label = %info.label, "closure serve: {e}"),
                }
            }
        }
        let out = darude_monty_driver::drive_with(script, Rc::new(set), Vec::new(), extra).await;
        crate::append_run(
            &state_dir,
            &crate::RunRecord {
                ts_millis: crate::now_millis(),
                ok: out.ok,
                result: format!("[{}] {}", site.path, out.result),
                stdout: out.stdout.clone(),
                error: out.error.clone(),
                globals,
            },
        );
        if !out.ok {
            return Err(capnp::Error::failed(format!(
                "{}: {}",
                site.path,
                if out.error.is_empty() { &out.result } else { &out.error }
            )));
        }
        let value = coerce_result(site.sig.ret, out.result_value, &out.result);
        let outv = darude_runtime::introspect::Value::struct_of([(
            "result".to_string(),
            value,
        )]);
        let mut builder = results.get().init_dynamic(result_schema)?;
        darude_runtime::introspect::value_to_struct(&mut builder, &outv)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// Durability (docs/capscript.md, scripted delegation bite three).
//
// The membrane probes every crossing cap with Persistent.save; a
// sub-object that answers with a recreate key gets a real SturdyRef
// minted platform-side, and a call after this grain hibernates comes
// back through restorable.v1 with that key. So durability here is:
// answer Recreatable.key() with a self-describing key, and rebuild
// from it.
//
//   fn:<name>        — a getFunction sub-cap. Stateless: everything
//                      re-derives from the active deployment.
//   closure:<id>     — a capability() closure. The description
//                      persists in state/closures/<id>.json: the site
//                      path, data captures as JSON, and cap captures
//                      as durable tokens (each captured cap saved
//                      through ITS cap.v1 save — the membrane
//                      answers with a platform token the grain
//                      re-inflates via Self.restore on wake).

const CLOSURES_DIR: &str = "closures";

fn recreatable_type_id() -> u64 {
    use capnp::traits::HasTypeId;
    <darude_wire::restorable_capnp::recreatable::Client as HasTypeId>::TYPE_ID
}

/// Answer Recreatable.key with `key` as the recreate bytes (the
/// membrane mints the real SturdyRef from them) + immediate policy.
fn answer_key(
    mut results: capnp::capability::Results<capnp::any_pointer::Owned>,
    key: &str,
    name: &str,
) -> Result<(), capnp::Error> {
    use darude_wire::persistent_capnp::wakeup_policy;
    use darude_wire::restorable_capnp::recreatable::key_results;
    let any = results.get();
    let mut out: key_results::Builder = any.init_as();
    out.set_object_id(key.as_bytes());
    out.set_name(name);
    let mut p = out.init_policy();
    p.set_kind(wakeup_policy::Kind::Immediate);
    p.set_interval_ms(0);
    Ok(())
}

/// Persist a closure's description and return its recreate key. Cap
/// captures are saved through their OWN cap.v1 save (the membrane
/// answers with a durable platform token); a capture that refuses to
/// save fails the whole save — no silently half-durable closures.
async fn save_closure(
    state_dir: &Path,
    path: &str,
    env: &[(String, EnvEntry)],
) -> Result<String> {
    let mut env_json = Vec::new();
    for (name, e) in env {
        match e {
            EnvEntry::Data(v) => env_json.push(serde_json::json!({
                "name": name,
                "data": darude_runtime::json_value::value_to_json(v),
            })),
            EnvEntry::Cap { iface_id, schema, hook } => {
                use capnp::capability::FromClientHook;
                let client: darude_wire::cap_v1_capnp::cap::Client =
                    FromClientHook::new(hook.add_ref());
                let resp = client.save_request().send().promise.await.map_err(|e| {
                    anyhow!("closure capture `{name}` won't persist: {e}")
                })?;
                let token = String::from_utf8_lossy(resp.get()?.get_token()?).to_string();
                if token.is_empty() {
                    return Err(anyhow!(
                        "closure capture `{name}`: provider returned no durable token"
                    ));
                }
                env_json.push(serde_json::json!({
                    "name": name,
                    "cap": {
                        "ifaceId": iface_id.to_string(),
                        "schema": hex(schema),
                        "token": token,
                    },
                }));
            }
        }
    }
    let doc = serde_json::json!({ "path": path, "env": env_json }).to_string();
    // Content-addressed id: identical saves dedupe to one file.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in doc.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let id = format!("{h:016x}");
    let dir = state_dir.join(CLOSURES_DIR);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(format!("{id}.json")), &doc)?;
    Ok(format!("closure:{id}"))
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// Schema-less JSON → Value for restored data captures. (The schema-
/// directed converter needs a struct schema; env data has none. Bytes
/// captures degrade to base64 Text across a save/restore.)
fn json_to_value_lossy(j: &serde_json::Value) -> darude_runtime::introspect::Value {
    use darude_runtime::introspect::Value as V;
    match j {
        serde_json::Value::Null => V::Null,
        serde_json::Value::Bool(b) => V::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                V::Int(i)
            } else {
                V::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => V::Text(s.clone()),
        serde_json::Value::Array(a) => V::List(a.iter().map(json_to_value_lossy).collect()),
        serde_json::Value::Object(o) => {
            V::Struct(o.iter().map(|(k, v)| (k.clone(), json_to_value_lossy(v))).collect())
        }
    }
}

/// The grain-side restorable.v1 impl: rebuild a vended sub-object from
/// its recreate key after a hibernation. Registered at every session
/// handshake (main.rs).
pub struct Restorer {
    pub state_dir: PathBuf,
    pub self_cell: SelfCell,
    pub served: ServedCell,
}

impl darude_wire::restorable_capnp::restorable::Server for Restorer {
    fn restore(
        &mut self,
        params: darude_wire::restorable_capnp::restorable::RestoreParams,
        mut results: darude_wire::restorable_capnp::restorable::RestoreResults,
    ) -> capnp::capability::Promise<(), capnp::Error> {
        use capnp::capability::Promise;
        use capnp_rpc::pry;
        let oid =
            String::from_utf8_lossy(pry!(pry!(params.get()).get_object_id())).to_string();
        if let Some(name) = oid.strip_prefix("fn:") {
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(FunctionServer {
                    state_dir: self.state_dir.clone(),
                    self_cell: self.self_cell.clone(),
                    served: self.served.clone(),
                    fn_name: name.to_string(),
                }));
            results.get().get_cap().set_as_capability(hook);
            return Promise::ok(());
        }
        let Some(id) = oid.strip_prefix("closure:") else {
            return Promise::err(capnp::Error::unimplemented(format!(
                "unknown recreate key `{oid}`"
            )));
        };
        if !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Promise::err(capnp::Error::failed("malformed closure id".into()));
        }
        let state_dir = self.state_dir.clone();
        let self_cell = self.self_cell.clone();
        let id = id.to_string();
        Promise::from_future(async move {
            let server = restore_closure(&state_dir, &self_cell, &id)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(server));
            results.get().get_cap().set_as_capability(hook);
            Ok(())
        })
    }
}

/// Reload a persisted closure description: data captures from JSON,
/// cap captures re-inflated through Self.restore (lazy caretakers —
/// nothing upstream wakes until the closure actually calls them).
async fn restore_closure(
    state_dir: &Path,
    self_cell: &SelfCell,
    id: &str,
) -> Result<ClosureServer> {
    let raw = std::fs::read_to_string(
        state_dir.join(CLOSURES_DIR).join(format!("{id}.json")),
    )
    .map_err(|_| anyhow!("closure {id}: no persisted description"))?;
    let doc: serde_json::Value = serde_json::from_str(&raw)?;
    let path = doc["path"].as_str().unwrap_or_default().to_string();
    let mut env: Vec<(String, EnvEntry)> = Vec::new();
    for e in doc["env"].as_array().cloned().unwrap_or_default() {
        let name = e["name"].as_str().unwrap_or_default().to_string();
        if let Some(cap) = e.get("cap") {
            let iface_id: u64 =
                cap["ifaceId"].as_str().unwrap_or("0").parse().unwrap_or(0);
            let schema = from_hex(cap["schema"].as_str().unwrap_or("")).unwrap_or_default();
            let token = cap["token"].as_str().unwrap_or_default();
            let sc = self_cell
                .borrow()
                .clone()
                .ok_or_else(|| anyhow!("no self handle yet — session not established"))?;
            let mut req = sc.restore_request();
            req.get().set_token(token);
            let resp = req
                .send()
                .promise
                .await
                .map_err(|e| anyhow!("capture `{name}`: Self.restore: {e}"))?;
            let r = resp.get()?;
            if !r.get_found() {
                return Err(anyhow!(
                    "capture `{name}` is no longer restorable (severed or forgotten)"
                ));
            }
            use capnp::capability::FromClientHook;
            let carrier = r
                .get_cap()
                .get_as_capability::<darude_runtime::self_::Client>()
                .map_err(|e| anyhow!("capture `{name}`: {e}"))?;
            env.push((
                name,
                EnvEntry::Cap { iface_id, schema, hook: carrier.into_client_hook() },
            ));
        } else {
            env.push((name, EnvEntry::Data(json_to_value_lossy(&e["data"]))));
        }
    }
    Ok(ClosureServer {
        state_dir: state_dir.to_path_buf(),
        self_cell: self_cell.clone(),
        path,
        env: Rc::new(env),
    })
}

/// The `__capability` host function (closures.rs rewrites
/// `capability(read)` into a call to this): classify the env dict —
/// data freezes, caps become grant-backed env entries — mint the
/// ClosureServer, register it in the run's CapSet, and hand the script
/// the callable.
pub fn capability_host(
    set: Rc<darude_monty_driver::CapSet>,
    sites: Rc<std::collections::BTreeMap<String, crate::closures::ClosureSite>>,
    key: String,
    state_dir: PathBuf,
    self_cell: SelfCell,
) -> darude_monty_driver::HostFn {
    use darude_runtime::introspect::Value;
    Rc::new(move |args: Vec<Value>| {
        let (path, env_fields) = match args.as_slice() {
            [Value::Text(p), Value::Struct(f)] => (p.clone(), f.clone()),
            _ => return Err("capability(): malformed host call".into()),
        };
        let site = sites
            .get(&path)
            .ok_or_else(|| format!("capability(): unknown closure site `{path}`"))?;
        let mut env: Vec<(String, EnvEntry)> = Vec::new();
        for (name, v) in env_fields {
            match v {
                Value::Cap(c) => {
                    let schema = set.schema_bytes_for(c.interface_id()).unwrap_or_default();
                    env.push((
                        name,
                        EnvEntry::Cap { iface_id: c.interface_id(), schema, hook: c.add_ref() },
                    ));
                }
                other => env.push((name, EnvEntry::Data(other))),
            }
        }
        let (iface_id, bytes) =
            synth::synthesize_closure(&key, site).map_err(|e| e.to_string())?;
        let server = ClosureServer {
            state_dir: state_dir.clone(),
            self_cell: self_cell.clone(),
            path,
            env: Rc::new(env),
        };
        let hook: Box<dyn capnp::private::capability::ClientHook> =
            Box::new(capnp_rpc::local::Client::new(server));
        let (handle, _) = set
            .register_opaque(Some(&site.sig.name), iface_id, hook, &bytes)
            .map_err(|e| e.to_string())?;
        Ok(darude_monty_driver::HostValue::CapHandle(handle))
    })
}

/// Param/result schemas for a method of the project interface. Vended
/// function caps reuse the project method's struct ids, so this serves
/// both dispatch paths.
fn method_schemas(
    served: &Served,
    method: &str,
) -> Result<(capnp::schema::StructSchema, capnp::schema::StructSchema), capnp::Error> {
    let iface = served
        .cache
        .interface(served.synth.interface_id)
        .map_err(|e| capnp::Error::failed(e.to_string()))?;
    let m = iface
        .method(method)
        .ok_or_else(|| capnp::Error::failed("method not in schema".into()))?;
    let param_schema = served
        .cache
        .struct_schema(m.param_type_id)
        .ok_or_else(|| capnp::Error::failed("param schema".into()))?;
    let result_schema = served
        .cache
        .struct_schema(m.result_type_id)
        .ok_or_else(|| capnp::Error::failed("result schema".into()))?;
    Ok((param_schema, result_schema))
}

/// Dispatch one live function: read the wire params via the
/// synthesized schema, run the body through the Monty driver, marshal
/// the typed result. Shared by the project server and vended
/// single-function caps.
fn serve_function_call(
    served: Rc<Served>,
    sig: FnSig,
    state_dir: PathBuf,
    self_cell: SelfCell,
    params: capnp::capability::Params<capnp::any_pointer::Owned>,
    mut results: capnp::capability::Results<capnp::any_pointer::Owned>,
) -> capnp::capability::Promise<(), capnp::Error> {
    capnp::capability::Promise::from_future(async move {
        let (param_schema, result_schema) = method_schemas(&served, &sig.name)?;
        // Read the wire params into a neutral Value.
        let args = {
            let p = params.get()?;
            let dyn_reader = p.get_dynamic(param_schema)?;
            darude_runtime::introspect::struct_to_value(dyn_reader)
                .map_err(|e| capnp::Error::failed(e.to_string()))?
        };
        let (out, _globals, set) = run_function(&self_cell, &state_dir, &sig, args).await;
        if !out.ok {
            return Err(capnp::Error::failed(format!(
                "{}: {}",
                sig.name,
                if out.error.is_empty() { &out.result } else { &out.error }
            )));
        }
        // A factory (`-> callable`): the returned closure cap rides
        // the OpaqueCap triple, same shape as getFunction's answer.
        let outv = if sig.ret == PyTy::Fn {
            use darude_runtime::introspect::{CapRef, Value};
            let Some(h) = out.return_caps.first() else {
                return Err(capnp::Error::failed(format!(
                    "{}: declared `-> callable` but returned {}",
                    sig.name, out.result
                )));
            };
            let parts = set
                .opaque_parts(*h)
                .ok_or_else(|| capnp::Error::failed("returned cap unresolvable".into()))?;
            Value::struct_of([
                ("fn".to_string(), Value::Cap(CapRef::new(parts.hook, parts.interface_id))),
                ("interfaceId".to_string(), Value::UInt(parts.interface_id)),
                ("schema".to_string(), Value::Data(parts.schema_bytes)),
                ("found".to_string(), Value::Bool(true)),
            ])
        } else {
            // Marshal the return into the typed single-field result
            // struct; on a shape mismatch fall back to the text repr.
            let value = coerce_result(sig.ret, out.result_value, &out.result);
            darude_runtime::introspect::Value::struct_of([("result".to_string(), value)])
        };
        let mut builder = results.get().init_dynamic(result_schema)?;
        darude_runtime::introspect::value_to_struct(&mut builder, &outv)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        Ok(())
    })
}

/// Coerce a function's returned value into its annotated result type,
/// degrading to the formatted text when shapes don't line up.
fn coerce_result(
    ret: PyTy,
    value: Option<darude_runtime::introspect::Value>,
    formatted: &str,
) -> darude_runtime::introspect::Value {
    use darude_runtime::introspect::Value as V;
    let fallback = || V::Text(formatted.to_string());
    let Some(v) = value else { return fallback() };
    match (ret, v) {
        (PyTy::Str, V::Text(s)) => V::Text(s),
        (PyTy::Int, V::Int(n)) => V::Int(n),
        (PyTy::Int, V::UInt(n)) => V::UInt(n),
        (PyTy::Float, V::Float(f)) => V::Float(f),
        (PyTy::Float, V::Int(n)) => V::Float(n as f64),
        (PyTy::Bool, V::Bool(b)) => V::Bool(b),
        (PyTy::Bytes, V::Data(d)) => V::Data(d),
        // Unannotated / mismatched: the text repr (schema says Text
        // for PyTy::Str anyway, and Str is the unannotated default).
        _ => fallback(),
    }
}

/// Run one deployed function with `args` (a struct Value of its
/// params): assemble the active source (capability() sites rewritten),
/// inject `__args`, append the generated call line, drive with the
/// `__capability` host fn wired, log. Returns the CapSet too so the
/// caller can package script-returned caps (a factory's closure).
async fn run_function(
    self_cell: &SelfCell,
    state_dir: &Path,
    sig: &FnSig,
    args: darude_runtime::introspect::Value,
) -> (darude_monty_driver::Outcome, Vec<String>, Rc<darude_monty_driver::CapSet>) {
    let set = Rc::new(darude_monty_driver::CapSet::new());
    let fail = |msg: String| {
        let o = darude_monty_driver::Outcome { error: msg, ..Default::default() };
        (o, Vec::new())
    };
    let st = load_state(state_dir);
    let src = match assemble_active(state_dir, &st) {
        Ok(s) => s,
        Err(e) => {
            let (o, g) = fail(format!("assemble active deployment: {e}"));
            return (o, g, set);
        }
    };
    let analysis = match crate::closures::analyze(&src) {
        Ok(a) => a,
        Err(e) => {
            let (o, g) = fail(e);
            return (o, g, set);
        }
    };
    // The generated call line: explicit kwargs from __args, await only
    // for async defs.
    let kwargs: Vec<String> =
        sig.params.iter().map(|(n, _)| format!("{n}=__args[\"{n}\"]")).collect();
    let call = format!(
        "\n__capscript_result = {await_kw}{name}({kwargs})\n__capscript_result\n",
        await_kw = if sig.is_async { "await " } else { "" },
        name = sig.name,
        kwargs = kwargs.join(", ")
    );
    let script = format!("{}{call}", analysis.transformed);

    let mut globals = Vec::new();
    // Plain `let` so the RefCell borrow ends before the awaits below.
    let sc = self_cell.borrow().clone();
    if let Some(sc) = sc {
        for (info, hook, iface_id, schema) in crate::stash_entries(&sc).await {
            match set.add_with_schema(Some(&info.label), iface_id, hook, &schema) {
                Ok(name) => globals.push(name),
                Err(e) => tracing::warn!(label = %info.label, "capscript serve: {e}"),
            }
        }
    }
    let sites: std::collections::BTreeMap<String, crate::closures::ClosureSite> =
        analysis.sites.iter().map(|s| (s.path.clone(), s.clone())).collect();
    let host = capability_host(
        set.clone(),
        Rc::new(sites),
        st.key.clone(),
        state_dir.to_path_buf(),
        self_cell.clone(),
    );
    let mut hooks = std::collections::HashMap::new();
    hooks.insert(crate::closures::HOST_FN.to_string(), host);
    let out = darude_monty_driver::drive_with_hooks(
        script,
        set.clone(),
        Vec::new(),
        vec![("__args".to_string(), args)],
        hooks,
    )
    .await;
    crate::append_run(
        state_dir,
        &crate::RunRecord {
            ts_millis: crate::now_millis(),
            ok: out.ok,
            result: format!("[{}] {}", sig.name, out.result),
            stdout: out.stdout.clone(),
            error: out.error.clone(),
            globals: globals.clone(),
        },
    );
    (out, globals, set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_runtime::introspect::{self, Value};

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    fn temp_state() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "capscript-deploy-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn deploy_freezes_and_serves_are_versioned() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(
            &state,
            "main.py",
            "def double(n: int) -> int:\n    \"\"\"Twice n.\"\"\"\n    return n * 2\n",
        )
        .unwrap();
        let d1 = deploy(&state).unwrap();
        assert_eq!(d1.version, 1);
        assert!(d1.first_deploy);
        assert_eq!(d1.functions, ["double"]);
        assert!(d1.warnings.is_empty());
        // Editing head does not change what's served.
        crate::write_file(&state, "main.py", "def double(n: int) -> int:\n    return n * 3\n")
            .unwrap();
        let served = load_served(&state).unwrap().expect("served");
        let src = assemble_active(&state, &load_state(&state)).unwrap();
        assert!(src.contains("n * 2"), "active is the frozen v1");
        assert_eq!(served.by_ordinal.len(), 2, "getFunction slot + double");
        assert_eq!(served.get_function_ordinal, 0);
        // Second deploy picks up head; id and ordinals stable.
        let d2 = deploy(&state).unwrap();
        assert_eq!(d2.version, 2);
        assert!(!d2.first_deploy);
        let served2 = load_served(&state).unwrap().unwrap();
        assert_eq!(served2.synth.interface_id, served.synth.interface_id);
        let _ = std::fs::remove_dir_all(&state);
    }

    // The full serving round trip, via the SAME dynamic_call machinery
    // a real consumer (caretaker → dispatch) uses: raw server wrapped
    // in a local client, called with a dynamic request against the
    // synthesized schema.
    #[test]
    fn dispatch_runs_the_deployed_function() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(
            &state,
            "main.py",
            "def greet(name: str, count: int) -> str:\n    \"\"\"Greet.\"\"\"\n    return \"hi \" + name + \" x\" + str(count)\n",
        )
        .unwrap();
        deploy(&state).unwrap();
        block_on(async {
            let served = Rc::new(load_served(&state).unwrap().unwrap());
            let iface_id = served.synth.interface_id;
            let cache = darude_runtime::introspect::SchemaCache::new();
            cache.load(&served.synth.cgr).unwrap();
            let server = ScriptServer {
                state_dir: state.clone(),
                self_cell: Rc::new(RefCell::new(None)),
                served: Rc::new(RefCell::new(Some(served))),
            };
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(server));
            let iface = cache.interface(iface_id).unwrap();
            let m = iface.method("greet").unwrap();
            let param_schema = cache.struct_schema(m.param_type_id).unwrap();
            let result_schema = cache.struct_schema(m.result_type_id).unwrap();
            let args = Value::struct_of([
                ("name".to_string(), Value::Text("world".into())),
                ("count".to_string(), Value::Int(3)),
            ]);
            let out = introspect::dynamic_call(
                &*hook,
                iface_id,
                m,
                param_schema,
                result_schema,
                &args,
            )
            .await
            .expect("dispatch");
            assert_eq!(
                out.get("result").and_then(|v| v.as_str()),
                Some("hi world x3"),
                "{out:?}"
            );
            // The serving run landed in the log, tagged.
            let runs = crate::read_runs(&state, 5);
            assert!(runs[0].result.contains("[greet]"), "{}", runs[0].result);
        });
        let _ = std::fs::remove_dir_all(&state);
    }

    // Bite one of scripted delegation, end to end THROUGH the Monty
    // driver: a consumer script calls getFunction on the project cap,
    // receives the single-function cap reified as a callable (the
    // OpaqueCap result convention), and awaits it. Also proves the
    // vend answers found=false for unknown names, and that the vended
    // cap serves exactly its one function.
    #[test]
    fn get_function_vends_a_callable_single_function_cap() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(
            &state,
            "main.py",
            "def double(n: int) -> int:\n    \"\"\"Twice n.\"\"\"\n    return n * 2\n\ndef shout(text: str) -> str:\n    return text.upper()\n",
        )
        .unwrap();
        deploy(&state).unwrap();
        block_on(async {
            let mk_set = || {
                let served = Rc::new(load_served(&state).unwrap().unwrap());
                let served_cell: ServedCell = Rc::new(RefCell::new(Some(served.clone())));
                let server = ScriptServer {
                    state_dir: state.clone(),
                    self_cell: Rc::new(RefCell::new(None)),
                    served: served_cell,
                };
                let hook: Box<dyn capnp::private::capability::ClientHook> =
                    Box::new(capnp_rpc::local::Client::new(server));
                let set = darude_monty_driver::CapSet::new();
                set.add_with_schema(Some("lib"), served.synth.interface_id, hook, &served.synth.cgr)
                    .unwrap();
                Rc::new(set)
            };
            let out = darude_monty_driver::drive(
                "f = await lib.getFunction(name=\"double\")\n(await f.double(n=21))[\"result\"]\n"
                    .into(),
                mk_set(),
                Vec::new(),
            )
            .await;
            assert!(out.ok, "error: {}", out.error);
            assert_eq!(out.result, "42");

            let out = darude_monty_driver::drive(
                "(await lib.getFunction(name=\"nope\")) is None".into(),
                mk_set(),
                Vec::new(),
            )
            .await;
            assert!(out.ok, "error: {}", out.error);
            assert_eq!(out.result, "True", "unknown name answers found=false → None");

            // The vended cap is single-function: calling the OTHER
            // function through it fails (the schema doesn't even
            // declare it — the honest single-method interface).
            let out = darude_monty_driver::drive(
                "f = await lib.getFunction(name=\"double\")\ntry:\n    await f.shout(text=\"x\")\n    r = \"no error\"\nexcept Exception as e:\n    r = \"denied: \" + str(e)\nr"
                    .into(),
                mk_set(),
                Vec::new(),
            )
            .await;
            assert!(out.ok, "error: {}", out.error);
            assert!(out.result.contains("denied:"), "result: {}", out.result);
        });
        let _ = std::fs::remove_dir_all(&state);
    }

    // Bite two: a deployed factory returns a closure via capability(),
    // the consumer receives it as a callable (the same OpaqueCap
    // triple), and each call re-runs the inner body with the captured
    // env frozen at mint — two lenses from one factory stay distinct.
    #[test]
    fn factories_vend_closures_with_frozen_captures() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(
            &state,
            "main.py",
            "def make_adder(n: int) -> callable:\n    def add(x: int) -> int:\n        \"\"\"Add the frozen offset.\"\"\"\n        return x + n\n    return capability(add)\n",
        )
        .unwrap();
        deploy(&state).unwrap();
        block_on(async {
            let served = Rc::new(load_served(&state).unwrap().unwrap());
            assert_eq!(served.synth.closure_ifaces.len(), 1, "site in the CGR");
            let served_cell: ServedCell = Rc::new(RefCell::new(Some(served.clone())));
            let server = ScriptServer {
                state_dir: state.clone(),
                self_cell: Rc::new(RefCell::new(None)),
                served: served_cell,
            };
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(server));
            let set = darude_monty_driver::CapSet::new();
            set.add_with_schema(Some("lib"), served.synth.interface_id, hook, &served.synth.cgr)
                .unwrap();
            let out = darude_monty_driver::drive(
                "a = await lib.make_adder(n=10)\nb = await lib.make_adder(n=100)\nr1 = await a.add(x=5)\nr2 = await b.add(x=5)\nstr(r1[\"result\"]) + \"/\" + str(r2[\"result\"])\n"
                    .into(),
                Rc::new(set),
                Vec::new(),
            )
            .await;
            assert!(out.ok, "error: {}", out.error);
            assert_eq!(out.result, "15/105", "two lenses, distinct frozen envs");
        });
        let _ = std::fs::remove_dir_all(&state);
    }

    // Bite three: the closure's Persistent.save persists its
    // description and answers a recreate key; the Restorer rebuilds a
    // working ClosureServer from it — the round trip a hibernation
    // forces, minus the membrane (the e2e covers that half).
    #[test]
    fn closure_save_then_restore_survives() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(
            &state,
            "main.py",
            "def make_adder(n: int) -> callable:\n    def add(x: int) -> int:\n        return x + n\n    return capability(add)\n",
        )
        .unwrap();
        deploy(&state).unwrap();
        block_on(async {
            use capnp::capability::FromClientHook;
            let served = Rc::new(load_served(&state).unwrap().unwrap());
            let served_cell: ServedCell = Rc::new(RefCell::new(Some(served.clone())));
            let server = ScriptServer {
                state_dir: state.clone(),
                self_cell: Rc::new(RefCell::new(None)),
                served: served_cell.clone(),
            };
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(server));
            let set = Rc::new(darude_monty_driver::CapSet::new());
            set.add_with_schema(Some("lib"), served.synth.interface_id, hook, &served.synth.cgr)
                .unwrap();
            let out = darude_monty_driver::drive(
                "await lib.make_adder(n=32)".into(),
                set.clone(),
                Vec::new(),
            )
            .await;
            assert!(out.ok, "error: {}", out.error);
            let parts = set.opaque_parts(out.return_caps[0]).expect("closure cap");

            // Recreatable.key() answers a closure: recreate key and
            // persists the file.
            let p: darude_wire::restorable_capnp::recreatable::Client =
                FromClientHook::new(parts.hook.add_ref());
            let resp = p.key_request().send().promise.await.expect("key");
            let key = String::from_utf8_lossy(
                resp.get().unwrap().get_object_id().unwrap()).to_string();
            assert!(key.starts_with("closure:"), "{key}");
            let id = key.strip_prefix("closure:").unwrap();
            assert!(state.join(CLOSURES_DIR).join(format!("{id}.json")).exists());

            // Restore rebuilds a server that still adds 32.
            let restorer: darude_wire::restorable_capnp::restorable::Client =
                capnp_rpc::new_client(Restorer {
                    state_dir: state.clone(),
                    self_cell: Rc::new(RefCell::new(None)),
                    served: served_cell,
                });
            let mut req = restorer.restore_request();
            req.get().set_object_id(key.as_bytes());
            let rresp = req.send().promise.await.expect("restore");
            let restored = rresp
                .get()
                .unwrap()
                .get_cap()
                .get_as_capability::<darude_runtime::self_::Client>()
                .unwrap()
                .into_client_hook();
            let (cid, cbytes) = {
                let site_src = crate::assemble(&state).unwrap();
                let a = crate::closures::analyze(&site_src).unwrap();
                synth::synthesize_closure(&load_state(&state).key, &a.sites[0]).unwrap()
            };
            let cache = darude_runtime::introspect::SchemaCache::new();
            cache.load(&cbytes).unwrap();
            let iface = cache.interface(cid).unwrap();
            let m = iface.method("add").unwrap();
            let out = introspect::dynamic_call(
                &*restored,
                cid,
                m,
                cache.struct_schema(m.param_type_id).unwrap(),
                cache.struct_schema(m.result_type_id).unwrap(),
                &Value::struct_of([("x".to_string(), Value::Int(10))]),
            )
            .await
            .expect("restored closure dispatch");
            assert_eq!(out.get("result"), Some(&Value::Int(42)), "{out:?}");
        });
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn placeholder_ordinals_answer_unimplemented() {
        let state = temp_state();
        crate::init_project(&state).unwrap();
        crate::write_file(&state, "main.py", "def a() -> int:\n    return 1\n").unwrap();
        deploy(&state).unwrap();
        crate::write_file(&state, "main.py", "def b() -> int:\n    return 2\n").unwrap();
        let d2 = deploy(&state).unwrap();
        assert!(d2.warnings.iter().any(|w| w.contains("`a`")), "{:?}", d2.warnings);
        block_on(async {
            let served = Rc::new(load_served(&state).unwrap().unwrap());
            let iface_id = served.synth.interface_id;
            let cache = darude_runtime::introspect::SchemaCache::new();
            cache.load(&served.synth.cgr).unwrap();
            let server = ScriptServer {
                state_dir: state.clone(),
                self_cell: Rc::new(RefCell::new(None)),
                served: Rc::new(RefCell::new(Some(served))),
            };
            let hook: Box<dyn capnp::private::capability::ClientHook> =
                Box::new(capnp_rpc::local::Client::new(server));
            let iface = cache.interface(iface_id).unwrap();
            // Ordinal 0 = deleted `a` (placeholder); ordinal 1 = live b.
            let a = iface.method("a").unwrap();
            let err = introspect::dynamic_call(
                &*hook,
                iface_id,
                a,
                cache.struct_schema(a.param_type_id).unwrap(),
                cache.struct_schema(a.result_type_id).unwrap(),
                &Value::struct_of([]),
            )
            .await
            .expect_err("placeholder errors");
            assert!(err.to_string().contains("placeholder"), "{err}");
            let b = iface.method("b").unwrap();
            let out = introspect::dynamic_call(
                &*hook,
                iface_id,
                b,
                cache.struct_schema(b.param_type_id).unwrap(),
                cache.struct_schema(b.result_type_id).unwrap(),
                &Value::struct_of([]),
            )
            .await
            .expect("b dispatches");
            assert_eq!(out.get("result"), Some(&Value::Int(2)));
        });
        let _ = std::fs::remove_dir_all(&state);
    }
}
