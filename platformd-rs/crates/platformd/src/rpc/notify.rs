// NotifyImpl — platform-side server for user-notify.v1
// (schemas/user-notify-v1.capnp): a grain pings its OWNER's subscribed
// devices through the Web Push machinery (push.rs).
//
// The "attention" platform cap, next to powerbox_request.v1's "asking"
// cap on the same rung: manifest-declared, launch-granted
// (install::grant_user_notify_caps), sever-anchored on its grant row
// like every platform cap. No consent dialog by design — consent lives
// at the device level (the owner subscribed a phone, or didn't), at
// the row (sever = mute this grain), and in the rate limit below.
//
// The rate limit keys on the AUTHORITY ROW, not the calling session:
// the cap forwarded into a code-exec script (no-double-wrap: the
// script wields this same caretaker) draws from the same budget, and a
// grain reconnecting gets no fresh bucket (the limiter is
// process-global, looked up by row id per call).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, Db};
use darude_wire::user_notify_v1_capnp::user_notify_v1;

use crate::push;

/// Budget: at most RATE_MAX accepted notify() calls per authority row
/// in any sliding RATE_WINDOW. Small on purpose — this is a phone
/// buzzer, not a log stream; a progress-updating agent should reuse
/// one `tag` (device-side coalescing) and pace itself.
const RATE_MAX: usize = 6;
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Defensive clips — the notification surface is small and the model
/// side is untrusted.
const TITLE_CLIP: usize = 120;
const BODY_CLIP: usize = 600;

/// Sliding-window limiter keyed by capability row id. Process-global
/// (see module comment); Mutex because the platform's audit/flush
/// machinery isn't confined to the LocalSet thread.
#[derive(Clone, Default)]
pub struct NotifyLimiter(Arc<Mutex<HashMap<String, Vec<Instant>>>>);

impl NotifyLimiter {
    /// Take one slot for `key` at `now`; false = over budget. Prunes
    /// stamps older than the window as it goes.
    pub fn try_acquire(&self, key: &str, now: Instant) -> bool {
        let mut m = self.0.lock().expect("notify limiter poisoned");
        let stamps = m.entry(key.to_string()).or_default();
        stamps.retain(|t| now.duration_since(*t) < RATE_WINDOW);
        if stamps.len() >= RATE_MAX {
            return false;
        }
        stamps.push(now);
        true
    }
}

pub fn global_limiter() -> NotifyLimiter {
    static LIMITER: OnceLock<NotifyLimiter> = OnceLock::new();
    LIMITER.get_or_init(NotifyLimiter::default).clone()
}

/// Char-boundary clip (the payload is model-authored text).
fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

pub struct NotifyImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    /// The pinging grain (the grant row's subject).
    pub instance_id: String,
    pub authority_cap_id: String,
    pub push: Arc<push::PushCtx>,
    pub limiter: NotifyLimiter,
}

