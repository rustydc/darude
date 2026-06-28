// subagent-ctl — e2e fixture proving attenuated-subagent delegation.
//
// One binary, two roles (see darude.app.yaml):
//
//   CHILD  — provides cap_echo.v1. echo(llm, prompt) builds a one-shot
//            chat and calls it THROUGH the passed-in llm cap, returning
//            the text. Identical in spirit to the cap-echo grain; reused
//            here so a spawned *copy of this same package* (sibling-only
//            spawn) can act as the subagent without a second package.
//
//   PARENT — an HTTP surface that uses this grain's OWN caps, captured at
//            session handshake (a sibling-only `spawner` and the `tool_a`
//            llm cap), to spawn a subagent and hand it a STRICT SUBSET of
//            its authority:
//              POST /api/delegate       spawn(self) → echo(tool_a, prompt)
//              POST /api/spawn-foreign  spawn(web-fetch) → expect refusal
//
// The HTTP handlers and the capnp session run on the same single-threaded
// LocalSet (capnp clients are !Send), so the caps are stashed in shared
// Rc<RefCell<Option<…>>> the same way basic-chat does it.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_wire::cap_echo_v1_capnp::cap_echo;
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use darude_wire::spawn_capnp::spawn;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::cell::RefCell;
use std::convert::Infallible;
use std::path::Path;
use std::rc::Rc;

/// Shared per-process state. The session factory fills `spawner` and
/// `tool_a` from the owner session's requires; the HTTP handlers read
/// them. `tool_b` is intentionally absent — the grain holds that cap
/// (the broker grant exists) but never takes it, never delegates it.
#[derive(Clone, Default)]
struct AppCtx {
    spawner: Rc<RefCell<Option<spawn::Client>>>,
    tool_a: Rc<RefCell<Option<llm_chat_v1::Client>>>,
}

// ── CHILD role: cap_echo.v1 over the delegated llm cap ───────────────

struct ChildEcho;

impl cap_echo::Server for ChildEcho {
    fn echo(
        &mut self,
        params: cap_echo::EchoParams,
        mut results: cap_echo::EchoResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let llm: llm_chat_v1::Client = pry!(p.get_llm());
        let prompt = pry!(pry!(p.get_prompt()).to_str()).to_string();
        Promise::from_future(async move {
            // chat({ messages: [{user, prompt}] }) THROUGH the passed cap.
            let mut req = llm.chat_request();
            {
                let mut r = req.get().init_req();
                let mut msgs = r.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                m.set_content(&prompt);
                r.set_model("");
                r.set_temperature(0.0);
                r.set_max_output_tokens(0);
            }
            let resp = req.send().promise.await?;
            let text = resp.get()?.get_resp()?.get_text()?.to_str()?.to_string();
            // Pass the upstream text through verbatim so the e2e can assert
            // on the llm-fake marker ("fake-echo: …").
            results.get().set_text(&text);
            Ok(())
        })
    }

    fn passthru(
        &mut self,
        params: cap_echo::PassthruParams,
        mut results: cap_echo::PassthruResults,
    ) -> Promise<(), capnp::Error> {
        let llm: llm_chat_v1::Client = pry!(pry!(params.get()).get_llm());
        results.get().set_llm(llm);
        Promise::ok(())
    }

    fn passthru_many(
        &mut self,
        params: cap_echo::PassthruManyParams,
        mut results: cap_echo::PassthruManyResults,
    ) -> Promise<(), capnp::Error> {
        let llms = pry!(pry!(params.get()).get_llms());
        pry!(results.get().set_llms(llms));
        Promise::ok(())
    }
}

// ── PARENT role: spawn a subagent and delegate a subset ──────────────

