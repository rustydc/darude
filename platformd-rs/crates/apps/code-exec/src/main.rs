// code-exec — runs an (LLM-authored) Python script in a Monty sandbox
// with the grain's capabilities injected as callable objects.
//
// A cap is modelled as a Monty `Dataclass` whose `type_id` is a handle
// into our cap table. When the script calls a method the dataclass
// doesn't have (`await web.fetch(url=...)`), Monty dispatches it to us as
// a MethodCall (FunctionCall with method_call=true, args[0]=self). We read
// args[0]'s handle, route to the real capnp cap, and run the call.
//
// Cap calls are *awaitable*: rather than block the script on each call, we
// hand it a pending future (`FunctionCall::resume_pending`) and run the
// real capnp request concurrently on the LocalSet. The script can race
// ahead and fan out — `await asyncio.gather(web.fetch(a), web.fetch(b))`
// issues both before either resolves, and we run them in parallel. When
// the script blocks on a future, Monty yields `ResolveFutures` with the
// pending `call_id`s; we drive the in-flight requests to completion and
// resume with their results (incrementally — a subset is fine). Scripts
// must therefore `await` cap calls; a bare `web.fetch(...)` yields the
// future object, not the result.
//
// Dispatch is fully *introspectable*: rather than hand-marshalling each
// interface, we load the cap's capnp schema at runtime (darude-wire's
// CodeGeneratorRequest bytes, the same OpaqueCap payload the agent
// provider consumes) into the vendored capnp crate's `SchemaLoader`,
// then dispatch every method dynamically — args marshalled into the
// method's parameter struct, the result struct read back out — via
// `darude_runtime::introspect`. Adding a new tool interface is now just
// wiring its cap in (see `CapSet::add`); no per-method marshalling code.
//
// Calling convention: a method declared `foo (req :SomeStruct)` is
// addressed by its inner fields (`cap.foo(field=...)`), and a result
// `-> (resp :SomeStruct)` reads back as that inner struct — the common
// single-struct param/result shape is unwrapped so scripts stay
// Pythonic. Multi-field params/results map field-for-field.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp::introspect::TypeVariant;
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use capnp_rpc::pry;
use darude_runtime::introspect::{self, InterfaceInfo, SchemaCache, Value};
use darude_runtime::code_exec_v1;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::tool_names::HandleAllocator;
use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use monty::{
    DictPairs, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyRun, NoLimitTracker, PrintWriter,
    RunProgress,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A single capability accessible inside the sandbox: an opaque
/// client hook plus the introspected interface that says how to call
/// it. Initial caps come from the static `requires` set + the tools
/// the agent forwarded on the `run()` call. Caps returned from
/// dispatched method calls are also added here on the fly — they get
/// a fresh handle, become a script-side dataclass, and can be either
/// used within the script or returned to the host as part of the
/// final value.
struct InjectedCap {
    /// Name the script reaches it by (the Monty global / dataclass
    /// type name).
    name: String,
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    iface: InterfaceInfo,
    /// CGR bytes for this cap's interface, needed to package the cap
    /// as an OpaqueCap when returning it to the host. Empty when we
    /// couldn't find them (the cap is still callable from this
    /// script, but won't survive being forwarded across the boundary).
    schema_bytes: Vec<u8>,
}

/// The caps available to a script, plus the schema cache they were
/// introspected from. A cap's index in `caps` is its Monty dataclass
/// `type_id`, so a MethodCall's self-arg routes back to the right cap.
///
/// Caps appended mid-script (from method returns) get handles past
/// the initial set; `caps` is wrapped in a RefCell because dispatch
/// borrows the set immutably while async-awaiting the upstream
/// call, then needs to mutate it when the result contains caps.
struct CapSet {
    cache: SchemaCache,
    caps: RefCell<Vec<InjectedCap>>,
    /// Shared handle allocation — same rule the agent (LLM tools) and
    /// Grist formulas use, so a cap is named consistently across surfaces.
    /// Static `requires` caps reserve their fixed name; per-call and
    /// returned caps are `assign`ed (collisions qualified by interface).
    allocator: RefCell<HandleAllocator>,
    /// Interface id → CGR bytes for every interface we've loaded.
    /// Lets `try_register_returned_cap` look up bytes for a cap
    /// returned by a method call (we know its interface_id; we need
    /// the bytes to package it as an OpaqueCap).
    schemas_by_id: RefCell<HashMap<u64, Vec<u8>>>,
}

impl CapSet {
    fn new() -> Self {
        let allocator = RefCell::new(HandleAllocator::new());
        // `blobs` is the script global carrying the caller's binary
        // payloads; keep cap handles from ever shadowing it.
        allocator.borrow_mut().reserve("blobs");
        Self {
            cache: SchemaCache::new(),
            caps: RefCell::new(Vec::new()),
            schemas_by_id: RefCell::new(HashMap::new()),
            allocator,
        }
    }

    /// Registers a cap under the Monty name `monty_name`, loading and
    /// introspecting `interface`'s schema (e.g. "web.fetch.v1") from the
    /// darude-wire registry. For the static `requires` set whose
    /// schema names are compile-time known.
    fn add(&self, monty_name: &str, interface: &str, hook: Box<dyn ClientHook>) -> Result<()> {
        let (interface_id, schema) = darude_wire::schema_for_interface(interface)
            .ok_or_else(|| anyhow::anyhow!("unknown interface `{interface}`"))?;
        self.cache.load(schema)?;
        let iface = self.cache.interface(interface_id)?;
        self.schemas_by_id.borrow_mut().insert(interface_id, schema.to_vec());
        // Fixed name (compile-time known); reserve it so per-call/returned
        // caps don't later collide with it.
        self.allocator.borrow_mut().reserve(monty_name);
        self.caps.borrow_mut().push(InjectedCap {
            name: monty_name.to_string(),
            hook,
            interface_id,
            iface,
            schema_bytes: schema.to_vec(),
        });
        Ok(())
    }

    /// Registers a cap whose schema arrives inline (the OpaqueCap path):
    /// the agent passes a cap from its current set as one of the tools
    /// on a `run()` call, and the schema bytes ride along on the wire
    /// rather than coming from the darude-wire registry. Used for
    /// per-call additions.
    fn add_with_schema(
        &self,
        label: Option<&str>,
        interface_id: u64,
        hook: Box<dyn ClientHook>,
        schema_bytes: &[u8],
    ) -> Result<String> {
        if !schema_bytes.is_empty() {
            self.cache.load(schema_bytes)?;
            self.schemas_by_id.borrow_mut().insert(interface_id, schema_bytes.to_vec());
        }
        let iface = self.cache.interface(interface_id)?;
        // Shared naming (same as the agent / Grist): the offer label, else
        // the interface name; collisions qualified by interface.
        let name = self.allocator.borrow_mut().assign(label, &self.cache, interface_id);
        self.caps.borrow_mut().push(InjectedCap {
            name: name.clone(),
            hook,
            interface_id,
            iface,
            schema_bytes: schema_bytes.to_vec(),
        });
        Ok(name)
    }

    /// Try to register a cap returned by a method dispatch. Looks up
    /// its schema bytes (from `schemas_by_id` if a sibling cap of the
    /// same interface was already loaded, otherwise from the
    /// darude_wire static registry). Returns the new handle on
    /// success or None when we don't know how to introspect the
    /// interface — in that case the script gets None for that field
    /// (current pre-fix behavior).
    fn try_register_returned_cap(&self, hook: Box<dyn ClientHook>, interface_id: u64) -> Option<u64> {
        // Resolve schema bytes.
        let schema_bytes = {
            let by_id = self.schemas_by_id.borrow();
            by_id.get(&interface_id).cloned()
        }
        .or_else(|| darude_wire::schema_for_interface_id(interface_id).map(|b| b.to_vec()))?;
        // Load (idempotent if already in cache).
        self.cache.load(&schema_bytes).ok()?;
        let iface = self.cache.interface(interface_id).ok()?;
        let name = self.allocator.borrow_mut().assign(None, &self.cache, interface_id);
        let mut caps = self.caps.borrow_mut();
        let handle = caps.len() as u64;
        self.schemas_by_id.borrow_mut().insert(interface_id, schema_bytes.clone());
        caps.push(InjectedCap { name, hook, interface_id, iface, schema_bytes });
        Some(handle)
    }

    /// Initial set of dataclass names that show up as globals in
    /// the script. Mid-script-registered caps don't get a global —
    /// they're accessed through whatever variable the script bound
    /// the dispatch result to.
    fn initial_names(&self) -> Vec<String> {
        self.caps.borrow().iter().map(|c| c.name.clone()).collect()
    }

    fn initial_dataclasses(&self) -> Vec<MontyObject> {
        self.caps
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, c)| cap_dataclass(&c.name, i as u64))
            .collect()
    }
}

