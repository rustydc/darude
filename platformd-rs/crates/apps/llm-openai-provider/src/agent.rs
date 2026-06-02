// Agentic tool-using loop, built on darude-runtime's introspect layer
// (the Rust SchemaLoader). Flow per agent() call:
//
//   1. Read AgentRequest: messages, tools (List<OpaqueCap>), maxSteps.
//   2. For each OpaqueCap:
//        - load its `schema` CGR bytes into a per-call SchemaCache
//        - lower the interface's methods to OpenAI tool definitions
//        - record (tool_name -> {cap, method}) for dispatch
//   3. Loop up to maxSteps:
//        - POST messages + tools to OpenAI /chat/completions
//        - text-only response: return AgentResponse{text}
//        - otherwise dispatch each tool_call dynamically through the
//          recorded cap: JSON args -> param struct (introspect), send,
//          result struct -> JSON, append as a "tool" message, loop.
//   4. Bail with `error` if maxSteps exhausted.
//
// Cap-ref translation: a tool result can carry a capability (a typed
// return like `makeGreeter -> (greeter :Greeter)`, or an OpaqueCap).
// Each such cap is registered under a fresh `cap://N` id, its interface
// lowered to *new* tools (so the model can call it next turn), and the
// id handed back to the model as a string. When the model later passes
// that id as a cap-typed param, we resolve it back to the live cap
// before dispatch.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use capnp::introspect::{Type, TypeVariant};
use capnp::private::capability::ClientHook;
use capnp::schema::StructSchema;
use capnp::traits::HasTypeId;
use darude_runtime::introspect::{self, CapRef, MethodInfo, SchemaCache, Value as IValue};
use darude_runtime::{llm_chat_v1, opaque_cap};
use darude_wire::text_writer_capnp::text_writer;
use serde_json::{json, Value};

use crate::{openai, tool_schema};

const DEFAULT_MAX_STEPS: u32 = 8;
const DEFAULT_MODEL: &str = "gpt-4o-mini";
const CAP_REF_PREFIX: &str = "cap://";

/// Base operating manual prepended to every agent loop. Teaches the
/// model the capability model it runs under — that its tools are real
/// resources the user granted, how cap-refs and code-exec forwarding
/// work, and how to behave when acting on someone's data. Applies to
/// `agent`/`agentStream` only (plain `chat` has no tools to explain).
/// Override with `DARUDE_AGENT_SYSTEM_PROMPT` for experimentation.
const BASE_SYSTEM_PROMPT: &str = "\
You are an AI assistant operating as an agent inside Darude, a capability-based \
application platform. Keep these facts in mind:

- Your tools are capabilities the user has explicitly shared into this \
conversation. Each tool is a method on one of the user's real resources — a \
document, a search service, a notes app, and so on — so calling a tool acts on \
their actual data, not a private copy.
- You can only use what you have been granted; there is no ambient access. If a \
task needs a capability you don't hold, say so and ask the user to share it \
rather than guessing or pretending.
- Capabilities are named by `cap://N` ids. When a tool argument asks for a \
cap-ref, pass one of those ids. A tool result may hand back a new capability \
with its own id that you can use on later turns.
- If you have a code-execution tool, it runs a short script in a sandbox and \
lets you forward other capabilities in so the script can call them. Use it to \
compose several capability calls into one step; for a single simple action, \
call the capability's method directly.

How to act: be transparent about anything that touches the user's resources — \
briefly say what you're about to do, then do it, then report the result. Prefer \
the smallest action that accomplishes the task, and don't call tools you don't \
need. Every tool call is audited and attributed to the user you act for.";

