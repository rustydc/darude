// user-notify.v1 sends Web Push to opted-in recipients with current access.
// Every call is anchored to the grain's revocable platform grant.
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

use crate::{notifications, push};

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

#[derive(Clone)]
pub struct NotifyImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    /// The pinging grain (the grant row's subject).
    pub instance_id: String,
    pub authority_cap_id: String,
    pub push: Arc<push::PushCtx>,
    pub limiter: NotifyLimiter,
}

impl NotifyImpl {
    // Both operations consume one slot per call, regardless of audience size.
    fn reserve(&self) -> Result<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Err(capnp::Error::failed("notify: capability revoked".into()));
        }
        if !self.limiter.try_acquire(&self.authority_cap_id, Instant::now()) {
            return Err(capnp::Error::overloaded(format!(
                "notify: rate limited ({RATE_MAX} per {}s per capability)",
                RATE_WINDOW.as_secs()
            )));
        }
        Ok(())
    }

    async fn deliver(
        &self,
        recipient: &str,
        tag: &str,
        message: Option<(&str, &str)>,
    ) -> anyhow::Result<u32> {
        let users = notifications::candidates(&self.broker, &self.instance_id, recipient)?;
        if recipient.is_empty() && users.is_empty() {
            anyhow::bail!("this grain has no owner to notify");
        }
        self.deliver_users(users, tag, message).await
    }

    async fn deliver_users(
        &self,
        users: Vec<String>,
        tag: &str,
        message: Option<(&str, &str)>,
    ) -> anyhow::Result<u32> {
        use futures::{stream, StreamExt, TryStreamExt};
        // Scope replacements and retractions to this grain. A caller-supplied
        // tag must never match a system alert or another grain's notification.
        let tag = if tag.is_empty() {
            format!("grain:{}", self.instance_id)
        } else {
            format!("grain:{}:{}", self.instance_id, clip(tag, 128))
        };
        let url = format!("/shell/grain/{}", self.instance_id);
        let note =
            message.map(|(title, body)| push::Notification { title, body, url: &url, tag: &tag });
        let deliveries = stream::iter(users).map(|user| {
            let note = note.as_ref();
            let tag = &tag;
            async move {
                if self.broker.is_severed(&self.authority_cap_id)
                    || !notifications::eligible(&self.broker, &user, &self.instance_id)?
                {
                    return Ok(0usize);
                }
                match note {
                    Some(n) => push::send_to_user(&self.push, &self.db, &user, n).await,
                    None => push::send_dismiss_to_user(&self.push, &self.db, &user, tag).await,
                }
            }
        });
        deliveries
            .buffer_unordered(8)
            .try_fold(0u32, |sum, n| async move { Ok(sum.saturating_add(n as u32)) })
            .await
    }
}

fn valid_call_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
}

fn delivery_error(e: anyhow::Error) -> capnp::Error {
    capnp::Error::failed(format!("notify: {e:#}"))
}

