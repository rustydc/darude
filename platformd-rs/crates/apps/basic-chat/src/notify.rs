// Durable self-notifications for the chat agent (docs/durable-held-caps.md).
//
// The agent is a Sink: it wants to be re-entered when something it cares about
// changes. An LLM can't author a capnp cap, so this module gives it a generic
// tool — `SelfNotify.notifyMe(memo, wake)` — that mints a `Trigger` carrying
// the agent's own instruction (`memo`). The model hands that Trigger (as a
// cap-ref tool argument) to any sink that takes one (`outline.watch`,
// `schedule`, …); the agent names no sink itself.
//
// On a fire the platform restores the Trigger via `restorable.restore(memo_id)`
// and calls `trigger(payload)`; we look the memo up and re-enter the chat with
// `memo` + the payload, via the injected `SelfFire`. The memo↔memo_id mapping
// is the "irreducible residue": the platform holds the token, the agent holds
// what to do when it fires.
//
// Save needs no Saver: with the captured-save refinement, `save()` returns the
// recreate key (the memo_id) + the agent's wakeup policy, and the platform
// mints the SturdyRef.

use std::rc::Rc;

use capnp::capability::{FromClientHook, Promise};
use capnp::Error;
use capnp_rpc::pry;
use darude_runtime::introspect::Value;
use darude_runtime::now_millis;
use darude_wire::persistent_capnp::wakeup_policy;
use darude_wire::restorable_capnp::recreatable;
use darude_wire::restorable_capnp::restorable;
use darude_wire::self_notify_v1_capnp::self_notify;
use darude_wire::trigger_v1_capnp::trigger;
use futures::future::LocalBoxFuture;

use crate::store::{ReminderRow, Store};

/// Re-enter the chat when a durable callback fires. Implemented by the grain
/// (main.rs) over its conversation state; abstracted here so the cap machinery
/// is testable without the HTTP/LLM stack.
pub trait SelfFire {
    /// Re-enter the chat once for a whole batch of pokes that fired on this
    /// inbox (one `trigger(List)` call coalesces them per the cap's policy).
    fn fire(&self, memo_id: String, payloads: Vec<Value>) -> LocalBoxFuture<'static, ()>;
}

/// Lower a `wake` string to a `(WakeupPolicy.Kind, intervalMs)` pair:
///   "immediate" | "debounce[:ms]" | "digest[:ms]" | "piggyback"
/// Anything unrecognized is `immediate`.
pub fn parse_wake(s: &str) -> (wakeup_policy::Kind, u32) {
    use wakeup_policy::Kind;
    let s = s.trim();
    if let Some(ms) = s.strip_prefix("debounce:") {
        return (Kind::Debounce, ms.trim().parse().unwrap_or(0));
    }
    if let Some(ms) = s.strip_prefix("digest:") {
        return (Kind::Digest, ms.trim().parse().unwrap_or(0));
    }
    match s {
        "piggyback" => (Kind::Piggyback, 0),
        "debounce" => (Kind::Debounce, 0),
        "digest" => (Kind::Digest, 0),
        _ => (Kind::Immediate, 0),
    }
}

/// The memo-carrying callback the agent owns. `Recreatable.key()` returns
/// its recreate key (memo_id) + policy for the membrane's crossing probe;
/// `trigger()` re-enters the chat.
#[derive(Clone)]
pub struct SelfTrigger {
    pub memo_id: String,
    pub store: Rc<Store>,
    pub fire: Rc<dyn SelfFire>,
}

impl recreatable::Server for SelfTrigger {
    fn key(
        &mut self,
        _params: recreatable::KeyParams,
        mut results: recreatable::KeyResults,
    ) -> Promise<(), Error> {
        // objectId = memo_id (the platform mints the token); policy from the
        // wake string the agent chose at notifyMe time; name = the reminder's
        // own text, so a source that saves this callback sees it labelled by
        // what it's FOR ("build finished") in its discovery walk, not the
        // bare interface.
        let row = self.store.get_reminder(&self.memo_id).ok().flatten();
        let wake = row.as_ref().map(|r| r.wake.clone()).unwrap_or_default();
        let (kind, interval) = parse_wake(&wake);
        let mut r = results.get();
        r.set_object_id(self.memo_id.as_bytes());
        if let Some(memo) = row.as_ref().map(|r| r.memo.trim()).filter(|s| !s.is_empty()) {
            // A display label, so keep it short.
            let name: String = memo.chars().take(60).collect();
            r.set_name(&name);
        }
        let mut pol = r.init_policy();
        pol.set_kind(kind);
        pol.set_interval_ms(interval);
        Promise::ok(())
    }
}