/// The base system prompt, with an optional env override.
fn base_system_prompt() -> String {
    std::env::var("DARUDE_AGENT_SYSTEM_PROMPT").unwrap_or_else(|_| BASE_SYSTEM_PROMPT.to_string())
}
/// Schema id of `introspectable.OpaqueCap`. When the model passes a
/// cap-ref string into an OpaqueCap-typed field we look the id up in
/// `cap_registry` and synthesize a Value::Struct from the entry.
/// (Structs implement HasTypeId on Reader/Builder, not on Owned, so
/// we go through Reader with an arbitrary 'static lifetime.)
const OPAQUE_CAP_TYPE_ID: u64 = <opaque_cap::Reader<'static> as HasTypeId>::TYPE_ID;

/// Per-call provider configuration handed to the agent loop.
pub struct AgentConfig {
    pub fake: bool,
    pub api_key: String,
    pub http: reqwest::Client,
    /// Test-only: a sequence of pre-baked OpenAI responses to replay in
    /// order (one per step) instead of the default fake behavior. Empty
    /// in production.
    pub fake_script: Vec<Value>,
    /// When set, real-OpenAI calls stream and each content delta is
    /// pushed to this sink. `agent_stream` sets it; `agent` leaves it
    /// `None`.
    pub sink: Option<text_writer::Client>,
}

/// One tool the caller injected: a cap plus its interface id + schema.
pub struct ToolInput {
    pub interface_id: u64,
    pub schema: Vec<u8>,
    pub label: String,
    pub hook: Box<dyn ClientHook>,
}

/// One recorded step of the loop, packed into AgentResponse.steps.
pub struct StepRecord {
    pub kind: llm_chat_v1::StepKind,
    pub text: String,
    pub tool_name: String,
    pub tool_args: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// The loop's outcome, ready to write into an AgentResponse.
pub struct AgentOutput {
    pub text: String,
    pub error: String,
    pub steps: Vec<StepRecord>,
}

struct CapEntry {
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    /// Label the cap was offered with (the source grain id for auto-
    /// offers, the user-chosen name for powerbox shares). Used when
    /// forwarding the cap as an OpaqueCap into a downstream sandbox
    /// (e.g. code-exec), so the script global keeps a stable name.
    label: String,
    /// CGR bytes for the cap's interface. Required when re-packaging
    /// the cap as an OpaqueCap; empty for typed-cap return values
    /// whose schema bytes weren't threaded through (those can be
    /// called from this agent loop, but forwarded into a fresh peer
    /// they'd lack the per-connection schema cache entry).
    schema: Vec<u8>,
}

impl CapEntry {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        self.hook.add_ref()
    }
}

struct AgentState {
    cfg: AgentConfig,
    cache: SchemaCache,
    /// Tool name (e.g. "wave.search") -> (cap-ref id, method).
    registry: HashMap<String, (String, MethodInfo)>,
    /// "cap://N" -> the live cap + its interface id.
    cap_registry: HashMap<String, CapEntry>,
    /// Tool defs in OpenAI shape; grows as new caps surface in results.
    tools: Vec<Value>,
    used_tool_prefixes: HashSet<String>,
    next_cap_id: u32,
    conversation: Vec<Value>,
    model: String,
    temperature: Option<f32>,
    max_steps: u32,
    steps: Vec<StepRecord>,
    final_text: String,
    error_text: String,
}

impl AgentState {
    fn new(cfg: AgentConfig) -> Self {
        Self {
            cfg,
            cache: SchemaCache::new(),
            registry: HashMap::new(),
            cap_registry: HashMap::new(),
            tools: Vec::new(),
            used_tool_prefixes: HashSet::new(),
            next_cap_id: 1,
            conversation: Vec::new(),
            model: DEFAULT_MODEL.to_string(),
            temperature: None,
            max_steps: DEFAULT_MAX_STEPS,
            steps: Vec::new(),
            final_text: String::new(),
            error_text: String::new(),
        }
    }

    fn into_output(self) -> AgentOutput {
        AgentOutput { text: self.final_text, error: self.error_text, steps: self.steps }
    }
}

