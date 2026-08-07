// The egress scope algebra — set logic over host patterns.
//
// A scope is what an egress capability's holder may ASK for. It is the
// attenuation axis of `docs/egress-caps.md`: a child's scope must be a
// SUBSET of its parent's (checked at mint), and a cap's EFFECTIVE scope is
// the INTERSECTION down its live chain (so narrowing a parent narrows
// everything derived from it, and authority only ever shrinks).
//
// This module is pure — no database, no network, no notion of whether a
// host resolves or is reachable. That is deliberate: scope answers "is
// this holder permitted to name this host", and nothing else. Whether the
// bytes can actually get there is the reach step's business, which is
// where the SSRF/LAN floor lives. Keeping private-ness out of here is what
// lets a cap scoped to a LAN address be a perfectly legal cap that simply
// fails on platform reach and works on a transport that reaches it.
//
// Pattern semantics match the manifest allowlist exactly (one definition,
// re-exported to the egress proxy): an exact name matches itself; `*.x`
// and `.x` match the apex `x` and any subdomain of it.

use serde::{Deserialize, Serialize};

/// The wildcard apex of a pattern, if it is a wildcard: `*.example.com`
/// and `.example.com` both yield `example.com`.
fn wildcard_apex(entry: &str) -> Option<&str> {
    entry.strip_prefix("*.").or_else(|| entry.strip_prefix('.'))
}

/// Does `pattern` cover the concrete host `host`? The allowlist matcher —
/// the single definition of the platform's host-pattern semantics.
pub fn pattern_matches_host(pattern: &str, host: &str) -> bool {
    // A trailing dot is the FQDN root and is not significant here.
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let pattern = pattern.trim().to_ascii_lowercase();
    match wildcard_apex(&pattern) {
        None => host == pattern,
        Some(apex) => host == apex || host.ends_with(&format!(".{apex}")),
    }
}

/// Set containment between two *patterns*: does everything `child` admits
/// also get admitted by `parent`?
///
/// The asymmetric case is the one worth naming: a concrete parent never
/// covers a wildcard child, because `*.a.example.com` admits
/// `x.a.example.com`, which the concrete `a.example.com` does not. Getting
/// that backwards would let attenuation silently widen.
fn pattern_covers_pattern(parent: &str, child: &str) -> bool {
    let parent = parent.trim().to_ascii_lowercase();
    let child = child.trim().to_ascii_lowercase();
    match (wildcard_apex(&parent), wildcard_apex(&child)) {
        // Both wildcards: the child's apex must sit at or inside the parent's.
        (Some(p), Some(c)) => c == p || c.ends_with(&format!(".{p}")),
        // Wildcard parent, concrete child: an ordinary host match.
        (Some(p), None) => child == p || child.ends_with(&format!(".{p}")),
        // Concrete parent, wildcard child: the child reaches strictly more.
        (None, Some(_)) => false,
        (None, None) => parent == child,
    }
}

/// What an egress capability's holder may ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EgressScope {
    /// Every host. The `egress: true` shape, and the default root scope.
    Any,
    /// Exactly these patterns. An empty list is legal and reaches nothing.
    Hosts(Vec<String>),
}

impl EgressScope {
    /// Decode the stored column: SQL NULL is `Any`, a JSON array is
    /// `Hosts`. A malformed value fails CLOSED (reaches nothing) rather
    /// than widening to `Any` — a corrupt scope must never become
    /// unrestricted egress.
    pub fn from_column(raw: Option<&str>) -> EgressScope {
        match raw {
            None => EgressScope::Any,
            Some(s) => match serde_json::from_str::<Vec<String>>(s) {
                Ok(hosts) => EgressScope::Hosts(hosts),
                Err(e) => {
                    tracing::error!("egress scope: malformed scope_json ({e}); failing closed");
                    EgressScope::Hosts(Vec::new())
                }
            },
        }
    }

    /// Encode for storage: `Any` is SQL NULL.
    pub fn to_column(&self) -> Option<String> {
        match self {
            EgressScope::Any => None,
            EgressScope::Hosts(h) => Some(serde_json::to_string(h).unwrap_or_else(|_| "[]".into())),
        }
    }

