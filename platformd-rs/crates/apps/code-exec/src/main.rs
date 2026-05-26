// code-exec — runs an (LLM-authored) Python script in a Monty sandbox
// with the grain's capabilities injected as callable objects.
//
// A cap is modelled as a Monty `Dataclass` whose `type_id` is a handle
// into our cap table. When the script calls a method the dataclass
// doesn't have (`web.fetch(url=...)`), Monty dispatches it to us as a
// MethodCall (FunctionCall with method_call=true, args[0]=self). We
// read args[0]'s handle, route to the real capnp cap, do the call
// (async, on the same LocalSet — Monty's pause/resume hands control
// back to our async loop between steps), and resume with the result.
// A method that returns a cap resumes with another Dataclass handle —
// caps-returning-caps, proven against stock Monty.
//
// MVP scope: the `web` cap (web.fetch.v1) is injected and the `fetch`
// method is marshalled by hand. The resume loop + cap-table +
// dataclass encoding are the reusable core; additional interfaces are
// more marshalling arms, and `darude-wire`'s compile-time schemas are
// what a generic version would reflect over (capnp-rust has no runtime
// schema loader, so fully-arbitrary OpaqueCap reflection is a separate
// effort).

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::{code_exec_v1, connect_to_platform};
use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
use monty::{DictPairs, MontyObject, MontyRun, NoLimitTracker, PrintWriter, RunProgress};

/// Cap-table handle for the injected `web` cap. (A real multi-cap
/// version keys a HashMap<u64, Cap>; the MVP injects one.)
const WEB_HANDLE: u64 = 0;

struct CodeExec {
    /// Lazily filled after handshake (the `web` cap arrives in our
    /// `requires`, which we only have post-handshake — so the server
    /// is constructed first and the cell populated once connected).
    web: std::rc::Rc<std::cell::RefCell<Option<web_fetch_v1::Client>>>,
}

