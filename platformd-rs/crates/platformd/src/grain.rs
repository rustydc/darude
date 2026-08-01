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
pub fn grain_slug_from_host(host: &str, shell_hosts: &[&str]) -> Option<String> {
    let raw = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    if shell_hosts.iter().any(|h| *h == raw) {
        return None;
    }
    // The first label is the slug.
    let slug = raw.split('.').next()?.to_string();
    if slug.is_empty() {
        return None;
    }
    Some(slug)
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
}
