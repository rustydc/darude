// code-exec — runs an (LLM-authored) Python script in a Monty sandbox
// with the grain's capabilities injected as callable objects.
//
// A cap is modelled as a Monty `Dataclass` whose `type_id` is a handle
// into our cap table. When the script calls a method the dataclass
// doesn't have (`web.fetch(url=...)`), Monty dispatches it to us as a
// MethodCall (FunctionCall with method_call=true, args[0]=self). We read
// args[0]'s handle, route to the real capnp cap, do the call (async, on
// the same LocalSet — Monty's pause/resume hands control back to our
// async loop between steps), and resume with the result.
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
use darude_runtime::{code_exec_v1, connect_to_platform};
use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
use monty::{DictPairs, MontyObject, MontyRun, NoLimitTracker, PrintWriter, RunProgress};
use std::cell::RefCell;
use std::rc::Rc;

/// A single capability injected into the sandbox: an opaque client hook
/// plus the introspected interface that says how to call it.
struct InjectedCap {
    /// Name the script reaches it by (the Monty global).
    name: String,
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    iface: InterfaceInfo,
}

/// The caps available to a script, plus the schema cache they were
/// introspected from. A cap's index here is its Monty dataclass
/// `type_id`, so a MethodCall's self-arg routes back to the right cap.
struct CapSet {
    cache: SchemaCache,
    caps: Vec<InjectedCap>,
}

impl CapSet {
    fn new() -> Self {
        Self { cache: SchemaCache::new(), caps: Vec::new() }
    }

    /// Registers a cap under the Monty name `monty_name`, loading and
    /// introspecting `interface`'s schema (e.g. "web.fetch.v1") from the
    /// darude-wire registry. For the static `requires` set whose
    /// schema names are compile-time known.
    fn add(&mut self, monty_name: &str, interface: &str, hook: Box<dyn ClientHook>) -> Result<()> {
        let (interface_id, schema) = darude_wire::schema_for_interface(interface)
            .ok_or_else(|| anyhow::anyhow!("unknown interface `{interface}`"))?;
        self.cache.load(schema)?;
        let iface = self.cache.interface(interface_id)?;
        self.caps.push(InjectedCap { name: monty_name.to_string(), hook, interface_id, iface });
        Ok(())
    }

    /// Registers a cap whose schema arrives inline (the OpaqueCap path):
    /// the agent passes a cap from its current set as one of the tools
    /// on a `run()` call, and the schema bytes ride along on the wire
    /// rather than coming from the darude-wire registry. Used for
    /// per-call additions.
    fn add_with_schema(
        &mut self,
        monty_name: &str,
        interface_id: u64,
        hook: Box<dyn ClientHook>,
        schema_bytes: &[u8],
    ) -> Result<()> {
        if !schema_bytes.is_empty() {
            self.cache.load(schema_bytes)?;
        }
        let iface = self.cache.interface(interface_id)?;
        self.caps.push(InjectedCap { name: monty_name.to_string(), hook, interface_id, iface });
        Ok(())
    }

    fn names(&self) -> Vec<String> {
        self.caps.iter().map(|c| c.name.clone()).collect()
    }