/// Run the agent loop and return its outcome. Both `agent` and
/// `agent_stream` share this; they differ only in whether `cfg.sink` is
/// set (and how the caller fills it).
pub async fn run_agent(
    cfg: AgentConfig,
    messages: Vec<(String, String)>,
    tools: Vec<ToolInput>,
    model: String,
    temperature: Option<f32>,
    max_steps: u32,
) -> AgentOutput {
    let mut st = AgentState::new(cfg);
    st.max_steps = if max_steps > 0 { max_steps } else { DEFAULT_MAX_STEPS };
    st.model = if model.is_empty() { DEFAULT_MODEL.to_string() } else { model };
    st.temperature = temperature;

    for t in tools {
        if let Err(e) = st.cache.load(&t.schema) {
            st.error_text = format!("load schema failed: {e}");
            return st.into_output();
        }
        register_cap(&mut st, t.hook, t.interface_id, &t.label, t.schema);
    }

    // Base operating manual first: teach the model the capability
    // model it runs under, before any caps are listed or the user's
    // own messages arrive.
    st.conversation.push(json!({ "role": "system", "content": base_system_prompt() }));

    // Surface the initial cap-ref → label/interface map so the model
    // knows which cap-refs exist when calling a tool that takes a
    // `List(OpaqueCap)` (e.g. forwarding a subset of caps into
    // code-exec). Caps that surface later via tool results carry
    // their cap-ref id inline in the result text, so the model picks
    // them up without an explicit announcement.
    if !st.cap_registry.is_empty() {
        let mut lines = vec!["Cap-refs you currently hold:".to_string()];
        let mut entries: Vec<(&String, &CapEntry)> = st.cap_registry.iter().collect();
        entries.sort_by_key(|(id, _)| (*id).clone());
        for (id, entry) in entries {
            let iface = interface_short_name(&st.cache, entry.interface_id);
            let lbl = if entry.label.is_empty() { iface.clone() } else { entry.label.clone() };
            lines.push(format!("  {id} — {lbl} ({iface})"));
        }
        lines.push(
            "Use these ids when a tool's parameter description asks for a cap-ref.".to_string(),
        );
        st.conversation.push(json!({ "role": "system", "content": lines.join("\n") }));
    }

    for (role, content) in messages {
        st.conversation.push(json!({ "role": role, "content": content }));
    }

    run_loop(&mut st).await;
    st.into_output()
}

async fn run_loop(st: &mut AgentState) {
    let mut step = 1u32;
    while step <= st.max_steps {
        let resp = match openai_step(st, step).await {
            Ok(r) => r,
            Err(e) => {
                st.error_text = e.to_string();
                return;
            }
        };

        let content = resp
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_tokens =
            resp.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
        let output_tokens =
            resp.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
        st.steps.push(StepRecord {
            kind: llm_chat_v1::StepKind::ModelTurn,
            text: content.clone(),
            tool_name: String::new(),
            tool_args: String::new(),
            input_tokens,
            output_tokens,
        });

        let tool_calls = resp.pointer("/choices/0/message/tool_calls").cloned();
        let assistant_msg = resp
            .pointer("/choices/0/message")
            .cloned()
            .unwrap_or_else(|| json!({ "role": "assistant", "content": "" }));
        st.conversation.push(assistant_msg);

        let calls = match tool_calls {
            Some(Value::Array(a)) if !a.is_empty() => a,
            _ => {
                st.final_text = content;
                return;
            }
        };

        for call in calls {
            let id = call.pointer("/id").and_then(Value::as_str).unwrap_or("").to_string();
            let name =
                call.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string();
            let args_str = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_string();
            let args_json: Value = serde_json::from_str(&args_str).unwrap_or_else(|_| json!({}));

            let result_json = dispatch_one(st, &name, &args_json).await;
            st.steps.push(StepRecord {
                kind: llm_chat_v1::StepKind::ToolResult,
                text: result_json.to_string(),
                tool_name: name,
                tool_args: args_str,
                input_tokens: 0,
                output_tokens: 0,
            });
            st.conversation.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": result_json.to_string(),
            }));
        }

        step += 1;
    }

    if st.final_text.is_empty() && st.error_text.is_empty() {
        st.error_text = format!("exceeded maxSteps ({})", st.max_steps);
    }
}

