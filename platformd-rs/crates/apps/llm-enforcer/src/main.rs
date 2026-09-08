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
use darude_runtime::llm_chat_v1;
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionProvides, SlotDecl,
};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct Ledger {
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_calls: u64,
}

struct Enforcer {
    /// Upstream llm.chat.v1 cap for THIS session — pre-bound to the
    /// session's principal so calls auto-attribute.
    upstream: llm_chat_v1::Client,
    /// Cross-session ledger + budget. Ledger entries accumulate
    /// across users; budget is the grain-wide cap.
    ledger: Rc<RefCell<Ledger>>,
    budget_tokens: u64,
}

// LlmChatV1 extends(Persistent); the default save() returns
// "unimplemented" — the platform's caretaker handles save, not the
// enforcer (which is just a flow-control wrapper around the upstream
// provider's cap and shouldn't be mintable as a SturdyRef target).

impl Enforcer {
    /// Tokens spent so far.
    fn used(&self) -> u64 {
        let l = self.ledger.borrow();
        l.total_input_tokens + l.total_output_tokens
    }

    /// Pre-call gate: refuse once the budget is already spent. The
    /// error string is the contract the chat/subagent surfaces.
    fn precheck(&self) -> Result<(), capnp::Error> {
        let used = self.used();
        if used >= self.budget_tokens {
            return Err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget})",
                budget = self.budget_tokens
            )));
        }
        Ok(())
    }

    /// Record a completed call and enforce the cap as a HARD ceiling:
    /// if this call pushed total usage past the budget, the response is
    /// refused (not delivered) — so a single over-budget turn fails,
    /// not just the next one. This is what bounds a runaway subagent to
    /// its own allowance: its per-child enforcer rejects the turn that
    /// blows the budget, rather than passing an unbounded result up.
    fn record_and_cap(
        ledger: &Rc<RefCell<Ledger>>,
        budget: u64,
        this_in: u64,
        this_out: u64,
    ) -> Result<(), capnp::Error> {
        let mut l = ledger.borrow_mut();
        l.total_calls += 1;
        l.total_input_tokens += this_in;
        l.total_output_tokens += this_out;
        let used = l.total_input_tokens + l.total_output_tokens;
        if used > budget {
            return Err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget})"
            )));
        }
        Ok(())
    }
}

impl llm_chat_v1::Server for Enforcer {
    fn chat(
        &mut self,
        params: llm_chat_v1::ChatParams,
        mut results: llm_chat_v1::ChatResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.precheck());
        let budget = self.budget_tokens;
        let upstream = self.upstream.clone();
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
            Enforcer::record_and_cap(
                &ledger,
                budget,
                inner.get_input_tokens() as u64,
                inner.get_output_tokens() as u64,
            )
        })
    }

    /// Forward listModels straight through — the enforcer adds no
    /// models of its own; it just relays whatever its upstream serves.
    fn list_models(
        &mut self,
        _params: llm_chat_v1::ListModelsParams,
        mut results: llm_chat_v1::ListModelsResults,
    ) -> Promise<(), capnp::Error> {
        let req = self.upstream.list_models_request();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            results.get().set_models(resp.get()?.get_models()?)?;
            Ok(())
        })
    }

    fn agent_stream(
        &mut self,
        params: llm_chat_v1::AgentStreamParams,
        mut results: llm_chat_v1::AgentStreamResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.precheck());
        let budget = self.budget_tokens;
        let upstream = self.upstream.clone();
        let mut req = upstream.agent_stream_request();
        let p = pry!(params.get());
        let in_req = pry!(p.get_req());
        let sink = pry!(p.get_sink());
        // Forward the optional live tool-event sink alongside.
        let events = if p.has_events() { Some(pry!(p.get_events())) } else { None };
        pry!(req.get().set_req(in_req));
        req.get().set_sink(sink);
        if let Some(events) = events {
            req.get().set_events(events);
        }
        let ledger = self.ledger.clone();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            let r = resp.get()?;
            let inner = r.get_resp()?;
            let (total_in, total_out) = sum_step_tokens(inner)?;
            results.get().set_resp(inner)?;
            Enforcer::record_and_cap(&ledger, budget, total_in, total_out)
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
        pry!(self.precheck());
        let budget = self.budget_tokens;
        let upstream = self.upstream.clone();
        let mut req = upstream.agent_request();
        let in_req = pry!(pry!(params.get()).get_req());
        pry!(req.get().set_req(in_req));
        let ledger = self.ledger.clone();
        Promise::from_future(async move {
            let resp = req.send().promise.await?;
            let r = resp.get()?;
            let inner = r.get_resp()?;
            let (total_in, total_out) = sum_step_tokens(inner)?;
            results.get().set_resp(inner)?;
            Enforcer::record_and_cap(&ledger, budget, total_in, total_out)
        })
    }
}

