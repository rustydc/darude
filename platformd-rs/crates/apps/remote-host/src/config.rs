// config — the grain's private connection state: where the host is, who
// we log in as, the SSH keypair, and the pinned host key.
//
// Everything here lives in the grain's state dir and NEVER crosses the
// membrane (docs/user-keys.md, docs/remote-host.md). The private key in
// particular is minted in-grain on first boot and is the one secret the
// platform, the browser, and even the owner never see — enrollment hands
// out only the *public* key.
//
// This module is deliberately capnp-free and I/O-narrow (a state dir in,
// files out) so the credential lifecycle is unit-testable on its own.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};

/// Files under the state dir. The private key is `0600`-shaped by living
/// only here; the others are non-secret.
const HOST_FILE: &str = "rh_host";
const PORT_FILE: &str = "rh_port";
const USER_FILE: &str = "rh_user";
const AUTH_FILE: &str = "rh_auth"; // "key" | "password"
const PASSWORD_FILE: &str = "rh_password";
const PRIVKEY_FILE: &str = "rh_id_ed25519";
const HOSTKEY_FILE: &str = "rh_known_host"; // the pinned host key (TOFU)

/// How we authenticate to the remote sshd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    /// The in-grain keypair (the good path — nothing to paste, the
    /// secret never existed outside the grain).
    Key,
    /// A stored password (supported, discouraged — see the config UI).
    Password,
}

impl AuthMode {
    fn as_str(self) -> &'static str {
        match self {
            AuthMode::Key => "key",
            AuthMode::Password => "password",
        }
    }
    fn parse(s: &str) -> AuthMode {
        match s.trim() {
            "password" => AuthMode::Password,
            _ => AuthMode::Key,
        }
    }
}

/// The connection target + auth selection, minus the secrets (which are
/// read on demand so they never sit in a long-lived struct). `host`
/// empty means "not configured yet".
#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMode,
}

impl Config {
    pub fn configured(&self) -> bool {
        !self.host.trim().is_empty() && !self.user.trim().is_empty()
    }
}

/// The grain's state directory (`$DARUDE_STATE_DIR`, else a temp dir for
/// tests/dev).
pub fn state_dir() -> PathBuf {
    std::env::var("DARUDE_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("darude-remote-host"))
}

fn read_trimmed(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Load the persisted connection config. Absent files read as empty, so
/// a fresh grain returns an unconfigured Config.
pub fn load(dir: &Path) -> Config {
    let port = read_trimmed(dir, PORT_FILE).parse().unwrap_or(22);
    Config {
        host: read_trimmed(dir, HOST_FILE),
        port: if port == 0 { 22 } else { port },
        user: read_trimmed(dir, USER_FILE),
        auth: AuthMode::parse(&read_trimmed(dir, AUTH_FILE)),
    }
}

/// Persist the connection config (not the secrets — the private key is
/// minted separately; a password is stored via `save_password`).
pub fn save(dir: &Path, host: &str, port: u16, user: &str, auth: AuthMode) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    std::fs::write(dir.join(HOST_FILE), host.trim())?;
    std::fs::write(dir.join(PORT_FILE), port.to_string())?;
    std::fs::write(dir.join(USER_FILE), user.trim())?;
    std::fs::write(dir.join(AUTH_FILE), auth.as_str())?;
    Ok(())
}

pub fn save_password(dir: &Path, password: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(PASSWORD_FILE), password)?;
    Ok(())
}

pub fn load_password(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(PASSWORD_FILE)).unwrap_or_default()
}

// --- The in-grain keypair ------------------------------------------------