impl user_notify_v1::Server for NotifyImpl {
    fn notify(
        &mut self,
        params: user_notify_v1::NotifyParams,
        mut results: user_notify_v1::NotifyResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "notify: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let title = clip(pry!(pry!(p.get_title()).to_str()).trim(), TITLE_CLIP);
        let body = clip(pry!(pry!(p.get_body()).to_str()).trim(), BODY_CLIP);
        let tag = pry!(pry!(p.get_tag()).to_str()).trim().to_string();
        if title.is_empty() && body.is_empty() {
            return Promise::err(capnp::Error::failed(
                "notify: title and body are both empty".into(),
            ));
        }
        // Owner resolution happens per call, not at grant time — the
        // ping goes to whoever owns the grain NOW (same rule as the
        // powerbox consent queue). Platform-owned grains have no one
        // to ping.
        let owner = match crate::owners::get_owner(&self.db, &self.instance_id) {
            Ok(Some(u)) => u,
            Ok(None) => {
                return Promise::err(capnp::Error::failed(
                    "notify: this grain has no owner to notify".into(),
                ))
            }
            Err(e) => return Promise::err(capnp::Error::failed(format!("notify: owner: {e:#}"))),
        };
        if !self.limiter.try_acquire(&self.authority_cap_id, Instant::now()) {
            return Promise::err(capnp::Error::overloaded(format!(
                "notify: rate limited ({RATE_MAX} per {}s per capability) — coalesce with a tag \
                 and slow down",
                RATE_WINDOW.as_secs()
            )));
        }
        // Empty tag still coalesces per grain — a tag-less caller must
        // not be able to stack unbounded cards on the device.
        let tag = if tag.is_empty() { format!("grain:{}", self.instance_id) } else { tag };
        // Tapping the notification opens the grain in the shell.
        let url = format!("/shell/grain/{}", self.instance_id);
        let (db, push, instance_id) =
            (self.db.clone(), self.push.clone(), self.instance_id.clone());
        Promise::from_future(async move {
            let note = push::Notification { title: &title, body: &body, url: &url, tag: &tag };
            let delivered = push::send_to_user(&push, &db, &owner, &note)
                .await
                .map_err(|e| capnp::Error::failed(format!("notify: {e:#}")))?;
            tracing::info!(
                target: "darude::notify",
                grain = %instance_id, owner = %owner, delivered,
                "user-notify: pinged owner"
            );
            results.get().set_delivered(delivered as u32);
            Ok(())
        })
    }

