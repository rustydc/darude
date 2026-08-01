// observer-probe — a minimal observer.v1 grain used by the e2e scripts to
// prove the observing-caretaker fire path end to end (docs/audit.md). It
// records every Exercise it is fired with as one JSON line in
// `$DARUDE_STATE_DIR/fires.jsonl`, which the e2e reads back from the host to
// assert delivery. Hidden test fixture; not something a user would launch.
//
// It implements observer.v1's `fire` (record) and `gate` (always allow — it
// is an observer, not an enforcer). Persistent is inherited empty: the
// platform mints the SturdyRef for this direct provide itself, so no
// grain-side save() logic is needed.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp::Error;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::{exercise, observer, persistent};
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;

struct Probe {
    log_path: PathBuf,
}

impl persistent::Server for Probe {}

fn phase_str(p: exercise::Phase) -> &'static str {
    match p {
        exercise::Phase::Invoked => "invoked",
        exercise::Phase::Ok => "ok",
        exercise::Phase::Failed => "failed",
        exercise::Phase::Revoked => "revoked",
    }
}

impl observer::Server for Probe {
    fn fire(
        &mut self,
        params: observer::FireParams,
        _results: observer::FireResults,
    ) -> Promise<(), Error> {
        let events = capnp_rpc::pry!(capnp_rpc::pry!(params.get()).get_events());
        let mut out = String::new();
        for ev in events.iter() {
            let interface = ev.get_interface().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
            let error = ev.get_error().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
            let phase = ev.get_phase().map(phase_str).unwrap_or("?");
            let caps = ev.get_caps().map(|c| c.len()).unwrap_or(0);
            let line = serde_json::json!({
                "interface": interface,
                "method": ev.get_method(),
                "phase": phase,
                "error": error,
                "started_ms": ev.get_started_at_millis(),
                "ended_ms": ev.get_ended_at_millis(),
                "caps": caps,
            });
            out.push_str(&line.to_string());
            out.push('\n');
        }
        // Append the batch. Best-effort: a probe that can't write its log is
        // a broken test, but must not fault the fire (which is the behavior
        // under test — a faulting observer must not fail the observed call).
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
        {
            let _ = f.write_all(out.as_bytes());
        } else {
            tracing::warn!("observer-probe: could not open {}", self.log_path.display());
        }
        Promise::ok(())
    }

    fn gate(
        &mut self,
        _params: observer::GateParams,
        mut results: observer::GateResults,
    ) -> Promise<(), Error> {
        // An observer, not an enforcer: never veto.
        let mut r = results.get();
        r.set_allow(true);
        r.set_reason("");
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
    let state_dir = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| ".".to_string());
    let log_path = PathBuf::from(state_dir).join("fires.jsonl");

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let factory: darude_runtime::sessions::SessionFactory = Rc::new(move |_ctx: SessionContext| {
            let log_path = log_path.clone();
            Box::pin(async move {
                let cap: observer::Client = capnp_rpc::new_client(Probe { log_path });
                Ok(SessionProvides::new().add("observer.v1", cap.into_client_hook()))
            })
        });
        tracing::info!("observer-probe: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