    /// May a holder of this scope name `host`?
    pub fn contains_host(&self, host: &str) -> bool {
        match self {
            EgressScope::Any => true,
            EgressScope::Hosts(hs) => hs.iter().any(|p| pattern_matches_host(p, host)),
        }
    }

    /// Is `self` entirely contained in `parent`? The mint-time attenuation
    /// check. Nothing about private-ness enters here: a child scoped to
    /// `192.168.1.50` under an `Any` parent is subset-legal.
    pub fn is_subset_of(&self, parent: &EgressScope) -> bool {
        match (parent, self) {
            (EgressScope::Any, _) => true,
            (EgressScope::Hosts(_), EgressScope::Any) => false,
            (EgressScope::Hosts(ps), EgressScope::Hosts(cs)) => cs
                .iter()
                .all(|c| ps.iter().any(|p| pattern_covers_pattern(p, c))),
        }
    }

    /// The scope admitted by EITHER — used to fold the caps a subject
    /// holds. Holding two caps reaches the union of both.
    pub fn union(&self, other: &EgressScope) -> EgressScope {
        match (self, other) {
            (EgressScope::Any, _) | (_, EgressScope::Any) => EgressScope::Any,
            (EgressScope::Hosts(a), EgressScope::Hosts(b)) => {
                let mut out = a.clone();
                for y in b {
                    if !out.iter().any(|x| x == y) {
                        out.push(y.clone());
                    }
                }
                EgressScope::Hosts(out)
            }
        }
    }

    /// The scope admitted by BOTH — used to fold a chain into its effective
    /// scope. Keeps the narrower side of each overlapping pair, so
    /// `*.example.com ∩ api.example.com` is `api.example.com`.
    pub fn intersect(&self, other: &EgressScope) -> EgressScope {
        match (self, other) {
            (EgressScope::Any, o) => o.clone(),
            (s, EgressScope::Any) => s.clone(),
            (EgressScope::Hosts(a), EgressScope::Hosts(b)) => {
                let mut out: Vec<String> = Vec::new();
                let mut push = |v: &String| {
                    if !out.iter().any(|o| o == v) {
                        out.push(v.clone());
                    }
                };
                // Each side's entries survive only if the other side covers
                // them; taking both directions keeps the narrower pattern of
                // any overlapping pair.
                for x in a {
                    if b.iter().any(|y| pattern_covers_pattern(y, x)) {
                        push(x);
                    }
                }
                for y in b {
                    if a.iter().any(|x| pattern_covers_pattern(x, y)) {
                        push(y);
                    }
                }
                EgressScope::Hosts(out)
            }
        }
    }
}