    fn dismiss(
        &mut self,
        params: user_notify_v1::DismissParams,
        _results: user_notify_v1::DismissResults,
    ) -> Promise<(), capnp::Error> {
        // Same gate order as notify(), same budget: an acknowledgement
        // is still a push the grain spends, so a dismiss storm can't
        // outrun the limiter either.
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "notify: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let tag = pry!(pry!(pry!(params.get()).get_tag()).to_str()).trim().to_string();
        let owner = match crate::owners::get_owner(&self.db, &self.instance_id) {
            Ok(Some(u)) => u,
            Ok(None) => {
                return Promise::err(capnp::Error::failed(
                    "notify: this grain has no owner to notify".into(),
                ))
            }
            Err(e) => return Promise::err(capnp::Error::failed(format!("notify: owner: {e:#}"))),
        };
        if !self.limiter.try_acquire(&self.authority_cap_id, Instant::now()) {
            return Promise::err(capnp::Error::overloaded(format!(
                "notify: rate limited ({RATE_MAX} per {}s per capability)",
                RATE_WINDOW.as_secs()
            )));
        }
        let tag = if tag.is_empty() { format!("grain:{}", self.instance_id) } else { tag };
        let (db, push, instance_id) =
            (self.db.clone(), self.push.clone(), self.instance_id.clone());
        Promise::from_future(async move {
            push::send_dismiss_to_user(&push, &db, &owner, &tag)
                .await
                .map_err(|e| capnp::Error::failed(format!("notify dismiss: {e:#}")))?;
            tracing::info!(
                target: "darude::notify",
                grain = %instance_id, owner = %owner, tag = %tag,
                "user-notify: dismissed"
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_enforces_sliding_window_per_key() {
        let l = NotifyLimiter::default();
        let t0 = Instant::now();
        for _ in 0..RATE_MAX {
            assert!(l.try_acquire("row-a", t0));
        }
        // Budget spent — and the denial itself must not consume a slot.
        assert!(!l.try_acquire("row-a", t0));
        assert!(!l.try_acquire("row-a", t0 + Duration::from_secs(1)));
        // Another row has its own budget.
        assert!(l.try_acquire("row-b", t0));
        // After the window slides past the burst, the budget refills.
        assert!(l.try_acquire("row-a", t0 + RATE_WINDOW + Duration::from_secs(1)));
    }

    #[test]
    fn clip_respects_char_boundaries() {
        assert_eq!(clip("short", 10), "short");
        let long = "é".repeat(400);
        let c = clip(&long, BODY_CLIP);
        assert!(c.ends_with('…'));
        assert!(c.len() <= BODY_CLIP + '…'.len_utf8());
    }

    // The full gate order over the capnp surface: severed check, empty
    // payload, owner resolution, rate limit — and the no-device happy
    // path (delivered = 0, not an error). vapid: None keeps the test
    // networkless: delivery short-circuits after every gate has run.
    #[tokio::test]
    async fn notify_gates_and_owner_resolution() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let db = Db::memory().unwrap();
                let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());
                let alice =
                    crate::users::create_user(&db, "alice", "A", "hunter2hunter2", false).unwrap();
                db.with(|c| {
                    for inst in ["inst-owned", "inst-orphan"] {
                        c.execute(
                            "INSERT INTO objects (id, type, name, created_at)
                             VALUES (?1, 'app_instance', ?1, 0)",
                            rusqlite::params![inst],
                        )
                        .unwrap();
                    }
                    c.execute(
                        "INSERT INTO app_packages
                            (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
                         VALUES ('pkg', 'file:///nowhere', 'local', 'local', '{}', 0)",
                        [],
                    )
                    .unwrap();
                    for inst in ["inst-owned", "inst-orphan"] {
                        c.execute(
                            "INSERT INTO app_instances
                                (id, package_id, name, state_path, route_path, status, created_at)
                             VALUES (?1, 'pkg', ?1, '/tmp/x', '/app/x/', 'ready', 0)",
                            rusqlite::params![inst],
                        )
                        .unwrap();
                    }
                });
                crate::owners::set_owner(&broker, "inst-owned", &alice.id, &["owner".into()])
                    .unwrap();
                let cap_id = broker
                    .grant_capability(&darude_broker::GrantParams {
                        subject_id: "inst-owned".into(),
                        object_id: "inst-owned".into(),
                        rights: vec!["notify".into()],
                        parent_id: None,
                        logical: Some("notify".into()),
                        display_tag: Some("platform:notify".into()),
                        offerer_username: None,
                        offer_label: None,
                        offer_interface: None,
                    })
                    .unwrap();

                let mk = |instance: &str, cap: &str| -> user_notify_v1::Client {
                    capnp_rpc::new_client(NotifyImpl {
                        db: db.clone(),
                        broker: broker.clone(),
                        instance_id: instance.into(),
                        authority_cap_id: cap.into(),
                        push: Arc::new(push::PushCtx {
                            vapid: None,
                            client: reqwest::Client::new(),
                            contact: "http://localhost".into(),
                        }),
                        limiter: NotifyLimiter::default(),
                    })
                };
                let notify = |client: &user_notify_v1::Client, title: &str| {
                    let mut req = client.notify_request();
                    req.get().set_title(title);
                    req.get().set_body("body");
                    req.send().promise
                };

                // Happy path with no subscribed device: delivered 0.
                let cap = mk("inst-owned", &cap_id);
                let r = notify(&cap, "done").await.unwrap();
                assert_eq!(r.get().unwrap().get_delivered(), 0);

                // Empty payload is refused.
                let mut req = cap.notify_request();
                req.get().set_title("  ");
                assert!(req.send().promise.await.is_err());

                // An ownerless grain has no one to ping.
                let orphan = mk("inst-orphan", &cap_id);
                let e = notify(&orphan, "hi").await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("no owner"), "{e}");

                // The budget runs out (one slot already spent above)...
                for _ in 1..RATE_MAX {
                    notify(&cap, "spam").await.unwrap();
                }
                let e = notify(&cap, "spam").await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("rate limited"), "{e}");

                // dismiss shares the SAME budget — the spent limiter
                // rejects it too...
                let mut dreq = cap.dismiss_request();
                dreq.get().set_tag("x");
                let e = dreq.send().promise.await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("rate limited"), "{e}");

                // ...but a fresh-budget impl dismisses fine with no
                // devices (delivery is a no-op, gates all ran).
                let cap2 = mk("inst-owned", &cap_id);
                let dreq = cap2.dismiss_request();
                dreq.send().promise.await.unwrap();

                // ...and severing beats everything, dismiss included.
                broker.sever(&cap_id, "test mute").unwrap();
                let e = notify(&cap, "after sever").await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("revoked"), "{e}");
                let dreq = cap2.dismiss_request();
                let e = dreq.send().promise.await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("revoked"), "{e}");
            })
            .await;
    }
}
