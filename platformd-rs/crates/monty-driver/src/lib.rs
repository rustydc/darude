// monty-driver — runs a Python script in a Monty sandbox with capnp
// capabilities injected as callable objects. This is the shared
// executor behind code-exec (stateless per-call runs) and, ahead,
// capscript (persistent projects; docs/capscript.md) — the "executor
// contract" seam: run a script against a CapSet, all effects are
// yielded cap calls.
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
// `darude_runtime::introspect`. Adding a new tool interface is just
// wiring its cap in (see `CapSet::add`); no per-method marshalling code.
//
// Calling convention: a method declared `foo (req :SomeStruct)` is
// addressed by its inner fields (`cap.foo(field=...)`), and a result
// `-> (resp :SomeStruct)` reads back as that inner struct — the common
// single-struct param/result shape is unwrapped so scripts stay
// Pythonic. Multi-field params/results map field-for-field.

use anyhow::Result;
use capnp::introspect::TypeVariant;
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use darude_runtime::introspect::{self, InterfaceInfo, SchemaCache, Value};
use darude_runtime::tool_names::HandleAllocator;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use monty::{
    DictPairs, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyRun, NoLimitTracker,
    PrintWriter, RunProgress,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A single capability accessible inside the sandbox: an opaque
/// client hook plus the introspected interface that says how to call
/// it. Initial caps come from whatever the host grain wires in
/// (static `requires`, per-call OpaqueCap tools, a stash). Caps
/// returned from dispatched method calls are also added here on the
/// fly — they get a fresh handle, become a script-side dataclass, and
/// can be either used within the script or returned to the host as
/// part of the final value.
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

/// The pieces a host needs to package a script-returned cap as an
/// OpaqueCap on the wire: `Outcome::return_caps` handles resolve to
/// these via [`CapSet::opaque_parts`].
pub struct OpaqueParts {
    pub name: String,
    pub interface_id: u64,
    pub schema_bytes: Vec<u8>,
    pub hook: Box<dyn ClientHook>,
}

/// The caps available to a script, plus the schema cache they were
/// introspected from. A cap's index in `caps` is its Monty dataclass
/// `type_id`, so a MethodCall's self-arg routes back to the right cap.
///
/// Caps appended mid-script (from method returns) get handles past
/// the initial set; `caps` is wrapped in a RefCell because dispatch
/// borrows the set immutably while async-awaiting the upstream
/// call, then needs to mutate it when the result contains caps.
pub struct CapSet {
    cache: SchemaCache,
    caps: RefCell<Vec<InjectedCap>>,
    /// Shared handle allocation — same rule the agent (LLM tools) and
    /// Grist formulas use, so a cap is named consistently across surfaces.
    /// Statically-wired caps reserve their fixed name; per-call and
    /// returned caps are `assign`ed (collisions qualified by interface).
    allocator: RefCell<HandleAllocator>,
    /// Interface id → CGR bytes for every interface we've loaded.
    /// Lets `try_register_returned_cap` look up bytes for a cap
    /// returned by a method call (we know its interface_id; we need
    /// the bytes to package it as an OpaqueCap).
    schemas_by_id: RefCell<HashMap<u64, Vec<u8>>>,
}

impl Default for CapSet {
    fn default() -> Self {
        Self::new()
    }
}

impl CapSet {
    pub fn new() -> Self {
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
    /// darude-wire registry. For statically-wired caps whose schema
    /// names are compile-time known.
    pub fn add(&self, monty_name: &str, interface: &str, hook: Box<dyn ClientHook>) -> Result<()> {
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
    /// the caller passes a cap it holds, and the schema bytes ride along
    /// on the wire rather than coming from the darude-wire registry.
    /// Returns the Monty global name assigned to it.
    pub fn add_with_schema(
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

    /// Resolve an `Outcome::return_caps` handle to the parts needed to
    /// package it as an OpaqueCap for the host's caller.
    pub fn opaque_parts(&self, handle: u64) -> Option<OpaqueParts> {
        let caps = self.caps.borrow();
        let c = caps.get(handle as usize)?;
        Some(OpaqueParts {
            name: c.name.clone(),
            interface_id: c.interface_id,
            schema_bytes: c.schema_bytes.clone(),
            hook: c.hook.add_ref(),
        })
    }

    /// Register a cap that arrived WITH its schema bytes inline (the
    /// OpaqueCap result convention — see `opaque_triple_to_monty`):
    /// load the bytes, name it, store it. Returns the new handle, or
    /// None when the schema doesn't introspect.
    fn register_inline(
        &self,
        hook: Box<dyn ClientHook>,
        interface_id: u64,
        schema_bytes: &[u8],
    ) -> Option<u64> {
        if !schema_bytes.is_empty() {
            self.cache.load(schema_bytes).ok()?;
        }
        let iface = self.cache.interface(interface_id).ok()?;
        let name = self.allocator.borrow_mut().assign(None, &self.cache, interface_id);
        let mut caps = self.caps.borrow_mut();
        let handle = caps.len() as u64;
        self.schemas_by_id.borrow_mut().insert(interface_id, schema_bytes.to_vec());
        caps.push(InjectedCap {
            name,
            hook,
            interface_id,
            iface,
            schema_bytes: schema_bytes.to_vec(),
        });
        Some(handle)
    }

    /// Host-side registration of a freshly minted cap (a host fn
    /// vending a closure server): like `add_with_schema` but returns
    /// the handle too, so the host fn can answer the script with the
    /// cap's dataclass.
    pub fn register_opaque(
        &self,
        label: Option<&str>,
        interface_id: u64,
        hook: Box<dyn ClientHook>,
        schema_bytes: &[u8],
    ) -> Result<(u64, String)> {
        if !schema_bytes.is_empty() {
            self.cache.load(schema_bytes)?;
        }
        let iface = self.cache.interface(interface_id)?;
        let name = self.allocator.borrow_mut().assign(label, &self.cache, interface_id);
        let mut caps = self.caps.borrow_mut();
        let handle = caps.len() as u64;
        self.schemas_by_id.borrow_mut().insert(interface_id, schema_bytes.to_vec());
        caps.push(InjectedCap {
            name: name.clone(),
            hook,
            interface_id,
            iface,
            schema_bytes: schema_bytes.to_vec(),
        });
        Ok((handle, name))
    }

    /// The CGR bytes recorded for `interface_id`, if any — what a host
    /// fn needs to keep a captured cap re-loadable in a later CapSet.
    pub fn schema_bytes_for(&self, interface_id: u64) -> Option<Vec<u8>> {
        self.schemas_by_id.borrow().get(&interface_id).cloned()
    }

    /// Try to register a cap returned by a method dispatch. Looks up
    /// its schema bytes (from `schemas_by_id` if a sibling cap of the
    /// same interface was already loaded, otherwise from the
    /// darude_wire static registry). Returns the new handle on
    /// success or None when we don't know how to introspect the
    /// interface — in that case the script gets None for that field.
    fn try_register_returned_cap(
        &self,
        hook: Box<dyn ClientHook>,
        interface_id: u64,
    ) -> Option<u64> {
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

    /// The UNIVERSAL cap surface (cap.v1 — docs/grain-abi-v2.md):
    /// methods the membrane implements on every platform-tracked cap,
    /// so every cap dataclass answers them even though no schema
    /// declares them. Schema-first precedence: a cap's own method of
    /// the same name always wins; these fill the gaps.
    fn universal_method(
        &self,
        name: &str,
    ) -> Option<(u64, introspect::MethodInfo, StructSchema, StructSchema)> {
        const UNIVERSAL: [&str; 5] = ["describe", "attenuate", "save", "forget", "drop"];
        if !UNIVERSAL.contains(&name) {
            return None;
        }
        let (cap_id, bytes) = darude_wire::schema_for_interface("cap.v1")?;
        self.cache.load(bytes).ok()?;
        let iface = self.cache.interface(cap_id).ok()?;
        let m = iface.method(name)?.clone();
        let p = self.cache.struct_schema(m.param_type_id)?;
        let r = self.cache.struct_schema(m.result_type_id)?;
        Some((cap_id, m, p, r))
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

/// A binary payload on its way into or out of the sandbox. Incoming
/// each becomes an entry in the script's `blobs` global; outgoing
/// (bytes / blob-shaped dicts in the return value) each becomes an
/// `Outcome::return_blobs` entry.
pub struct NamedBlob {
    /// Script-side key (incoming only; empty on the way out).
    pub name: String,
    pub mime_type: String,
    pub file_name: String,
    pub data: Vec<u8>,
}

#[derive(Default)]
pub struct Outcome {
    pub ok: bool,
    /// The final value as a neutral `Value`, when it converts (scalars,
    /// lists, string-keyed dicts). None for cap-carrying or otherwise
    /// unconvertible values — `result` (the text repr) always exists.
    /// Serving hosts (capscript's synthesized interface) marshal this
    /// into their typed result structs.
    pub result_value: Option<Value>,
    /// Script's return value formatted as text. Caps embedded in the
    /// return value show up as "<cap:N>" placeholders, with N
    /// indexing into `return_caps`; binary payloads as "<blob:N>"
    /// indexing into `return_blobs`.
    pub result: String,
    pub stdout: String,
    pub error: String,
    /// Handles into the CapSet for caps the script returned; resolve
    /// with [`CapSet::opaque_parts`] to package them for the caller.
    pub return_caps: Vec<u64>,
    /// Binary payloads the script returned: bytes values (untyped
    /// octet-stream) and blob-shaped dicts (typed).
    pub return_blobs: Vec<NamedBlob>,
}

/// What a host function answers the script with: a plain value, or a
/// cap the host already registered in the CapSet (the script receives
/// its callable dataclass).
pub enum HostValue {
    Value(Value),
    CapHandle(u64),
}

/// A synchronous host-side function callable from the script by bare
/// name (`__capability(...)`) — the same trapdoor mechanism as cap
/// method calls, minus the async hop. Args arrive as neutral `Value`s
/// (cap dataclasses become `Value::Cap`); positional only. An Err
/// raises a catchable RuntimeError at the call site.
pub type HostFn = Rc<dyn Fn(Vec<Value>) -> Result<HostValue, String>>;

/// Drive the Monty script to completion, routing cap method calls to
/// capnp. Single-threaded: Monty's pause/resume interleaves with our
/// `.await`ed capnp calls on the LocalSet. Cap calls run concurrently —
/// the script is resumed with a pending future on each call, and the
/// in-flight requests are driven when the script blocks awaiting them.
pub async fn drive(script: String, caps: Rc<CapSet>, blobs: Vec<NamedBlob>) -> Outcome {
    drive_with(script, caps, blobs, Vec::new()).await
}

/// `drive` with extra host-injected globals (neutral `Value`s,
/// converted to Monty objects — caps in them register in the CapSet).
/// The serving path uses this to hand a called function its arguments
/// as an `__args` dict.
pub async fn drive_with(
    script: String,
    caps: Rc<CapSet>,
    blobs: Vec<NamedBlob>,
    extra_globals: Vec<(String, Value)>,
) -> Outcome {
    drive_with_hooks(script, caps, blobs, extra_globals, HashMap::new()).await
}

/// `drive_with` plus named host functions (see [`HostFn`]).
pub async fn drive_with_hooks(
    script: String,
    caps: Rc<CapSet>,
    blobs: Vec<NamedBlob>,
    extra_globals: Vec<(String, Value)>,
    host_fns: HashMap<String, HostFn>,
) -> Outcome {
    // The `blobs` global: name → {"mimeType", "fileName", "data"} with
    // `data` as bytes — the same dict shape a cap method returning a
    // Blob produces, so payloads pipe between the two unchanged.
    // Always present (empty dict when no blobs), so scripts can probe
    // it without a NameError.
    let mut names = caps.initial_names();
    let mut objs = caps.initial_dataclasses();
    for (name, value) in &extra_globals {
        names.push(name.clone());
        objs.push(value_to_monty(value, &caps));
    }
    for name in host_fns.keys() {
        names.push(name.clone());
        objs.push(MontyObject::Function { name: name.clone(), docstring: None });
    }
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
            return Outcome {
                ok: false,
                error: format!("compile error: {e}"),
                ..Default::default()
            }
        }
    };
    let mut stdout = String::new();
    let mut progress =
        match runner.start(objs, NoLimitTracker, PrintWriter::CollectString(&mut stdout)) {
            Ok(p) => p,
            Err(e) => {
                return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() }
            }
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
                    result_value: monty_to_value(&v).ok(),
                };
            }
            // A registered host function: synchronous, resolved right
            // here on the run loop (no pending future needed).
            RunProgress::FunctionCall(call)
                if !call.method_call && host_fns.contains_key(&call.function_name) =>
            {
                let hf = host_fns[&call.function_name].clone();
                let args: Result<Vec<Value>, String> =
                    call.args.iter().map(|a| monty_to_value_in(a, Some(&caps))).collect();
                let ext = match args.and_then(|a| hf(a)) {
                    Ok(HostValue::Value(v)) => ExtFunctionResult::Return(value_to_monty(&v, &caps)),
                    Ok(HostValue::CapHandle(h)) => {
                        let name = caps
                            .caps
                            .borrow()
                            .get(h as usize)
                            .map(|c| c.name.clone())
                            .unwrap_or_else(|| "cap".into());
                        ExtFunctionResult::Return(cap_dataclass(&name, h))
                    }
                    Err(e) => ExtFunctionResult::Error(MontyException::new(
                        ExcType::RuntimeError,
                        Some(e),
                    )),
                };
                progress = match call.resume(ext, PrintWriter::CollectString(&mut stdout)) {
                    Ok(p) => p,
                    Err(e) => {
                        return Outcome {
                            ok: false,
                            error: e.to_string(),
                            stdout,
                            ..Default::default()
                        }
                    }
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
                            return Outcome {
                                ok: false,
                                error: e.to_string(),
                                stdout,
                                ..Default::default()
                            }
                        }
                    };
                    inflight.push(async move { (call_id, prepared.execute().await) });
                }
                Err(e) => {
                    // Couldn't route the call (not a cap, unknown handle or
                    // method): raise it in the script as a RuntimeError so
                    // `await`/`gather` see an ordinary, catchable exception.
                    let exc = MontyException::new(ExcType::RuntimeError, Some(e));
                    progress = match call.resume(
                        ExtFunctionResult::Error(exc),
                        PrintWriter::CollectString(&mut stdout),
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            return Outcome {
                                ok: false,
                                error: e.to_string(),
                                stdout,
                                ..Default::default()
                            }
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
                    Err(e) => {
                        return Outcome {
                            ok: false,
                            error: e.to_string(),
                            stdout,
                            ..Default::default()
                        }
                    }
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
            // Untyped bytes: return as an octet-stream blob. The host's
            // caller can still view (if it's really text) or forward it.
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
    /// For universal `attenuate`: the RECEIVER's interface id — the
    /// returned child cap serves the same interface as its parent, but
    /// the wire field is a bare Capability, so the driver re-brands the
    /// result before registering it.
    inherit_iface: Option<u64>,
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
    let (cap_name, hook, interface_id, method, param_schema, result_schema, inherit_iface) = {
        let caps_vec = caps.caps.borrow();
        let cap =
            caps_vec.get(recv as usize).ok_or_else(|| format!("unknown cap handle {recv}"))?;
        // The cap's own schema first; the universal cap.v1 surface
        // (membrane-implemented on every platform cap) fills the gaps —
        // `lens.save()`, `sheet.attenuate(...)`, `cap.describe()`.
        match cap.iface.method(&call.function_name) {
            Some(m) => {
                let method = m.clone();
                let param_schema =
                    caps.cache.struct_schema(method.param_type_id).ok_or_else(|| {
                        format!("param schema for `{}` not loaded", call.function_name)
                    })?;
                let result_schema =
                    caps.cache.struct_schema(method.result_type_id).ok_or_else(|| {
                        format!("result schema for `{}` not loaded", call.function_name)
                    })?;
                (
                    cap.name.clone(),
                    cap.hook.add_ref(),
                    cap.interface_id,
                    method,
                    param_schema,
                    result_schema,
                    None,
                )
            }
            None => {
                let (cap_id, method, param_schema, result_schema) =
                    caps.universal_method(&call.function_name).ok_or_else(|| {
                        format!("`{}` has no method `{}`", cap.name, call.function_name)
                    })?;
                let inherit = (call.function_name == "attenuate").then_some(cap.interface_id);
                (
                    cap.name.clone(),
                    cap.hook.add_ref(),
                    cap_id,
                    method,
                    param_schema,
                    result_schema,
                    inherit,
                )
            }
        }
    };

    let args = build_args(param_schema, call, caps)?;
    Ok(PreparedCall {
        cap_name,
        function_name: call.function_name.clone(),
        hook,
        interface_id,
        method,
        param_schema,
        result_schema,
        args,
        inherit_iface,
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
            "monty dispatch: start"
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
                "monty dispatch: failed: {e}"
            );
            format!("{}.{} failed: {e}", self.cap_name, self.function_name)
        })?;
        tracing::info!(
            cap = %self.cap_name, method = %self.function_name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "monty dispatch: done"
        );

        let out = unwrap_result(self.result_schema, result);
        // Universal attenuate: the wire returns a bare `cap` field; the
        // child serves the parent's interface, so re-brand before the
        // run loop registers it (schemas_by_id already has the parent's
        // bytes — the receiver was registered with them).
        if let Some(iface) = self.inherit_iface {
            if let Some(Value::Cap(c)) = out.get("cap") {
                return Ok(Value::Cap(darude_runtime::introspect::CapRef::new(c.add_ref(), iface)));
            }
        }
        Ok(out)
    }
}

/// Builds the parameter `Value` for a call. If the method's parameter
/// struct is a single struct field (the `method (req :T)` shape), the
/// script's args fill that inner struct directly; otherwise they map to
/// the parameter struct's own fields.
fn build_args<T: monty::ResourceTracker>(
    param_schema: StructSchema,
    call: &monty::FunctionCall<T>,
    caps: &CapSet,
) -> Result<Value, String> {
    if let Some((field, inner)) = single_struct_field(param_schema) {
        Ok(Value::struct_of([(field, collect_struct(inner, call, caps)?)]))
    } else {
        collect_struct(param_schema, call, caps)
    }
}

/// Collects a call's positional args (mapped to fields in declaration
/// order, skipping the dataclass `self` at index 0) and kwargs (by name,
/// overriding) into a struct `Value` against `schema`. Cap dataclasses
/// convert to live `Value::Cap`s — a script passing a cap it holds.
fn collect_struct<T: monty::ResourceTracker>(
    schema: StructSchema,
    call: &monty::FunctionCall<T>,
    caps: &CapSet,
) -> Result<Value, String> {
    let fields = schema.get_fields().map_err(|e| e.to_string())?;
    let mut out: Vec<(String, Value)> = Vec::new();
    for (pos, arg) in call.args.iter().skip(1).enumerate() {
        if (pos as u16) < fields.len() {
            let name = field_name(fields.get(pos as u16))?;
            out.push((name, monty_to_value_in(arg, Some(caps))?));
        }
    }
    for (k, v) in &call.kwargs {
        if let MontyObject::String(name) = k {
            out.retain(|(n, _)| n != name);
            out.push((name.clone(), monty_to_value_in(v, Some(caps))?));
        }
    }
    Ok(Value::Struct(out))
}

/// If `schema` is a struct with exactly one field that is itself a
/// struct, returns (field name, inner struct schema). Public because
/// the single-struct unwrap is a cross-surface *convention*
/// (docs/tool-calling-conventions.md) — hosts presenting a method's
/// parameters (capscript's editor autocomplete) need the same view of
/// them the dispatch path uses.
pub fn single_struct_field(schema: StructSchema) -> Option<(String, StructSchema)> {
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
    monty_to_value_in(o, None)
}

/// `monty_to_value` with cap awareness: when `caps` is given, a cap
/// dataclass converts to `Value::Cap` — which is how a script passes a
/// cap it holds as an ARGUMENT (to a cap method, or to a host fn's env
/// dict).
fn monty_to_value_in(o: &MontyObject, caps: Option<&CapSet>) -> Result<Value, String> {
    Ok(match o {
        MontyObject::None => Value::Null,
        MontyObject::Bool(b) => Value::Bool(*b),
        MontyObject::Int(n) => Value::Int(*n),
        MontyObject::Float(f) => Value::Float(*f),
        MontyObject::String(s) => Value::Text(s.clone()),
        MontyObject::Bytes(b) => Value::Data(b.clone()),
        MontyObject::List(items) | MontyObject::Tuple(items) => Value::List(
            items.iter().map(|x| monty_to_value_in(x, caps)).collect::<Result<Vec<_>, _>>()?,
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
                fields.push((name.clone(), monty_to_value_in(v, caps)?));
            }
            Value::Struct(fields)
        }
        MontyObject::Dataclass { type_id, name, .. } => {
            let Some(set) = caps else {
                return Err(format!("cannot pass {name} (a cap) here"));
            };
            let caps_vec = set.caps.borrow();
            let Some(c) = caps_vec.get(*type_id as usize) else {
                return Err(format!("cannot pass {name} (unknown cap handle)"));
            };
            Value::Cap(darude_runtime::introspect::CapRef::new(c.hook.add_ref(), c.interface_id))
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
        Value::Struct(fields) => {
            // The OpaqueCap result convention: a struct of exactly
            // (one cap field, interfaceId, schema [, found]) is a cap
            // traveling WITH its schema — reify it into the callable
            // object itself rather than a dict the script can't use.
            if let Some(obj) = opaque_triple_to_monty(fields, caps) {
                return obj;
            }
            MontyObject::Dict(DictPairs::from(
                fields
                    .iter()
                    .map(|(k, v)| (MontyObject::String(k.clone()), value_to_monty(v, caps)))
                    .collect::<Vec<_>>(),
            ))
        }
    }
}

/// Recognize the OpaqueCap RESULT convention
/// (docs/tool-calling-conventions.md): a struct whose fields are
/// exactly one capability-valued field plus `interfaceId` (UInt64) and
/// `schema` (Data), optionally `found` (Bool) — the shape `Self.get`
/// and capscript's `getFunction` answer. The inline schema is loaded
/// and the cap registered under `interfaceId`, so the script receives
/// the callable object directly; `found == false` becomes `None`.
/// Returns None (no reification) for any other struct shape, including
/// a triple whose schema won't introspect — those fall through to the
/// plain dict conversion.
fn opaque_triple_to_monty(fields: &[(String, Value)], caps: &CapSet) -> Option<MontyObject> {
    let mut cap: Option<&darude_runtime::introspect::CapRef> = None;
    let mut iface_id: Option<u64> = None;
    let mut schema: Option<&[u8]> = None;
    let mut found = true;
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("interfaceId", Value::UInt(n)) => iface_id = Some(*n),
            ("interfaceId", Value::Int(n)) => iface_id = Some(*n as u64),
            ("schema", Value::Data(d)) => schema = Some(d),
            ("found", Value::Bool(b)) => found = *b,
            // A null cap slot (the not-found shape) reads as Null.
            (_, Value::Null) => {}
            (_, Value::Cap(c)) if cap.is_none() => cap = Some(c),
            _ => return None,
        }
    }
    // `interfaceId` is the marker field. The not-found shape carries
    // no cap and no schema at all — null POINTER fields are dropped by
    // the dynamic struct read — so check `found` before requiring them.
    let iface_id = iface_id?;
    if !found {
        return Some(MontyObject::None);
    }
    let (schema, cap) = (schema?, cap?);
    let handle = caps.register_inline(cap.add_ref(), iface_id, schema)?;
    let name = caps
        .caps
        .borrow()
        .get(handle as usize)
        .map(|inj| inj.name.clone())
        .unwrap_or_else(|| "cap".into());
    Some(cap_dataclass(&name, handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::{FromClientHook, Promise};
    use darude_wire::web_fetch_v1_capnp::web_fetch_v1;

    // Stub web.fetch.v1 that echoes a body, so we can drive the full
    // Monty resume loop + introspectable dispatch without a real
    // web-fetch grain.
    struct StubWeb;
    impl web_fetch_v1::Server for StubWeb {
        fn fetch(
            &mut self,
            params: web_fetch_v1::FetchParams,
            mut results: web_fetch_v1::FetchResults,
        ) -> Promise<(), capnp::Error> {
            let url =
                capnp_rpc::pry!(capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_req()).get_url())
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
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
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
        // web.fetch-specific code in the driver.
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

    #[test]
    fn opaque_triple_results_reify_to_callables() {
        // The OpaqueCap result convention: (cap, interfaceId, schema,
        // found) structs become the callable object itself; found=false
        // becomes None; anything else is left for the dict conversion.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let set = CapSet::new();
            let web: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            let (id, bytes) = darude_wire::schema_for_interface("web.fetch.v1").unwrap();
            let triple = vec![
                (
                    "cap".to_string(),
                    Value::Cap(darude_runtime::introspect::CapRef::new(web.into_client_hook(), 0)),
                ),
                ("interfaceId".to_string(), Value::UInt(id)),
                ("schema".to_string(), Value::Data(bytes.to_vec())),
                ("found".to_string(), Value::Bool(true)),
            ];
            let obj = opaque_triple_to_monty(&triple, &set).expect("reified");
            assert!(matches!(obj, MontyObject::Dataclass { .. }), "{obj:?}");
            assert_eq!(set.caps.borrow().len(), 1, "registered in the cap set");

            let not_found = vec![
                ("cap".to_string(), Value::Null),
                ("interfaceId".to_string(), Value::UInt(0)),
                ("schema".to_string(), Value::Data(Vec::new())),
                ("found".to_string(), Value::Bool(false)),
            ];
            assert!(matches!(opaque_triple_to_monty(&not_found, &set), Some(MontyObject::None)));

            // A plain struct result is NOT the convention shape.
            let plain = vec![("a".to_string(), Value::Int(1))];
            assert!(opaque_triple_to_monty(&plain, &set).is_none());
        });
    }

    #[test]
    fn returned_cap_resolves_to_opaque_parts() {
        // A cap embedded in the return value becomes a "<cap:N>"
        // placeholder + a return_caps handle, and opaque_parts()
        // yields everything a host needs to package it onward.
        let out = run_script("web");
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "<cap:0:web>");
        assert_eq!(out.return_caps.len(), 1);
        // Re-run the resolution against a fresh set (the CapSet from the
        // helper is dropped); build one inline instead.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let web: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            let set = Rc::new(CapSet::new());
            set.add("web", "web.fetch.v1", web.into_client_hook()).unwrap();
            let out = drive("web".into(), set.clone(), Vec::new()).await;
            assert!(out.ok, "error: {}", out.error);
            let parts = set.opaque_parts(out.return_caps[0]).expect("parts");
            assert_eq!(parts.name, "web");
            assert!(!parts.schema_bytes.is_empty());
        });
    }
}
