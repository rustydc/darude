// Fake LLM — wire-compatible stand-in for llm-openai-provider used
// by the e2e scripts. No network, no API key, no egress requirement.
// Responses are deterministic in the same shape the C++ provider's
// fake mode used to produce so MVP-era assertions
// (fake-echo: <msg>, model=gpt-4o-mini-fake, etc.) still hold.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::{connect_to_platform, llm_chat_v1};
use std::time::{SystemTime, UNIX_EPOCH};

struct FakeLlm;

impl llm_chat_v1::Server for FakeLlm {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        // Last user message; if there isn't one, fall back to empty.
        let mut last_user = String::new();
        let msgs = pry!(req.get_messages());
        for i in (0..msgs.len()).rev() {
            let m = msgs.get(i);
            if matches!(pry!(m.get_role()), llm_chat_v1::Role::User) {
                last_user = pry!(pry!(m.get_content()).to_str()).to_string();
                break;
            }
        }
        let text = format!("fake-echo: {last_user}");
        let mut resp = results.get().init_resp();
        resp.set_text(&text);
        resp.set_model("gpt-4o-mini-fake");
        resp.set_input_tokens(last_user.len() as u32);
        resp.set_output_tokens(last_user.len() as u32 + 11);
        resp.set_provider_response_id(&format!("fake-{}", now_millis()));
        Promise::ok(())
    }

    fn with_tag(
        &mut self,
        _params: llm_chat_v1::WithTagParams,
        mut results: llm_chat_v1::WithTagResults,
    ) -> Promise<(), capnp::Error> {
        // No broker integration here — the platform's caretaker
        // wraps this cap with the tag chain. We just return another
        // FakeLlm; calls through the wrapper hit our chat/agent.
        let client: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
        results.get().set_cap(client);
        Promise::ok(())
    }

    fn agent(
        &mut self,
        _params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let mut resp = results.get().init_resp();
        resp.set_text("fake-agent: done");
        resp.set_error("");
        let _ = resp.init_steps(0);
        Promise::ok(())
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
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
        let impl_client: llm_chat_v1::Client = capnp_rpc::new_client(FakeLlm);
        let provides = vec![(
            "llm.chat.v1".to_string(),
            impl_client.into_client_hook(),
        )];
        let (_requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        println!("llm-fake: ready");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
