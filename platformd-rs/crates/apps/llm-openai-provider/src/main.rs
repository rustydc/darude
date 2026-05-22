// OpenAI provider app — Rust port of apps/llm-openai-provider/src/main.ts.
//
// Authority: { secret: OPENAI_API_KEY, egress: true, caps: [] }
//
// The trust terminus: the API key and outbound network capability live
// here and nowhere else. Compromise scope is one key and the prompts
// that transit through. The chat app and enforcer cannot see this
// process, its env, or anything in /darude/state on this instance.

mod agent;

use anyhow::Result;
use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_runtime::{connect_to_platform, llm_chat_v1};
use serde::{Deserialize, Serialize};

const DEFAULT_MODEL: &str = "gpt-4o-mini";

struct OpenAIProvider {
    api_key: String,
    fake: bool,
    http: reqwest::Client,
}

impl llm_chat_v1::Server for OpenAIProvider {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let req_reader = pry!(pry!(params.get()).get_req());
        let msgs_reader = pry!(req_reader.get_messages());
        let mut messages: Vec<Message> = Vec::with_capacity(msgs_reader.len() as usize);
        for m in msgs_reader.iter() {
            let role = match pry!(m.get_role()) {
                llm_chat_v1::Role::System => "system",
                llm_chat_v1::Role::User => "user",
                llm_chat_v1::Role::Assistant => "assistant",
            };
            let content = pry!(pry!(m.get_content()).to_str()).to_string();
            messages.push(Message {
                role: role.to_string(),
                content,
            });
        }
        let model_in = pry!(pry!(req_reader.get_model()).to_str());
        let model = if model_in.is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            model_in.to_string()
        };
        let temp_in = req_reader.get_temperature();
        let temperature = if temp_in.is_nan() { None } else { Some(temp_in) };
        let max_in = req_reader.get_max_output_tokens();
        let max_output_tokens = if max_in == 0 { None } else { Some(max_in) };

        let api_key = self.api_key.clone();
        let fake = self.fake;
        let http = self.http.clone();
        Promise::from_future(async move {
            if fake {
                let last_user = messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "user")
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                let mut resp = results.get().init_resp();
                resp.set_text(&format!("fake-echo: {last_user}"));
                resp.set_model(&format!("{model}-fake"));
                resp.set_input_tokens(last_user.len() as u32);
                resp.set_output_tokens(last_user.len() as u32 + 11);
                resp.set_provider_response_id(&format!(
                    "fake-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                ));
                return Ok(());
            }
            let body = OpenAIRequest {
                model: model.clone(),
                messages,
                temperature,
                max_tokens: max_output_tokens,
            };
            let res = http
                .post("https://api.openai.com/v1/chat/completions")
                .bearer_auth(&api_key)
                .json(&body)
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("openai: {e}")))?;
            if !res.status().is_success() {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                return Err(capnp::Error::failed(format!(
                    "openai: {} {}",
                    status,
                    text.chars().take(500).collect::<String>()
                )));
            }
            let json: OpenAIResponse = res
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("openai: parse {e}")))?;
            let text = json
                .choices
                .first()
                .map(|c| c.message.content.clone())
                .unwrap_or_default();
            let mut resp = results.get().init_resp();
            resp.set_text(&text);
            resp.set_model(&json.model);
            if let Some(u) = &json.usage {
                resp.set_input_tokens(u.prompt_tokens.unwrap_or(0));
                resp.set_output_tokens(u.completion_tokens.unwrap_or(0));
            }
            if let Some(id) = &json.id {
                resp.set_provider_response_id(id);
            }
            Ok(())
        })
    }

    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let api_key = self.api_key.clone();
        let fake = self.fake;
        let http = self.http.clone();
        Promise::from_future(async move {
            let p = params.get().map_err(|e| capnp::Error::failed(e.to_string()))?;
            // results.get() → agent_results::Builder, whose .init_resp()
            // returns the AgentResponse::Builder the agent module fills
            // in. Capnp's method-results wrapper has one pointer field
            // for the named return value (`resp` here).
            let response = results.get().init_resp();
            agent::handle_agent(fake, &api_key, &http, p, response)
                .await
                .map_err(|e| capnp::Error::failed(e.to_string()))
        })
    }
}

#[derive(Serialize)]
struct OpenAIRequest {
    model: String,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "max_tokens")]
    max_tokens: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct OpenAIResponse {
    id: Option<String>,
    model: String,
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: String,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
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
        let key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
        let fake = std::env::var("DARUDE_FAKE_OPENAI").as_deref() == Ok("1");
        if key.is_empty() && !fake {
            eprintln!("openai-provider: OPENAI_API_KEY not set; provider will refuse requests");
        }
        if fake {
            println!("openai-provider: FAKE mode (no real API calls)");
        }
        let provider = OpenAIProvider {
            api_key: key,
            fake,
            http: reqwest::Client::new(),
        };
        let provider_client: llm_chat_v1::Client = capnp_rpc::new_client(provider);
        use capnp::capability::FromClientHook;
        let provides = vec![(
            "llm.chat.v1".to_string(),
            provider_client.into_client_hook(),
        )];
        let (_requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        println!("openai-provider: ready");
        // Keep the process alive; the rpc system task lives until session ends.
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