/// Load the grain's private key, minting a fresh ed25519 keypair on
/// first call and persisting it. The returned key is the SSH client
/// identity; only its public half is ever shown (see `public_openssh`).
///
/// The mint-on-first-use shape is the whole security argument: the
/// secret is born inside the grain, written once to private state, and
/// never handed to the platform, the browser, or the owner. Enrollment
/// is "append the public key on the host", performed by someone who
/// already has access — the correct direction for the trust bootstrap.
pub fn load_or_mint_key(dir: &Path) -> Result<PrivateKey> {
    let path = dir.join(PRIVKEY_FILE);
    if let Ok(pem) = std::fs::read_to_string(&path) {
        if let Ok(k) = PrivateKey::from_openssh(&pem) {
            return Ok(k);
        }
        // A corrupt key file is a hard error, not a silent re-mint: a
        // re-mint would orphan the enrolled public key and read as "the
        // host suddenly rejects us" instead of a clear failure.
        return Err(anyhow!("private key at {} is unreadable", path.display()));
    }
    std::fs::create_dir_all(dir)?;
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .map_err(|e| anyhow!("mint ed25519 key: {e}"))?;
    let pem = key.to_openssh(LineEnding::LF).map_err(|e| anyhow!("encode key: {e}"))?;
    std::fs::write(&path, pem.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    tracing::info!("remote-host: minted a fresh ed25519 identity");
    Ok(key)
}

/// The authorized_keys line for the grain's identity: the public key
/// plus a `darude:<instance>` comment so the remote admin can see and
/// remove exactly this grant. This is the ONLY thing enrollment exposes.
pub fn public_openssh(key: &PrivateKey, instance: &str) -> Result<String> {
    let mut pk = key.public_key().clone();
    pk.set_comment(format!("darude:{instance}"));
    pk.to_openssh().map_err(|e| anyhow!("encode public key: {e}"))
}

// --- Host-key trust-on-first-use ----------------------------------------

/// The pinned host key's SHA256 fingerprint for display, or None if no
/// host has been contacted yet.
pub fn pinned_fingerprint(dir: &Path) -> Option<String> {
    let pem = std::fs::read_to_string(dir.join(HOSTKEY_FILE)).ok()?;
    let pk = PublicKey::from_openssh(pem.trim()).ok()?;
    Some(pk.fingerprint(HashAlg::Sha256).to_string())
}

/// Decide whether to accept the host key the server just presented, and
/// pin it on first contact (TOFU). Returns Ok(true) to proceed:
///
///   * no pin yet  → pin this key, accept (first contact),
///   * pin matches → accept,
///   * pin differs → REFUSE (Ok(false)) — a changed host key is either a
///     re-provisioned box or a MITM, and must be resolved by an explicit
///     human re-accept in the config UI, never auto-repinned.
///
/// Pure over (stored pin, presented key) so the decision is unit-tested
/// without a network; the caller handles the file I/O side effects it
/// returns.
pub fn host_key_decision(pinned: Option<&str>, presented_openssh: &str) -> HostKeyDecision {
    let presented = presented_openssh.trim();
    match pinned {
        None => HostKeyDecision::PinAndAccept,
        Some(p) if key_body(p.trim()) == key_body(presented) => HostKeyDecision::Accept,
        Some(_) => HostKeyDecision::Reject,
    }
}

/// The trust decision for a presented host key.
#[derive(Debug, PartialEq, Eq)]
pub enum HostKeyDecision {
    /// First contact: pin this key and proceed.
    PinAndAccept,
    /// Known key, matches the pin: proceed.
    Accept,
    /// Known host, key CHANGED: refuse until a human re-accepts.
    Reject,
}

/// The `type base64` core of an authorized_keys/host-key line, dropping
/// any trailing comment so a comment change never reads as a key change.
fn key_body(line: &str) -> String {
    line.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

pub fn read_pinned_host_key(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(HOSTKEY_FILE)).ok().map(|s| s.trim().to_string())
}

pub fn pin_host_key(dir: &Path, presented_openssh: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(HOSTKEY_FILE), presented_openssh.trim())?;
    Ok(())
}

/// Clear the pinned host key — the "re-accept a changed host key" action
/// (the next connection re-pins whatever the host presents).
pub fn clear_host_key(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(HOSTKEY_FILE));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rh-cfg-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_load_roundtrips_and_defaults_port() {
        let d = tmp("roundtrip");
        save(&d, "host.example", 2222, "admin", AuthMode::Key).unwrap();
        let c = load(&d);
        assert_eq!(c.host, "host.example");
        assert_eq!(c.port, 2222);
        assert_eq!(c.user, "admin");
        assert_eq!(c.auth, AuthMode::Key);
        assert!(c.configured());
        // A fresh dir is unconfigured with a sane default port.
        let e = load(&tmp("empty"));
        assert!(!e.configured());
        assert_eq!(e.port, 22);
        assert_eq!(e.auth, AuthMode::Key);
    }

    #[test]
    fn mint_is_stable_and_exposes_only_public() {
        let d = tmp("mint");
        let k1 = load_or_mint_key(&d).unwrap();
        let k2 = load_or_mint_key(&d).unwrap(); // second call reloads, never re-mints
        assert_eq!(
            k1.public_key().to_openssh().unwrap(),
            k2.public_key().to_openssh().unwrap(),
            "the identity is stable across boots"
        );
        let line = public_openssh(&k1, "inst-7").unwrap();
        assert!(line.starts_with("ssh-ed25519 "), "authorized_keys shape: {line}");
        assert!(line.trim_end().ends_with("darude:inst-7"), "carries the instance tag: {line}");
        // The private PEM stays on disk; the public line never contains it.
        assert!(!line.contains("PRIVATE"));
    }

    #[test]
    fn host_key_tofu_pins_then_matches_then_rejects_change() {
        let a = "ssh-ed25519 AAAAaaaa host-a";
        let a_recomment = "ssh-ed25519 AAAAaaaa host-a-renamed";
        let b = "ssh-ed25519 BBBBbbbb host-b";
        // First contact pins.
        assert_eq!(host_key_decision(None, a), HostKeyDecision::PinAndAccept);
        // Same key (even with a different trailing comment) matches.
        assert_eq!(host_key_decision(Some(a), a_recomment), HostKeyDecision::Accept);
        // A different key is refused — the MITM / re-provision signal.
        assert_eq!(host_key_decision(Some(a), b), HostKeyDecision::Reject);
    }

    #[test]
    fn pin_read_clear_cycle() {
        let d = tmp("pin");
        // A real (parseable) public key, so the fingerprint round-trips.
        let host_line = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .to_openssh()
            .unwrap();
        assert!(read_pinned_host_key(&d).is_none());
        pin_host_key(&d, &format!("{host_line} host-a\n")).unwrap();
        assert_eq!(
            read_pinned_host_key(&d).as_deref(),
            Some(format!("{host_line} host-a").as_str())
        );
        assert!(pinned_fingerprint(&d).unwrap().starts_with("SHA256:"));
        clear_host_key(&d);
        assert!(read_pinned_host_key(&d).is_none());
    }
}
