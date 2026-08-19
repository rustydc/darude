// code-exec — runs an (LLM-authored) Python script in a Monty sandbox
// with the grain's capabilities injected as callable objects.
//
// The interpreter loop itself — cap dataclasses, pause/resume dispatch
// via runtime schema introspection, blob piping, the single-struct
// unwrap calling convention — lives in the shared `darude-monty-driver`
// crate (it also backs capscript). This grain is the stateless per-call
// consumer: each `run()` builds a fresh CapSet from the static
// `requires` set plus the OpaqueCap tools the caller forwarded, drives
// the script, and packages the outcome (result text, stdout, returned
// caps/blobs) back onto the wire.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_monty_driver::{drive, CapSet, NamedBlob};
use darude_runtime::code_exec_v1;
use darude_runtime::sessions::{serve_grain, GrainProfile, SessionContext, SessionProvides, SlotDecl};
use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
use std::cell::RefCell;
use std::rc::Rc;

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
                for (i, handle) in out.return_caps.iter().enumerate() {
                    let parts = match caps_for_resp.opaque_parts(*handle) {
                        Some(p) => p,
                        None => {
                            tracing::warn!("return_cap handle {handle} out of range");
                            continue;
                        }
                    };
                    if parts.schema_bytes.is_empty() {
                        tracing::warn!(
                            cap = %parts.name,
                            "return_cap has no schema bytes; receiver won't be able to dispatch"
                        );
                    }
                    let mut oc = rc_b.reborrow().get(i as u32);
                    oc.set_interface_id(parts.interface_id);
                    oc.set_label(&parts.name);
                    oc.set_schema(&parts.schema_bytes);
                    oc.reborrow().init_cap().set_as_capability(parts.hook);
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
        serve_grain(
            factory,
            GrainProfile {
                // Outbound fetch for scripts — code-declared (the
                // manifest exit), wired post-launch via the powerbox.
                slots: vec![SlotDecl {
                    name: "web".into(),
                    interface: "web.fetch.v1".into(),
                    rights: vec!["fetch".into()],
                    many: false,
                    doc: "the web.fetch backend scripts may call".into(),
                }],
                ..Default::default()
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("serve_grain: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