/// A statically-required cap held by the grain between calls. We
/// re-add these into a fresh CapSet on every `run()` so each script
/// gets its own SchemaCache (no leakage between callers, no
/// long-running cache growth).
struct StaticCap {
    monty_name: String,
    interface: String,
    hook: Box<dyn ClientHook>,
}

struct CodeExec {
    /// Filled at handshake from the grain's `requires` set. Each
    /// run() builds a fresh CapSet from these plus the per-call
    /// OpaqueCaps in the request.
    static_caps: Rc<RefCell<Vec<StaticCap>>>,
}

/// A binary payload on its way into or out of the sandbox. Incoming
/// (the run's `blobs` param) each becomes an entry in the script's
/// `blobs` global; outgoing (bytes / blob-shaped dicts in the return
/// value) each becomes a RunResponse.returnBlobs entry.
struct NamedBlob {
    /// Script-side key (incoming only; empty on the way out).
    name: String,
    mime_type: String,
    file_name: String,
    data: Vec<u8>,
}

impl code_exec_v1::Server for CodeExec {
    fn run(
        &mut self,
        params: code_exec_v1::RunParams,
        mut results: code_exec_v1::RunResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let script = pry!(pry!(p.get_script()).to_str()).to_string();
        let mut in_blobs: Vec<NamedBlob> = Vec::new();
        for nb in pry!(p.get_blobs()).iter() {
            let b = pry!(nb.get_blob());
            in_blobs.push(NamedBlob {
                name: pry!(pry!(nb.get_name()).to_str()).to_string(),
                mime_type: pry!(pry!(b.get_mime_type()).to_str()).to_string(),
                file_name: pry!(pry!(b.get_file_name()).to_str()).to_string(),
                data: pry!(b.get_data()).to_vec(),
            });
        }

        // Build a per-call CapSet: static `requires` set + the
        // OpaqueCaps the agent chose to forward in this call.
        let set = CapSet::new();
        for sc in self.static_caps.borrow().iter() {
            if let Err(e) = set.add(&sc.monty_name, &sc.interface, sc.hook.add_ref()) {
                let mut resp = results.get().init_resp();
                resp.set_ok(false);
                resp.set_error(format!("code-exec: static cap `{}`: {e}", sc.monty_name));
                return Promise::ok(());
            }
        }
        let tools = pry!(p.get_tools());
        tracing::info!(
            script_len = script.len(),
            tools_count = tools.len(),
            "code-exec run: received params"
        );
        for i in 0..tools.len() {
            let oc = tools.get(i);
            let interface_id = oc.get_interface_id();
            let label = pry!(pry!(oc.get_label()).to_str()).to_string();
            let schema_bytes = pry!(oc.get_schema()).to_vec();
            tracing::info!(
                i, label = %label, iface_id = format!("{:#x}", interface_id),
                schema_len = schema_bytes.len(),
                "code-exec run: tools[{i}] header"
            );
            let carrier: darude_runtime::accept_cap::Client = match oc
                .get_cap()
                .get_as_capability()
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(i, label = %label, "code-exec run: tools[{i}] cap is null/bad: {e}");
                    let mut resp = results.get().init_resp();
                    resp.set_ok(false);
                    resp.set_error(format!(
                        "code-exec: tools[{i}] (`{label}`) cap is null/bad: {e}"
                    ));
                    return Promise::ok(());
                }
            };
            let hook = carrier.into_client_hook();
            // The handle (Monty global name) is derived by the shared
            // allocator from the offer label (sanitized), else the
            // interface — consistent with the agent and Grist surfaces.
            let label_opt = (!label.is_empty()).then_some(label.as_str());
            if let Err(e) = set.add_with_schema(label_opt, interface_id, hook, &schema_bytes) {
                let mut resp = results.get().init_resp();
                resp.set_ok(false);
                resp.set_error(format!("code-exec: tools[{i}] (`{label}`): {e}"));
                return Promise::ok(());
            }
        }

        let caps = Rc::new(set);
        let caps_for_resp = caps.clone();
        Promise::from_future(async move {
            let out = drive(script, caps, in_blobs).await;
            let mut resp = results.get().init_resp();
            resp.set_ok(out.ok);
            resp.set_result(&out.result);
            resp.set_stdout(&out.stdout);
            resp.set_error(&out.error);
            // Write the cap returns. Each entry is an OpaqueCap with
            // (interface_id, label, schema, cap). The provider
            // receives these via its usual is_opaque_cap detection in
            // result_to_json, registers each as a new cap-ref, and
            // surfaces them to the model alongside the result text.
            {
                let mut rc_b = resp.reborrow().init_return_caps(out.return_caps.len() as u32);
                let caps_vec = caps_for_resp.caps.borrow();
                for (i, handle) in out.return_caps.iter().enumerate() {
                    let injected = match caps_vec.get(*handle as usize) {
                        Some(c) => c,
                        None => {
                            tracing::warn!("return_cap handle {handle} out of range");
                            continue;
                        }
                    };
                    if injected.schema_bytes.is_empty() {
                        tracing::warn!(
                            cap = %injected.name,
                            "return_cap has no schema bytes; receiver won't be able to dispatch"
                        );
                    }
                    let mut oc = rc_b.reborrow().get(i as u32);
                    oc.set_interface_id(injected.interface_id);
                    oc.set_label(&injected.name);
                    oc.set_schema(&injected.schema_bytes);
                    oc.reborrow().init_cap().set_as_capability(injected.hook.add_ref());
                }
            }
            // Write the blob returns; the provider's structural Blob
            // detection registers each as a blob-ref (view/forward).
            let mut rb_b = resp.init_return_blobs(out.return_blobs.len() as u32);
            for (i, b) in out.return_blobs.iter().enumerate() {
                let mut bb = rb_b.reborrow().get(i as u32);
                bb.set_mime_type(&b.mime_type);
                bb.set_file_name(&b.file_name);
                bb.set_data(&b.data);
            }
            Ok(())
        })
    }
}

