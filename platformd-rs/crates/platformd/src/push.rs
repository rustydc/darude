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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use crate::state::AppState;
use darude_broker::Db;
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use rusqlite::params;
use sha2::Sha256;

// ---------------------------------------------------------------------
// RFC 8291 content encryption
// ---------------------------------------------------------------------

/// One aes128gcm record must hold the whole payload (we never split):
/// 4096-byte record = plaintext + 1 delimiter + 16 tag.
const RECORD_SIZE: u32 = 4096;
pub const MAX_PLAINTEXT: usize = (RECORD_SIZE as usize) - 17;

/// Encrypt `plaintext` to a subscription's keys per RFC 8291: a fresh
/// ephemeral ECDH keypair + salt per message. `ua_public` is the
/// browser's uncompressed P-256 point (65 bytes), `auth_secret` its
/// 16-byte auth secret; the result is the complete aes128gcm body.
pub fn encrypt(ua_public: &[u8], auth_secret: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut salt = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut salt);
    let as_secret = SecretKey::random(&mut rand::rngs::OsRng);
    encrypt_with(&as_secret, &salt, ua_public, auth_secret, plaintext)
}

/// Deterministic core (the RFC Appendix A vector injects key + salt).
fn encrypt_with(
    as_secret: &SecretKey,
    salt: &[u8; 16],
    ua_public: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    if plaintext.len() > MAX_PLAINTEXT {
        return Err(anyhow!("push payload {} bytes exceeds {MAX_PLAINTEXT}", plaintext.len()));
    }
    let ua_pub = PublicKey::from_sec1_bytes(ua_public).context("subscription p256dh key")?;
    let as_public = as_secret.public_key().to_encoded_point(false);
    let as_public = as_public.as_bytes(); // 65-byte uncompressed point

    // ecdh_secret, then IKM = HKDF(salt: auth_secret, ecdh) expanded
    // with "WebPush: info" || 0x00 || ua_public || as_public.
    let shared = p256::ecdh::diffie_hellman(as_secret.to_nonzero_scalar(), ua_pub.as_affine());
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(auth_secret), shared.raw_secret_bytes())
        .expand(&key_info, &mut ikm)
        .map_err(|e| anyhow!("hkdf ikm: {e}"))?;

    // CEK + nonce from the message salt (RFC 8188).
    let hk = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut cek = [0u8; 16];
    hk.expand(b"Content-Encoding: aes128gcm\x00", &mut cek)
        .map_err(|e| anyhow!("hkdf cek: {e}"))?;
    let mut nonce = [0u8; 12];
    hk.expand(b"Content-Encoding: nonce\x00", &mut nonce)
        .map_err(|e| anyhow!("hkdf nonce: {e}"))?;

    // Header (salt || rs || idlen || keyid=as_public), then the single
    // record: AES-128-GCM over plaintext || 0x02 (last-record pad
    // delimiter), tag appended.
    let mut out = Vec::with_capacity(16 + 4 + 1 + 65 + plaintext.len() + 17);
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(as_public);
    let mut record = Vec::with_capacity(plaintext.len() + 1);
    record.extend_from_slice(plaintext);
    record.push(0x02);
    let cipher = Aes128Gcm::new_from_slice(&cek).expect("cek is 16 bytes");
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), record.as_slice())
        .map_err(|e| anyhow!("aes-gcm: {e}"))?;
    out.extend_from_slice(&ct);
    Ok(out)
}

// ---------------------------------------------------------------------
// VAPID (RFC 8292)
// ---------------------------------------------------------------------

/// The platform's VAPID identity: one P-256 keypair, created on first
/// use and persisted next to the server salt. The public key is what
/// the browser pins at subscribe time (applicationServerKey); the JWT
/// proves each delivery came from the same key.
pub struct Vapid {
    secret: SecretKey,
}

