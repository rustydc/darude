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
//
// The ledger is DURABLE: every booked call is mirrored to a one-row
// SQLite table in the grain's private state dir (docs/plan.md: "the
// enforcer's budget ledger is simply the enforcer's own private
// state"), so a restart or a hibernation wake resumes from the last
// recorded spend instead of zero — an exhausted budget stays exhausted.

use anyhow::{Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::llm_chat_v1;
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionProvides, SlotDecl,
};
use rusqlite::Connection;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

/// File name of the ledger db inside the grain's state dir.
const LEDGER_DB: &str = "ledger.sqlite";

/// The token ledger. Totals live in memory for the per-call check;
/// every `record` is written through to the one-row `ledger` table
/// before the call is judged, so what the next boot reads back is
/// exactly what this boot enforced.
struct Ledger {
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_calls: u64,
    /// `None` = in-memory only (no state dir: tests, unsandboxed runs);
    /// the grain still enforces, it just forgets on exit.
    db: Option<Connection>,
}

impl Ledger {
    /// A ledger that lives only for this process.
    fn in_memory() -> Self {
        Ledger { total_input_tokens: 0, total_output_tokens: 0, total_calls: 0, db: None }
    }

    /// Open (or create) the ledger under `state_dir`, loading the totals
    /// the previous boot left behind. With no state dir, in-memory.
    fn open(state_dir: Option<&Path>) -> Result<Self> {
        let Some(dir) = state_dir else {
            return Ok(Self::in_memory());
        };
        let path = dir.join(LEDGER_DB);
        let db = Connection::open(&path)
            .with_context(|| format!("open ledger db {}", path.display()))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS ledger (
               id            INTEGER PRIMARY KEY CHECK (id = 1),
               calls         INTEGER NOT NULL,
               input_tokens  INTEGER NOT NULL,
               output_tokens INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO ledger (id, calls, input_tokens, output_tokens)
               VALUES (1, 0, 0, 0);",
        )
        .context("init ledger table")?;
        let (calls, input, output): (i64, i64, i64) = db
            .query_row(
                "SELECT calls, input_tokens, output_tokens FROM ledger WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .context("read ledger")?;
        Ok(Ledger {
            total_calls: calls.max(0) as u64,
            total_input_tokens: input.max(0) as u64,
            total_output_tokens: output.max(0) as u64,
            db: Some(db),
        })
    }

    /// Tokens spent so far.
    fn used(&self) -> u64 {
        self.total_input_tokens + self.total_output_tokens
    }

    /// Book one completed call, then mirror the totals to disk. The
    /// in-memory totals are updated first, so a failed write still
    /// counts for the rest of this boot (it is logged, loudly: the
    /// next boot would under-count).
    fn record(&mut self, this_in: u64, this_out: u64) {
        self.total_calls += 1;
        self.total_input_tokens = self.total_input_tokens.saturating_add(this_in);
        self.total_output_tokens = self.total_output_tokens.saturating_add(this_out);
        if let Some(db) = &self.db {
            let r = db.execute(
                "UPDATE ledger SET calls = ?1, input_tokens = ?2, output_tokens = ?3 WHERE id = 1",
                rusqlite::params![
                    self.total_calls as i64,
                    self.total_input_tokens as i64,
                    self.total_output_tokens as i64
                ],
            );
            if let Err(e) = r {
                tracing::error!(
                    "enforcer: ledger write failed (spend will be lost on restart): {e}"
                );
            }
        }
    }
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
        self.ledger.borrow().used()
    }

