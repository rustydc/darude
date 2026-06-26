// durable-smoke-grain — a minimal real grain for the durable-held-caps
// gVisor smoke test (tests/durable_gvisor_smoke.rs). NOT shipped; it exists
// only so an integration test can boot a real sandboxed process and drive
// the restore-to-a-grain delivery path end to end.
//
// It plays the SINK of a durable notification: it serves `restorable.v1`,
// and `restore(objectId)` hands back a `trigger.v1.Trigger` that records
// whatever text it's fired with. Observability is via files in the grain's
// writable, host-visible state dir ($DARUDE_STATE_DIR):
//
//   - boot.log     — one line appended on every process start. The test
//     asserts >= 2 lines to prove the grain was hibernated (SIGTERM'd) and
//     then *re-launched* by the restore-driven wake, not merely kept alive.
//   - notified.txt — the text of each delivered notification. The test
//     asserts it contains the payload it fired, proving the wake actually
//     reconstituted the Trigger and delivered to it.

use std::io::Write as _;
use std::rc::Rc;

use capnp::capability::{FromClientHook, Promise};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_wire::persistent_capnp::persistent;
use darude_wire::restorable_capnp::restorable;
use darude_wire::trigger_v1_capnp::{trigger, trigger_value};

/// Append a line to `$DARUDE_STATE_DIR/<name>`. Best-effort: the smoke test
/// reads these back, but a write failure shouldn't crash the grain.
fn append_state(name: &str, line: &str) {
    let Ok(dir) = std::env::var("DARUDE_STATE_DIR") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::path::Path::new(&dir).join(name))
    {
        let _ = writeln!(f, "{line}");
    }
}

/// The reconstituted callback: records each fired notification.
struct RecordingTrigger;
impl persistent::Server for RecordingTrigger {}
impl trigger::Server for RecordingTrigger {
    fn trigger(
        &mut self,
        params: trigger::TriggerParams,
        _results: trigger::TriggerResults,
    ) -> Promise<(), capnp::Error> {
        // Record each poke in the batch (length-1 today).
        let texts = (|| -> Result<Vec<String>, capnp::Error> {
            let p = params.get()?;
            let mut out = Vec::new();
            for tv in p.get_payloads()?.iter() {
                out.push(match tv.which()? {
                    trigger_value::Which::Text(t) => t?.to_str()?.to_string(),
                    _ => "<non-text>".to_string(),
                });
            }
            Ok(out)
        })();
        match texts {
            Ok(ts) => {
                for t in ts {
                    append_state("notified.txt", &t);
                }
                Promise::ok(())
            }
            Err(e) => Promise::err(e),
        }
    }
}

/// restorable.v1: rebuild the sub-object cap for any objectId. The smoke
/// test uses a single object, so we ignore the id and hand back a fresh
/// recording Trigger.
struct Restorer;
impl persistent::Server for Restorer {}
impl restorable::Server for Restorer {
    fn restore(
        &mut self,
        _params: restorable::RestoreParams,
        mut results: restorable::RestoreResults,
    ) -> Promise<(), capnp::Error> {
        let trig: trigger::Client = capnp_rpc::new_client(RecordingTrigger);
        results
            .get()
            .get_cap()
            .set_as_capability(trig.into_client_hook());
        Promise::ok(())
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // Mark this boot so the test can count process launches (hibernate proof).
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    append_state("boot.log", &format!("boot pid={} t={stamp}", std::process::id()));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(|_ctx: SessionContext| {
                Box::pin(async {
                    let r: restorable::Client = capnp_rpc::new_client(Restorer);
                    Ok(SessionProvides::new().add("restorable.v1", r.into_client_hook()))
                })
            });
        tracing::info!("durable-smoke-grain: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