impl Vapid {
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        let p = data_dir.join("vapid_key.txt");
        if p.exists() {
            let b64 = std::fs::read_to_string(&p)?;
            let bytes = B64.decode(b64.trim()).context("vapid_key.txt: bad base64")?;
            let secret = SecretKey::from_slice(&bytes).context("vapid_key.txt: bad key")?;
            return Ok(Self { secret });
        }
        let secret = SecretKey::random(&mut rand::rngs::OsRng);
        std::fs::write(&p, B64.encode(secret.to_bytes()))?;
        Ok(Self { secret })
    }

    /// Uncompressed public point, base64url — the applicationServerKey
    /// the client passes to pushManager.subscribe().
    pub fn public_key_b64(&self) -> String {
        B64.encode(self.secret.public_key().to_encoded_point(false).as_bytes())
    }

    /// The Authorization header for one delivery: a 12h ES256 JWT bound
    /// to the push service's origin, plus the sender key.
    /// `sub` is the operator contact (e.g. "https://darude.example").
    pub fn authorization(&self, endpoint: &str, sub: &str) -> Result<String> {
        let url = url::Url::parse(endpoint).context("push endpoint")?;
        let aud = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        let exp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 12 * 3600;
        let jwt = self.jwt(&aud, sub, exp);
        Ok(format!("vapid t={jwt}, k={}", self.public_key_b64()))
    }

    fn jwt(&self, aud: &str, sub: &str, exp: u64) -> String {
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = B64.encode(
            serde_json::json!({ "aud": aud, "exp": exp, "sub": sub }).to_string(),
        );
        let signing_input = format!("{header}.{claims}");
        let sig: Signature = SigningKey::from(&self.secret).sign(signing_input.as_bytes());
        format!("{signing_input}.{}", B64.encode(sig.to_bytes()))
    }
}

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
    // Reject junk early: keys must decode and have the P-256/auth shapes.
    let pk = B64.decode(p256dh).context("p256dh: bad base64url")?;
    if pk.len() != 65 || pk[0] != 0x04 {
        return Err(anyhow!("p256dh: expected a 65-byte uncompressed P-256 point"));
    }
    if B64.decode(auth).context("auth: bad base64url")?.len() != 16 {
        return Err(anyhow!("auth: expected 16 bytes"));
    }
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
    /// Shell path to open on tap (e.g. "/shell/powerbox").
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
    let ua_public = B64.decode(&sub.p256dh).context("stored p256dh")?;
    let auth_secret = B64.decode(&sub.auth).context("stored auth")?;
    let body = encrypt(&ua_public, &auth_secret, payload)?;
    let authz = vapid.authorization(&sub.endpoint, &ctx.contact)?;
    let resp = ctx
        .client
        .post(&sub.endpoint)
        .header("authorization", authz)
        .header("content-encoding", "aes128gcm")
        .header("content-type", "application/octet-stream")
        .header("ttl", "86400")
        .header("urgency", "high")
        .body(body)
        .send()
        .await?;
    match resp.status().as_u16() {
        200..=299 => Ok(true),
        404 | 410 => Ok(false),
        s => Err(anyhow!("push service returned {s}")),
    }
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
            let note =
                Notification { title, body: &body, url: "/shell/powerbox", tag: "powerbox" };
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
            let note = Notification { title, body: &body, url: "/shell/instances", tag: "egress" };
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

    // The complete RFC 8291 Appendix A vector: fixed AS key + salt in,
    // byte-exact message out. This pins the whole pipeline — ECDH,
    // both HKDF stages, the aes128gcm header, padding, and AES-GCM.
    #[test]
    fn rfc8291_appendix_a_vector() {
        let ua_public = B64
            .decode("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4")
            .unwrap();
        let auth_secret = B64.decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let salt: [u8; 16] =
            B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
        let as_secret = SecretKey::from_slice(
            &B64.decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap(),
        )
        .unwrap();
        // Sanity: the fixed key derives the vector's public point.
        assert_eq!(
            B64.encode(as_secret.public_key().to_encoded_point(false).as_bytes()),
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
        );
        let plaintext = B64.decode("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24").unwrap();
        let msg = encrypt_with(&as_secret, &salt, &ua_public, &auth_secret, &plaintext).unwrap();
        assert_eq!(
            B64.encode(&msg),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn encrypt_rejects_oversized_payload() {
        let ua = SecretKey::random(&mut rand::rngs::OsRng);
        let ua_pub = ua.public_key().to_encoded_point(false);
        let auth = [7u8; 16];
        assert!(encrypt(ua_pub.as_bytes(), &auth, &vec![0u8; MAX_PLAINTEXT]).is_ok());
        assert!(encrypt(ua_pub.as_bytes(), &auth, &vec![0u8; MAX_PLAINTEXT + 1]).is_err());
    }

    // A message encrypted with the public API decrypts with the
    // browser-side half of RFC 8291 — the round-trip a real
    // subscription performs.
    #[test]
    fn encrypt_roundtrips_against_ua_keys() {
        let ua_secret = SecretKey::random(&mut rand::rngs::OsRng);
        let ua_public_pt = ua_secret.public_key().to_encoded_point(false);
        let ua_public = ua_public_pt.as_bytes();
        let auth_secret = [42u8; 16];
        let plaintext = br#"{"title":"hi","body":"there"}"#;
        let msg = encrypt(ua_public, &auth_secret, plaintext).unwrap();

        // UA side: parse header, re-derive, decrypt.
        let salt = &msg[..16];
        let rs = u32::from_be_bytes(msg[16..20].try_into().unwrap());
        assert_eq!(rs, RECORD_SIZE);
        let idlen = msg[20] as usize;
        assert_eq!(idlen, 65);
        let as_public = &msg[21..21 + idlen];
        let ct = &msg[21 + idlen..];
        let as_pub = PublicKey::from_sec1_bytes(as_public).unwrap();
        let shared =
            p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), as_pub.as_affine());
        let mut key_info = Vec::new();
        key_info.extend_from_slice(b"WebPush: info\x00");
        key_info.extend_from_slice(ua_public);
        key_info.extend_from_slice(as_public);
        let mut ikm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&auth_secret), shared.raw_secret_bytes())
            .expand(&key_info, &mut ikm)
            .unwrap();
        let hk = Hkdf::<Sha256>::new(Some(salt), &ikm);
        let mut cek = [0u8; 16];
        hk.expand(b"Content-Encoding: aes128gcm\x00", &mut cek).unwrap();
        let mut nonce = [0u8; 12];
        hk.expand(b"Content-Encoding: nonce\x00", &mut nonce).unwrap();
        let cipher = Aes128Gcm::new_from_slice(&cek).unwrap();
        let mut record = cipher.decrypt(Nonce::from_slice(&nonce), ct).unwrap();
        assert_eq!(record.pop(), Some(0x02), "last-record delimiter");
        assert_eq!(record, plaintext);
    }

    // VAPID: key persists across loads, and the JWT verifies against
    // the advertised public key with the right claims.
    #[test]
    fn vapid_persists_and_jwt_verifies() {
        use p256::ecdsa::signature::Verifier;
        use p256::ecdsa::VerifyingKey;

        let dir = std::env::temp_dir().join(format!("vapid-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let v1 = Vapid::load_or_create(&dir).unwrap();
        let v2 = Vapid::load_or_create(&dir).unwrap();
        assert_eq!(v1.public_key_b64(), v2.public_key_b64(), "key persists");

        let authz =
            v1.authorization("https://fcm.googleapis.com/fcm/send/abc123", "https://darude.example")
                .unwrap();
        let t = authz
            .strip_prefix("vapid t=")
            .and_then(|r| r.split_once(", k="))
            .expect("vapid t=..., k=... shape");
        assert_eq!(t.1, v1.public_key_b64());
        let jwt = t.0;
        let (signing_input, sig_b64) = jwt.rsplit_once('.').unwrap();
        let sig = Signature::from_slice(&B64.decode(sig_b64).unwrap()).unwrap();
        let pk_bytes = B64.decode(v1.public_key_b64()).unwrap();
        let vk = VerifyingKey::from_sec1_bytes(&pk_bytes).unwrap();
        vk.verify(signing_input.as_bytes(), &sig).expect("ES256 signature verifies");

        let claims_b64 = signing_input.split('.').nth(1).unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&B64.decode(claims_b64).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["sub"], "https://darude.example");
        assert!(claims["exp"].as_u64().unwrap() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The powerbox poke diff: new requests ping, an owner's queue
    // emptying dismisses, a partial resolution does neither.
    #[test]
    fn queue_delta_pings_new_and_dismisses_emptied_owners() {
        use std::collections::HashSet;
        let req = |id: &str, owner: &str| (id.to_string(), owner.to_string(), "web.fetch.v1".to_string());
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
        let ua = SecretKey::random(&mut rand::rngs::OsRng);
        let p256dh = B64.encode(ua.public_key().to_encoded_point(false).as_bytes());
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