/// Spawn a sibling copy of ourselves as the subagent, then call
/// echo(tool_a, prompt) on it — handing it ONLY the llm cap. Returns
/// (text, child_instance_id).
async fn do_delegate(ctx: &AppCtx, prompt: &str) -> Result<(String, String)> {
    let spawner = ctx
        .spawner
        .borrow()
        .clone()
        .ok_or_else(|| anyhow!("no spawner cap on this session yet"))?;
    let tool_a = ctx
        .tool_a
        .borrow()
        .clone()
        .ok_or_else(|| anyhow!("no tool_a (llm) cap on this session yet"))?;

    // Spawn subagent-ctl, typed against cap_echo.v1 (sibling-only — the
    // grant only allowlists this very package).
    let mut sreq = spawner.spawn_request();
    {
        let mut b = sreq.get();
        b.set_package_id("subagent-ctl");
        b.set_interface("cap_echo.v1");
        b.set_params(&[]);
    }
    let sresp = sreq.send().promise.await?;
    let sres = sresp.get()?;
    let child_id = sres.get_instance_id()?.to_str()?.to_string();
    let child: cap_echo::Client = sres.get_cap().get_as_capability()?;

    // Delegate ONLY tool_a into the subagent via the method param. The
    // platform's membrane re-wraps it on the crossing — the subagent
    // gets an audited, severable caretaker, not tool_a raw.
    let mut ereq = child.echo_request();
    {
        let mut b = ereq.get();
        b.set_llm(tool_a);
        b.set_prompt(prompt);
    }
    let eresp = ereq.send().promise.await?;
    let text = eresp.get()?.get_text()?.to_str()?.to_string();
    Ok((text, child_id))
}

/// Try to spawn a package this cap is NOT allowlisted for. The
/// sibling-only spawner must refuse (default-deny). Returns the error
/// text the platform surfaced.
async fn do_spawn_foreign(ctx: &AppCtx) -> String {
    let Some(spawner) = ctx.spawner.borrow().clone() else {
        return "no spawner cap yet".into();
    };
    let mut sreq = spawner.spawn_request();
    {
        let mut b = sreq.get();
        b.set_package_id("web-fetch");
        b.set_interface("web.fetch.v1");
        b.set_params(&[]);
    }
    match sreq.send().promise.await {
        Ok(_) => "UNEXPECTED: foreign spawn succeeded".into(),
        Err(e) => e.to_string(),
    }
}

fn json_resp(status: u16, v: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(v.to_string())))
        .unwrap()
}

fn text_resp(status: u16, body: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(body.to_owned())))
        .unwrap()
}

async fn handle(ctx: AppCtx, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET && (path == "/" || path == "/index.html") {
        return Ok(text_resp(200, "subagent-ctl: ready\n"));
    }

    if method == Method::POST && path == "/api/delegate" {
        let body = req
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();
        let prompt = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("prompt").and_then(|p| p.as_str()).map(String::from))
            .unwrap_or_else(|| "hello".into());
        return Ok(match do_delegate(&ctx, &prompt).await {
            Ok((text, child_id)) => json_resp(
                200,
                json!({ "ok": true, "text": text, "childInstanceId": child_id }),
            ),
            // 200 with an error body — the e2e greps the body for "revoke"
            // after severing, so we surface the platform's message inline.
            Err(e) => json_resp(200, json!({ "ok": false, "error": e.to_string() })),
        });
    }

    if method == Method::POST && path == "/api/spawn-foreign" {
        let err = do_spawn_foreign(&ctx).await;
        return Ok(json_resp(200, json!({ "error": err })));
    }

    Ok(text_resp(404, "not found\n"))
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
        let socket_path = std::env::var("DARUDE_HTTP_SOCKET")
            .map_err(|_| anyhow!("DARUDE_HTTP_SOCKET not set"))?;

        let ctx = AppCtx::default();

        // Session factory: capture this grain's spawner + tool_a (the
        // parent role's authority), and provide cap_echo.v1 (the child
        // role). tool_b is deliberately not taken — held, never used.
        let ctx_for_factory = ctx.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |sctx: SessionContext| {
                let ctx = ctx_for_factory.clone();
                Box::pin(async move {
                    let mut requires = sctx.requires;
                    if let Some(sp) = requires.take::<spawn::Client>("spawner") {
                        *ctx.spawner.borrow_mut() = Some(sp);
                    }
                    if let Some(llm) = requires.take::<llm_chat_v1::Client>("tool_a") {
                        *ctx.tool_a.borrow_mut() = Some(llm);
                    }
                    let child: cap_echo::Client = capnp_rpc::new_client(ChildEcho);
                    Ok(SessionProvides::new().add("cap_echo.v1", child.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("subagent-ctl: serve_sessions ended: {e}");
            }
        });

        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
        println!("subagent-ctl: serving on {socket_path}");

        loop {
            let (stream, _) = listener.accept().await?;
            let ctx = ctx.clone();
            let io = TokioIo::new(stream);
            tokio::task::spawn_local(async move {
                if let Err(e) = http1::Builder::new()
                    .serve_connection(io, service_fn(move |req| handle(ctx.clone(), req)))
                    .await
                {
                    tracing::debug!("subagent-ctl conn: {e}");
                }
            });
        }
    })
}