    /// Pre-call gate: refuse once the budget is already spent. The
    /// `budget exhausted (used N/M)` core is the contract the
    /// chat/subagent surfaces; the suffix says the refusal happened
    /// BEFORE the call, which is how a ledger carried over from a
    /// previous boot is told apart from one that just counted the call.
    fn precheck(&self) -> Result<(), capnp::Error> {
        let used = self.used();
        if used >= self.budget_tokens {
            return Err(capnp::Error::failed(format!(
                "enforcer: budget exhausted (used {used}/{budget}); refusing before the call",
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
        l.record(this_in, this_out);
        let used = l.used();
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
        let state_dir = std::env::var("DARUDE_STATE_DIR").ok().map(std::path::PathBuf::from);

        // Per-instance budget, in priority order:
        //   1. init.dat `{"budgetTokens": N}` — a spawn-time budget
        //      (spawn.v1 params), how a parent gives a subagent's
        //      enforcer its own allowance (docs/subagents.md).
        //   2. DARUDE_BUDGET_TOKENS env — a launch-wide default.
        //   3. 1_000_000 fallback.
        let budget_from_init: Option<u64> = state_dir
            .as_ref()
            .and_then(|d| std::fs::read(d.join("init.dat")).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("budgetTokens").and_then(|n| n.as_u64()));
        let budget_tokens: u64 = budget_from_init
            .or_else(|| std::env::var("DARUDE_BUDGET_TOKENS").ok().and_then(|s| s.parse().ok()))
            .unwrap_or(1_000_000);

        // Shared ledger so usage stats reflect the grain as a whole;
        // budget too — the cap is grain-wide, not per-user. Durable in
        // the state dir: a grain that cannot open its own state is
        // broken, so that is a loud launch failure, never a silent
        // fall back to forgetting.
        let ledger: Rc<RefCell<Ledger>> =
            Rc::new(RefCell::new(Ledger::open(state_dir.as_deref())?));
        {
            let l = ledger.borrow();
            tracing::info!(
                "enforcer: ledger loaded calls={} in={} out={} (durable={})",
                l.total_calls,
                l.total_input_tokens,
                l.total_output_tokens,
                l.db.is_some()
            );
        }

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

    fn enforcer_over(ledger: Rc<RefCell<Ledger>>, budget: u64) -> Enforcer {
        Enforcer { upstream: capnp_rpc::new_client(NoUpstream), ledger, budget_tokens: budget }
    }

    fn enforcer(budget: u64) -> Enforcer {
        enforcer_over(Rc::new(RefCell::new(Ledger::in_memory())), budget)
    }

    fn assert_exhausted(r: Result<(), capnp::Error>, used: u64, budget: u64) {
        let e = r.expect_err("budget exhausted");
        assert!(e.to_string().contains(&format!("budget exhausted (used {used}/{budget})")), "{e}");
    }

    /// A fresh, private state dir for one test (tests run in parallel).
    struct StateDir(std::path::PathBuf);
    impl StateDir {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "darude-enforcer-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&d).unwrap();
            StateDir(d)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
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
    fn a_pre_call_refusal_says_so_and_a_post_call_one_does_not() {
        // The suffix is what lets a caller (and the budget e2e) tell a
        // ledger carried over from a previous boot apart from one that
        // just counted the call it is refusing.
        let e = enforcer(5);
        let post = Enforcer::record_and_cap(&e.ledger, 5, 3, 3).unwrap_err().to_string();
        assert!(!post.contains("refusing before the call"), "{post}");
        let pre = e.precheck().unwrap_err().to_string();
        assert!(pre.contains("budget exhausted (used 6/5); refusing before the call"), "{pre}");
    }

    #[test]
    fn ledger_is_shared_across_sessions_of_one_grain() {
        // Two sessions (users) over one ledger: the cap is grain-wide.
        let ledger = Rc::new(RefCell::new(Ledger::in_memory()));
        let a = enforcer_over(ledger.clone(), 50);
        let b = enforcer_over(ledger.clone(), 50);
        assert!(Enforcer::record_and_cap(&a.ledger, 50, 25, 25).is_ok());
        assert_exhausted(b.precheck(), 50, 50);
    }

    #[test]
    fn ledger_survives_a_reopen() {
        let dir = StateDir::new("reopen");
        {
            let ledger = Rc::new(RefCell::new(Ledger::open(Some(dir.path())).unwrap()));
            assert!(Enforcer::record_and_cap(&ledger, 100, 30, 20).is_ok());
            assert!(Enforcer::record_and_cap(&ledger, 100, 5, 5).is_ok());
        }
        assert!(dir.path().join(LEDGER_DB).is_file(), "the ledger db lands in the state dir");
        // The next boot reads back exactly what the last one booked…
        let l = Ledger::open(Some(dir.path())).unwrap();
        assert_eq!((l.total_calls, l.total_input_tokens, l.total_output_tokens), (2, 35, 25));
        // …so a budget the carried spend already exceeds refuses up front.
        let e = enforcer_over(Rc::new(RefCell::new(l)), 50);
        assert_exhausted(e.precheck(), 60, 50);
        assert!(e.precheck().unwrap_err().to_string().contains("refusing before the call"));
    }

    #[test]
    fn a_refused_overshoot_is_still_on_disk_for_the_next_boot() {
        // The call that blows the budget is refused to the caller but
        // its cost is booked — and persisted, so a restart cannot
        // launder it back under the ceiling.
        let dir = StateDir::new("overshoot");
        {
            let ledger = Rc::new(RefCell::new(Ledger::open(Some(dir.path())).unwrap()));
            assert_exhausted(Enforcer::record_and_cap(&ledger, 5, 34, 0), 34, 5);
        }
        let e = enforcer_over(Rc::new(RefCell::new(Ledger::open(Some(dir.path())).unwrap())), 5);
        assert_exhausted(e.precheck(), 34, 5);
    }

    #[test]
    fn a_fresh_state_dir_starts_from_zero_and_no_state_dir_stays_in_memory() {
        let dir = StateDir::new("fresh");
        let l = Ledger::open(Some(dir.path())).unwrap();
        assert_eq!(l.used(), 0);
        assert!(l.db.is_some());
        let m = Ledger::open(None).unwrap();
        assert!(m.db.is_none());
        assert_eq!(m.used(), 0);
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