impl user_notify_v1::Server for NotifyImpl {
    fn incoming_call(
        &mut self,
        params: user_notify_v1::IncomingCallParams,
        _: user_notify_v1::IncomingCallResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let call = pry!(pry!(p.get_call_id()).to_str());
        let caller = pry!(pry!(p.get_caller()).to_str()).trim();
        let required = pry!(pry!(p.get_required_right()).to_str());
        let ids = pry!(p.get_recipients());
        if !valid_call_id(call)
            || caller.is_empty()
            || caller.len() > 512
            || caller.chars().any(char::is_control)
            || required.len() > 64
            || ids.is_empty()
            || ids.len() > 64
        {
            return Promise::err(capnp::Error::failed("invalid call invitation".into()));
        }
        let mut users = std::collections::BTreeSet::new();
        for id in ids {
            let id = pry!(pry!(id).to_str()).trim();
            if id.is_empty() || id == "*" || id.len() > 256 {
                return Promise::err(capnp::Error::failed(
                    "expected explicit recipient IDs".into(),
                ));
            }
            users.insert(id.to_owned());
        }
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed("capability revoked".into()));
        }
        if !self.limiter.try_acquire(&format!("calls:{}", self.authority_cap_id), Instant::now()) {
            return Promise::err(capnp::Error::overloaded("call rate limited".into()));
        }
        pry!(crate::incoming::ring(
            &self.db,
            &self.instance_id,
            &self.authority_cap_id,
            call,
            &clip(caller, TITLE_CLIP),
            required,
            &users
        )
        .map_err(delivery_error));
        Promise::ok(())
    }

    fn end_call(
        &mut self,
        params: user_notify_v1::EndCallParams,
        _: user_notify_v1::EndCallResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let call = pry!(pry!(p.get_call_id()).to_str());
        let recipient = pry!(pry!(p.get_recipient()).to_str());
        if !valid_call_id(call)
            || recipient.len() > 256
            || self.broker.is_severed(&self.authority_cap_id)
        {
            return Promise::err(capnp::Error::failed("invalid or revoked call".into()));
        }
        // Retractions must still work when the send budget is exhausted.
        pry!(crate::incoming::end(&self.db, &self.instance_id, call, recipient)
            .map_err(delivery_error));
        Promise::ok(())
    }

    fn notify(
        &mut self,
        params: user_notify_v1::NotifyParams,
        mut results: user_notify_v1::NotifyResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let title = clip(pry!(pry!(p.get_title()).to_str()).trim(), TITLE_CLIP);
        let body = clip(pry!(pry!(p.get_body()).to_str()).trim(), BODY_CLIP);
        let tag = pry!(pry!(p.get_tag()).to_str()).trim().to_owned();
        let recipient = pry!(pry!(p.get_recipient()).to_str()).to_owned();
        if title.is_empty() && body.is_empty() {
            return Promise::err(capnp::Error::failed(
                "notify: title and body are both empty".into(),
            ));
        }
        pry!(self.reserve());
        let sender = self.clone();
        Promise::from_future(async move {
            let delivered = sender
                .deliver(&recipient, &tag, Some((&title, &body)))
                .await
                .map_err(delivery_error)?;
            results.get().set_delivered(delivered);
            Ok(())
        })
    }

    fn notify_users(
        &mut self,
        params: user_notify_v1::NotifyUsersParams,
        mut results: user_notify_v1::NotifyUsersResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let title = clip(pry!(pry!(p.get_title()).to_str()).trim(), TITLE_CLIP);
        let body = clip(pry!(pry!(p.get_body()).to_str()).trim(), BODY_CLIP);
        let tag = pry!(pry!(p.get_tag()).to_str()).trim().to_owned();
        let ids = pry!(p.get_recipients());
        if (title.is_empty() && body.is_empty()) || ids.len() > 1024 {
            return Promise::err(capnp::Error::failed(
                "invalid notification or recipient count".into(),
            ));
        }
        let mut users = std::collections::BTreeSet::new();
        for id in ids {
            let id = pry!(pry!(id).to_str()).trim();
            if id.is_empty() || id == "*" || id.len() > 256 {
                return Promise::err(capnp::Error::failed(
                    "expected explicit recipient IDs".into(),
                ));
            }
            users.insert(id.to_owned());
        }
        pry!(self.reserve());
        let sender = self.clone();
        Promise::from_future(async move {
            let delivered = sender
                .deliver_users(users.into_iter().collect(), &tag, Some((&title, &body)))
                .await
                .map_err(delivery_error)?;
            results.get().set_delivered(delivered);
            Ok(())
        })
    }

    fn dismiss(
        &mut self,
        params: user_notify_v1::DismissParams,
        _results: user_notify_v1::DismissResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let tag = pry!(pry!(p.get_tag()).to_str()).trim().to_owned();
        let recipient = pry!(pry!(p.get_recipient()).to_str()).to_owned();
        pry!(self.reserve());
        let sender = self.clone();
        Promise::from_future(async move {
            sender.deliver(&recipient, &tag, None).await.map_err(delivery_error)?;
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

    fn fixture() -> (Arc<Broker>, crate::users::UserRow, String) {
        let db = Db::memory().unwrap();
        let broker = Arc::new(darude_broker::Broker::new(db.clone()).unwrap());
        let alice = crate::users::create_user(&db, "alice", "A", "hunter2hunter2", false).unwrap();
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
        crate::owners::set_owner(&broker, "inst-owned", &alice.id, &["owner".into()]).unwrap();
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

        (broker, alice, cap_id)
    }

    #[tokio::test]
    async fn call_invitations_follow_live_grants_and_cannot_be_replayed() {
        use crate::incoming::{configure, consume, current, end, ring};
        let (broker, owner, cap) = fixture();
        let db = broker.db();
        let grain = "inst-owned";
        db.with(|c| {
            c.execute(
                "INSERT INTO launcher_devices(id,user_id,label,digest)
            VALUES('phone',?1,'Phone',X'01'),('tablet',?1,'Tablet',X'02')",
                [&owner.id],
            )
        })
        .unwrap();
        let users = std::collections::BTreeSet::from([owner.id.clone()]);
        let send = || {
            let id = uuid::Uuid::new_v4().to_string();
            ring(&db, grain, &cap, &id, "Bob", "edit", &users).unwrap();
            id
        };
        let read = |device| current(&broker, device, &owner.id, None).unwrap();
        send();
        assert!(configure(&broker, &owner.id, "phone", grain, true).unwrap());
        assert!(read("phone").is_none(), "no retroactive invitation");
        let call = send();
        let first = read("phone").unwrap();
        assert!(read("tablet").is_none());
        assert!(!consume(&db, "tablet", &owner.id, &first.event).unwrap());
        end(&db, "inst-orphan", &call, "").unwrap();
        assert_eq!(read("phone").unwrap().call, call);
        end(&db, grain, &call, &owner.id).unwrap();
        assert!(read("phone").is_none());
        send();
        assert!(configure(&broker, &owner.id, "phone", grain, false).unwrap());
        assert!(configure(&broker, &owner.id, "phone", grain, true).unwrap());
        assert!(read("phone").is_none());
        send();
        let expired = read("phone").unwrap();
        db.with(|c| c.execute("UPDATE ringing SET expires=0", [])).unwrap();
        assert!(read("phone").is_none());
        assert!(!consume(&db, "phone", &owner.id, &expired.event).unwrap());
        send();
        broker.sever(&cap, "stop calls").unwrap();
        assert!(read("phone").is_none());
    }

    #[test]
    fn private_multicast_and_guest_expiry_follow_current_access() {
        use crate::notifications::{candidates, eligible, set_enabled};
        use crate::share_links::{
            create_share_link, redeem_share_token, revoke_share_link, CreateShareLinkOpts,
        };
        let (broker, owner, _) = fixture();
        let db = broker.db();
        let id = "inst-owned";
        let guest = crate::users::create_anonymous_user(&db).unwrap();
        let session = crate::auth::create_session(&db, &guest.id, None).unwrap();
        let invite = || {
            let (token, _) = create_share_link(
                &broker,
                &CreateShareLinkOpts {
                    creator_user_id: owner.id.clone(),
                    instance_id: id.into(),
                    allow_anonymous: true,
                    permissions: vec!["read".into()],
                    ..Default::default()
                },
            )
            .unwrap();
            redeem_share_token(&broker, &token, &guest.id).unwrap();
            token
        };
        let recipients = |recipient| {
            let mut users = candidates(&broker, id, recipient).unwrap();
            users.retain(|user| eligible(&broker, user, id).unwrap());
            users
        };
        assert!(!set_enabled(&broker, &guest, &session.id, id, true).unwrap());
        let token = invite();
        assert!(recipients("").is_empty(), "owners must opt in too");
        assert!(recipients("*").is_empty());
        assert!(!set_enabled(&broker, &guest, "wrong-session", id, true).unwrap());
        assert!(set_enabled(&broker, &guest, &session.id, id, true).unwrap());
        assert!(recipients("").is_empty());
        assert_eq!(recipients("*"), std::slice::from_ref(&guest.id));
        assert!(set_enabled(&broker, &owner, "", id, true).unwrap());
        assert_eq!(recipients(""), std::slice::from_ref(&owner.id));
        assert_eq!(recipients(&guest.id), std::slice::from_ref(&guest.id));
        assert!(recipients("unrelated").is_empty());
        assert_eq!(recipients("*").len(), 2);
        assert!(set_enabled(&broker, &owner, "", id, false).unwrap());
        assert_eq!(recipients("*"), std::slice::from_ref(&guest.id));

        revoke_share_link(&broker, &token, "owner").unwrap();
        assert!(recipients("*").is_empty());
        invite();
        assert!(recipients(&guest.id).is_empty(), "a new grant needs new consent");
        assert!(set_enabled(&broker, &guest, &session.id, id, true).unwrap());
        db.with(|c| c.execute("UPDATE sessions SET expires_at = 0 WHERE id = ?1", [&session.id]))
            .unwrap();
        assert!(recipients("*").is_empty());
        assert!(recipients(&guest.id).is_empty());
    }

    // The full gate order over the capnp surface: severed check, empty
    // payload, owner resolution, rate limit — and the no-device happy
    // path (delivered = 0, not an error). vapid: None keeps the test
    // networkless: delivery short-circuits after every gate has run.
    #[tokio::test]
    async fn notify_gates_and_owner_resolution() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, _, cap_id) = fixture();
                let db = broker.db();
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

                let multi = |id: &str| {
                    let mut req = cap2.notify_users_request();
                    req.get().set_title("Team update");
                    req.get().init_recipients(1).set(0, id);
                    req.send().promise
                };
                assert!(multi("").await.is_err());
                assert!(multi("*").await.is_err());
                let r = multi("missing-user").await.unwrap();
                assert_eq!(r.get().unwrap().get_delivered(), 0);

                let ring = |call: &str, user: &str| {
                    let mut req = cap.incoming_call_request();
                    req.get().set_caller("Bob");
                    req.get().set_call_id(call);
                    req.get().init_recipients(1).set(0, user);
                    req.send().promise
                };
                let id = uuid::Uuid::new_v4().to_string();
                assert!(ring(&id, "*").await.is_err());
                assert!(ring("https://example.com", "alice").await.is_err());
                // Ordinary messages cannot use up the call budget.
                for _ in 0..RATE_MAX {
                    ring(&id, "alice").await.unwrap();
                }
                assert!(ring(&id, "alice").await.is_err());
                let mut cancel = cap.end_call_request();
                cancel.get().set_call_id(&id);
                cancel.send().promise.await.unwrap();

                // ...and severing beats everything, dismiss included.
                broker.sever(&cap_id, "test mute").unwrap();
                assert!(multi("missing-user").await.is_err());
                let e = notify(&cap, "after sever").await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("revoked"), "{e}");
                let dreq = cap2.dismiss_request();
                let e = dreq.send().promise.await.map(|_| ()).unwrap_err();
                assert!(e.to_string().contains("revoked"), "{e}");
            })
            .await;
    }
}
