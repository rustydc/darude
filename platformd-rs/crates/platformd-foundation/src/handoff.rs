// Per-grain cookie + /_handoff dance — direct port of the same dance
// in packages/platformd/src/server.ts.
//
// The shell sets a session cookie on the shell host (e.g. localhost).
// Browser-correctness forbids that cookie from reaching a grain
// subdomain (basic-chat-XXX.localhost). To bridge, the grain bounces
// unauth'd requests to /_handoff on the shell, which (with the shell
// session in hand) mints a short-lived signed token and redirects to
// the grain's /_handoff_redeem. That endpoint validates the token,
// sets a *grain-scoped* cookie, and forwards to the original path.
//
// Tokens + grain cookies are both HMAC-signed payloads keyed by the
// server_salt — short-lived, transparent (no DB row), revocation is
// purely via the broker (checkAppAccess on every grain request).
//
// NOT single-use. Validation is pure HMAC + `exp` with no server-side
// nonce/consumption record, so a handoff token is REPLAYABLE for its full
// HANDOFF_TTL_MS window, and it travels in the redeem URL's query string
// (browser history, Referer on any subresource the grain loads, proxy
// logs). The mitigations are the short TTL and that a replay only re-mints
// the same grain-scoped cookie the holder already obtained — it grants no
// authority the broker wouldn't grant on the next request anyway. Making it
// truly one-shot would need a redeemed-nonce table; keep the TTL tight
// until then.

use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const GRAIN_COOKIE_NAME: &str = "darude_grain";
const HANDOFF_TTL_MS: i64 = 60 * 1000; // 60s — token lifetime
const GRAIN_COOKIE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffPayload {
    pub user_id: String,
    pub grain_id: String,
    pub exp: i64,
    /// Optional display-tag — populated when a share-link redemption
    /// flows through /shared/<token>. Persisted into the grain cookie
    /// so subsequent requests on the grain subdomain emit the
    /// X-Darude-Share-Tag header.
    #[serde(default)]
    pub tag: Option<String>,
}

pub fn mint_handoff_token(salt: &str, user_id: &str, grain_id: &str) -> String {
    mint_handoff_token_tagged(salt, user_id, grain_id, None)
}

pub fn mint_handoff_token_tagged(
    salt: &str,
    user_id: &str,
    grain_id: &str,
    tag: Option<&str>,
) -> String {
    let payload = HandoffPayload {
        user_id: user_id.into(),
        grain_id: grain_id.into(),
        exp: crate::auth::wall_clock_millis() + HANDOFF_TTL_MS,
        tag: tag.map(|s| s.to_string()),
    };
    sign(salt, b"darude-handoff-v1", &payload)
}

pub fn verify_handoff_token(salt: &str, token: &str) -> Option<HandoffPayload> {
    verify::<HandoffPayload>(salt, b"darude-handoff-v1", token)
        .filter(|p| p.exp > crate::auth::wall_clock_millis())
}

pub fn mint_grain_cookie(salt: &str, user_id: &str, grain_id: &str) -> String {
    mint_grain_cookie_tagged(salt, user_id, grain_id, None)
}

pub fn mint_grain_cookie_tagged(
    salt: &str,
    user_id: &str,
    grain_id: &str,
    tag: Option<&str>,
) -> String {
    let payload = HandoffPayload {
        user_id: user_id.into(),
        grain_id: grain_id.into(),
        exp: crate::auth::wall_clock_millis() + GRAIN_COOKIE_TTL_MS,
        tag: tag.map(|s| s.to_string()),
    };
    sign(salt, b"darude-grain-cookie-v1", &payload)
}

pub fn verify_grain_cookie(salt: &str, cookie: &str) -> Option<HandoffPayload> {
    verify::<HandoffPayload>(salt, b"darude-grain-cookie-v1", cookie)
        .filter(|p| p.exp > crate::auth::wall_clock_millis())
}

fn sign<T: Serialize>(salt: &str, context: &[u8], payload: &T) -> String {
    let json = serde_json::to_vec(payload).expect("serialize payload");
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&json);
    let mac = hmac_sign(salt, context, b64.as_bytes());
    format!("{}.{}", b64, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac))
}

fn verify<T: for<'de> Deserialize<'de>>(salt: &str, context: &[u8], token: &str) -> Option<T> {
    let (body, sig_b64) = token.split_once('.')?;
    let expected = hmac_sign(salt, context, body.as_bytes());
    let actual = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(sig_b64)
        .ok()?;
    if actual.len() != expected.len() {
        return None;
    }
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return None;
    }
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .ok()?;
    serde_json::from_slice::<T>(&json).ok()
}

fn hmac_sign(salt: &str, context: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(salt.as_bytes()).expect("hmac key");
    mac.update(context);
    mac.update(b"\0");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_roundtrip() {
        let tok = mint_handoff_token("salt", "u1", "g1");
        let p = verify_handoff_token("salt", &tok).unwrap();
        assert_eq!(p.user_id, "u1");
        assert_eq!(p.grain_id, "g1");
        assert!(verify_handoff_token("other-salt", &tok).is_none());
    }

    #[test]
    fn tampered_token_rejected() {
        let tok = mint_handoff_token("salt", "u1", "g1");
        let mut chars: Vec<char> = tok.chars().collect();
        chars[0] = if chars[0] == 'a' { 'b' } else { 'a' };
        let bad: String = chars.into_iter().collect();
        assert!(verify_handoff_token("salt", &bad).is_none());
    }

    #[test]
    fn grain_cookie_roundtrip() {
        let c = mint_grain_cookie("salt", "u1", "g1");
        let p = verify_grain_cookie("salt", &c).unwrap();
        assert_eq!(p.grain_id, "g1");
    }
}