impl code_exec_v1::Server for CodeExec {
    fn run(
        &mut self,
        params: code_exec_v1::RunParams,
        mut results: code_exec_v1::RunResults,
    ) -> Promise<(), capnp::Error> {
        let script = pry!(pry!(pry!(params.get()).get_script()).to_str()).to_string();
        let web = match self.web.borrow().as_ref() {
            Some(w) => w.clone(),
            None => {
                let mut resp = results.get().init_resp();
                resp.set_ok(false);
                resp.set_error("code-exec: `web` cap not wired");
                return Promise::ok(());
            }
        };
        Promise::from_future(async move {
            let out = drive(script, web).await;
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
async fn drive(script: String, web: web_fetch_v1::Client) -> Outcome {
    let web_obj = cap_dataclass("WebFetchV1", WEB_HANDLE);
    let runner = match MontyRun::new(script, "agent.py", vec!["web".to_string()]) {
        Ok(r) => r,
        Err(e) => {
            return Outcome { ok: false, error: format!("compile error: {e}"), ..Default::default() }
        }
    };
    let mut stdout = String::new();
    let mut progress = match runner.start(
        vec![web_obj],
        NoLimitTracker,
        PrintWriter::CollectString(&mut stdout),
    ) {
        Ok(p) => p,
        Err(e) => return Outcome { ok: false, error: e.to_string(), stdout, ..Default::default() },
    };
    loop {
        match progress {
            RunProgress::Complete(v) => {
                return Outcome { ok: true, result: format!("{v}"), stdout, error: String::new() }
            }
            RunProgress::FunctionCall(call) => {
                let dispatched = dispatch(&call, &web).await;
                match dispatched {
                    Ok(val) => {
                        progress = match call.resume(val, PrintWriter::CollectString(&mut stdout)) {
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
                    Err(e) => {
                        return Outcome { ok: false, error: e, stdout, ..Default::default() }
                    }
                }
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

fn cap_dataclass(iface: &str, handle: u64) -> MontyObject {
    MontyObject::Dataclass {
        name: iface.to_string(),
        type_id: handle,
        field_names: vec![],
        attrs: DictPairs::from(Vec::new()),
        frozen: true,
    }
}

/// Route a Monty MethodCall to the capnp cap it targets and marshal
/// the result back. Generic over the resource tracker T.
async fn dispatch<T: monty::ResourceTracker>(
    call: &monty::FunctionCall<T>,
    web: &web_fetch_v1::Client,
) -> Result<MontyObject, String> {
    let recv = match call.args.first() {
        Some(MontyObject::Dataclass { type_id, .. }) => *type_id,
        _ => return Err(format!("`{}` is not a cap method call", call.function_name)),
    };
    if recv != WEB_HANDLE {
        return Err(format!("unknown cap handle {recv}"));
    }
    match call.function_name.as_str() {
        "fetch" => {
            let url = arg_str(call, "url", 1)
                .ok_or_else(|| "web.fetch: `url` (str) required".to_string())?;
            let max_bytes = arg_int(call, "max_bytes", 2).unwrap_or(0) as u32;
            let mut req = web.fetch_request();
            {
                let mut r = req.get().init_req();
                r.set_url(&url);
                r.set_max_bytes(max_bytes);
            }
            let resp = req
                .send()
                .promise
                .await
                .map_err(|e| format!("web.fetch failed: {e}"))?;
            let r = resp
                .get()
                .and_then(|x| x.get_resp())
                .map_err(|e| e.to_string())?;
            let getstr = |t: capnp::Result<capnp::text::Reader>| -> String {
                t.ok().and_then(|s| s.to_str().ok()).unwrap_or("").to_string()
            };
            let pairs = vec![
                (MontyObject::String("status".into()), MontyObject::Int(r.get_status() as i64)),
                (MontyObject::String("content_type".into()), MontyObject::String(getstr(r.get_content_type()))),
                (MontyObject::String("body".into()), MontyObject::String(getstr(r.get_body()))),
                (MontyObject::String("error".into()), MontyObject::String(getstr(r.get_error()))),
                (MontyObject::String("truncated".into()), MontyObject::Bool(r.get_truncated())),
            ];
            Ok(MontyObject::Dict(DictPairs::from(pairs)))
        }
        m => Err(format!("web cap has no method `{m}`")),
    }
}

/// Pull a string argument by kwarg name, falling back to a positional
/// index (args[idx], since args[0] is the dataclass `self`).
fn arg_str<T: monty::ResourceTracker>(
    call: &monty::FunctionCall<T>,
    name: &str,
    pos: usize,
) -> Option<String> {
    for (k, v) in &call.kwargs {
        if matches!(k, MontyObject::String(s) if s == name) {
            if let MontyObject::String(s) = v {
                return Some(s.clone());
            }
        }
    }
    if let Some(MontyObject::String(s)) = call.args.get(pos) {
        return Some(s.clone());
    }
    None
}

fn arg_int<T: monty::ResourceTracker>(
    call: &monty::FunctionCall<T>,
    name: &str,
    pos: usize,
) -> Option<i64> {
    for (k, v) in &call.kwargs {
        if matches!(k, MontyObject::String(s) if s == name) {
            if let MontyObject::Int(n) = v {
                return Some(*n);
            }
        }
    }
    if let Some(MontyObject::Int(n)) = call.args.get(pos) {
        return Some(*n);
    }
    None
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
        // Single handshake: provide code.exec.v1 (server with a
        // not-yet-filled `web` cell), receive our requires, then fill
        // the cell with the `web` cap. The cell breaks the cycle —
        // the server must exist to be provided, but `web` only
        // arrives in the handshake response.
        let web_cell: std::rc::Rc<std::cell::RefCell<Option<web_fetch_v1::Client>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let server: code_exec_v1::Client =
            capnp_rpc::new_client(CodeExec { web: web_cell.clone() });
        let (requires, _handle) =
            connect_to_platform(vec![("code.exec.v1".to_string(), server.into_client_hook())])
                .await
                .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        match requires.get::<web_fetch_v1::Client>("web") {
            Some(web) => *web_cell.borrow_mut() = Some(web),
            None => tracing::warn!(
                "code-exec: no `web` cap wired — run() will error until one is bound"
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

    // Stub web.fetch.v1 that returns a fixed body, so we can drive the
    // full Monty resume loop without a real web-fetch grain.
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
            drive(script.to_string(), web).await
        })
    }

    #[test]
    fn script_calls_web_fetch_and_reads_result() {
        // The script calls the injected `web` cap (synchronous from
        // the script's view; the host does the async capnp call
        // behind the pause/resume), then reads a field of the result.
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