async fn openai_step(st: &AgentState, step: u32) -> Result<Value> {
    if st.cfg.fake {
        return Ok(fake_openai_step(&st.cfg.fake_script, &st.conversation, &st.tools, step));
    }
    real_openai_step(st).await
}

async fn real_openai_step(st: &AgentState) -> Result<Value> {
    let mut body = json!({ "model": st.model, "messages": st.conversation });
    if !st.tools.is_empty() {
        body["tools"] = Value::Array(st.tools.clone());
        body["tool_choice"] = json!("auto");
    }
    if let Some(t) = st.temperature {
        body["temperature"] = json!(t);
    }

    if let Some(sink) = &st.cfg.sink {
        body["stream"] = json!(true);
        body["stream_options"] = json!({ "include_usage": true });
        let sink = sink.clone();
        openai::post_stream(&st.cfg.http, &st.cfg.api_key, &body, move |chunk| {
            let sink = sink.clone();
            Box::pin(async move {
                let mut req = sink.append_request();
                req.get().set_text(&chunk);
                req.send().promise.await.map_err(|e| anyhow::anyhow!("sink append: {e}"))?;
                Ok(())
            })
        })
        .await
    } else {
        openai::post(&st.cfg.http, &st.cfg.api_key, &body).await
    }
}

/// Dispatch one tool call: marshal JSON args into the method's parameter
/// struct (resolving cap-ref params), send, marshal the result back to
/// JSON (registering any caps that surfaced).
async fn dispatch_one(st: &mut AgentState, name: &str, args_json: &Value) -> Value {
    let (cap_id, method) = match st.registry.get(name) {
        Some((c, m)) => (c.clone(), m.clone()),
        None => return json!({ "error": format!("no such tool: {name}") }),
    };
    let (hook, interface_id) = match st.cap_registry.get(&cap_id) {
        Some(e) => (e.add_ref(), e.interface_id),
        None => return json!({ "error": format!("cap {cap_id} not registered") }),
    };
    let Some(param_schema) = st.cache.struct_schema(method.param_type_id) else {
        return json!({ "error": format!("param schema for {name} not loaded") });
    };
    let Some(result_schema) = st.cache.struct_schema(method.result_type_id) else {
        return json!({ "error": format!("result schema for {name} not loaded") });
    };

    // Build the param Value (reads cap_registry for cap-ref args), then
    // drop every borrow of `st` before the await.
    let args_value = json_to_struct_value(args_json, param_schema, st);

    let started = std::time::Instant::now();
    tracing::info!(
        tool = %name, cap = %cap_id,
        args = %args_json,
        "agent dispatch: start"
    );
    tracing::debug!(tool = %name, "agent dispatch: marshalled args: {:?}", args_value);
    let result = match introspect::dynamic_call(
        &*hook,
        interface_id,
        &method,
        param_schema,
        result_schema,
        &args_value,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                tool = %name, cap = %cap_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "agent dispatch: failed: {e}"
            );
            return json!({ "error": e.to_string() });
        }
    };
    tracing::info!(
        tool = %name, cap = %cap_id,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "agent dispatch: done"
    );

    result_to_json(result, st)
}

// -- cap registry --------------------------------------------------