impl trigger::Server for SelfTrigger {
    fn trigger(
        &mut self,
        params: trigger::TriggerParams,
        _results: trigger::TriggerResults,
    ) -> Promise<(), Error> {
        // A batch of pokes gathered across this inbox's tokens (coalesced per
        // the cap's policy). Decode them all and re-enter the chat once.
        let values = pry!((|| -> Result<Vec<Value>, Error> {
            let mut out = Vec::new();
            for tv in params.get()?.get_payloads()?.iter() {
                out.push(
                    darude_runtime::trigger::read_trigger_value(tv)
                        .map_err(|e| Error::failed(format!("self-trigger: read payload: {e}")))?,
                );
            }
            Ok(out)
        })());
        let memo_id = self.memo_id.clone();
        let fire = self.fire.clone();
        Promise::from_future(async move {
            fire.fire(memo_id, values).await;
            Ok(())
        })
    }
}

/// restorable.v1: rebuild the callback for `objectId` (== memo_id) on wake.
pub struct Restorer {
    pub store: Rc<Store>,
    pub fire: Rc<dyn SelfFire>,
}

impl restorable::Server for Restorer {
    fn restore(
        &mut self,
        params: restorable::RestoreParams,
        mut results: restorable::RestoreResults,
    ) -> Promise<(), Error> {
        let memo_id = String::from_utf8_lossy(pry!(pry!(params.get()).get_object_id())).to_string();
        let st = SelfTrigger {
            memo_id,
            store: self.store.clone(),
            fire: self.fire.clone(),
        };
        // Two faces on one cap (stage 4, no extends): trigger.v1 for
        // fires, Recreatable for the membrane's crossing probe.
        let t: trigger::Client = darude_runtime::multiface::client_with_recreatable(
            trigger::ServerDispatch { server: st.clone() },
            st,
        );
        results.get().get_cap().set_as_capability(t.into_client_hook());
        Promise::ok(())
    }
}

/// The `notifyMe` tool the agent vends to its own LLM. Bound per-turn to the
/// conversation + user the reminder should replay into.
pub struct SelfNotifyImpl {
    pub store: Rc<Store>,
    pub fire: Rc<dyn SelfFire>,
    pub conversation_id: String,
    pub user_id: String,
    pub user_name: String,
}

impl self_notify::Server for SelfNotifyImpl {
    fn notify_me(
        &mut self,
        params: self_notify::NotifyMeParams,
        mut results: self_notify::NotifyMeResults,
    ) -> Promise<(), Error> {
        let (memo, wake) = pry!((|| {
            let p = params.get()?;
            Ok::<_, Error>((
                p.get_memo()?.to_str()?.to_string(),
                p.get_wake()?.to_str()?.to_string(),
            ))
        })());
        let memo_id = uuid::Uuid::new_v4().to_string();
        let row = ReminderRow {
            memo_id: memo_id.clone(),
            memo,
            wake,
            conversation_id: self.conversation_id.clone(),
            user_id: self.user_id.clone(),
            user_name: self.user_name.clone(),
            created_at: now_millis(),
        };
        if let Err(e) = self.store.insert_reminder(&row) {
            return Promise::err(Error::failed(format!("notifyMe: store: {e}")));
        }
        let st = SelfTrigger {
            memo_id,
            store: self.store.clone(),
            fire: self.fire.clone(),
        };
        // Two faces on one cap (stage 4, no extends): trigger.v1 for
        // fires, Recreatable for the membrane's crossing probe.
        let t: trigger::Client = darude_runtime::multiface::client_with_recreatable(
            trigger::ServerDispatch { server: st.clone() },
            st,
        );
        results.get().set_callback(t);
        Promise::ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records the batches it was fired with.
    struct RecordingFire {
        log: Rc<RefCell<Vec<(String, Vec<Value>)>>>,
    }
    impl SelfFire for RecordingFire {
        fn fire(&self, memo_id: String, payloads: Vec<Value>) -> LocalBoxFuture<'static, ()> {
            let log = self.log.clone();
            Box::pin(async move {
                log.borrow_mut().push((memo_id, payloads));
            })
        }
    }

    #[test]
    fn parse_wake_cases() {
        use wakeup_policy::Kind;
        assert!(matches!(parse_wake("immediate"), (Kind::Immediate, 0)));
        assert!(matches!(parse_wake("piggyback"), (Kind::Piggyback, 0)));
        assert!(matches!(parse_wake("debounce:300000"), (Kind::Debounce, 300000)));
        assert!(matches!(parse_wake("digest:86400000"), (Kind::Digest, 86400000)));
        assert!(matches!(parse_wake("debounce"), (Kind::Debounce, 0)));
        assert!(matches!(parse_wake("garbage"), (Kind::Immediate, 0)));
    }

    fn deps() -> (Rc<Store>, Rc<RefCell<Vec<(String, Vec<Value>)>>>, Rc<dyn SelfFire>) {
        let store = Rc::new(Store::open(None).unwrap());
        let log = Rc::new(RefCell::new(Vec::new()));
        let fire: Rc<dyn SelfFire> = Rc::new(RecordingFire { log: log.clone() });
        (store, log, fire)
    }