    fn dataclasses(&self) -> Vec<MontyObject> {
        self.caps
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

impl code_exec_v1::Server for CodeExec {
    fn run(
        &mut self,
        params: code_exec_v1::RunParams,
        mut results: code_exec_v1::RunResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let script = pry!(pry!(p.get_script()).to_str()).to_string();

        // Build a per-call CapSet: static `requires` set + the
        // OpaqueCaps the agent chose to forward in this call.
        let mut set = CapSet::new();
        for sc in self.static_caps.borrow().iter() {
            if let Err(e) = set.add(&sc.monty_name, &sc.interface, sc.hook.add_ref()) {
                let mut resp = results.get().init_resp();
                resp.set_ok(false);
                resp.set_error(&format!("code-exec: static cap `{}`: {e}", sc.monty_name));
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
            let carrier: darude_runtime::bootstrap_api::Client = match oc
                .get_cap()
                .get_as_capability()
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(i, label = %label, "code-exec run: tools[{i}] cap is null/bad: {e}");
                    let mut resp = results.get().init_resp();
                    resp.set_ok(false);
                    resp.set_error(&format!(
                        "code-exec: tools[{i}] (`{label}`) cap is null/bad: {e}"
                    ));
                    return Promise::ok(());
                }
            };
            let hook = carrier.into_client_hook();
            let name = if label.is_empty() { format!("cap{i}") } else { label };
            if let Err(e) = set.add_with_schema(&name, interface_id, hook, &schema_bytes) {
                let mut resp = results.get().init_resp();
                resp.set_ok(false);
                resp.set_error(&format!("code-exec: tools[{i}] (`{name}`): {e}"));
                return Promise::ok(());
            }
        }

        let caps = Rc::new(set);
        Promise::from_future(async move {
            let out = drive(script, caps).await;
            let mut resp = results.get().init_resp();
            resp.set_ok(out.ok);
            resp.set_result(&out.result);
            resp.set_stdout(&out.stdout);
            resp.set_error(&out.error);
            Ok(())
        })
    }
}

#[derive(Default)]
struct Outcome {
    ok: bool,
    result: String,
    stdout: String,
    error: String,
}

/// Drive the Monty script to completion, routing cap method calls to
/// capnp. Single-threaded: Monty's sync pause/resume interleaves with
/// our `.await`ed capnp calls on the LocalSet.
async fn drive(script: String, caps: Rc<CapSet>) -> Outcome {
    let objs = caps.dataclasses();
    let runner = match MontyRun::new(script, "agent.py", caps.names()) {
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
    loop {
        match progress {
            RunProgress::Complete(v) => {
                return Outcome { ok: true, result: format!("{v}"), stdout, error: String::new() }
            }
            RunProgress::FunctionCall(call) => match dispatch(&call, &caps).await {
                Ok(val) => {
                    progress = match call.resume(val, PrintWriter::CollectString(&mut stdout)) {
                        Ok(p) => p,
                        Err(e) => {
                            return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() }
                        }
                    };
                }
                Err(e) => return Outcome { ok: false, error: e, stdout, ..Default::default() },
            },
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

fn cap_dataclass(iface: &str, handle: u64) -> MontyObject {
    MontyObject::Dataclass {
        name: iface.to_string(),
        type_id: handle,
        field_names: vec![],
        attrs: DictPairs::from(Vec::new()),
        frozen: true,
    }
}

/// Route a Monty MethodCall to the capnp cap it targets, dispatching the
/// method dynamically against the loaded schema and marshalling the
/// result back into a Monty object.
async fn dispatch<T: monty::ResourceTracker>(
    call: &monty::FunctionCall<T>,
    caps: &CapSet,
) -> Result<MontyObject, String> {
    let recv = match call.args.first() {
        Some(MontyObject::Dataclass { type_id, .. }) => *type_id,
        _ => return Err(format!("`{}` is not a cap method call", call.function_name)),
    };
    let cap = caps
        .caps
        .get(recv as usize)
        .ok_or_else(|| format!("unknown cap handle {recv}"))?;
    let method = cap
        .iface
        .method(&call.function_name)
        .ok_or_else(|| format!("`{}` has no method `{}`", cap.name, call.function_name))?;
    let param_schema = caps
        .cache
        .struct_schema(method.param_type_id)
        .ok_or_else(|| format!("param schema for `{}` not loaded", call.function_name))?;
    let result_schema = caps
        .cache
        .struct_schema(method.result_type_id)
        .ok_or_else(|| format!("result schema for `{}` not loaded", call.function_name))?;

    let args = build_args(param_schema, call)?;
    let started = std::time::Instant::now();
    tracing::info!(
        cap = %cap.name, method = %call.function_name,
        "code-exec dispatch: start"
    );
    let result = introspect::dynamic_call(
        &*cap.hook,
        cap.interface_id,
        method,
        param_schema,
        result_schema,
        &args,
    )
    .await
    .map_err(|e| {
        tracing::warn!(
            cap = %cap.name, method = %call.function_name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "code-exec dispatch: failed: {e}"
        );
        format!("{}.{} failed: {e}", cap.name, call.function_name)
    })?;
    tracing::info!(
        cap = %cap.name, method = %call.function_name,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "code-exec dispatch: done"
    );

    Ok(value_to_monty(&unwrap_result(result_schema, result)))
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
        other => return Err(format!("cannot pass {other:?} to a cap method")),
    })
}

fn value_to_monty(v: &Value) -> MontyObject {
    match v {
        Value::Null => MontyObject::None,
        Value::Bool(b) => MontyObject::Bool(*b),
        Value::Int(n) => MontyObject::Int(*n),
        Value::UInt(n) => MontyObject::Int(*n as i64),
        Value::Float(f) => MontyObject::Float(*f),
        Value::Text(s) => MontyObject::String(s.clone()),
        Value::Data(d) => MontyObject::Bytes(d.clone()),
        Value::Enum(s) => MontyObject::String(s.clone()),
        Value::List(items) => MontyObject::List(items.iter().map(value_to_monty).collect()),
        // code-exec's tools don't return caps; surface any cap-typed
        // result field as None rather than try to model a live cap in
        // the script. (The agent provider is the cap-aware consumer.)
        Value::Cap(_) => MontyObject::None,
        Value::Struct(fields) => MontyObject::Dict(DictPairs::from(
            fields
                .iter()
                .map(|(k, v)| (MontyObject::String(k.clone()), value_to_monty(v)))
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
        // Single handshake: provide code.exec.v1 (server holds a
        // not-yet-filled static-caps list), receive our `requires`,
        // then record what the script always-on caps are. Per-call
        // additions arrive in `run()`'s `tools` param as OpaqueCaps.
        let static_caps: Rc<RefCell<Vec<StaticCap>>> = Rc::new(RefCell::new(Vec::new()));
        let server: code_exec_v1::Client =
            capnp_rpc::new_client(CodeExec { static_caps: static_caps.clone() });
        let (requires, _handle) =
            connect_to_platform(vec![("code.exec.v1".to_string(), server.into_client_hook())])
                .await
                .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;

        match requires.get::<web_fetch_v1::Client>("web") {
            Some(web) => static_caps.borrow_mut().push(StaticCap {
                monty_name: "web".into(),
                interface: "web.fetch.v1".into(),
                hook: web.into_client_hook(),
            }),
            None => tracing::warn!(
                "code-exec: no `web` cap wired — scripts that touch `web` will error"
            ),
        }

        println!("code-exec: ready");
        std::future::pending::<()>().await;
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
            let mut resp = results.get().init_resp();
            resp.set_status(200);
            resp.set_content_type("text/plain");
            resp.set_body(&format!("fetched {url}"));
            resp.set_error("");
            resp.set_truncated(false);
            Promise::ok(())
        }
    }

    fn run_script(script: &str) -> Outcome {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let web: web_fetch_v1::Client = capnp_rpc::new_client(StubWeb);
            let mut set = CapSet::new();
            set.add("web", "web.fetch.v1", web.into_client_hook()).unwrap();
            drive(script.to_string(), Rc::new(set)).await
        })
    }

    #[test]
    fn script_calls_web_fetch_and_reads_result() {
        // The script calls the injected `web` cap (synchronous from the
        // script's view; the host does the async capnp call behind the
        // pause/resume), then reads a field of the result. The whole
        // marshal/dispatch path is schema-driven — no web.fetch-specific
        // code in this grain.
        let out = run_script(
            r#"
r = web.fetch(url="http://example.com")
r["body"]
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "fetched http://example.com");
    }

    #[test]
    fn script_can_loop_over_cap_calls() {
        // Real control flow over a cap: fetch several urls, collect
        // bodies. Proves the resume loop handles repeated MethodCalls.
        let out = run_script(
            r#"
urls = ["http://a", "http://b", "http://c"]
bodies = [web.fetch(url=u)["body"] for u in urls]
",".join(bodies)
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "fetched http://a,fetched http://b,fetched http://c");
    }

    #[test]
    fn script_reads_typed_result_fields() {
        // status comes back as an int and truncated as a bool — proves
        // the dynamic result marshalling preserves capnp scalar types.
        let out = run_script(
            r#"
r = web.fetch(url="http://x")
str(r["status"]) + "/" + str(r["truncated"])
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "200/False");
    }

    #[test]
    fn script_print_is_captured() {
        let out = run_script(
            r#"
print("hello from script")
web.fetch(url="http://x")["status"]
"#,
        );
        assert!(out.ok, "error: {}", out.error);
        assert_eq!(out.result, "200");
        assert!(out.stdout.contains("hello from script"), "stdout: {:?}", out.stdout);
    }
}
