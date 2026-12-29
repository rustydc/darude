// push — Web Push for the shell PWA, so the platform can reach the
// user's phone when something needs them (today: a powerbox consent
// request parking an agent, plus a user-triggered test ping).
//
// Three layers, top down:
//   - a watcher task on the shell EventBus: a `Powerbox` poke → list
//     pending consent requests → push to each request's grain OWNER
//     (the user who can actually resolve it);
//   - delivery: encrypt the payload per subscription and POST it to
//     the browser's push service, with a VAPID (RFC 8292) ES256 JWT
//     proving the sender; prune subscriptions the service says are
//     gone;
//   - crypto: RFC 8291 aes128gcm content encryption (ECDH P-256 →
//     HKDF-SHA256 → AES-128-GCM), RustCrypto stack so the RFC's
//     Appendix A vector runs verbatim in the unit tests.
//
// Trust note: the push service (FCM for Android Chrome) sees WHEN a
// message flows and to WHICH endpoint, never what's in it — payloads
// are encrypted to the browser's subscription key. The VAPID keypair
// is platform state next to the server salt (vapid_key.txt); the
// subscription endpoint URL is itself a capability (holding it lets
// you queue opaque messages), which is why rows live in the control DB
// and are pruned eagerly.

use darude_runtime::now_millis;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::state::AppState;
use anyhow::{anyhow, Result};
use darude_broker::Db;
pub use darude_web_push::{encrypt, Vapid, MAX_PLAINTEXT};
use rusqlite::params;