#[derive(Default)]
struct Outcome {
    ok: bool,
    /// Script's return value formatted as text. Caps embedded in the
    /// return value show up as "<cap:N>" placeholders, with N
    /// indexing into `return_caps`; binary payloads as "<blob:N>"
    /// indexing into `return_blobs`.
    result: String,
    stdout: String,
    error: String,
    /// Handles into `CapSet::caps` for caps the script returned.
    /// These get packaged as OpaqueCaps in the run handler — the
    /// agent receives them as freshly-mintable cap-refs.
    return_caps: Vec<u64>,
    /// Binary payloads the script returned: bytes values (untyped
    /// octet-stream) and blob-shaped dicts (typed).
    return_blobs: Vec<NamedBlob>,
}

/// Drive the Monty script to completion, routing cap method calls to
/// capnp. Single-threaded: Monty's pause/resume interleaves with our
/// `.await`ed capnp calls on the LocalSet. Cap calls run concurrently —
/// the script is resumed with a pending future on each call, and the
/// in-flight requests are driven when the script blocks awaiting them.
async fn drive(script: String, caps: Rc<CapSet>, blobs: Vec<NamedBlob>) -> Outcome {
    // The `blobs` global: name → {"mimeType", "fileName", "data"} with
    // `data` as bytes — the same dict shape a cap method returning a
    // Blob produces, so payloads pipe between the two unchanged.
    // Always present (empty dict when no blobs), so scripts can probe
    // it without a NameError.
    let mut names = caps.initial_names();
    let mut objs = caps.initial_dataclasses();
    names.push("blobs".into());
    objs.push(MontyObject::Dict(DictPairs::from(
        blobs
            .iter()
            .map(|b| {
                (
                    MontyObject::String(b.name.clone()),
                    MontyObject::Dict(DictPairs::from(vec![
                        (
                            MontyObject::String("mimeType".into()),
                            MontyObject::String(b.mime_type.clone()),
                        ),
                        (
                            MontyObject::String("fileName".into()),
                            MontyObject::String(b.file_name.clone()),
                        ),
                        (MontyObject::String("data".into()), MontyObject::Bytes(b.data.clone())),
                    ])),
                )
            })
            .collect::<Vec<_>>(),
    )));
    let runner = match MontyRun::new(script, "agent.py", names) {
        Ok(r) => r,
        Err(e) => {
            return Outcome { ok: false, error: format!("compile error: {e}"), ..Default::default() }
        }
    };
    let mut stdout = String::new();
    let mut progress = match runner.start(objs, NoLimitTracker, PrintWriter::CollectString(&mut stdout)) {
        Ok(p) => p,
        Err(e) => return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() },
    };

    // Cap calls the script has kicked off but that haven't resolved yet.
    // Each future yields `(call_id, Result<unwrapped-result, error>)`. They
    // make progress only while we `.await` `inflight.next()` below, so the
    // script can fire off a batch (e.g. via `asyncio.gather`) before any of
    // them runs.
    let mut inflight = FuturesUnordered::new();
    // Results for futures that have resolved (a value, or a failure turned
    // into a script exception) but whose values the script hasn't awaited
    // yet — its current block is on a different call_id.
    let mut ready: Vec<(u32, ExtFunctionResult)> = Vec::new();

    loop {
        match progress {
            RunProgress::Complete(v) => {
                // Walk the script's return value: build the text
                // representation and collect any cap dataclasses
                // along the way as cap returns, and any binary
                // payloads as blob returns.
                let mut return_caps = Vec::new();
                let mut return_blobs = Vec::new();
                let result = format_with_caps(&v, &caps, &mut return_caps, &mut return_blobs);
                return Outcome {
                    ok: true,
                    result,
                    stdout,
                    error: String::new(),
                    return_caps,
                    return_blobs,
                };
            }
            RunProgress::FunctionCall(call) => match prepare_call(&call, &caps) {
                Ok(prepared) => {
                    // Hand the script a pending future and let it run ahead;
                    // the capnp request runs concurrently in `inflight`.
                    let call_id = call.call_id;
                    progress = match call.resume_pending(PrintWriter::CollectString(&mut stdout)) {
                        Ok(p) => p,
                        Err(e) => {
                            return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() }
                        }
                    };
                    inflight.push(async move { (call_id, prepared.execute().await) });
                }
                Err(e) => {
                    // Couldn't route the call (not a cap, unknown handle or
                    // method): raise it in the script as a RuntimeError so
                    // `await`/`gather` see an ordinary, catchable exception.
                    let exc = MontyException::new(ExcType::RuntimeError, Some(e));
                    progress = match call.resume(ExtFunctionResult::Error(exc), PrintWriter::CollectString(&mut stdout))
                    {
                        Ok(p) => p,
                        Err(e) => {
                            return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() }
                        }
                    };
                }
            },
            RunProgress::ResolveFutures(state) => {
                // The script is blocked awaiting one or more futures. Hand
                // back any matching results we've already stashed, then drive
                // in-flight calls until at least one awaited future resolves.
                let pending = state.pending_call_ids().to_vec();
                let mut results: Vec<(u32, ExtFunctionResult)> = Vec::new();
                let mut i = 0;
                while i < ready.len() {
                    if pending.contains(&ready[i].0) {
                        results.push(ready.remove(i));
                    } else {
                        i += 1;
                    }
                }
                while results.is_empty() {
                    match inflight.next().await {
                        // Resolve the result here, on the run loop: a value is
                        // marshalled to a Monty object (so any caps it carries
                        // register single-threaded), a failure becomes a
                        // RuntimeError raised at the script's `await` so it can
                        // be caught with `try`/`except`.
                        Some((call_id, outcome)) => {
                            let res = match outcome {
                                Ok(value) => ExtFunctionResult::Return(value_to_monty(&value, &caps)),
                                Err(e) => ExtFunctionResult::Error(MontyException::new(ExcType::RuntimeError, Some(e))),
                            };
                            if pending.contains(&call_id) {
                                results.push((call_id, res));
                            } else {
                                ready.push((call_id, res));
                            }
                        }
                        None => {
                            return Outcome {
                                ok: false,
                                error: format!(
                                    "script is awaiting futures {pending:?} but no cap calls are in flight"
                                ),
                                stdout,
                                ..Default::default()
                            }
                        }
                    }
                }
                progress = match state.resume(results, PrintWriter::CollectString(&mut stdout)) {
                    Ok(p) => p,
                    Err(e) => return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() },
                };
            }
            other => {
                return Outcome {
                    ok: false,
                    error: format!("unsupported execution state: {other:?}"),
                    stdout,
                    ..Default::default()
                }
            }
        }
    }
}