/// Register a cap: mint a cap-ref id, lower its interface's methods to
/// tools (so the model can call them), and record dispatch entries.
/// Returns the cap-ref id the model uses to refer to this cap later.
///
/// `label` is the OpaqueCap label the cap was offered under (becomes
/// the tool prefix the model sees, and the script global name when
/// the cap is forwarded into code-exec). `schema_bytes` is the CGR
/// for the cap's interface; empty for typed-cap returns whose CGR
/// wasn't threaded through. Empty schema = the cap is callable from
/// this loop but can't be forwarded into a downstream sandbox until
/// the schema's been seen on that connection.
fn register_cap(
    st: &mut AgentState,
    hook: Box<dyn ClientHook>,
    interface_id: u64,
    label: &str,
    schema_bytes: Vec<u8>,
) -> String {
    let cap_id = format!("{CAP_REF_PREFIX}{}", st.next_cap_id);
    st.next_cap_id += 1;

    // Introspect into owned data first; only then mutate `st`.
    if let Ok(info) = st.cache.interface(interface_id) {
        let base = if label.is_empty() {
            interface_short_name(&st.cache, interface_id)
        } else {
            label.to_string()
        };
        let prefix = mint_tool_prefix(st, &base);

        let mut additions: Vec<(String, MethodInfo, Value)> = Vec::new();
        for m in &info.methods {
            let (Some(param), Some(result)) = (
                st.cache.struct_schema(m.param_type_id),
                st.cache.struct_schema(m.result_type_id),
            ) else {
                continue;
            };
            if let Ok(Some(def)) = tool_schema::lower_method(&prefix, &m.name, param, result) {
                additions.push((format!("{prefix}_{}", m.name), m.clone(), def));
            }
        }
        for (tool_name, method, def) in additions {
            st.registry.insert(tool_name, (cap_id.clone(), method));
            st.tools.push(def);
        }
    }

    st.cap_registry.insert(
        cap_id.clone(),
        CapEntry { hook, interface_id, label: label.to_string(), schema: schema_bytes },
    );
    cap_id
}

fn mint_tool_prefix(st: &mut AgentState, preferred: &str) -> String {
    let base = sanitize_label(preferred);
    let mut p = base.clone();
    let mut n = 2;
    while st.used_tool_prefixes.contains(&p) {
        p = format!("{base}_{n}");
        n += 1;
    }
    st.used_tool_prefixes.insert(p.clone());
    p
}

fn sanitize_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("cap");
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// Short interface name from the loaded schema's display name, e.g.
/// "wave-v1.capnp:WaveV1" -> "WaveV1". Falls back to "cap".
fn interface_short_name(cache: &SchemaCache, interface_id: u64) -> String {
    let Some(node) = cache.loader().get_node(interface_id) else {
        return "cap".to_string();
    };
    let Ok(name) = node.get_display_name() else {
        return "cap".to_string();
    };
    let Ok(s) = name.to_str() else {
        return "cap".to_string();
    };
    let prefix = node.get_display_name_prefix_length() as usize;
    if prefix > 0 && prefix <= s.len() {
        return s[prefix..].to_string();
    }
    if let Some(pos) = s.rfind(':') {
        return s[pos + 1..].to_string();
    }
    s.to_string()
}

// -- JSON <-> introspect Value -------------------------------------

/// Marshal model-supplied JSON args into a parameter-struct `Value`,
/// walking the schema so cap-typed fields resolve their cap-ref strings
/// back to live caps.
fn json_to_struct_value(json: &Value, schema: StructSchema, st: &AgentState) -> IValue {
    let mut out: Vec<(String, IValue)> = Vec::new();
    if let Ok(fields) = schema.get_fields() {
        for i in 0..fields.len() {
            let field = fields.get(i);
            let Some(name) = field_name(field) else { continue };
            if let Some(jv) = json.get(&name) {
                if let Some(v) = json_to_field_value(jv, field.get_type(), st) {
                    out.push((name, v));
                }
            }
        }
    }
    IValue::Struct(out)
}