// ---------------------------------------------------------------------
// Subscription rows
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SubscriptionRow {
    pub id: String,
    pub user_id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

/// Upsert by endpoint: a browser re-subscribing (new permission, SW
/// update) replaces its old row, whoever owned it — the endpoint
/// identifies the browser, the session identifies the user.
pub fn add_subscription(
    db: &Db,
    user_id: &str,
    endpoint: &str,
    p256dh: &str,
    auth: &str,
    user_agent: &str,
) -> Result<()> {
    darude_web_push::validate_keys(p256dh, auth)?;
    if !endpoint.starts_with("https://") {
        return Err(anyhow!("endpoint: must be https"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    db.with(|c| {
        c.execute(
            "INSERT INTO push_subscriptions (id, user_id, endpoint, p256dh, auth, user_agent, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(endpoint) DO UPDATE SET
               user_id = excluded.user_id, p256dh = excluded.p256dh,
               auth = excluded.auth, user_agent = excluded.user_agent",
            params![id, user_id, endpoint, p256dh, auth, user_agent, now_millis()],
        )
    })?;
    Ok(())
}

/// Remove by endpoint, only if the caller owns the row. Returns whether
/// a row went away.
pub fn remove_subscription(db: &Db, user_id: &str, endpoint: &str) -> Result<bool> {
    let n = db.with(|c| {
        c.execute(
            "DELETE FROM push_subscriptions WHERE endpoint = ?1 AND user_id = ?2",
            params![endpoint, user_id],
        )
    })?;
    Ok(n > 0)
}

pub fn subscriptions_for_user(db: &Db, user_id: &str) -> Result<Vec<SubscriptionRow>> {
    db.with(|c| -> Result<Vec<SubscriptionRow>> {
        let mut stmt = c.prepare(
            "SELECT id, user_id, endpoint, p256dh, auth FROM push_subscriptions
             WHERE user_id = ?1 ORDER BY created_at",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok(SubscriptionRow {
                id: r.get(0)?,
                user_id: r.get(1)?,
                endpoint: r.get(2)?,
                p256dh: r.get(3)?,
                auth: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

fn prune_subscription(db: &Db, id: &str) {
    let _ = db.with(|c| c.execute("DELETE FROM push_subscriptions WHERE id = ?1", params![id]));
}

// ---------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------

/// Everything a delivery needs, shared by the routes and the watcher.
/// `vapid: None` means the keypair could not be loaded/created — push
/// is disabled but the shell still serves.
pub struct PushCtx {
    pub vapid: Option<Vapid>,
    pub client: reqwest::Client,
    /// VAPID `sub` claim — the operator contact, from the public host.
    pub contact: String,
}

impl PushCtx {
    pub fn init(state: &AppState) -> Self {
        Self::from_parts(&state.data_dir, &state.public_scheme, &state.public_host)
    }

    /// The pieces without an AppState — the supervisor's notify cap
    /// builds from its own copies of these.
    pub fn from_parts(data_dir: &Path, public_scheme: &str, public_host: &str) -> Self {
        let vapid = match Vapid::load_or_create(data_dir) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("push: vapid key unavailable, push disabled: {e:#}");
                None
            }
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("reqwest client");
        let contact = format!("{public_scheme}://{public_host}");
        Self { vapid, client, contact }
    }
}

/// One notification, JSON-encoded for the service worker.
#[derive(serde::Serialize)]
pub struct Notification<'a> {
    pub title: &'a str,
    pub body: &'a str,
    /// Shell path to open on tap (e.g. "/shell/access").
    pub url: &'a str,
    /// Coalescing key — same tag replaces, not stacks.
    pub tag: &'a str,
}

/// Push `note` to every subscription `user_id` holds. Subscriptions the
/// push service reports gone (404/410) are pruned. Returns how many
/// deliveries were accepted.
pub async fn send_to_user(
    ctx: &PushCtx,
    db: &Db,
    user_id: &str,
    note: &Notification<'_>,
) -> Result<usize> {
    send_payload_to_user(ctx, db, user_id, &serde_json::to_vec(note)?).await
}

/// The retraction half: tell every one of `user_id`'s devices to CLOSE
/// the notification carrying `tag` — the cross-device acknowledgement.
/// The service worker recognizes `kind: "dismiss"` and closes by tag
/// instead of showing anything. Silent pushes draw on a browser-side
/// quota, so callers should send these on real acknowledgement only.
pub async fn send_dismiss_to_user(
    ctx: &PushCtx,
    db: &Db,
    user_id: &str,
    tag: &str,
) -> Result<usize> {
    let payload = serde_json::to_vec(&serde_json::json!({ "kind": "dismiss", "tag": tag }))?;
    send_payload_to_user(ctx, db, user_id, &payload).await
}

/// Shared delivery loop for both message kinds.
async fn send_payload_to_user(
    ctx: &PushCtx,
    db: &Db,
    user_id: &str,
    payload: &[u8],
) -> Result<usize> {
    let Some(vapid) = &ctx.vapid else { return Ok(0) };
    let subs = subscriptions_for_user(db, user_id)?;
    let mut delivered = 0;
    for sub in subs {
        match send_one(ctx, vapid, &sub, payload).await {
            Ok(true) => delivered += 1,
            Ok(false) => {
                tracing::info!(endpoint = %sub.endpoint, "push: subscription gone, pruning");
                prune_subscription(db, &sub.id);
            }
            Err(e) => tracing::warn!(endpoint = %sub.endpoint, "push: delivery failed: {e:#}"),
        }
    }
    Ok(delivered)
}

/// Deliver one encrypted message. Ok(true) = accepted, Ok(false) = the
/// subscription no longer exists, Err = transient/other failure.
async fn send_one(
    ctx: &PushCtx,
    vapid: &Vapid,
    sub: &SubscriptionRow,
    payload: &[u8],
) -> Result<bool> {
    vapid.deliver(&ctx.client, &ctx.contact, &sub.endpoint, &sub.p256dh, &sub.auth, payload).await
}

// ---------------------------------------------------------------------
// Powerbox watcher
// ---------------------------------------------------------------------

/// What one consent-queue poke should do, computed purely so it's
/// testable: which entries are NEW (ping their owner) and which
/// owners just went from having pending entries to having none
/// (dismiss their card everywhere). Entries are (id, owner, label)
/// triples; all of a queue's pings share one tag, so the card is
/// dismissed only when the QUEUE is empty for that owner — a single
/// resolution with more pending just leaves the (replaced) card
/// standing. Shared by the powerbox watcher and the egress-approval
/// watcher, which are the same shape.
fn queue_delta(
    seen: &std::collections::HashSet<String>,
    prev_owners: &std::collections::HashSet<String>,
    pending: &[(String, String, String)],
) -> (Vec<(String, String, String)>, Vec<String>) {
    let owners_now: std::collections::HashSet<String> =
        pending.iter().map(|(_, o, _)| o.clone()).collect();
    let new: Vec<(String, String, String)> =
        pending.iter().filter(|(id, _, _)| !seen.contains(id)).cloned().collect();
    let cleared: Vec<String> =
        prev_owners.iter().filter(|o| !owners_now.contains(*o)).cloned().collect();
    (new, cleared)
}

/// Follow the shell EventBus and push on every NEW pending powerbox
/// request — the "an agent is parked on your consent" ping — and
/// retract the card once an owner's queue empties (resolved anywhere,
/// dismissed everywhere). Level-triggered like the bus itself: each
/// poke re-lists pending requests and diffs against what was already
/// notified. Seeded with the already-pending ids so a platformd
/// restart doesn't re-ping (requests can only be filed while platformd
/// is up, so nothing is missed by seeding).
pub async fn watch_powerbox(state: AppState, ctx: Arc<PushCtx>) {
    use crate::events::BusEvent;
    let initial = pending_requests(&state.db).unwrap_or_default();
    let mut seen: std::collections::HashSet<String> =
        initial.iter().map(|(id, _, _)| id.clone()).collect();
    let mut prev_owners: std::collections::HashSet<String> =
        initial.iter().map(|(_, o, _)| o.clone()).collect();
    let mut rx = state.events.subscribe();
    loop {
        match rx.recv().await {
            Ok(BusEvent::Powerbox) => {}
            // Lag just means missed pokes; the next listing catches up.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            Ok(_) => continue,
        }
        let pending = match pending_requests(&state.db) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("push: listing powerbox requests: {e:#}");
                continue;
            }
        };
        let (new, cleared) = queue_delta(&seen, &prev_owners, &pending);
        seen = pending.iter().map(|(id, _, _)| id.clone()).collect();
        prev_owners = pending.iter().map(|(_, o, _)| o.clone()).collect();
        for (_, owner, interface) in new {
            let title = "Capability request";
            let body = format!("A grain is asking for {interface} — open the shell to decide.");
            let note = Notification { title, body: &body, url: "/shell/access", tag: "powerbox" };
            if let Err(e) = send_to_user(&ctx, &state.db, &owner, &note).await {
                tracing::warn!("push: powerbox ping: {e:#}");
            }
        }
        for owner in cleared {
            if let Err(e) = send_dismiss_to_user(&ctx, &state.db, &owner, "powerbox").await {
                tracing::warn!("push: powerbox dismiss: {e:#}");
            }
        }
    }
}

/// Pending requests as (request_id, owner_user_id, interface) — the
/// owner is who the shell's consent queue shows the request to.
fn pending_requests(db: &Db) -> Result<Vec<(String, String, String)>> {
    db.with(|c| -> Result<Vec<(String, String, String)>> {
        let mut stmt = c.prepare(
            "SELECT r.id, io.user_id, r.interface
               FROM powerbox_requests r
               JOIN instance_owners io ON io.instance_id = r.instance_id
              WHERE r.status = 'pending'",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
}

// ---------------------------------------------------------------------
// Egress-approval watcher
// ---------------------------------------------------------------------

/// Follow the shell EventBus and push on every NEW pending egress
/// domain — "your grain wants to reach a new host" — and retract the
/// card once an owner's approval queue empties. Same level-triggered
/// diff discipline as the powerbox watcher (shared `queue_delta`),
/// seeded so a platformd restart doesn't re-ping prompts already
/// standing.
pub async fn watch_egress(state: AppState, ctx: Arc<PushCtx>) {
    use crate::events::BusEvent;
    let initial = pending_egress(&state.db).unwrap_or_default();
    let mut seen: std::collections::HashSet<String> =
        initial.iter().map(|(id, _, _)| id.clone()).collect();
    let mut prev_owners: std::collections::HashSet<String> =
        initial.iter().map(|(_, o, _)| o.clone()).collect();
    let mut rx = state.events.subscribe();
    loop {
        match rx.recv().await {
            Ok(BusEvent::Egress) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            Ok(_) => continue,
        }
        let pending = match pending_egress(&state.db) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("push: listing pending egress domains: {e:#}");
                continue;
            }
        };
        let (new, cleared) = queue_delta(&seen, &prev_owners, &pending);
        seen = pending.iter().map(|(id, _, _)| id.clone()).collect();
        prev_owners = pending.iter().map(|(_, o, _)| o.clone()).collect();
        for (_, owner, label) in new {
            let title = "Egress approval";
            let body = format!("{label} — open the shell to allow or block it.");
            let note = Notification { title, body: &body, url: "/shell/access", tag: "egress" };
            if let Err(e) = send_to_user(&ctx, &state.db, &owner, &note).await {
                tracing::warn!("push: egress ping: {e:#}");
            }
        }
        for owner in cleared {
            if let Err(e) = send_dismiss_to_user(&ctx, &state.db, &owner, "egress").await {
                tracing::warn!("push: egress dismiss: {e:#}");
            }
        }
    }
}

/// Pending egress domains as (instance|host key, owner_user_id,
/// human label). Only instances currently in prompt mode — flipping a
/// grain back to auto retires its prompts (broker::list_pending_egress
/// applies the same filter for the API view).
fn pending_egress(db: &Db) -> Result<Vec<(String, String, String)>> {
    db.with(|c| -> Result<Vec<(String, String, String)>> {
        let mut stmt = c.prepare(
            "SELECT d.instance_id, d.host, io.user_id, ai.name
               FROM egress_domains d
               JOIN egress_modes m ON m.instance_id = d.instance_id AND m.mode = 'prompt'
               JOIN instance_owners io ON io.instance_id = d.instance_id
               LEFT JOIN app_instances ai ON ai.id = d.instance_id
              WHERE d.pending_at IS NOT NULL
                AND d.approved_at IS NULL
                AND d.blocked_at IS NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let instance_id: String = r.get(0)?;
                let host: String = r.get(1)?;
                let owner: String = r.get(2)?;
                let name: Option<String> = r.get(3)?;
                Ok((
                    format!("{instance_id}|{host}"),
                    owner,
                    format!("{} wants to reach {host}", name.unwrap_or(instance_id)),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
}

// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // The powerbox poke diff: new requests ping, an owner's queue
    // emptying dismisses, a partial resolution does neither.
    #[test]
    fn queue_delta_pings_new_and_dismisses_emptied_owners() {
        use std::collections::HashSet;
        let req =
            |id: &str, owner: &str| (id.to_string(), owner.to_string(), "web.fetch.v1".to_string());
        let seen: HashSet<String> = ["r1".into(), "r2".into()].into();
        let prev: HashSet<String> = ["alice".into(), "bob".into()].into();

        // Bob's r1 was resolved (his queue empties), Alice still has
        // r2 pending, and Carol files a brand-new r3.
        let pending = vec![req("r2", "alice"), req("r3", "carol")];
        let (new, cleared) = queue_delta(&seen, &prev, &pending);
        assert_eq!(new, vec![req("r3", "carol")], "only the unseen request pings");
        assert_eq!(cleared, vec!["bob".to_string()], "only the emptied owner dismisses");

        // Nothing pending at all: no pings, both prior owners clear.
        let (new, mut cleared) = queue_delta(&seen, &prev, &[]);
        assert!(new.is_empty());
        cleared.sort();
        assert_eq!(cleared, vec!["alice".to_string(), "bob".to_string()]);
    }

    // Subscription rows: validation, upsert-by-endpoint, owner-scoped
    // removal.
    #[test]
    fn subscriptions_validate_upsert_and_remove() {
        let db = Db::memory().unwrap();
        // Two users (objects row first — users.id references objects).
        for (id, handle) in [("u1", "alice"), ("u2", "bob")] {
            db.with(|c| {
                c.execute(
                    "INSERT INTO objects (id, type, created_at) VALUES (?1, 'user', 0)",
                    params![id],
                )?;
                c.execute(
                    "INSERT INTO users (id, handle, display_name, created_at)
                     VALUES (?1, ?2, ?2, 0)",
                    params![id, handle],
                )
            })
            .unwrap();
        }
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let p256dh = Vapid::load_or_create(&dir).unwrap().public_key_b64();
        std::fs::remove_dir_all(dir).unwrap();
        let auth = B64.encode([9u8; 16]);
        let ep = "https://fcm.googleapis.com/fcm/send/tok";

        // Junk is rejected.
        assert!(add_subscription(&db, "u1", "http://evil", &p256dh, &auth, "").is_err());
        assert!(add_subscription(&db, "u1", ep, "notbase64!!", &auth, "").is_err());
        assert!(add_subscription(&db, "u1", ep, &p256dh, &B64.encode([1u8; 4]), "").is_err());

        add_subscription(&db, "u1", ep, &p256dh, &auth, "android").unwrap();
        assert_eq!(subscriptions_for_user(&db, "u1").unwrap().len(), 1);

        // Same endpoint re-subscribed by another session (now bob's
        // browser): the row moves, not duplicates.
        add_subscription(&db, "u2", ep, &p256dh, &auth, "android").unwrap();
        assert!(subscriptions_for_user(&db, "u1").unwrap().is_empty());
        assert_eq!(subscriptions_for_user(&db, "u2").unwrap().len(), 1);

        // Removal is owner-scoped.
        assert!(!remove_subscription(&db, "u1", ep).unwrap());
        assert!(remove_subscription(&db, "u2", ep).unwrap());
        assert!(subscriptions_for_user(&db, "u2").unwrap().is_empty());
    }
}