/// What egress authority a subject actually has right now.
///
/// The three cases are distinct on purpose. Collapsing `Revoked` into
/// `Unmanaged` would make severing a grain's last egress capability fall
/// back to its manifest allowlist — i.e. fail OPEN, defeating the point of
/// making egress severable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressAuthority {
    /// Live capabilities; this scope is authoritative.
    Caps(EgressScope),
    /// Capability rows exist for this subject but every one is severed or
    /// revoked. No authority — deny, never fall back.
    Revoked,
    /// No egress capability was ever minted for this subject: a grain that
    /// predates the cap layer, or one with no owner to root a cap under.
    /// The caller falls back to the manifest allowlist.
    Unmanaged,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(v: &[&str]) -> EgressScope {
        EgressScope::Hosts(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn union_is_how_held_caps_compose() {
        assert_eq!(hosts(&["a.com"]).union(&hosts(&["b.com"])), hosts(&["a.com", "b.com"]));
        // Any absorbs.
        assert_eq!(hosts(&["a.com"]).union(&EgressScope::Any), EgressScope::Any);
        assert_eq!(EgressScope::Any.union(&hosts(&["a.com"])), EgressScope::Any);
        // No duplicates.
        assert_eq!(hosts(&["a.com"]).union(&hosts(&["a.com"])), hosts(&["a.com"]));
    }

    #[test]
    fn pattern_matching_mirrors_the_allowlist() {
        assert!(pattern_matches_host("api.example.com", "api.example.com"));
        assert!(!pattern_matches_host("api.example.com", "x.api.example.com"));
        // Wildcards cover the apex and any depth of subdomain.
        for w in ["*.example.com", ".example.com"] {
            assert!(pattern_matches_host(w, "example.com"));
            assert!(pattern_matches_host(w, "api.example.com"));
            assert!(pattern_matches_host(w, "a.b.example.com"));
            // The classic suffix-confusion near-miss.
            assert!(!pattern_matches_host(w, "example.com.evil.com"));
            assert!(!pattern_matches_host(w, "notexample.com"));
        }
        // Case and the FQDN trailing dot are insignificant.
        assert!(pattern_matches_host("API.Example.COM", "api.example.com."));
    }

    #[test]
    fn subset_is_the_attenuation_check() {
        // Anything narrows under Any; Any narrows under nothing else.
        assert!(hosts(&["api.example.com"]).is_subset_of(&EgressScope::Any));
        assert!(EgressScope::Any.is_subset_of(&EgressScope::Any));
        assert!(!EgressScope::Any.is_subset_of(&hosts(&["api.example.com"])));
        // A concrete host narrows under a wildcard that covers it.
        assert!(hosts(&["api.example.com"]).is_subset_of(&hosts(&["*.example.com"])));
        // …but NOT under an unrelated one.
        assert!(!hosts(&["api.other.com"]).is_subset_of(&hosts(&["*.example.com"])));
        // A wildcard narrows under a wider wildcard.
        assert!(hosts(&["*.a.example.com"]).is_subset_of(&hosts(&["*.example.com"])));
        // A wildcard NEVER narrows under a concrete host — it admits
        // subdomains the parent does not. Getting this backwards would let
        // attenuation silently widen.
        assert!(!hosts(&["*.a.example.com"]).is_subset_of(&hosts(&["a.example.com"])));
        // Every entry must be covered, not just some.
        assert!(!hosts(&["api.example.com", "evil.com"]).is_subset_of(&hosts(&["*.example.com"])));
        // The empty scope reaches nothing, so it is under everything.
        assert!(hosts(&[]).is_subset_of(&hosts(&["api.example.com"])));
    }

    #[test]
    fn private_addresses_are_not_a_scope_concern() {
        // A LAN literal is a perfectly legal attenuation of Any. Whether it
        // RESOLVES is the reach step's business, not the scope's.
        assert!(hosts(&["192.168.1.50"]).is_subset_of(&EgressScope::Any));
        assert!(hosts(&["192.168.1.50"]).contains_host("192.168.1.50"));
    }

    #[test]
    fn intersect_keeps_the_narrower_side() {
        // Overlapping wildcard/concrete keeps the concrete.
        assert_eq!(
            hosts(&["*.example.com"]).intersect(&hosts(&["api.example.com"])),
            hosts(&["api.example.com"])
        );
        // Any is the identity.
        assert_eq!(EgressScope::Any.intersect(&hosts(&["a.com"])), hosts(&["a.com"]));
        assert_eq!(hosts(&["a.com"]).intersect(&EgressScope::Any), hosts(&["a.com"]));
        // Disjoint scopes intersect to nothing — a chain that narrows past
        // itself reaches no hosts at all, which is the safe direction.
        assert_eq!(hosts(&["a.com"]).intersect(&hosts(&["b.com"])), hosts(&[]));
        // No duplicates when both sides name the same host.
        assert_eq!(hosts(&["a.com"]).intersect(&hosts(&["a.com"])), hosts(&["a.com"]));
    }

    #[test]
    fn column_roundtrip_and_malformed_fails_closed() {
        assert_eq!(EgressScope::from_column(None), EgressScope::Any);
        assert_eq!(EgressScope::Any.to_column(), None);
        let s = hosts(&["a.com", "*.b.com"]);
        assert_eq!(EgressScope::from_column(s.to_column().as_deref()), s);
        // A corrupt scope must never widen to Any.
        assert_eq!(EgressScope::from_column(Some("{not json")), hosts(&[]));
    }
}
