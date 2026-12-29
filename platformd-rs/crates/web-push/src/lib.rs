//! RFC 8291 encryption, VAPID identity and Web Push transport shared by
//! Darude and standalone apps. Callers authenticate users and own subscription storage.
use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::elliptic_curve::Generate;
use p256::{PublicKey, SecretKey};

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
    let as_secret = SecretKey::generate();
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
    let as_public = as_secret.public_key().to_sec1_point(false);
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
        let secret = SecretKey::generate();
        std::fs::write(&p, B64.encode(secret.to_bytes()))?;
        Ok(Self { secret })
    }

    /// Uncompressed public point, base64url — the applicationServerKey
    /// the client passes to pushManager.subscribe().
    pub fn public_key_b64(&self) -> String {
        B64.encode(self.secret.public_key().to_sec1_point(false).as_bytes())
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
        let claims =
            B64.encode(serde_json::json!({ "aud": aud, "exp": exp, "sub": sub }).to_string());
        let signing_input = format!("{header}.{claims}");
        let sig: Signature = SigningKey::from(&self.secret).sign(signing_input.as_bytes());
        format!("{signing_input}.{}", B64.encode(sig.to_bytes()))
    }
}

/// Validate a browser subscription before persisting it.
pub fn validate_keys(p256dh: &str, auth: &str) -> Result<()> {
    let pk = B64.decode(p256dh).context("p256dh: bad base64url")?;
    if pk.len() != 65 || PublicKey::from_sec1_bytes(&pk).is_err() {
        return Err(anyhow!("p256dh: expected an uncompressed P-256 point"));
    }
    if B64.decode(auth).context("auth: bad base64url")?.len() != 16 {
        return Err(anyhow!("auth: expected 16 bytes"));
    }
    Ok(())
}

impl Vapid {
    /// Accepted = true, expired (404/410) = false. Other errors are transient.
    pub async fn deliver(
        &self,
        client: &reqwest::Client,
        contact: &str,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
        payload: &[u8],
    ) -> Result<bool> {
        let ua_public = B64.decode(p256dh).context("stored p256dh")?;
        let auth_secret = B64.decode(auth).context("stored auth")?;
        let body = encrypt(&ua_public, &auth_secret, payload)?;
        let authz = self.authorization(endpoint, contact)?;
        let resp = client
            .post(endpoint)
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
}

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
        let salt: [u8; 16] = B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
        let as_secret = SecretKey::from_slice(
            &B64.decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap(),
        )
        .unwrap();
        // Sanity: the fixed key derives the vector's public point.
        assert_eq!(
            B64.encode(as_secret.public_key().to_sec1_point(false).as_bytes()),
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
        );
        let plaintext =
            B64.decode("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24").unwrap();
        let msg = encrypt_with(&as_secret, &salt, &ua_public, &auth_secret, &plaintext).unwrap();
        assert_eq!(
            B64.encode(&msg),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn encrypt_rejects_oversized_payload() {
        let ua = SecretKey::generate();
        let ua_pub = ua.public_key().to_sec1_point(false);
        let auth = [7u8; 16];
        assert!(encrypt(ua_pub.as_bytes(), &auth, &vec![0u8; MAX_PLAINTEXT]).is_ok());
        assert!(encrypt(ua_pub.as_bytes(), &auth, &vec![0u8; MAX_PLAINTEXT + 1]).is_err());
    }

    // A message encrypted with the public API decrypts with the
    // browser-side half of RFC 8291 — the round-trip a real
    // subscription performs.
    #[test]
    fn encrypt_roundtrips_against_ua_keys() {
        let ua_secret = SecretKey::generate();
        let ua_public_pt = ua_secret.public_key().to_sec1_point(false);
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
        let shared = p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), as_pub.as_affine());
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

        let authz = v1
            .authorization("https://fcm.googleapis.com/fcm/send/abc123", "https://darude.example")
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
}