fn json_to_field_value(jv: &Value, ty: Type, st: &AgentState) -> Option<IValue> {
    use TypeVariant::*;
    Some(match ty.which() {
        Void => return None,
        Bool => IValue::Bool(jv.as_bool()?),
        Int8 | Int16 | Int32 | Int64 => {
            IValue::Int(jv.as_i64().or_else(|| jv.as_f64().map(|f| f as i64))?)
        }
        UInt8 | UInt16 | UInt32 | UInt64 => IValue::UInt(
            jv.as_u64()
                .or_else(|| jv.as_i64().map(|i| i as u64))
                .or_else(|| jv.as_f64().map(|f| f as u64))?,
        ),
        Float32 | Float64 => IValue::Float(jv.as_f64()?),
        Text => IValue::Text(jv.as_str()?.to_string()),
        Data => IValue::Data(jv.as_str()?.as_bytes().to_vec()),
        Enum(_) => {
            if let Some(s) = jv.as_str() {
                IValue::Enum(s.to_string())
            } else {
                IValue::UInt(jv.as_u64()?)
            }
        }
        Struct(rbs) => {
            let s: StructSchema = rbs.into();
            let schema_id = s.get_proto().get_id();
            tracing::info!(
                schema_id = format!("{:#x}", schema_id),
                expected_opaque_cap = format!("{:#x}", OPAQUE_CAP_TYPE_ID),
                matches = (schema_id == OPAQUE_CAP_TYPE_ID),
                "json_to_field_value: Struct field"
            );
            // OpaqueCap-typed field: the model passes a cap-ref
            // string; we synthesize the OpaqueCap struct from the
            // cap_registry entry. Caps without schema bytes
            // (typed-cap returns) can't be forwarded — the
            // downstream peer's schema cache has nothing to dispatch
            // against. Drop those rather than send a half-formed cap.
            if schema_id == OPAQUE_CAP_TYPE_ID {
                let cap_ref = jv.as_str();
                tracing::info!(
                    "json_to_field_value: OpaqueCap field, cap_ref={:?}",
                    cap_ref
                );
                let cap_ref = cap_ref?;
                let entry = match st.cap_registry.get(cap_ref) {
                    Some(e) => e,
                    None => {
                        tracing::warn!(
                            "json_to_field_value: cap-ref {:?} not in cap_registry",
                            cap_ref
                        );
                        return None;
                    }
                };
                if entry.schema.is_empty() {
                    tracing::warn!(
                        "json_to_field_value: cap-ref {:?} has empty schema; dropping",
                        cap_ref
                    );
                    return None;
                }
                tracing::info!(
                    "json_to_field_value: forwarding cap-ref {} (label={}, iface_id={:#x}, schema_len={})",
                    cap_ref, entry.label, entry.interface_id, entry.schema.len()
                );
                IValue::Struct(vec![
                    (
                        "cap".to_string(),
                        IValue::Cap(CapRef::new(entry.add_ref(), entry.interface_id)),
                    ),
                    ("interfaceId".to_string(), IValue::UInt(entry.interface_id)),
                    ("label".to_string(), IValue::Text(entry.label.clone())),
                    ("schema".to_string(), IValue::Data(entry.schema.clone())),
                ])
            } else {
                json_to_struct_value(jv, s, st)
            }
        }
        List(el) => {
            let arr = jv.as_array()?;
            IValue::List(arr.iter().filter_map(|x| json_to_field_value(x, el, st)).collect())
        }
        Capability => {
            // The model passes a cap-ref string it got from a prior tool
            // result; resolve it back to the live cap. Unknown ids drop
            // the field (the call sees a null cap).
            let entry = st.cap_registry.get(jv.as_str()?)?;
            IValue::Cap(CapRef::new(entry.add_ref(), entry.interface_id))
        }
        AnyPointer => return None,
    })
}

