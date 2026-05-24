// LLM enforcer app — Rust port of apps/llm-enforcer/src/main.ts.
//
// Authority: { secret: none, egress: false, caps: [llm.chat.v1 → provider] }
//
// Provides AND consumes llm.chat.v1. The chat app cannot tell whether
// it's wired to an enforcer or straight to a provider — that's the
// property that makes enforcers swappable. Anyone can write a
// different enforcer (per-conversation budgets, fair-share, different
// accounting) and neither the chat app nor the provider changes.
//
// Compromise scope: this app can miscount, lie about budget, deny
// service. It cannot leak a key or reach OpenAI — physically has no
// egress.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::{connect_to_platform, llm_chat_v1};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct Ledger {
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_calls: u64,
}

struct Enforcer {
    upstream: Rc<RefCell<Option<llm_chat_v1::Client>>>,
    ledger: Rc<RefCell<Ledger>>,
    budget_tokens: u64,
}

impl llm_chat_v1::Server for Enforcer {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        let used = {
            let l = self.ledger.borrow();
            l.total_input_tokens + l.total_output_tokens
        };
        if used >= self.budget_tokens {
            return Promise::err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget})",
                budget = self.budget_tokens
            )));
        }
        let upstream_ref = self.upstream.clone();
        let Some(upstream) = upstream_ref.borrow().clone() else {
            return Promise::err(capnp::Error::failed("enforcer: upstream not bound yet".into()));
        };
        // Forward: copy the request and call upstream.chat().
        let mut req = upstream.chat_request();
        let in_req = pry!(pry!(params.get()).get_req());
        pry!(req.get().set_req(in_req));
        let ledger = self.ledger.clone();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            let r = resp.get()?;
            let inner = r.get_resp()?;
            results.get().set_resp(inner)?;
            let mut l = ledger.borrow_mut();
            l.total_calls += 1;
            l.total_input_tokens += inner.get_input_tokens() as u64;
            l.total_output_tokens += inner.get_output_tokens() as u64;
            Ok(())
        })
    }

    /// Forward agent() through, summing per-step token usage into
    /// the ledger so the budget check accounts for tool-using
    /// conversations the same way it accounts for plain chat.
    fn agent(
        &mut self,
        params: llm_chat_v1::AgentParams,
        mut results: llm_chat_v1::AgentResults,
    ) -> Promise<(), capnp::Error> {
        let used = {
            let l = self.ledger.borrow();
            l.total_input_tokens + l.total_output_tokens
        };
        if used >= self.budget_tokens {
            return Promise::err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget})",
                budget = self.budget_tokens
            )));
        }
        let Some(upstream) = self.upstream.borrow().clone() else {
            return Promise::err(capnp::Error::failed("enforcer: upstream not bound yet".into()));
        };
        let mut req = upstream.agent_request();
        let in_req = pry!(pry!(params.get()).get_req());
        pry!(req.get().set_req(in_req));
        let ledger = self.ledger.clone();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            let r = resp.get()?;
            let inner = r.get_resp()?;
            let mut total_in: u64 = 0;
            let mut total_out: u64 = 0;
            for s in inner.get_steps()?.iter() {
                total_in = total_in.saturating_add(s.get_input_tokens() as u64);
                total_out = total_out.saturating_add(s.get_output_tokens() as u64);
            }
            results.get().set_resp(inner)?;
            let mut l = ledger.borrow_mut();
            l.total_calls += 1;
            l.total_input_tokens += total_in;
            l.total_output_tokens += total_out;
            Ok(())
        })
    }

    /// Streaming variant. Same budget gate + token accounting as
    /// agent(); the events cap is forwarded verbatim to the upstream
    /// provider so per-step pushes go straight from provider to the
    /// chat without the enforcer mediating the stream.
    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        let used = {
            let l = self.ledger.borrow();
            l.total_input_tokens + l.total_output_tokens
        };
        if used >= self.budget_tokens {
            return Promise::err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget})",
                budget = self.budget_tokens
            )));
        }
        let Some(upstream) = self.upstream.borrow().clone() else {
            return Promise::err(capnp::Error::failed("enforcer: upstream not bound yet".into()));
        };
        let mut req = upstream.agent_stream_request();
        let params = pry!(params.get());
        let in_req = pry!(params.get_req());
        let events = pry!(params.get_events());
        {
            let mut b = req.get();
            pry!(b.reborrow().set_req(in_req));
            b.set_events(events);
        }
        let ledger = self.ledger.clone();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            let r = resp.get()?;
            let inner = r.get_resp()?;
            let mut total_in: u64 = 0;
            let mut total_out: u64 = 0;
            for s in inner.get_steps()?.iter() {
                total_in = total_in.saturating_add(s.get_input_tokens() as u64);
                total_out = total_out.saturating_add(s.get_output_tokens() as u64);
            }
            results.get().set_resp(inner)?;
            let mut l = ledger.borrow_mut();
            l.total_calls += 1;
            l.total_input_tokens += total_in;
            l.total_output_tokens += total_out;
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
        let budget_tokens: u64 = std::env::var("DARUDE_BUDGET_TOKENS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50_000);

        // We need the upstream cap to construct the impl, BUT we hand the
        // impl to platformd as part of the same handshake that returns the
        // upstream. Solution mirrors the TS: a holder we fill in after the
        // handshake completes.
        let upstream_holder: Rc<RefCell<Option<llm_chat_v1::Client>>> = Rc::new(RefCell::new(None));
        let ledger: Rc<RefCell<Ledger>> = Rc::new(RefCell::new(Ledger::default()));

        let impl_obj = Enforcer {
            upstream: upstream_holder.clone(),
            ledger: ledger.clone(),
            budget_tokens,
        };
        let impl_client: llm_chat_v1::Client = capnp_rpc::new_client(impl_obj);
        let provides = vec![(
            "llm.chat.v1".to_string(),
            impl_client.into_client_hook(),
        )];

        let (requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        let upstream: llm_chat_v1::Client = requires
            .get("llm")
            .ok_or_else(|| anyhow::anyhow!("enforcer: bootstrap missing 'llm' requires"))?;
        *upstream_holder.borrow_mut() = Some(upstream);
        println!("enforcer: ready (budget={budget_tokens} tokens)");

        // Periodic ledger summary, like the TS.
        let l2 = ledger.clone();
        tokio::task::spawn_local(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let l = l2.borrow();
                if l.total_calls > 0 {
                    println!(
                        "enforcer: ledger calls={} in={} out={}",
                        l.total_calls, l.total_input_tokens, l.total_output_tokens
                    );
                }
            }
        });
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
