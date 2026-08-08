// Grain host routing helpers. Live grain proxying — identity-header
// injection, the per-grain cookie handoff, the UDS proxy — lives in
// platformd-http (http.rs); this module keeps only the Host-header slug
// parser it shares.
//
// An earlier MVP `dispatch_grain` lived here that authenticated grains
// against the shell session cookie directly and forwarded that cookie
// upstream. It was superseded by the handoff-token dance and deleted:
// unreachable code that hands a grain the shell cookie is a trap, not
// a fallback.

/// Given a Host header, return the grain slug if this looks like a
/// `<slug>.<shellHost>` (or `<slug>.localhost`) — otherwise None,
/// meaning "treat as shell host."
///
/// The host suffix MUST be one of `shell_hosts`, and the slug must be a
/// single label directly in front of it. Without that check, any host —
/// `wave-abc.attacker.com` — would parse to slug `wave-abc`, so `/_handoff_
/// redeem` on an attacker-chosen host would mint a grain cookie scoped to
/// that host: grain origin isolation would rest entirely on DNS. Requiring
/// a known suffix means an unexpected host is treated as the shell (or
/// rejected upstream), never as a grain.
pub fn grain_slug_from_host(host: &str, shell_hosts: &[&str]) -> Option<String> {
    let raw = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    if shell_hosts.iter().any(|h| *h == raw) {
        return None;
    }
    // Must be exactly `<slug>.<one of shell_hosts>`: a single label in front
    // of a KNOWN shell host. `a.b.example.com` (two labels) and
    // `wave.attacker.com` (unknown suffix) both fall through to None.
    for h in shell_hosts {
        if let Some(slug) = raw.strip_suffix(&format!(".{h}")) {
            if !slug.is_empty() && !slug.contains('.') {
                return Some(slug.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_shell_match() {
        let hosts = vec!["localhost", "darude.example.com"];
        assert_eq!(grain_slug_from_host("localhost", &hosts), None);
        assert_eq!(grain_slug_from_host("localhost:7777", &hosts), None);
        assert_eq!(grain_slug_from_host("darude.example.com", &hosts), None);
        assert_eq!(
            grain_slug_from_host("wave-abc.localhost", &hosts).as_deref(),
            Some("wave-abc")
        );
        assert_eq!(
            grain_slug_from_host("wave-abc.localhost:7777", &hosts).as_deref(),
            Some("wave-abc")
        );
        assert_eq!(
            grain_slug_from_host("BASIC-CHAT-DEF.darude.example.com", &hosts).as_deref(),
            Some("basic-chat-def")
        );
    }

    #[test]
    fn slug_rejects_foreign_and_multilabel_hosts() {
        let hosts = vec!["localhost", "darude.example.com"];
        // Unknown suffix: must NOT be treated as a grain, or origin isolation
        // rests on DNS (an attacker points wave-abc.attacker.com at us).
        assert_eq!(grain_slug_from_host("wave-abc.attacker.com", &hosts), None);
        assert_eq!(grain_slug_from_host("attacker.com", &hosts), None);
        // A bare unknown host with a shell-host-looking label is still refused.
        assert_eq!(grain_slug_from_host("evil.example.com", &hosts), None);
        // Extra label between slug and the shell host: not a valid grain host.
        assert_eq!(grain_slug_from_host("a.b.darude.example.com", &hosts), None);
        // The shell host itself with a leading dot / empty slug is not a grain.
        assert_eq!(grain_slug_from_host(".darude.example.com", &hosts), None);
    }
}