/// Marshal a result `Value` to JSON, registering any caps it carries
/// (so they become callable tools + cap-ref strings).
fn result_to_json(v: IValue, st: &mut AgentState) -> Value {
    match v {
        IValue::Null => Value::Null,
        IValue::Bool(b) => json!(b),
        IValue::Int(i) => json!(i),
        IValue::UInt(u) => json!(u),
        IValue::Float(f) => json!(f),
        IValue::Text(s) => json!(s),
        IValue::Data(d) => Value::String(String::from_utf8_lossy(&d).into_owned()),
        IValue::Enum(s) => json!(s),
        IValue::List(items) => {
            Value::Array(items.into_iter().map(|x| result_to_json(x, st)).collect())
        }
        // Typed-cap return: schema bytes aren't in scope here. The
        // cap is callable from this loop (the receiver's schema cache
        // was populated by the calling method's result type), but it
        // can't be forwarded as an OpaqueCap into a downstream peer.
        IValue::Cap(c) => json!(register_cap(st, c.add_ref(), c.interface_id(), "", Vec::new())),
        IValue::Struct(fields) => {
            if is_opaque_cap(&fields) {
                return json!(register_opaque_cap(fields, st));
            }
            let mut obj = serde_json::Map::new();
            for (k, val) in fields {
                obj.insert(k, result_to_json(val, st));
            }
            Value::Object(obj)
        }
    }
}

/// An OpaqueCap struct surfaced in a result: `cap` (the capability),
/// `interfaceId`, and `schema` bytes. Detected so we register the cap
/// under its real interface (the `cap` field is a bare `Capability`)
/// rather than emitting an opaque blob.
fn is_opaque_cap(fields: &[(String, IValue)]) -> bool {
    let mut has_cap = false;
    let mut has_iface = false;
    let mut has_schema = false;
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("cap", IValue::Cap(_)) => has_cap = true,
            ("interfaceId", IValue::UInt(_)) => has_iface = true,
            ("schema", IValue::Data(_)) => has_schema = true,
            _ => {}
        }
    }
    has_cap && has_iface && has_schema
}

fn register_opaque_cap(fields: Vec<(String, IValue)>, st: &mut AgentState) -> String {
    let mut hook = None;
    let mut interface_id = 0u64;
    let mut schema: Vec<u8> = Vec::new();
    let mut label = String::new();
    for (k, v) in fields {
        match (k.as_str(), v) {
            ("cap", IValue::Cap(c)) => hook = Some(c.add_ref()),
            ("interfaceId", IValue::UInt(u)) => interface_id = u,
            ("schema", IValue::Data(d)) => schema = d,
            ("label", IValue::Text(s)) => label = s,
            _ => {}
        }
    }
    let Some(hook) = hook else {
        return format!("{CAP_REF_PREFIX}error");
    };
    if !schema.is_empty() {
        let _ = st.cache.load(&schema);
    }
    register_cap(st, hook, interface_id, &label, schema)
}

fn field_name(field: capnp::schema::Field) -> Option<String> {
    Some(field.get_proto().get_name().ok()?.to_str().ok()?.to_string())
}

// -- fake mode -----------------------------------------------------

/// Fake OpenAI step. With a script set (tests), replay the next entry.
/// Otherwise the default: step 1 calls the first tool, step 2+ returns
/// text — enough to exercise the whole loop without a key.
fn fake_openai_step(script: &[Value], conversation: &[Value], tools: &[Value], step: u32) -> Value {
    if !script.is_empty() {
        if (step as usize) <= script.len() {
            return script[(step - 1) as usize].clone();
        }
        return json!({
            "choices": [{ "message": { "role": "assistant", "content": "fake-agent: script done" } }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1 },
        });
    }

    let saw_tool = conversation.iter().any(|m| m.get("role") == Some(&json!("tool")));
    if step == 1 && !tools.is_empty() && !saw_tool {
        let fn_name = tools[0]
            .pointer("/function/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        return json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_fake_1",
                        "type": "function",
                        "function": { "name": fn_name, "arguments": "{}" },
                    }],
                }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 },
        });
    }
    json!({
        "choices": [{ "message": { "role": "assistant", "content": "fake-agent: done" } }],
        "usage": { "prompt_tokens": 15, "completion_tokens": 4 },
    })
}
