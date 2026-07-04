// cap-echo — a test grain whose only method takes a CAPABILITY param.
//
// echo(llm :llm.chat.v1, prompt :Text) -> (text :Text) calls
// llm.chat({user: prompt}) through the passed-in cap and returns the
// response text. It exists to exercise the console's cap-param
// delegation end to end: the console renders `llm` as a grain picker,
// resolves the user's pick into a caretaker, and binds it here — a
// successful round trip (e.g. "fake-echo: hi" via the llm-fake grain)
// proves the whole chain with no network dependency.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::persistent;
use darude_wire::cap_echo_v1_capnp::cap_echo;
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use std::rc::Rc;

struct CapEcho;

impl persistent::Server for CapEcho {}

impl cap_echo::Server for CapEcho {
    fn echo(
        &mut self,
        params: cap_echo::EchoParams,
        mut results: cap_echo::EchoResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let llm: llm_chat_v1::Client = pry!(p.get_llm());
        let prompt = pry!(pry!(p.get_prompt()).to_str()).to_string();
        Promise::from_future(async move {
            // Build chat({ messages: [{user, prompt}] }) and call it
            // through the delegated cap.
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
            results.get().set_text(&format!("cap-echo[{text}]"));
            Ok(())
        })
    }

    fn passthru(
        &mut self,
        params: cap_echo::PassthruParams,
        mut results: cap_echo::PassthruResults,
    ) -> Promise<(), capnp::Error> {
        // Hand the passed cap straight back as the result.
        let llm: llm_chat_v1::Client = pry!(pry!(params.get()).get_llm());
        results.get().set_llm(llm);
        Promise::ok(())
    }

    fn ping(
        &mut self,
        params: cap_echo::PingParams,
        mut results: cap_echo::PingResults,
    ) -> Promise<(), capnp::Error> {
        let msg = pry!(pry!(pry!(params.get()).get_msg()).to_str()).to_string();
        results.get().set_msg(&format!("pong: {msg}"));
        Promise::ok(())
    }

    fn passthru_many(
        &mut self,
        params: cap_echo::PassthruManyParams,
        mut results: cap_echo::PassthruManyResults,
    ) -> Promise<(), capnp::Error> {
        // Hand the whole list of caps straight back.
        let llms = pry!(pry!(params.get()).get_llms());
        pry!(results.get().set_llms(llms));
        Promise::ok(())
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
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(|_ctx: SessionContext| {
                Box::pin(async {
                    let cap: cap_echo::Client = capnp_rpc::new_client(CapEcho);
                    Ok(SessionProvides::new().add("cap_echo.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("cap-echo: ready");
        serve_sessions(factory).await
    })
}