    // notifyMe stores a reminder, returns a callback whose save() yields the
    // memo_id + the chosen policy, and whose trigger() re-enters via SelfFire.
    #[test]
    fn notify_me_save_and_fire_round_trip() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (store, log, fire) = deps();
            let tool: self_notify::Client = capnp_rpc::new_client(SelfNotifyImpl {
                store: store.clone(),
                fire,
                conversation_id: "c1".into(),
                user_id: "u1".into(),
                user_name: "Alice".into(),
            });

            let mut req = tool.notify_me_request();
            req.get().set_memo("re-summarize the roadmap");
            req.get().set_wake("debounce:300000");
            let resp = req.send().promise.await.unwrap();
            let callback: trigger::Client = resp.get().unwrap().get_callback().unwrap();

            // The reminder was persisted with the memo + conversation.
            let all = store.all_reminders().unwrap();
            assert_eq!(all.len(), 1);
            let memo_id = all[0].memo_id.clone();
            assert_eq!(all[0].memo, "re-summarize the roadmap");
            assert_eq!(all[0].conversation_id, "c1");
            assert_eq!(all[0].wake, "debounce:300000");

            // Recreatable.key() returns the recreate key (memo_id) + the
            // debounce policy — what the membrane's crossing probe reads.
            let pclient: recreatable::Client = FromClientHook::new(callback.client.hook.add_ref());
            let saved = pclient.key_request().send().promise.await.unwrap();
            let sr = saved.get().unwrap();
            assert_eq!(std::str::from_utf8(sr.get_object_id().unwrap()).unwrap(), memo_id);
            let pol = sr.get_policy().unwrap();
            assert!(matches!(pol.get_kind().unwrap(), wakeup_policy::Kind::Debounce));
            assert_eq!(pol.get_interval_ms(), 300000);

            // trigger() re-enters via SelfFire with the memo_id + payload.
            let mut treq = callback.trigger_request();
            treq.get().init_payloads(1).get(0).set_text("cursor-42");
            treq.send().promise.await.unwrap();
            let fired = log.borrow();
            assert_eq!(fired.len(), 1);
            assert_eq!(fired[0].0, memo_id);
            assert_eq!(fired[0].1.len(), 1);
            assert!(matches!(&fired[0].1[0], Value::Text(t) if t == "cursor-42"));
        });
    }

    // A trigger carrying a batch of pokes re-enters the chat exactly once,
    // handing the whole batch to SelfFire (one turn per inbox drain).
    #[test]
    fn trigger_batch_fires_once() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (store, log, fire) = deps();
            store
                .insert_reminder(&ReminderRow {
                    memo_id: "m-batch".into(),
                    memo: "ping".into(),
                    wake: "digest:1000".into(),
                    conversation_id: "c1".into(),
                    user_id: "u1".into(),
                    user_name: "Alice".into(),
                    created_at: 0,
                })
                .unwrap();
            let t: trigger::Client = capnp_rpc::new_client(SelfTrigger {
                memo_id: "m-batch".into(),
                store,
                fire,
            });
            let mut treq = t.trigger_request();
            let mut ps = treq.get().init_payloads(3);
            ps.reborrow().get(0).set_text("a");
            ps.reborrow().get(1).set_text("b");
            ps.reborrow().get(2).set_text("c");
            treq.send().promise.await.unwrap();

            let fired = log.borrow();
            assert_eq!(fired.len(), 1, "one fire for the whole batch");
            assert_eq!(fired[0].0, "m-batch");
            assert_eq!(fired[0].1.len(), 3, "all three pokes in one batch");
        });
    }

    // restore(memo_id) rebuilds a callback that fires the same memo on wake.
    #[test]
    fn restore_rebuilds_a_firing_callback() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (store, log, fire) = deps();
            store
                .insert_reminder(&ReminderRow {
                    memo_id: "m-1".into(),
                    memo: "ping".into(),
                    wake: "immediate".into(),
                    conversation_id: "c1".into(),
                    user_id: "u1".into(),
                    user_name: "Alice".into(),
                    created_at: 0,
                })
                .unwrap();
            let restorer: restorable::Client = capnp_rpc::new_client(Restorer {
                store: store.clone(),
                fire,
            });
            let mut req = restorer.restore_request();
            req.get().set_object_id(b"m-1");
            let resp = req.send().promise.await.unwrap();
            let cap: trigger::Client = resp.get().unwrap().get_cap().get_as_capability().unwrap();
            let mut treq = cap.trigger_request();
            treq.get().init_payloads(1).get(0).set_text("x");
            treq.send().promise.await.unwrap();
            assert_eq!(log.borrow()[0].0, "m-1");
        });
    }
}