/// Sum an agent response's step tokens into ledger units. The wire
/// fields use the inclusive convention (inputTokens covers the whole
/// prompt; cacheRead/cacheWrite are portions of it), so one formula
/// charges roughly billed cost on every vendor, in base-input-token
/// units: uncached input and cache writes at full weight, cache reads
/// discounted to 1/10 (both vendors bill cached prefix at a steep
/// discount; Anthropic's 1.25x write premium is deliberately ignored
/// to keep the units simple).
fn sum_step_tokens(
    inner: llm_chat_v1::agent_response::Reader<'_>,
) -> Result<(u64, u64), capnp::Error> {
    let mut total_in: u64 = 0;
    let mut total_out: u64 = 0;
    for s in inner.get_steps()?.iter() {
        let input = s.get_input_tokens() as u64;
        let read = (s.get_cache_read_tokens() as u64).min(input);
        total_in = total_in.saturating_add(input - read).saturating_add(read / 10);
        total_out = total_out.saturating_add(s.get_output_tokens() as u64);
    }
    Ok((total_in, total_out))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // Per-instance budget, in priority order:
        //   1. init.dat `{"budgetTokens": N}` — a spawn-time budget
        //      (spawn.v1 params), how a parent gives a subagent's
        //      enforcer its own allowance (docs/subagents.md).
        //   2. DARUDE_BUDGET_TOKENS env — a launch-wide default.
        //   3. 1_000_000 fallback.
        let budget_from_init: Option<u64> = std::env::var("DARUDE_STATE_DIR")
            .ok()
            .map(std::path::PathBuf::from)
            .and_then(|d| std::fs::read(d.join("init.dat")).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("budgetTokens").and_then(|n| n.as_u64()));
        let budget_tokens: u64 = budget_from_init
            .or_else(|| std::env::var("DARUDE_BUDGET_TOKENS").ok().and_then(|s| s.parse().ok()))
            .unwrap_or(1_000_000);

        // Shared ledger so usage stats reflect the grain as a whole;
        // budget too — the cap is grain-wide, not per-user.
        let ledger: Rc<RefCell<Ledger>> = Rc::new(RefCell::new(Ledger::default()));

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

        // The upstream binding is an INSTANCE fact: the platform
        // channel delivers it once per boot; user sessions build
        // their view from this cache (they carry no requires).
        let upstream_cell: Rc<RefCell<Option<llm_chat_v1::Client>>> = Rc::new(RefCell::new(None));
        let factory_ledger = ledger.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let ledger = factory_ledger.clone();
                let upstream_cell = upstream_cell.clone();
                Box::pin(async move {
                    let mut requires = ctx.requires;
                    // Initial bindings are a PULL (docs/self-discovery.md
                    // step 5): the handshake pushes only the platform-
                    // synth bootstrap; the `llm` upstream merges in from
                    // Self.held() before the take below.
                    if let Some(sc) = requires.get::<darude_runtime::self_::Client>("self") {
                        requires.pull_from_self(&sc).await;
                    }
                    if let Some(up) = requires.take::<llm_chat_v1::Client>("llm") {
                        *upstream_cell.borrow_mut() = Some(up);
                    }
                    let upstream: llm_chat_v1::Client =
                        upstream_cell.borrow().clone().ok_or_else(|| {
                            anyhow::anyhow!("enforcer: 'llm' binding not delivered yet")
                        })?;
                    let cap: llm_chat_v1::Client =
                        capnp_rpc::new_client(Enforcer { upstream, ledger, budget_tokens });
                    Ok(SessionProvides::new().add("llm.chat.v1", cap.into_client_hook()))
                })
            });
        tracing::info!("enforcer: ready (budget={budget_tokens} tokens)");
        serve_grain(
            factory,
            GrainProfile {
                // The upstream model backend — code-declared (the
                // manifest exit), wired post-launch via the powerbox.
                slots: vec![SlotDecl {
                    name: "llm".into(),
                    interface: "llm.chat.v1".into(),
                    rights: vec!["complete".into()],
                    many: false,
                    doc: "the upstream llm this enforcer fronts".into(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use darude_runtime::llm_chat_v1::agent_response;

    /// An upstream that never answers: `used`/`precheck` only read the
    /// ledger, so the client just has to exist.
    struct NoUpstream;
    impl llm_chat_v1::Server for NoUpstream {}

    fn enforcer(budget: u64) -> Enforcer {
        Enforcer {
            upstream: capnp_rpc::new_client(NoUpstream),
            ledger: Rc::new(RefCell::new(Ledger::default())),
            budget_tokens: budget,
        }
    }

    fn assert_exhausted(r: Result<(), capnp::Error>, used: u64, budget: u64) {
        let e = r.expect_err("budget exhausted");
        assert!(e.to_string().contains(&format!("budget exhausted (used {used}/{budget})")), "{e}");
    }

    #[test]
    fn record_and_cap_is_a_hard_ceiling_that_still_records_the_overshoot() {
        let e = enforcer(100);
        // Two calls that land exactly ON the budget are both delivered:
        // the cap refuses only when usage passes the budget.
        assert!(Enforcer::record_and_cap(&e.ledger, 100, 30, 20).is_ok());
        assert!(Enforcer::record_and_cap(&e.ledger, 100, 40, 10).is_ok());
        assert_eq!(e.used(), 100);
        // Spent to the last token: the pre-call gate now refuses…
        assert_exhausted(e.precheck(), 100, 100);
        // …and a call that got through anyway (in flight when the budget
        // filled) is refused on completion, but its cost is still booked.
        assert_exhausted(Enforcer::record_and_cap(&e.ledger, 100, 1, 0), 101, 100);
        assert_eq!(e.used(), 101);
        let l = e.ledger.borrow();
        assert_eq!((l.total_calls, l.total_input_tokens, l.total_output_tokens), (3, 71, 30));
    }

    #[test]
    fn precheck_passes_while_anything_remains() {
        let e = enforcer(10);
        assert!(e.precheck().is_ok());
        assert!(Enforcer::record_and_cap(&e.ledger, 10, 9, 0).is_ok());
        assert!(e.precheck().is_ok(), "one token left is still an allowance");
        // A single over-budget turn fails on its own, not just the next one.
        assert_exhausted(Enforcer::record_and_cap(&e.ledger, 10, 5, 5), 19, 10);
        assert_exhausted(e.precheck(), 19, 10);
    }

    #[test]
    fn zero_budget_refuses_every_call_up_front() {
        let e = enforcer(0);
        assert_exhausted(e.precheck(), 0, 0);
    }

    #[test]
    fn ledger_is_shared_across_sessions_of_one_grain() {
        // Two sessions (users) over one ledger: the cap is grain-wide.
        let ledger = Rc::new(RefCell::new(Ledger::default()));
        let a = Enforcer {
            upstream: capnp_rpc::new_client(NoUpstream),
            ledger: ledger.clone(),
            budget_tokens: 50,
        };
        let b = Enforcer {
            upstream: capnp_rpc::new_client(NoUpstream),
            ledger: ledger.clone(),
            budget_tokens: 50,
        };
        assert!(Enforcer::record_and_cap(&a.ledger, 50, 25, 25).is_ok());
        assert_exhausted(b.precheck(), 50, 50);
    }

    /// Build an agent response with the given per-step
    /// (input, output, cache_read) tokens and sum it.
    fn summed(steps: &[(u32, u32, u32)]) -> (u64, u64) {
        let mut msg = capnp::message::Builder::new_default();
        let mut resp = msg.init_root::<agent_response::Builder>();
        let mut list = resp.reborrow().init_steps(steps.len() as u32);
        for (i, (input, output, read)) in steps.iter().enumerate() {
            let mut s = list.reborrow().get(i as u32);
            s.set_input_tokens(*input);
            s.set_output_tokens(*output);
            s.set_cache_read_tokens(*read);
        }
        sum_step_tokens(resp.into_reader()).unwrap()
    }

    #[test]
    fn step_tokens_sum_across_steps_with_cache_reads_discounted() {
        assert_eq!(summed(&[]), (0, 0));
        assert_eq!(summed(&[(100, 10, 0)]), (100, 10));
        // inputTokens is inclusive of the cached prefix: 100 in, 60 of
        // them cache reads → 40 at full weight + 60/10.
        assert_eq!(summed(&[(100, 10, 60)]), (46, 10));
        // Multi-step: sums, per step.
        assert_eq!(summed(&[(100, 10, 60), (200, 5, 200), (7, 1, 0)]), (46 + 20 + 7, 16));
    }

    #[test]
    fn a_cache_read_larger_than_the_input_is_capped_not_underflowed() {
        // A provider reporting more cached than total input can't drive
        // the charge negative (or wrap): read is clamped to input.
        assert_eq!(summed(&[(10, 0, 1_000)]), (1, 0));
    }
}