/// Walks a Monty value tree, formatting it as a text repr while
/// collecting any cap dataclasses along the way as cap returns and any
/// binary payloads as blob returns. Each cap encountered becomes a
/// "<cap:N>" placeholder in the text (its handle appended to `found`,
/// the handle being its index in `caps.caps`); each bytes value or
/// blob-shaped dict becomes "<blob:N>" (appended to `blobs`) — raw
/// bytes never land in the text repr the model reads.
fn format_with_caps(
    v: &MontyObject,
    caps: &CapSet,
    found: &mut Vec<u64>,
    blobs: &mut Vec<NamedBlob>,
) -> String {
    match v {
        MontyObject::Dataclass { type_id, name, .. } => {
            // Is this handle in the CapSet? If so, it's a cap.
            let is_cap = caps.caps.borrow().get(*type_id as usize).is_some();
            if is_cap {
                let idx = found.len();
                found.push(*type_id);
                return format!("<cap:{idx}:{name}>");
            }
            format!("{v}")
        }
        MontyObject::Bytes(b) => {
            // Untyped bytes: return as an octet-stream blob. The agent
            // can still view (if it's really text) or forward it.
            let idx = blobs.len();
            blobs.push(NamedBlob {
                name: String::new(),
                mime_type: "application/octet-stream".into(),
                file_name: String::new(),
                data: b.clone(),
            });
            format!("<blob:{idx}>")
        }
        MontyObject::List(items) => {
            let parts: Vec<String> =
                items.iter().map(|x| format_with_caps(x, caps, found, blobs)).collect();
            format!("[{}]", parts.join(", "))
        }
        MontyObject::Tuple(items) => {
            let parts: Vec<String> =
                items.iter().map(|x| format_with_caps(x, caps, found, blobs)).collect();
            if parts.len() == 1 {
                format!("({},)", parts[0])
            } else {
                format!("({})", parts.join(", "))
            }
        }
        MontyObject::Dict(pairs) => {
            if let Some(rb) = blob_shaped(pairs) {
                let idx = blobs.len();
                blobs.push(rb);
                return format!("<blob:{idx}>");
            }
            let parts: Vec<String> = (pairs)
                .into_iter()
                .map(|(k, val)| {
                    format!(
                        "{}: {}",
                        format_with_caps(k, caps, found, blobs),
                        format_with_caps(val, caps, found, blobs)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        _ => format!("{v}"),
    }
}

/// A dict shaped exactly {"mimeType": str, "fileName": str, "data":
/// bytes} is a Blob — the shape cap methods return them in and the
/// `blobs` global carries them in, matched structurally like the
/// provider does.
fn blob_shaped(pairs: &DictPairs) -> Option<NamedBlob> {
    let mut mime = None;
    let mut name = None;
    let mut data = None;
    let mut n = 0;
    for (k, v) in pairs.into_iter() {
        n += 1;
        match (k, v) {
            (MontyObject::String(s), MontyObject::String(x)) if s == "mimeType" => {
                mime = Some(x.clone())
            }
            (MontyObject::String(s), MontyObject::String(x)) if s == "fileName" => {
                name = Some(x.clone())
            }
            (MontyObject::String(s), MontyObject::Bytes(b)) if s == "data" => {
                data = Some(b.clone())
            }
            _ => return None,
        }
    }
    if n != 3 {
        return None;
    }
    Some(NamedBlob { name: String::new(), mime_type: mime?, file_name: name?, data: data? })
}

fn cap_dataclass(iface: &str, handle: u64) -> MontyObject {
    MontyObject::Dataclass {
        name: iface.to_string(),
        type_id: handle,
        field_names: vec![],
        attrs: DictPairs::from(Vec::new()),
        frozen: true,
    }
}

/// A cap method call routed to its capnp cap, ready to run. We pull
/// everything the request needs out of the Monty `FunctionCall` *before*
/// resuming the script (which consumes the call), so the actual capnp
/// request can run concurrently while the script races ahead issuing more
/// calls. The schemas are `Copy` handles into the cap set's loader arena,
/// which `caps` keeps alive for the whole run, so the future owns them.
struct PreparedCall {
    cap_name: String,
    function_name: String,
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    method: introspect::MethodInfo,
    param_schema: StructSchema,
    result_schema: StructSchema,
    args: Value,
}

/// Route a Monty MethodCall to the capnp cap it targets, snapshotting the
/// schema-driven call info needed to dispatch it. This borrows the cap
/// table only briefly (synchronously) and does *not* issue the request —
/// `PreparedCall::execute` does that, off the run loop. Caps in the
/// *result* are registered later, when the result is marshalled back via
/// `value_to_monty` on the single-threaded run loop.
fn prepare_call<T: monty::ResourceTracker>(
    call: &monty::FunctionCall<T>,
    caps: &CapSet,
) -> Result<PreparedCall, String> {
    let recv = match call.args.first() {
        Some(MontyObject::Dataclass { type_id, .. }) => *type_id,
        _ => return Err(format!("`{}` is not a cap method call", call.function_name)),
    };
    // Snapshot the cap's static info while we hold the borrow, then drop
    // it so concurrent calls (and any cap-returning result) can remutate
    // the CapSet.
    let (cap_name, hook, interface_id, method, param_schema, result_schema) = {
        let caps_vec = caps.caps.borrow();
        let cap = caps_vec
            .get(recv as usize)
            .ok_or_else(|| format!("unknown cap handle {recv}"))?;
        let method = cap
            .iface
            .method(&call.function_name)
            .ok_or_else(|| format!("`{}` has no method `{}`", cap.name, call.function_name))?
            .clone();
        let param_schema = caps
            .cache
            .struct_schema(method.param_type_id)
            .ok_or_else(|| format!("param schema for `{}` not loaded", call.function_name))?;
        let result_schema = caps
            .cache
            .struct_schema(method.result_type_id)
            .ok_or_else(|| format!("result schema for `{}` not loaded", call.function_name))?;
        (
            cap.name.clone(),
            cap.hook.add_ref(),
            cap.interface_id,
            method,
            param_schema,
            result_schema,
        )
    };

    let args = build_args(param_schema, call)?;
    Ok(PreparedCall {
        cap_name,
        function_name: call.function_name.clone(),
        hook,
        interface_id,
        method,
        param_schema,
        result_schema,
        args,
    })
}

impl PreparedCall {
    /// Issue the capnp request and return the *unwrapped* result struct as
    /// a neutral `Value`. Marshalling it into a Monty object — and
    /// registering any caps it carries — happens back on the run loop, so
    /// this future touches neither the cap table nor Monty.
    async fn execute(self) -> Result<Value, String> {
        let started = std::time::Instant::now();
        tracing::info!(
            cap = %self.cap_name, method = %self.function_name,
            "code-exec dispatch: start"
        );
        let result = introspect::dynamic_call(
            &*self.hook,
            self.interface_id,
            &self.method,
            self.param_schema,
            self.result_schema,
            &self.args,
        )
        .await
        .map_err(|e| {
            tracing::warn!(
                cap = %self.cap_name, method = %self.function_name,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "code-exec dispatch: failed: {e}"
            );
            format!("{}.{} failed: {e}", self.cap_name, self.function_name)
        })?;
        tracing::info!(
            cap = %self.cap_name, method = %self.function_name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "code-exec dispatch: done"
        );

        Ok(unwrap_result(self.result_schema, result))
    }
}

/// Builds the parameter `Value` for a call. If the method's parameter
/// struct is a single struct field (the `method (req :T)` shape), the
/// script's args fill that inner struct directly; otherwise they map to
/// the parameter struct's own fields.
fn build_args<T: monty::ResourceTracker>(
    param_schema: StructSchema,
    call: &monty::FunctionCall<T>,
) -> Result<Value, String> {
    if let Some((field, inner)) = single_struct_field(param_schema) {
        Ok(Value::struct_of([(field, collect_struct(inner, call)?)]))
    } else {
        collect_struct(param_schema, call)
    }
}

/// Collects a call's positional args (mapped to fields in declaration
/// order, skipping the dataclass `self` at index 0) and kwargs (by name,
/// overriding) into a struct `Value` against `schema`.
fn collect_struct<T: monty::ResourceTracker>(
    schema: StructSchema,
    call: &monty::FunctionCall<T>,
) -> Result<Value, String> {
    let fields = schema.get_fields().map_err(|e| e.to_string())?;
    let mut out: Vec<(String, Value)> = Vec::new();
    for (pos, arg) in call.args.iter().skip(1).enumerate() {
        if (pos as u16) < fields.len() {
            let name = field_name(fields.get(pos as u16))?;
            out.push((name, monty_to_value(arg)?));
        }
    }
    for (k, v) in &call.kwargs {
        if let MontyObject::String(name) = k {
            out.retain(|(n, _)| n != name);
            out.push((name.clone(), monty_to_value(v)?));
        }
    }
    Ok(Value::Struct(out))
}

/// If `schema` is a struct with exactly one field that is itself a
/// struct, returns (field name, inner struct schema).
fn single_struct_field(schema: StructSchema) -> Option<(String, StructSchema)> {
    let fields = schema.get_fields().ok()?;
    if fields.len() != 1 {
        return None;
    }
    let f = fields.get(0);
    if let TypeVariant::Struct(inner) = f.get_type().which() {
        Some((field_name(f).ok()?, inner.into()))
    } else {
        None
    }
}

/// Unwraps a single-struct-field result (`-> (resp :T)`) to its inner
/// struct, so scripts read result fields directly.
fn unwrap_result(result_schema: StructSchema, value: Value) -> Value {
    match single_struct_field(result_schema) {
        Some((field, _)) => value.get(&field).cloned().unwrap_or(Value::Null),
        None => value,
    }
}

fn field_name(f: capnp::schema::Field) -> Result<String, String> {
    Ok(f.get_proto()
        .get_name()
        .map_err(|e| e.to_string())?
        .to_str()
        .map_err(|e| e.to_string())?
        .to_string())
}

fn monty_to_value(o: &MontyObject) -> Result<Value, String> {
    Ok(match o {
        MontyObject::None => Value::Null,
        MontyObject::Bool(b) => Value::Bool(*b),
        MontyObject::Int(n) => Value::Int(*n),
        MontyObject::Float(f) => Value::Float(*f),
        MontyObject::String(s) => Value::Text(s.clone()),
        MontyObject::Bytes(b) => Value::Data(b.clone()),
        MontyObject::List(items) | MontyObject::Tuple(items) => Value::List(
            items.iter().map(monty_to_value).collect::<Result<Vec<_>, _>>()?,
        ),
        // Dicts marshal as structs (string keys → field names), so a
        // script can pass structured params — including a blob dict
        // ({"mimeType", "fileName", "data"}, e.g. from the `blobs`
        // global or a prior cap result) into a Blob-typed cap param.
        MontyObject::Dict(pairs) => {
            let mut fields: Vec<(String, Value)> = Vec::new();
            for (k, v) in pairs.into_iter() {
                let MontyObject::String(name) = k else {
                    return Err(format!("cap method arg dicts need string keys, got {k:?}"));
                };
                fields.push((name.clone(), monty_to_value(v)?));
            }
            Value::Struct(fields)
        }
        other => return Err(format!("cannot pass {other:?} to a cap method")),
    })
}

fn value_to_monty(v: &Value, caps: &CapSet) -> MontyObject {
    match v {
        Value::Null => MontyObject::None,
        Value::Bool(b) => MontyObject::Bool(*b),
        Value::Int(n) => MontyObject::Int(*n),
        Value::UInt(n) => MontyObject::Int(*n as i64),
        Value::Float(f) => MontyObject::Float(*f),
        Value::Text(s) => MontyObject::String(s.clone()),
        Value::Data(d) => MontyObject::Bytes(d.clone()),
        Value::Enum(s) => MontyObject::String(s.clone()),
        Value::List(items) => {
            MontyObject::List(items.iter().map(|x| value_to_monty(x, caps)).collect())
        }
        // A cap returned from a method: register it as a fresh entry
        // in the CapSet (so the script can dispatch methods on it and
        // can return it to the host) and surface as a dataclass with
        // the new handle. If we don't know how to introspect the
        // interface (no schema bytes recorded for it), we still drop
        // to None — the script gets a "this cap isn't usable" signal
        // rather than a broken object.
        Value::Cap(c) => {
            let interface_id = c.interface_id();
            match caps.try_register_returned_cap(c.add_ref(), interface_id) {
                Some(handle) => {
                    let name = caps
                        .caps
                        .borrow()
                        .get(handle as usize)
                        .map(|inj| inj.name.clone())
                        .unwrap_or_else(|| "cap".into());
                    cap_dataclass(&name, handle)
                }
                None => {
                    tracing::warn!(
                        iface_id = format!("{interface_id:#x}"),
                        "value_to_monty: returned cap's interface unknown; dropping to None"
                    );
                    MontyObject::None
                }
            }
        }
        Value::Struct(fields) => MontyObject::Dict(DictPairs::from(
            fields
                .iter()
                .map(|(k, v)| (MontyObject::String(k.clone()), value_to_monty(v, caps)))
                .collect::<Vec<_>>(),
        )),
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
        // Each session gets its own CodeExec impl with a freshly
        // populated static-caps list. The `web` binding is an
        // INSTANCE fact delivered on the platform channel; user
        // sessions read it from this cache.
        let web_cell: Rc<RefCell<Option<web_fetch_v1::Client>>> = Rc::new(RefCell::new(None));
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let web_cell = web_cell.clone();
                Box::pin(async move {
                    let mut ctx = ctx;
                    // Initial bindings are a PULL (docs/self-discovery.md
                    // step 5): the handshake pushes only the platform-
                    // synth bootstrap; the `web` binding merges in from
                    // Self.held() before the read below.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        ctx.requires.pull_from_self(&sc).await;
                    }
                    if let Some(web) = ctx.requires.get::<web_fetch_v1::Client>("web") {
                        *web_cell.borrow_mut() = Some(web);
                    }
                    let static_caps: Rc<RefCell<Vec<StaticCap>>> =
                        Rc::new(RefCell::new(Vec::new()));
                    if let Some(web) = web_cell.borrow().as_ref() {
                        static_caps.borrow_mut().push(StaticCap {
                            monty_name: "web".into(),
                            interface: "web.fetch.v1".into(),
                            hook: web.clone().into_client_hook(),
                        });
                    } else if !ctx.is_platform {
                        tracing::warn!(
                            "code-exec: no `web` binding yet — scripts that touch `web` will error"
                        );
                    }
                    // Any other tool the script needs (grist, etc.) comes in
                    // per-call via `run(tools)` as an introspectable OpaqueCap —
                    // code-exec stays generic and links no app interface.
                    let cap: code_exec_v1::Client =
                        capnp_rpc::new_client(CodeExec { static_caps });
                    Ok(SessionProvides::new()
                        .add("code.exec.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("code-exec: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;

    // Stub web.fetch.v1 that echoes a body, so we can drive the full
    // Monty resume loop + introspectable dispatch without a real
    // web-fetch grain.
    struct StubWeb;
    impl darude_wire::persistent_capnp::persistent::Server for StubWeb {}
    impl web_fetch_v1::Server for StubWeb {
        fn fetch(
            &mut self,
            params: web_fetch_v1::FetchParams,
            mut results: web_fetch_v1::FetchResults,
        ) -> Promise<(), capnp::Error> {
            let url = capnp_rpc::pry!(capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_req()).get_url())
                .to_str()
                .unwrap_or("")
                .to_string();
            // A sentinel url lets tests exercise the failure path: the cap
            // returns an error, which the host turns into a script exception.
            if url.contains("boom") {
                return Promise::err(capnp::Error::failed("boom".into()));
            }
            let mut resp = results.get().init_resp();
            resp.set_status(200);
            resp.set_content_type("text/plain");
            resp.set_body(format!("fetched {url}"));
            resp.set_error("");
            resp.set_truncated(false);
            Promise::ok(())
        }
    }

    fn run_script_with_blobs(script: &str, blobs: Vec<NamedBlob>) -> Outcome {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let web: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            let set = CapSet::new();
            set.add("web", "web.fetch.v1", web.into_client_hook()).unwrap();
            drive(script.to_string(), Rc::new(set), blobs).await
        })
    }

    fn run_script(script: &str) -> Outcome {
        run_script_with_blobs(script, Vec::new())
    }

    #[test]
    fn script_calls_web_fetch_and_reads_result() {
        // The script awaits the injected `web` cap (the host runs the capnp
        // call behind the pause/resume), then reads a field of the result.
        // The whole marshal/dispatch path is schema-driven — no
        // web.fetch-specific code in this grain.
        let out = run_script(
            r#"
r = await web.fetch(url="http://example.com")
r["body"]
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "fetched http://example.com");
    }

    #[test]
    fn script_can_loop_over_cap_calls() {
        // Real control flow over a cap: fetch several urls, collect
        // bodies. Proves the resume loop handles repeated awaited calls.
        let out = run_script(
            r#"
urls = ["http://a", "http://b", "http://c"]
bodies = []
for u in urls:
    r = await web.fetch(url=u)
    bodies.append(r["body"])
",".join(bodies)
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "fetched http://a,fetched http://b,fetched http://c");
    }

    #[test]
    fn script_can_fan_out_concurrently() {
        // asyncio.gather issues both fetches before either resolves, so the
        // host runs them concurrently and resolves the futures incrementally.
        let out = run_script(
            r#"
import asyncio

async def go():
    a, b = await asyncio.gather(
        web.fetch(url="http://a"),
        web.fetch(url="http://b"),
    )
    return a["body"] + "|" + b["body"]

await go()
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "fetched http://a|fetched http://b");
    }

    #[test]
    fn cap_failure_raises_catchable_exception() {
        // A failed cap call surfaces as an exception at the `await`, so the
        // script can recover with try/except rather than aborting the run.
        let out = run_script(
            r#"
try:
    await web.fetch(url="http://boom")
    result = "no error"
except Exception as e:
    result = "caught: " + str(e)
result
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert!(out.result.contains("caught:"), "result: {}", out.result);
        assert!(out.result.contains("boom"), "result: {}", out.result);
    }

    #[test]
    fn script_reads_typed_result_fields() {
        // status comes back as an int and truncated as a bool — proves
        // the dynamic result marshalling preserves capnp scalar types.
        let out = run_script(
            r#"
r = await web.fetch(url="http://x")
str(r["status"]) + "/" + str(r["truncated"])
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "200/False");
    }

    #[test]
    fn injected_blobs_are_readable() {
        // The `blobs` global carries the caller's payloads: bytes plus
        // metadata, keyed by name.
        let out = run_script_with_blobs(
            r#"
b = blobs["photo"]
str(len(b["data"])) + "/" + b["mimeType"] + "/" + b["fileName"]
"#,
            vec![NamedBlob {
                name: "photo".into(),
                mime_type: "image/png".into(),
                file_name: "p.png".into(),
                data: vec![1, 2, 3],
            }],
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "3/image/png/p.png");
    }

    #[test]
    fn blobs_global_is_empty_dict_when_none_passed() {
        let out = run_script("len(blobs)");
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "0");
    }

    #[test]
    fn returned_blob_dicts_and_bytes_become_return_blobs() {
        // A blob-shaped dict returns typed; bare bytes return as
        // octet-stream. Neither dumps raw bytes into the text repr.
        let out = run_script_with_blobs(
            r#"
[blobs["photo"], b"abc"]
"#,
            vec![NamedBlob {
                name: "photo".into(),
                mime_type: "image/png".into(),
                file_name: "p.png".into(),
                data: vec![9, 9],
            }],
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "[<blob:0>, <blob:1>]");
        assert_eq!(out.return_blobs.len(), 2);
        assert_eq!(out.return_blobs[0].mime_type, "image/png");
        assert_eq!(out.return_blobs[0].file_name, "p.png");
        assert_eq!(out.return_blobs[0].data, vec![9, 9]);
        assert_eq!(out.return_blobs[1].mime_type, "application/octet-stream");
        assert_eq!(out.return_blobs[1].data, b"abc".to_vec());
    }

    #[test]
    fn dict_args_marshal_as_structs() {
        // monty_to_value turns string-keyed dicts into struct values, so
        // blob dicts (and any nested struct) can flow into cap params.
        let v = monty_to_value(&MontyObject::Dict(DictPairs::from(vec![
            (MontyObject::String("mimeType".into()), MontyObject::String("image/png".into())),
            (MontyObject::String("fileName".into()), MontyObject::String("p.png".into())),
            (MontyObject::String("data".into()), MontyObject::Bytes(vec![1])),
        ])))
        .unwrap();
        match v {
            Value::Struct(fields) => {
                assert_eq!(fields.len(), 3);
                assert_eq!(fields[0].0, "mimeType");
                assert!(matches!(&fields[2].1, Value::Data(d) if d == &vec![1]));
            }
            other => panic!("expected struct, got {other:?}"),
        }
    }

    #[test]
    fn script_print_is_captured() {
        let out = run_script(
            r#"
print("hello from script")
(await web.fetch(url="http://x"))["status"]
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "200");
        assert!(out.stdout.contains("hello from script"), "stdout: {:?}", out.stdout);
    }
}
