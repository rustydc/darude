// Per-grain egress forward proxy.
//
// A proxied-egress grain lives in an empty network namespace; its only
// way out is a Unix-domain socket bind-mounted into its run dir. This
// module is the host end of that socket: a minimal HTTP forward proxy,
// one instance per grain, that
//
//   * enforces the grain's host allowlist (the manifest's
//     `egress: [hosts]`; an empty allowlist means "any host"),
//   * blocks SSRF / metadata targets (loopback, RFC1918, link-local
//     169.254.0.0/16 — which includes the cloud metadata endpoint —
//     CGNAT, ULA, multicast, …) on the *resolved* address, so a
//     public name that resolves to an internal IP is still refused.
//     The manifest can NEVER open a private range — a manifest is
//     author/installer-controlled, and "any user installs an app" must
//     not become "any user reaches the LAN". The one override is an
//     ADMIN grant: a broker `private_egress` row authorizing this
//     instance to reach one private IP literal (a Home Assistant box,
//     a NAS — see docs/private-egress.md). Grants are consulted live
//     per connection, so a revoke cuts the next connection, the same
//     discipline as severing a capability. Loopback, link-local/
//     metadata, and the other hard-blocked ranges stay refused even
//     when granted, and a *name* that resolves to a private address is
//     always refused (that's the rebinding vector the resolve-side
//     check exists for),
//   * rejects bare IP-literal CONNECT targets unless the literal is
//     explicitly allowlisted or admin-granted (an IP literal bypasses
//     name filtering),
//   * resolves DNS itself — the grain never does, so "resolve a name,
//     connect to a different IP" is not a move it can make,
//   * audits every connection (allowed or denied) into the broker's
//     audit stream, keyed to the grain, so egress shows up next to
//     capability calls in the shell,
//   * keeps the per-grain **domain ledger** (`egress_domains`): every
//     distinct host the grain asks for is recorded, a deduplicated
//     summary of the audit stream. Each row carries an approval. In
//     the default **auto** mode the first allowed contact stamps its
//     own approval (nothing the policy permits stops working — the
//     ledger is the audit of those auto-approvals). In **prompt** mode
//     a host that would be allowed only because the policy is "any
//     host" is instead refused pending the instance OWNER's approval:
//     the row parks as pending, the owner gets pinged, and approval
//     opens the host on the next connection. Hosts the manifest
//     allowlist names (author-declared, installer-accepted) and
//     admin-granted private literals never prompt. In **all** mode
//     everything the policy permits is pre-approved and allowed
//     connections go unrecorded — no audit row, no ledger row — the
//     owner's opt-out for grains whose egress is a peer swarm
//     (thousands of ephemeral IPs would drown both surfaces, and a
//     ledger write per dial is real cost). Enforcement is untouched:
//     the allowlist, SSRF filter, and blocks still apply, denied
//     attempts still audit and record (rare, high-signal), and the
//     mode flip itself is audited. An admin/owner can
//     also block any entry (or pre-emptively block or approve a
//     host/wildcard never contacted); approvals, blocks, and the mode
//     are consulted live per connection, same as private-egress
//     grants, so every decision applies to the next connection with
//     no restart.
//
// It does NOT terminate TLS. A CONNECT is a blind byte tunnel: the
// platform never sees plaintext prompts or keys, only the host it's
// asked to reach. That keeps egress control orthogonal to the
// secret-minimization the membrane is built around.
//
// ## UDP: the ASSOCIATE verb
//
// CONNECT is TCP-shaped; peer-to-peer protocols (BitTorrent DHT, UDP
// trackers, uTP) need datagrams. `ASSOCIATE * HTTP/1.1` upgrades the
// UDS stream to a datagram relay: after the 200, both directions carry
// length-prefixed frames (see `read_frame`), each naming a destination
// (grain→proxy) or source (proxy→grain) plus one UDP payload. One
// association = one host-side UDP socket, so replies route back the
// way NAT does it — the grain can be a functioning DHT node without
// ever holding a routable port. Policy is per *datagram destination*:
// the same allowlist (scoped by `udp:`/`tcp:` entry prefixes; bare
// entries cover both), the same SSRF filter, the same live blocks
// (re-read every few seconds on a live association). One deliberate
// divergence from CONNECT: under an "any host" policy a PUBLIC IP
// literal destination is permitted — swarm protocols hand back bare
// IP:port pairs, and refusing literals would refuse the use case. The
// SSRF floor is identical (private/metadata ranges stay blocked), so
// the loosening grants only the public internet — which an any-host
// grain already reaches by name over TCP. Recording is per distinct
// host per association, not per datagram; 'all' mode mutes allowed
// hosts here exactly as it does connections. Denied datagrams are
// dropped silently (UDP has no per-datagram error channel) — the
// ledger row is the observable. IPv4 only for now: the association
// socket is v4, and v6-only destinations resolve as unreachable.
//
// Today an empty allowlist still permits any (public) host — the
// `egress: true` legacy shape — so this is a strict tightening: nothing
// that worked stops working, but every connection is now namespaced,
// filtered for SSRF, and audited.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use darude_broker::{
    AuditInput, AuditStatus, Broker, EgressContact, EgressDomainState, EgressScope,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};

/// One grain's outbound policy.
pub struct EgressPolicy {
    /// Host allowlist. Empty = any host (still SSRF-filtered + audited).
    /// Entries may be exact (`api.openai.com`), apex+subdomain wildcards
    /// (`*.openai.com` or `.openai.com`), or — to permit a raw IP
    /// literal target — the literal itself (`1.2.3.4`). An entry may be
    /// scoped to one transport with a `tcp:` or `udp:` prefix
    /// (`udp:tracker.example.org`); a bare entry covers both. Private-range
    /// literals here still resolve BLOCKED: only an admin `private_egress`
    /// grant (checked per connection against the broker) opens a private
    /// range, and the hard-blocked ranges (loopback, link-local/metadata,
    /// multicast, …) are refused no matter what.
    pub allow: Vec<String>,
}

/// Which transport a policy check is for — allowlist entries can be
/// scoped per transport with `tcp:` / `udp:` prefixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

/// The host part of allowlist `entry` if it applies to `proto`; None
/// when the entry is scoped to the other transport.
fn entry_for_proto(entry: &str, proto: Proto) -> Option<&str> {
    let e = entry.trim();
    if let Some(h) = e.strip_prefix("tcp:") {
        (proto == Proto::Tcp).then_some(h)
    } else if let Some(h) = e.strip_prefix("udp:") {
        (proto == Proto::Udp).then_some(h)
    } else {
        Some(e)
    }
}

impl EgressPolicy {
    pub fn new(allow: Vec<String>) -> Self {
        Self { allow }
    }
}

/// Why a target was refused (also the audited reason string).
#[derive(Debug, PartialEq, Eq)]
enum Deny {
    NotAllowlisted,
    IpLiteralNotAllowlisted,
    BlockedAddress,
    Unresolvable,
    ConnectFailed,
    DomainBlocked,
    ApprovalPending,
    UdpPromptIpLiteral,
    NoEgressCapability,
    TransportUnavailable,
    TransportRefused,
    TransportUdpUnsupported,
}

impl Deny {
    fn reason(&self) -> &'static str {
        match self {
            Deny::NotAllowlisted => "host not in egress allowlist",
            Deny::IpLiteralNotAllowlisted => "ip-literal target not allowlisted",
            Deny::BlockedAddress => {
                "target is a private or reserved address, unreachable on this \
                 capability's network — hold a capability with LAN reach, or \
                 one rooted at a transport that reaches it"
            }
            Deny::Unresolvable => "host did not resolve",
            Deny::ConnectFailed => "host resolved but the connection failed or timed out",
            Deny::DomainBlocked => "host blocked for this grain (egress domain ledger)",
            Deny::ApprovalPending => "host awaiting owner egress approval (prompt mode)",
            Deny::UdpPromptIpLiteral => {
                "bare-IP UDP refused in prompt mode (a peer swarm can't be \
                 approved host-by-host — use auto or all mode)"
            }
            Deny::NoEgressCapability => {
                "no live egress capability for this grain (severed, or its \
                 owner's egress root was)"
            }
            Deny::TransportUnavailable => {
                "the transport grain providing this capability's network is \
                 not reachable (not running?)"
            }
            Deny::TransportRefused => "the transport grain refused the connection",
            Deny::TransportUdpUnsupported => {
                "this capability's network is reached through a CONNECT \
                 tunnel, which cannot carry UDP datagrams"
            }
        }
    }

    /// The refusal the grain's client sees. Approval-pending gets its
    /// own reason phrase so an HTTP client's "CONNECT tunnel: 403 …"
    /// error tells a human (or an agent) that asking the owner — not
    /// changing the request — is the fix.
    fn response(&self) -> &'static [u8] {
        match self {
            Deny::ApprovalPending => {
                b"HTTP/1.1 403 Egress Approval Pending\r\nContent-Length: 0\r\n\r\n"
            }
            // Not a policy refusal: the platform tried and the network said
            // no, which a client should retry, not re-request approval for.
            Deny::ConnectFailed => b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n",
            _ => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        }
    }
}

/// Give this instance its egress capability, derived from its manifest
/// allowlist, if it does not already hold one (docs/egress-caps.md).
///
/// This is where "manifest `egress:` becomes the root scope" happens — and
/// it is the ONLY place a manifest allowlist has any authority. Afterwards
/// the capability is the whole story: the manifest is a seed, not a
/// standing permission.
///
/// The cap is attenuated under `owner_id`'s egress root, so it is visible
/// in the capabilities tab, delegable, and severable — and suspending the
/// owner takes it down with everything else they hold. The grain gets
/// `manifest ∩ owner-root`, never more: an owner who narrowed their own
/// root binds a grain whose manifest asks for more, rather than failing
/// the launch.
///
/// `owner_id` must be the USER who owns this grain's subtree, which for a
/// spawned grain is the owner of its launched ancestor — spawned grains
/// carry no `logical = 'owner'` row of their own, so a direct
/// `owners::get_owner` lookup returns nothing for them. The caller
/// resolves it (the supervisor uses `resolve_subtree_owner`); getting it
/// wrong means a grain silently gets no egress.
pub fn ensure_instance_egress_cap(
    broker: &Broker,
    instance_id: &str,
    owner_id: &str,
    manifest_allow: &[String],
) -> anyhow::Result<Option<String>> {
    if let Some((id, _, _)) = broker.held_egress_caps(instance_id)?.into_iter().next() {
        return Ok(Some(id));
    }
    let db = broker.db();
    let root = crate::users::ensure_user_egress_root(broker, &db, owner_id)?;
    let Some((root_scope, _)) = broker.effective_egress_scope(&root)? else {
        // The owner's own egress root is severed — the account is
        // suspended, or their egress was killed wholesale. Mint nothing:
        // the grain then has no authority and the proxy denies.
        return Ok(None);
    };
    let manifest_scope = if manifest_allow.is_empty() {
        EgressScope::Any
    } else {
        EgressScope::Hosts(manifest_allow.to_vec())
    };
    let scope = manifest_scope.intersect(&root_scope);
    let id = broker.attenuate_egress_cap(&root, instance_id, &scope, Some("manifest"))?;
    migrate_private_egress_grants(broker, instance_id)?;
    Ok(Some(id))
}

/// Carry any live `private_egress` rows for this instance over to LAN
/// capabilities (docs/egress-caps.md, migration).
///
/// The admin table is superseded: a grant was "this instance may reach
/// this private IP", which is exactly a capability scoped to that host
/// with `reach: lan`. Translating lazily at launch means an existing
/// install keeps working across the upgrade without an operator step,
/// and the result is an ordinary capability — visible in the
/// capabilities tab, attenuable, severable — instead of a row in a
/// bespoke side table.
///
/// Rooted under the granting ADMIN's LAN root, preserving who authorized
/// it. Idempotent: a second call finds the cap already present.
fn migrate_private_egress_grants(broker: &Broker, instance_id: &str) -> anyhow::Result<()> {
    let rows = broker.private_egress_for_instance_detailed(instance_id)?;
    if rows.is_empty() {
        return Ok(());
    }
    let db = broker.db();
    // A grain holds ONE capability, so the grants fold into it: keep the
    // hosts its manifest already gave it and add the granted literals,
    // with `reach: lan` so those literals may resolve into private ranges.
    let (existing, reach) = match broker.egress_cap_for(instance_id)? {
        Some((_, EgressScope::Hosts(h), reach)) => (h, reach),
        Some((_, EgressScope::Any, reach)) => (Vec::new(), reach),
        None => (Vec::new(), "platform".to_string()),
    };
    let granted: Vec<String> = rows.iter().map(|(h, _)| h.clone()).collect();
    if reach == "lan" && granted.iter().all(|h| existing.iter().any(|e| e == h)) {
        return Ok(()); // already carried over
    }
    let granted_by = rows[0].1.clone();
    let mut hosts = existing;
    for h in &granted {
        if !hosts.iter().any(|e| e == h) {
            hosts.push(h.clone());
        }
    }
    let root = crate::users::ensure_lan_egress_root(broker, &db, &granted_by)?;
    if let Some((root_scope, _)) = broker.effective_egress_scope(&root)? {
        let widened = root_scope.union(&EgressScope::Hosts(hosts.clone()));
        broker.set_egress_scope(&root, &widened)?;
    }
    broker.replace_egress_cap(
        &root,
        instance_id,
        &EgressScope::Hosts(hosts),
        Some("private-egress"),
    )?;
    tracing::info!(
        instance = %instance_id, hosts = ?granted,
        "egress: carried private-egress grants over to a LAN capability"
    );
    Ok(())
}

/// The grain's egress authority for this connection: the allowlist in
/// force, and the network it leaves on. `None` denies.
///
/// ONE lookup, because a grain holds ONE capability — scope and reach
/// come from the same row, so resolving them separately walked the same
/// parent chain twice per connection. Reach does not depend on the
/// destination either: which network the bytes take is a property of the
/// capability, not of the host.
///
/// The capability is the only authority. There is no manifest fallback:
/// "no live cap" denies, whether it was severed or never minted. A
/// fallback would mean revoking a grain's last egress capability silently
/// restored the manifest's authority — failing open on the one operation
/// whose purpose is taking authority away.
fn resolve_egress(
    broker: &Broker,
    subject: &str,
    data_dir: &std::path::Path,
) -> Option<(Arc<EgressPolicy>, Reach)> {
    let cap = match broker.egress_cap_for(subject) {
        Ok(c) => c,
        Err(e) => {
            // Fail closed: we could not establish authority, so we grant
            // none. (Contrast the ledger reads, which fail open — losing
            // an approval layer must not take working egress down, but
            // losing the authority check itself must.)
            tracing::error!(subject, "egress: authority lookup failed ({e}); denying");
            return None;
        }
    };
    let (_, scope, reach) = cap?;
    let policy = Arc::new(EgressPolicy::new(match scope {
        // `EgressPolicy`'s empty allowlist already means "any host".
        EgressScope::Any => Vec::new(),
        EgressScope::Hosts(h) => h,
    }));
    let reach = if let Some(provider) = reach.strip_prefix("transport:") {
        Reach::Transport(
            data_dir.join("instances").join(provider).join("run").join("egress-out.sock"),
        )
    } else if reach == "lan" {
        Reach::Lan
    } else {
        // Unknown values resolve to the platform's own dial — the floored
        // one — so an unrecognized reach degrades to the safe network.
        Reach::Platform
    };
    Some((policy, reach))
}

/// Resource ceilings for one grain's proxy. A grain is untrusted code
/// with a socket into the platform process: without these, one grain
/// could pin the platform's file descriptors open forever (a connect to
/// a black-holed address, a tunnel neither side ever closes) or exhaust
/// them outright by opening connections in a loop.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Upper bound on a single upstream TCP dial (`DARUDE_EGRESS_CONNECT_SECS`).
    pub connect_timeout: Duration,
    /// A spliced tunnel with no bytes in either direction for this long
    /// is closed (`DARUDE_EGRESS_IDLE_SECS`; `0` means never).
    pub idle_timeout: Option<Duration>,
    /// Concurrent connections one grain may hold open through its proxy
    /// (`DARUDE_EGRESS_MAX_CONNS`); the rest get a 503 at accept.
    pub max_conns: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Some(Duration::from_secs(30 * 60)),
            max_conns: 256,
        }
    }
}

impl Limits {
    /// The process-wide limits, read from the environment once. Bad
    /// values fall back to the default for that field (logged).
    pub fn from_env() -> Limits {
        static CACHED: std::sync::OnceLock<Limits> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            let d = Limits::default();
            let secs = |var: &str| -> Option<u64> {
                let raw = std::env::var(var).ok()?;
                match raw.trim().parse::<u64>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        tracing::warn!("{var}={raw:?} is not a whole number of seconds; ignoring");
                        None
                    }
                }
            };
            Limits {
                connect_timeout: secs("DARUDE_EGRESS_CONNECT_SECS")
                    .filter(|s| *s > 0)
                    .map(Duration::from_secs)
                    .unwrap_or(d.connect_timeout),
                idle_timeout: match secs("DARUDE_EGRESS_IDLE_SECS") {
                    Some(0) => None,
                    Some(s) => Some(Duration::from_secs(s)),
                    None => d.idle_timeout,
                },
                max_conns: secs("DARUDE_EGRESS_MAX_CONNS")
                    .filter(|n| *n > 0)
                    .map(|n| n as usize)
                    .unwrap_or(d.max_conns),
            }
        })
    }
}

/// Spawn the proxy task for one grain. `listener` is already bound to
/// the grain's egress UDS (bound synchronously by the caller so the
/// grain never races a not-yet-ready socket). Runs on the current
/// LocalSet; returns immediately.
///
/// The returned handle is the accept loop, which owns the listener and
/// never ends on its own. The caller must abort it when the grain stops:
/// a dropped handle detaches, and every restart would then strand one
/// more listening socket (and its fd) for the life of platformd.
///
/// The proxy carries no allowlist of its own: the grain's egress
/// CAPABILITY is resolved per connection (`resolve_policy`), so severing
/// or narrowing it applies to the next connection with no restart.
///
/// `data_dir` locates a transport grain's `egress-out.sock` when a
/// capability's reach names one.
pub fn start(
    listener: UnixListener,
    broker: Arc<Broker>,
    subject_id: String,
    data_dir: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    start_with_limits(listener, broker, subject_id, data_dir, Limits::from_env())
}

/// `start` with explicit ceilings (tests; `start` reads them from the
/// environment).
pub fn start_with_limits(
    listener: UnixListener,
    broker: Arc<Broker>,
    subject_id: String,
    data_dir: std::path::PathBuf,
    limits: Limits,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        // Live connections through THIS grain's proxy. Everything runs on
        // one LocalSet thread, so a plain Cell is the whole bookkeeping.
        let live = std::rc::Rc::new(std::cell::Cell::new(0usize));
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(s) => s,
                // Accept errors are per-connection or transient (EMFILE,
                // ECONNABORTED): back off and keep serving. Ending the loop
                // here would silently cut the grain's egress until restart.
                Err(e) => {
                    tracing::warn!(subject = %subject_id, "egress: accept failed: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            if live.get() >= limits.max_conns {
                tracing::warn!(
                    subject = %subject_id,
                    max = limits.max_conns,
                    "egress: connection cap reached; refusing"
                );
                tokio::task::spawn_local(async move {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 503 Egress Connection Cap\r\nContent-Length: 0\r\n\r\n",
                        )
                        .await;
                });
                continue;
            }
            live.set(live.get() + 1);
            let guard = LiveGuard(live.clone());
            let broker = broker.clone();
            let subject = subject_id.clone();
            let data_dir = data_dir.clone();
            tokio::task::spawn_local(async move {
                let _guard = guard;
                if let Err(e) = handle_conn(stream, broker, subject, data_dir, limits).await {
                    tracing::debug!("egress: connection ended: {e}");
                }
            });
        }
    })
}

/// Decrements the grain's live-connection count however the connection
/// task ends (return, `?`, panic unwind).
struct LiveGuard(std::rc::Rc<std::cell::Cell<usize>>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

const MAX_HEADER_BYTES: usize = 64 * 1024;

async fn handle_conn(
    mut client: UnixStream,
    broker: Arc<Broker>,
    subject: String,
    data_dir: std::path::PathBuf,
    limits: Limits,
) -> std::io::Result<()> {
    // Read the request head (everything up to and including the blank
    // line). Anything after it is the start of the body / tunnel and is
    // preserved as `rest`.
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let head_end;
    loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            head_end = pos + 4;
            break;
        }
        if buf.len() > MAX_HEADER_BYTES {
            let _ = client.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n").await;
            return Ok(());
        }
        let n = client.read(&mut tmp).await?;
        if n == 0 {
            return Ok(()); // client hung up before a full request
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let rest = buf[head_end..].to_vec();
    let head = &buf[..head_end];
    let head_str = String::from_utf8_lossy(head);
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    // ASSOCIATE upgrades the stream to a UDP datagram relay; it manages
    // its own policy snapshot (refreshed while the association lives),
    // so it branches before the per-connection reads below.
    if method.eq_ignore_ascii_case("ASSOCIATE") {
        return handle_associate(client, rest, broker, subject, data_dir).await;
    }

    // The allowlist in force for THIS connection, from the grain's egress
    // capability. Re-read per connection like the grants and ledger below,
    // so severing or narrowing applies to the next connection, no restart.
    let Some((policy, reach)) = resolve_egress(&broker, &subject, &data_dir) else {
        let (host, port) = split_host_port(target, 443);
        audit(
            &broker,
            &subject,
            format!("{method} {host}:{port}"),
            AuditStatus::Error,
            Some(Deny::NoEgressCapability.reason().to_string()),
        );
        let _ = broker.record_egress_contact(&subject, &host, EgressContact::Denied);
        client.write_all(Deny::NoEgressCapability.response()).await?;
        return Ok(());
    };

    // The instance's live admin-granted private hosts, read fresh per
    // connection (one indexed query) so a revoke applies to the NEXT
    // connection — no restart. A read failure fails closed: no grants.
    // The ledger's per-host approval/block states and the instance's
    // egress mode, same freshness discipline: an approval, block, or
    // mode flip applies to the NEXT connection. On a read failure,
    // states fail open (blocks/approvals are a layer on top of the
    // allowlist; losing them must not take working egress down) and
    // the mode falls back to auto.
    let states = broker.egress_states_for_instance(&subject).unwrap_or_default();
    let mode = broker.egress_mode(&subject).unwrap_or_else(|_| "auto".to_string());
    let prompt = mode == "prompt";
    // 'all' mutes recording for allowed traffic only — see should_record.
    let quiet = mode == "all";

    if method.eq_ignore_ascii_case("CONNECT") {
        // target = host:port
        let (host, port) = split_host_port(target, 443);
        let result = resolve_checked(&host, port, &policy, &states, prompt, &reach, &limits).await;
        // TOFU ledger: remember every host this grain asked for —
        // allowed (stamping the auto/manifest approval), denied, or
        // parked pending the owner. 'all' mode skips the allowed rows.
        if should_record(quiet, result.is_ok()) {
            let _ = broker.record_egress_contact(&subject, &host, contact_of(&result));
        }
        match result {
            Ok((upstream, _)) => {
                if !quiet {
                    audit(
                        &broker,
                        &subject,
                        format!("CONNECT {host}:{port}"),
                        AuditStatus::Ok,
                        None,
                    );
                }
                client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
                // CONNECT clients send nothing before the 200, so `rest`
                // is normally empty; forward it anyway for safety.
                splice_upstream(&mut client, upstream, &rest, limits.idle_timeout).await?;
                Ok(())
            }
            Err(d) => {
                audit(
                    &broker,
                    &subject,
                    format!("CONNECT {host}:{port}"),
                    AuditStatus::Error,
                    Some(d.reason().to_string()),
                );
                client.write_all(d.response()).await?;
                Ok(())
            }
        }
    } else if let Some(after) = target.strip_prefix("http://") {
        // Plain-HTTP absolute-form request from a proxy-aware client.
        let slash = after.find('/').unwrap_or(after.len());
        let authority = &after[..slash];
        let path = if slash < after.len() { &after[slash..] } else { "/" };
        let (host, port) = split_host_port(authority, 80);
        let result = resolve_checked(&host, port, &policy, &states, prompt, &reach, &limits).await;
        if should_record(quiet, result.is_ok()) {
            let _ = broker.record_egress_contact(&subject, &host, contact_of(&result));
        }
        match result {
            Ok((upstream, _)) => {
                if !quiet {
                    audit(
                        &broker,
                        &subject,
                        format!("{method} http://{host}:{port}{path}"),
                        AuditStatus::Ok,
                        None,
                    );
                }
                // Rewrite the request line to origin-form and replay the
                // remaining headers + any buffered body verbatim.
                let rest_of_head = &head_str[request_line.len()..]; // starts with \r\n…
                let rewritten = format!("{method} {path} HTTP/1.1{rest_of_head}");
                let mut preamble = rewritten.into_bytes();
                preamble.extend_from_slice(&rest);
                splice_upstream(&mut client, upstream, &preamble, limits.idle_timeout).await?;
                Ok(())
            }
            Err(d) => {
                audit(
                    &broker,
                    &subject,
                    format!("{method} http://{host}:{port}{path}"),
                    AuditStatus::Error,
                    Some(d.reason().to_string()),
                );
                client.write_all(d.response()).await?;
                Ok(())
            }
        }
    } else {
        client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await?;
        Ok(())
    }
}

// ── ASSOCIATE: the UDP relay ─────────────────────────────────────────
//
// Frame format, both directions, after the 200:
//
//   [u16 addr_len][addr utf8][u16 data_len][data]
//
// grain→proxy: addr is the destination ("host:port" — a name the proxy
// resolves, or an IP literal as swarm protocols hand back).
// proxy→grain: addr is the source ("ip:port"). Lengths are big-endian;
// a UDP payload always fits u16.

/// Read one datagram frame; Ok(None) on a clean EOF at a frame boundary.
async fn read_frame<R: AsyncReadExt + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(String, Vec<u8>)>> {
    let mut len = [0u8; 2];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut addr = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut addr).await?;
    r.read_exact(&mut len).await?;
    let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut data).await?;
    let addr = String::from_utf8(addr)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 frame addr"))?;
    Ok(Some((addr, data)))
}

/// Write one datagram frame (single write_all: frames from concurrent
/// sources must not interleave).
async fn write_frame<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    addr: &str,
    data: &[u8],
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4 + addr.len() + data.len());
    buf.extend_from_slice(&(addr.len() as u16).to_be_bytes());
    buf.extend_from_slice(addr.as_bytes());
    buf.extend_from_slice(&(data.len() as u16).to_be_bytes());
    buf.extend_from_slice(data);
    w.write_all(&buf).await
}

/// One UDP association: policy inputs (re-read every few seconds so a
/// block or mode flip lands on a live association — the TCP path's
/// consult-per-connection discipline, approximated for a long-lived
/// stream without a broker query per datagram), the per-association
/// resolve cache, and once-per-host reporting dedup (an association's
/// audit/ledger unit is the distinct host, never the datagram).
struct AssocState {
    broker: Arc<Broker>,
    subject: String,
    states: Vec<EgressDomainState>,
    mode: String,
    /// Where to find a transport's socket, for re-resolving on refresh.
    data_dir: std::path::PathBuf,
    /// The allowlist and network in force, re-resolved on refresh. `None`
    /// means the grain has no live egress capability: a running
    /// association stops forwarding within one refresh window rather than
    /// continuing until the grain closes it.
    policy: Option<(Arc<EgressPolicy>, Reach)>,
    refreshed: std::time::Instant,
    resolved: std::collections::HashMap<String, std::net::SocketAddr>,
    reported: std::collections::HashSet<(String, bool)>,
}

const ASSOC_REFRESH: std::time::Duration = std::time::Duration::from_secs(5);

impl AssocState {
    fn new(broker: Arc<Broker>, subject: String, data_dir: std::path::PathBuf) -> Self {
        let states = broker.egress_states_for_instance(&subject).unwrap_or_default();
        let mode = broker.egress_mode(&subject).unwrap_or_else(|_| "auto".to_string());
        let policy = resolve_egress(&broker, &subject, &data_dir);
        Self {
            broker,
            subject,
            states,
            mode,
            data_dir,
            policy,
            refreshed: std::time::Instant::now(),
            resolved: Default::default(),
            reported: Default::default(),
        }
    }

    fn maybe_refresh(&mut self) {
        if self.refreshed.elapsed() < ASSOC_REFRESH {
            return;
        }
        self.refreshed = std::time::Instant::now();
        // Same failure semantics as the per-connection reads: grants
        // fail closed (empty), states/mode fail open to the last known
        // (losing the ledger must not take working egress down).
        if let Ok(s) = self.broker.egress_states_for_instance(&self.subject) {
            self.states = s;
        }
        if let Ok(m) = self.broker.egress_mode(&self.subject) {
            self.mode = m;
        }
        // Re-resolve the capability scope too, so severing a cap cuts a
        // live association's next datagrams instead of waiting for the
        // grain to close the stream.
        self.policy = resolve_egress(&self.broker, &self.subject, &self.data_dir);
    }

    /// Policy-check one outbound datagram and forward it. A denied
    /// datagram is dropped silently — UDP has no per-datagram error
    /// channel; the ledger/audit row (first denial per host) is the
    /// observable.
    async fn forward(&mut self, udp: &tokio::net::UdpSocket, dest: &str, data: &[u8]) {
        self.maybe_refresh();
        let (host, port) = split_host_port(dest, 0);
        if port == 0 {
            return; // no default port for UDP — destinations are explicit
        }
        let quiet = self.mode == "all";
        // No live capability: drop the datagram like any other denial.
        let Some((policy, reach)) = self.policy.clone() else {
            if self.reported.insert((host.clone(), false)) {
                let _ =
                    self.broker.record_egress_contact(&self.subject, &host, EgressContact::Denied);
                audit(
                    &self.broker,
                    &self.subject,
                    format!("UDP {host}:{port}"),
                    AuditStatus::Error,
                    Some(Deny::NoEgressCapability.reason().to_string()),
                );
            }
            return;
        };
        match self.resolve_udp(&host, port, &policy, &reach).await {
            Ok((addr, via)) => {
                if self.reported.insert((host.clone(), true)) && should_record(quiet, true) {
                    let _ = self.broker.record_egress_contact(
                        &self.subject,
                        &host,
                        EgressContact::Allowed { via },
                    );
                    audit(
                        &self.broker,
                        &self.subject,
                        format!("UDP {host}:{port}"),
                        AuditStatus::Ok,
                        None,
                    );
                }
                let _ = udp.send_to(data, addr).await;
            }
            Err(d) => {
                if self.reported.insert((host.clone(), false)) {
                    // Denials always record (should_record(quiet, false)).
                    let contact = if matches!(d, Deny::ApprovalPending) {
                        EgressContact::Pending
                    } else {
                        EgressContact::Denied
                    };
                    let _ = self.broker.record_egress_contact(&self.subject, &host, contact);
                    audit(
                        &self.broker,
                        &self.subject,
                        format!("UDP {host}:{port}"),
                        AuditStatus::Error,
                        Some(d.reason().to_string()),
                    );
                }
            }
        }
    }

    /// Admission for one datagram destined for a TRANSPORT's network.
    ///
    /// Name-side only: unlike the platform path this does NOT resolve, and
    /// must not — a tailnet name means nothing to the platform's resolver,
    /// and MagicDNS resolves in-process inside the transport grain. The
    /// scope check, the ledger, and the audit row all still happen here,
    /// so the consumer's own authority is enforced before a single byte
    /// reaches the transport. Returns true if the datagram may be sent.
    fn admit_for_transport(&mut self, dest: &str) -> bool {
        self.maybe_refresh();
        let (host, port) = split_host_port(dest, 0);
        if port == 0 {
            return false; // no default port for UDP — destinations are explicit
        }
        let quiet = self.mode == "all";
        let Some((policy, _)) = self.policy.clone() else {
            if self.reported.insert((host.clone(), false)) {
                let _ =
                    self.broker.record_egress_contact(&self.subject, &host, EgressContact::Denied);
                audit(
                    &self.broker,
                    &self.subject,
                    format!("UDP {host}:{port}"),
                    AuditStatus::Error,
                    Some(Deny::NoEgressCapability.reason().to_string()),
                );
            }
            return false;
        };
        match admit(&host, &policy, &self.states, self.mode == "prompt", Proto::Udp) {
            Ok(adm) => {
                if self.reported.insert((host.clone(), true)) && should_record(quiet, true) {
                    let _ = self.broker.record_egress_contact(
                        &self.subject,
                        &host,
                        EgressContact::Allowed { via: adm.via },
                    );
                    audit(
                        &self.broker,
                        &self.subject,
                        format!("UDP {host}:{port}"),
                        AuditStatus::Ok,
                        None,
                    );
                }
                true
            }
            Err(d) => {
                if self.reported.insert((host.clone(), false)) {
                    let contact = if matches!(d, Deny::ApprovalPending) {
                        EgressContact::Pending
                    } else {
                        EgressContact::Denied
                    };
                    let _ = self.broker.record_egress_contact(&self.subject, &host, contact);
                    audit(
                        &self.broker,
                        &self.subject,
                        format!("UDP {host}:{port}"),
                        AuditStatus::Error,
                        Some(d.reason().to_string()),
                    );
                }
                false
            }
        }
    }

    /// The UDP flavor of `resolve_checked`: ADMIT the destination (the
    /// same shared decision the TCP path uses), then reach it on the
    /// platform network — resolving once per association and caching the
    /// address, since a datagram stream re-targets the same hosts
    /// constantly. IPv4 only: the association socket is v4.
    async fn resolve_udp(
        &mut self,
        host: &str,
        port: u16,
        policy: &EgressPolicy,
        reach: &Reach,
    ) -> Result<(std::net::SocketAddr, &'static str), Deny> {
        let prompt = self.mode == "prompt";
        let adm = admit(host, policy, &self.states, prompt, Proto::Udp)?;
        let key = format!("{host}:{port}");
        if let Some(addr) = self.resolved.get(&key) {
            return Ok((*addr, adm.via));
        }
        // Reach decides the floor here too, and it comes from the
        // association's own capability — no per-host lookup.
        let allow_private = match reach {
            // Only an explicitly-named literal may sit in a private range;
            // a name resolving there is the rebinding attack (see
            // `is_ip_literal`).
            Reach::Lan => is_ip_literal(host),
            // Unreachable: handle_associate routes a transport-reach
            // association to associate_via_transport before any host UDP
            // socket is bound. Refuse defensively rather than send the
            // datagram out the platform's network, which is not the one
            // the holder was granted.
            Reach::Transport(_) => return Err(Deny::TransportUdpUnsupported),
            Reach::Platform => false,
        };
        let addrs: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host((host, port)).await.map_err(|_| Deny::Unresolvable)?.collect();
        let mut saw_blocked = false;
        for addr in addrs {
            if !addr.is_ipv4() {
                continue;
            }
            if ip_is_blocked(addr.ip(), allow_private) {
                saw_blocked = true;
                continue;
            }
            self.resolved.insert(key, addr);
            return Ok((addr, adm.via));
        }
        Err(if saw_blocked { Deny::BlockedAddress } else { Deny::Unresolvable })
    }
}

/// Serve one `ASSOCIATE` upgrade whose capability names a TRANSPORT:
/// open an association on the transport's own socket and relay frames,
/// admitting and auditing each destination on the way out.
///
/// The transport already speaks this verb, so the platform forwards the
/// same request and pumps frames both ways. What it does NOT do is
/// resolve: a tailnet name is meaningless to the platform's resolver and
/// MagicDNS resolves inside the transport grain, so destinations pass
/// through as written and the scope check is name-side (see
/// `admit_for_transport`).
///
/// Inbound frames are relayed verbatim: their source addresses are
/// tailnet addresses, which the platform's SSRF floor would refuse —
/// correctly for its own network, wrongly for this one. Filtering them
/// is the transport's business and its tailnet ACLs'.
async fn associate_via_transport(
    client: UnixStream,
    rest: Vec<u8>,
    broker: Arc<Broker>,
    subject: String,
    data_dir: std::path::PathBuf,
    transport_sock: std::path::PathBuf,
) -> std::io::Result<()> {
    let mut up = match connect_transport(&transport_sock).await {
        Ok(s) => s,
        Err(_) => {
            let mut client = client;
            let _ = client.write_all(Deny::TransportUnavailable.response()).await;
            return Ok(());
        }
    };
    // Open the association on the transport and wait for its 200.
    if up.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n").await.is_err() {
        let mut client = client;
        let _ = client.write_all(Deny::TransportUnavailable.response()).await;
        return Ok(());
    }
    let mut head = Vec::with_capacity(128);
    let mut tmp = [0u8; 128];
    loop {
        if find_subslice(&head, b"\r\n\r\n").is_some() {
            break;
        }
        if head.len() > 8192 {
            let mut client = client;
            let _ = client.write_all(Deny::TransportRefused.response()).await;
            return Ok(());
        }
        match up.read(&mut tmp).await {
            Ok(0) | Err(_) => {
                let mut client = client;
                let _ = client.write_all(Deny::TransportUnavailable.response()).await;
                return Ok(());
            }
            Ok(n) => head.extend_from_slice(&tmp[..n]),
        }
    }
    if !String::from_utf8_lossy(&head)
        .split_whitespace()
        .nth(1)
        .map(|c| c == "200")
        .unwrap_or(false)
    {
        let mut client = client;
        let _ = client.write_all(Deny::TransportRefused.response()).await;
        return Ok(());
    }

    let mut assoc = AssocState::new(broker, subject, data_dir);
    if assoc.mode != "all" {
        audit(&assoc.broker, &assoc.subject, "ASSOCIATE".to_string(), AuditStatus::Ok, None);
    }
    let (client_read, mut client_write) = client.into_split();
    client_write.write_all(b"HTTP/1.1 200 Association Established\r\n\r\n").await?;
    let (up_read, mut up_write) = up.into_split();
    let mut reader = std::io::Cursor::new(rest).chain(client_read);

    // Inbound: transport → consumer, verbatim.
    let inbound = tokio::task::spawn_local(async move {
        let mut up_reader = up_read;
        while let Ok(Some((src, data))) = read_frame(&mut up_reader).await {
            if write_frame(&mut client_write, &src, &data).await.is_err() {
                break;
            }
        }
    });

    // Outbound: consumer → transport, one admission check per datagram.
    let result = async {
        while let Some((dest, data)) = read_frame(&mut reader).await? {
            if !assoc.admit_for_transport(&dest) {
                continue; // dropped; UDP has no per-datagram error channel
            }
            if write_frame(&mut up_write, &dest, &data).await.is_err() {
                break;
            }
        }
        Ok(())
    }
    .await;
    inbound.abort();
    result
}

/// Serve one `ASSOCIATE` upgrade: bind the association's UDP socket,
/// answer 200, then relay frames↔datagrams until the grain closes the
/// stream. Inbound datagrams from public sources are framed back with
/// their source address (that's what makes DHT request/response work);
/// private/metadata sources are dropped.
async fn handle_associate(
    client: UnixStream,
    rest: Vec<u8>,
    broker: Arc<Broker>,
    subject: String,
    data_dir: std::path::PathBuf,
) -> std::io::Result<()> {
    // A transport carries its own network, so it terminates ASSOCIATE
    // itself (egress-tailscale binds one tailnet-side UDP socket per
    // association). The platform admits and audits, then relays frames —
    // it must NOT bind a host UDP socket, which would send the datagrams
    // out the wrong network entirely.
    if let Some((_, Reach::Transport(sock))) = resolve_egress(&broker, &subject, &data_dir) {
        return associate_via_transport(client, rest, broker, subject, data_dir, sock).await;
    }
    let udp = match tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            let mut client = client;
            let _ = client
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Err(e);
        }
    };
    let mut assoc = AssocState::new(broker, subject, data_dir);
    // One audit row per association open — the association is the
    // auditable unit; per-host rows follow as destinations show up.
    if assoc.mode != "all" {
        audit(&assoc.broker, &assoc.subject, "ASSOCIATE".to_string(), AuditStatus::Ok, None);
    }
    let (read_half, mut write_half) = client.into_split();
    write_half.write_all(b"HTTP/1.1 200 Association Established\r\n\r\n").await?;
    // `rest` (bytes buffered past the request head) is the start of the
    // frame stream if the client pipelined.
    let mut reader = std::io::Cursor::new(rest).chain(read_half);

    let inbound = {
        let udp = udp.clone();
        tokio::task::spawn_local(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, src)) = udp.recv_from(&mut buf).await else { break };
                if ip_is_blocked(src.ip(), false) {
                    continue;
                }
                if write_frame(&mut write_half, &src.to_string(), &buf[..n]).await.is_err() {
                    break;
                }
            }
        })
    };

    let result = async {
        while let Some((dest, data)) = read_frame(&mut reader).await? {
            assoc.forward(&udp, &dest, &data).await;
        }
        Ok(())
    }
    .await;
    // The inbound pump holds the write half and the socket — abort it
    // whether we ended cleanly or on a stream error, or it would sit on
    // recv_from forever.
    inbound.abort();
    result
}

/// Should this contact land in the audit stream + domain ledger?
/// `quiet` ('all' mode) mutes allowed traffic only — denials always
/// record, whatever the mode: they're rare, high-signal, and the
/// blocked/denied counters are how a probing grain gets noticed.
fn should_record(quiet: bool, allowed: bool) -> bool {
    !quiet || !allowed
}

/// Map a proxy decision to its ledger record.
fn contact_of<T>(result: &Result<(T, &'static str), Deny>) -> EgressContact {
    match result {
        Ok((_, via)) => EgressContact::Allowed { via },
        Err(Deny::ApprovalPending) => EgressContact::Pending,
        Err(_) => EgressContact::Denied,
    }
}

// ---------------------------------------------------------------------------
// ADMIT / REACH.
//
// One outbound connection is two separable decisions, and keeping them
// apart is what lets the same authority check serve different networks:
//
//   ADMIT — may this grain ASK for this host? Decided purely on the
//     requested host string against the policy, the admin grants, and
//     the ledger. No DNS, no I/O, no notion of where the bytes will
//     actually go. Shared by TCP and UDP (they used to carry duplicate
//     copies of this match).
//
//   REACH — can this destination be dialed, and on which network? This
//     is where DNS happens and where the SSRF/LAN floor applies, because
//     both are properties of the *network being dialed*, not of the
//     authority. `reach_direct` is the platform's own network.
//
// Today there is exactly one reach (the platform's). The split is what
// makes a second one (a grain-provided transport — a tailnet, a VPN)
// a matter of choosing a reach rather than bypassing the whole proxy,
// which is what routing does now. See docs/egress-caps.md.
// ---------------------------------------------------------------------------

/// The outcome of ADMIT: this grain is authorized to *attempt* this
/// host. Carries the two things the reach step needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Admission {
    /// Approval provenance, stamped on the ledger row:
    /// `"auto"` (an any-host scope) | `"capability"` (named explicitly).
    via: &'static str,
}

/// ADMIT — the authority decision for one outbound destination. Pure:
/// nothing here resolves, dials, or touches the network.
///
/// `states` is the instance's live ledger (`egress_domains` rows) — a
/// blocked entry overrides everything. With `prompt` set, a name
/// permitted only by an "any host" policy additionally needs a ledger
/// approval; hosts the capability names explicitly never prompt (that
/// consent happened when the scope was set).
///
/// Nothing here knows about private ranges. A capability scoped to a LAN
/// address is an ordinary scope entry; whether the dial is permitted to
/// land there is decided by its REACH.
fn admit(
    host: &str,
    policy: &EgressPolicy,
    states: &[EgressDomainState],
    prompt: bool,
    proto: Proto,
) -> Result<Admission, Deny> {
    if state_matches(host, states, |s| s.blocked) {
        return Err(Deny::DomainBlocked);
    }
    let target = check_host(host, policy, proto)?;
    let via = match target {
        Target::AnyHostName => {
            if prompt && !state_matches(host, states, |s| s.approved) {
                return Err(Deny::ApprovalPending);
            }
            // In prompt mode an approved row already carries the
            // owner's stamp (COALESCE keeps it); "auto" only lands on
            // auto-mode first contacts.
            "auto"
        }
        Target::AnyHostIpLiteral => {
            // UDP-only (check_host never yields this for TCP): a bare
            // literal can't be parked for host-by-host consent — a peer
            // swarm would flood the queue — so prompt mode refuses it
            // outright rather than pending it.
            if prompt {
                return Err(Deny::UdpPromptIpLiteral);
            }
            "auto"
        }
        Target::AllowlistedName | Target::AllowlistedIpLiteral => "capability",
    };
    Ok(Admission { via })
}

/// REACH, platform network — resolve the host ourselves, apply the
/// SSRF/LAN floor to every resolved address, and dial the first that
/// survives.
///
/// Resolving here (rather than letting the grain hand us an address) and
/// connecting to the *resolved* `SocketAddr` without re-resolving is what
/// closes the DNS-rebinding window: there is no gap between the address
/// we checked and the address we dial.
async fn reach_direct(
    host: &str,
    port: u16,
    allow_private: bool,
    connect_timeout: Duration,
) -> Result<TcpStream, Deny> {
    let addrs: Vec<std::net::SocketAddr> =
        tokio::net::lookup_host((host, port)).await.map_err(|_| Deny::Unresolvable)?.collect();
    if addrs.is_empty() {
        return Err(Deny::Unresolvable);
    }
    let mut saw_blocked = false;
    let mut tried = false;
    for addr in addrs {
        if ip_is_blocked(addr.ip(), allow_private) {
            saw_blocked = true;
            continue;
        }
        tried = true;
        if let Ok(s) = timed_connect(addr, connect_timeout).await {
            return Ok(s);
        }
    }
    if saw_blocked {
        Err(Deny::BlockedAddress)
    } else if tried {
        Err(Deny::ConnectFailed)
    } else {
        Err(Deny::Unresolvable)
    }
}

/// One bounded TCP dial. A black-holed address (firewalled, or a host
/// that simply never answers the SYN) must not hold a connection — and
/// its slot under the grain's cap — for the kernel's minutes-long
/// default; the timeout is reported as an ordinary connect error so the
/// caller falls through to the next address.
async fn timed_connect(
    addr: std::net::SocketAddr,
    connect_timeout: Duration,
) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(connect_timeout, TcpStream::connect(addr)).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("connect {addr}: timed out after {connect_timeout:?}"),
        )),
    }
}

/// REACH, transport network — hand the dial to a grain that carries a
/// network the platform does not have (a tailnet, a VPN).
///
/// The transport already speaks CONNECT-over-UDS on `egress-out.sock`, so
/// this forwards the same request the grain made and splices the tunnel.
/// The platform's SSRF/LAN floor is deliberately NOT applied: the
/// destination lives on the user's own network, whose authority is the
/// transport grain itself, and the floor would refuse exactly the
/// addresses that network exists to reach.
///
/// Note what has changed versus the old routing splice: the connection
/// has already been ADMITTED against the consumer's own capability scope
/// and AUDITED under the consumer's subject before we get here. Routing
/// used to bypass all of that by splicing the raw socket at launch.
async fn reach_transport(
    transport_sock: &std::path::Path,
    host: &str,
    port: u16,
) -> Result<UnixStream, Deny> {
    let mut up = connect_transport(transport_sock).await.map_err(|_| Deny::TransportUnavailable)?;
    let req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    up.write_all(req.as_bytes()).await.map_err(|_| Deny::TransportUnavailable)?;
    // Read just the status line/head; the transport answers 200 then goes
    // binary, so stop at the blank line and splice from there.
    let mut buf = Vec::with_capacity(256);
    let mut tmp = [0u8; 256];
    loop {
        if find_subslice(&buf, b"\r\n\r\n").is_some() {
            break;
        }
        if buf.len() > 8192 {
            return Err(Deny::TransportRefused);
        }
        let n = up.read(&mut tmp).await.map_err(|_| Deny::TransportUnavailable)?;
        if n == 0 {
            return Err(Deny::TransportUnavailable);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    if !head.split_whitespace().nth(1).map(|c| c == "200").unwrap_or(false) {
        return Err(Deny::TransportRefused);
    }
    Ok(up)
}

/// Starts a transport grain by instance id; resolves to whether it is
/// now running. Installed by the supervisor ([`set_transport_waker`]).
pub type TransportWaker =
    std::rc::Rc<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool>>>>;

thread_local! {
    // The proxies run on the supervisor's LocalSet thread, so the hook
    // the supervisor installs there is the one every proxy sees.
    static TRANSPORT_WAKER: std::cell::RefCell<Option<TransportWaker>> =
        const { std::cell::RefCell::new(None) };
}

/// Let the proxy wake a stopped transport on demand: a connection whose
/// capability reaches a transport that isn't listening (hibernated,
/// crashed, stopped by hand) asks for it to be started and retries,
/// rather than failing — the egress twin of HTTP wake-on-call. Only an
/// already-admitted connection can trigger it, so it grants no reach.
pub fn set_transport_waker(waker: TransportWaker) {
    TRANSPORT_WAKER.with(|w| *w.borrow_mut() = Some(waker));
}

/// How long a woken transport gets to bind its socket after the start.
const TRANSPORT_WAKE_GRACE: Duration = Duration::from_secs(10);

/// Connect to a transport's `egress-out.sock`, waking the transport
/// once if nothing is listening. The provider id is the instance dir
/// the socket lives in (`instances/<id>/run/egress-out.sock`).
async fn connect_transport(sock: &std::path::Path) -> std::io::Result<UnixStream> {
    let first = match UnixStream::connect(sock).await {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    let waker = TRANSPORT_WAKER.with(|w| w.borrow().clone());
    let provider = sock
        .parent()
        .and_then(|run| run.parent())
        .and_then(|inst| inst.file_name())
        .and_then(|id| id.to_str())
        .map(str::to_owned);
    let (Some(waker), Some(provider)) = (waker, provider) else {
        return Err(first);
    };
    tracing::info!(provider = %provider, "egress: transport not listening; waking it");
    if !waker(provider).await {
        return Err(first);
    }
    let deadline = tokio::time::Instant::now() + TRANSPORT_WAKE_GRACE;
    loop {
        match UnixStream::connect(sock).await {
            Ok(s) => return Ok(s),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// Where the bytes go once admitted. `Direct` is the platform's own
/// (floored) dial; `Transport` is a grain-provided network.
enum Upstream {
    Direct(TcpStream),
    Transport(UnixStream),
}

/// ADMIT then REACH for one TCP connection: the open upstream plus the
/// approval stamp for the ledger, or the refusal.
///
/// `reach` comes from the capability that admitted the host, so which
/// network a connection leaves on is a property of the authority used,
/// not of the grain.
async fn resolve_checked(
    host: &str,
    port: u16,
    policy: &EgressPolicy,
    states: &[EgressDomainState],
    prompt: bool,
    reach: &Reach,
    limits: &Limits,
) -> Result<(Upstream, &'static str), Deny> {
    let adm = admit(host, policy, states, prompt, Proto::Tcp)?;
    let up = match reach {
        Reach::Platform => {
            Upstream::Direct(reach_direct(host, port, false, limits.connect_timeout).await?)
        }
        // LAN reach unlocks the private ranges ONLY for an IP literal.
        // `check_host` has already established that a literal is named
        // explicitly by the scope (an any-host scope refuses bare literals
        // over TCP), so this is "an address the owner wrote down".
        //
        // A NAME never unlocks them, even on a LAN capability: a public
        // name resolving to a private address is the DNS-rebinding attack,
        // and the resolve-side check must keep refusing it. The old
        // `private_egress` design got this right by only ever granting
        // literals; moving the decision to the reach must not lose it.
        Reach::Lan => Upstream::Direct(
            reach_direct(host, port, is_ip_literal(host), limits.connect_timeout).await?,
        ),
        Reach::Transport(sock) => Upstream::Transport(reach_transport(sock, host, port).await?),
    };
    Ok((up, adm.via))
}

/// Write any buffered preamble upstream, then splice the tunnel. Both
/// reaches are byte-identical from here — the difference is only which
/// network the far end sits on.
async fn splice_upstream(
    client: &mut UnixStream,
    upstream: Upstream,
    preamble: &[u8],
    idle: Option<Duration>,
) -> std::io::Result<()> {
    match upstream {
        Upstream::Direct(mut up) => {
            if !preamble.is_empty() {
                up.write_all(preamble).await?;
            }
            relay(client, &mut up, idle).await.ok();
        }
        Upstream::Transport(mut up) => {
            if !preamble.is_empty() {
                up.write_all(preamble).await?;
            }
            relay(client, &mut up, idle).await.ok();
        }
    }
    Ok(())
}

/// `tokio::io::copy_bidirectional` with an idle clock: bytes in either
/// direction reset it, and a tunnel that stays silent for `idle` is
/// closed from both ends. Half-close is honoured like the tokio
/// version's (EOF on one side shuts down the other side's write half
/// and the surviving direction keeps flowing until it too ends).
///
/// `None` means no idle limit at all.
async fn relay<A, B>(a: &mut A, b: &mut B, idle: Option<Duration>) -> std::io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    let mut abuf = vec![0u8; 16 * 1024];
    let mut bbuf = vec![0u8; 16 * 1024];
    let (mut a_open, mut b_open) = (true, true);
    // "Never" is a year: long past any real session, and well inside the
    // range `Instant` arithmetic supports.
    let idle = idle.unwrap_or(Duration::from_secs(365 * 24 * 3600));
    let timer = tokio::time::sleep(idle);
    tokio::pin!(timer);
    while a_open || b_open {
        tokio::select! {
            r = ar.read(&mut abuf), if a_open => match r? {
                0 => {
                    a_open = false;
                    let _ = bw.shutdown().await;
                }
                n => {
                    bw.write_all(&abuf[..n]).await?;
                    timer.as_mut().reset(tokio::time::Instant::now() + idle);
                }
            },
            r = br.read(&mut bbuf), if b_open => match r? {
                0 => {
                    b_open = false;
                    let _ = aw.shutdown().await;
                }
                n => {
                    aw.write_all(&bbuf[..n]).await?;
                    timer.as_mut().reset(tokio::time::Instant::now() + idle);
                }
            },
            _ = &mut timer => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "egress tunnel idle timeout",
                ));
            }
        }
    }
    Ok(())
}

/// The network a connection leaves on, resolved from the admitting cap.
///
/// This is where the SSRF/LAN floor lives, and it is the ONLY thing that
/// decides it — the floor is a property of the dial being performed, not
/// of the target or of any per-host grant. `Platform` refuses private
/// ranges for everyone; `Lan` is the same dial with them permitted, and
/// is reachable only by holding a capability whose reach says so. The
/// hard block (loopback, 169.254.169.254 metadata, multicast) applies to
/// both, always.
#[derive(Debug, Clone)]
enum Reach {
    Platform,
    /// The platform's dial with private ranges permitted (docs/egress-caps.md).
    Lan,
    /// Path to the transport grain's `egress-out.sock`.
    Transport(std::path::PathBuf),
}

/// What kind of target passed the name-side check — only an
/// admin-granted IP literal unlocks the private ranges at resolve
/// time, and only an any-host name is subject to prompt-mode approval.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Name permitted only because the policy is "any host" — the one
    /// class prompt mode gates behind owner approval.
    AnyHostName,
    /// PUBLIC IP literal permitted under an "any host" policy — UDP
    /// only (swarm protocols address peers by bare IP:port; TCP keeps
    /// refusing literals under any-host). Prompt mode refuses these
    /// outright rather than flooding the consent queue.
    AnyHostIpLiteral,
    /// Name permitted by an explicit entry in the capability's scope
    /// (named deliberately, so it never prompts).
    AllowlistedName,
    /// IP literal named explicitly by the capability's scope. Whether it
    /// may sit in a private range is the REACH's call, not this one.
    AllowlistedIpLiteral,
}

/// Is this an IP literal (bare, or bracketed IPv6 like `[::1]`) rather
/// than a name? Load-bearing for LAN reach: only a literal may resolve
/// into a private range, because a literal IS its address — nothing is
/// resolved on the grain's behalf, so there is no rebinding window.
fn is_ip_literal(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .map(|h| h.parse::<IpAddr>().is_ok())
            .unwrap_or(false)
}

/// Allowlist check on the *name* the grain asked for (pre-resolution).
/// `proto` scopes which allowlist entries apply (`tcp:`/`udp:`
/// prefixes; bare entries cover both) and selects the IP-literal rule:
/// TCP refuses bare literals under an "any host" policy, UDP permits
/// public ones (see `Target::AnyHostIpLiteral`).
fn check_host(host: &str, policy: &EgressPolicy, proto: Proto) -> Result<Target, Deny> {
    let host = host.trim_end_matches('.'); // drop FQDN trailing dot
    let is_ip_literal = is_ip_literal(host);
    fn applicable(entry: &str, proto: Proto) -> Option<&str> {
        entry_for_proto(entry, proto)
    }

    if is_ip_literal {
        // IP literals bypass name allowlisting, so over TCP they must
        // be named explicitly — never permitted by an empty ("any
        // host") policy. Over UDP an empty policy permits public
        // literals (the SSRF filter still applies at resolve time).
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let strip = |a: &str| a.trim_start_matches('[').trim_end_matches(']').to_string();
        if policy.allow.iter().filter_map(|e| applicable(e, proto)).any(|a| strip(a) == bare) {
            return Ok(Target::AllowlistedIpLiteral);
        }
        if policy.allow.is_empty() && proto == Proto::Udp {
            return Ok(Target::AnyHostIpLiteral);
        }
        return Err(Deny::IpLiteralNotAllowlisted);
    }

    if policy.allow.is_empty() {
        return Ok(Target::AnyHostName); // any host (still SSRF-filtered after resolve)
    }
    if policy
        .allow
        .iter()
        .filter_map(|e| applicable(e, proto))
        .any(|entry| host_matches(host, entry))
    {
        Ok(Target::AllowlistedName)
    } else {
        Err(Deny::NotAllowlisted)
    }
}

/// Grant-time validation for the admin surface: a private-egress grant
/// must name a private-range IP literal — a real LAN destination. Names
/// are refused (they'd re-open the rebinding vector the resolve-side
/// check closes), public addresses are refused (the manifest allowlist
/// already handles those), and hard-blocked addresses (loopback,
/// link-local/metadata) are refused outright — the proxy would ignore
/// such a grant anyway, but it should never exist.
pub fn private_egress_grantable(host: &str) -> Result<(), String> {
    let bare = host.trim().trim_start_matches('[').trim_end_matches(']');
    let ip: IpAddr = bare
        .parse()
        .map_err(|_| format!("{host:?} is not an IP literal — private-egress grants name the exact address, never a DNS name"))?;
    if ip_is_hard_blocked(ip) {
        return Err(format!("{host} is loopback/link-local/metadata — never grantable"));
    }
    if !ip_is_private(ip) {
        return Err(format!(
            "{host} is a public address — use the manifest's egress allowlist for public hosts"
        ));
    }
    Ok(())
}

/// Does the requested host match any ledger entry passing `pred`
/// (blocked, approved, …)? Entries are stored normalized (lowercase,
/// no brackets/trailing dot) and use the same syntax as the allowlist:
/// exact names, IP literals, or `*.example.com` wildcards.
fn state_matches(
    host: &str,
    states: &[EgressDomainState],
    pred: impl Fn(&EgressDomainState) -> bool,
) -> bool {
    let bare = host.trim_end_matches('.').trim_start_matches('[').trim_end_matches(']');
    states.iter().filter(|s| pred(s)).any(|s| host_matches(bare, &s.host))
}

/// Does `host` match allowlist `entry`? Exact (case-insensitive), or a
/// wildcard `*.example.com` / `.example.com` matching the apex
/// (`example.com`) and any subdomain (`a.b.example.com`).
fn host_matches(host: &str, entry: &str) -> bool {
    // One definition of the platform's host-pattern semantics, shared with
    // the egress scope algebra (broker::egress_scope). The allowlist and a
    // capability's scope must agree on what `*.example.com` covers, or
    // attenuation would mean something different from admission.
    darude_broker::pattern_matches_host(entry, host)
}

/// SSRF guard: is this a non-public address the proxy must refuse?
/// `allow_private` — set only for an IP literal carrying an admin
/// `private_egress` grant — permits the merely-private ranges (RFC1918,
/// CGNAT, ULA: real LAN destinations an admin can authorize) but never
/// the hard block (loopback, link-local/metadata, multicast, reserved:
/// platform sockets and cloud credentials, not devices).
pub fn ip_is_blocked(ip: IpAddr, allow_private: bool) -> bool {
    if ip_is_hard_blocked(ip) {
        return true;
    }
    !allow_private && ip_is_private(ip)
}

/// If `v6` embeds an IPv4 address the sandbox could actually reach an
/// internal host through, return it — so the v4 rules apply to the embedded
/// address. Covers three ways a hostile DNS record can smuggle a v4 target
/// past a naive v6 filter:
///   * `::ffff:a.b.c.d`  — v4-mapped (the common one)
///   * `::a.b.c.d`       — v4-compatible (`::/96`, deprecated but still
///     routed on some stacks)
///   * `64:ff9b::a.b.c.d` — the NAT64 well-known prefix (`64:ff9b::/96`);
///     on a host with a NAT64 gateway this reaches the embedded v4, so
///     `64:ff9b::7f00:1` is loopback.
///
/// `Ipv6Addr::to_ipv4()` catches the first two (mapped *and* compatible);
/// NAT64 has a non-zero high word, so it needs an explicit test.
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4() {
        return Some(v4);
    }
    let seg = v6.segments();
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6].iter().all(|s| *s == 0) {
        return Some(Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        ));
    }
    None
}

/// Ranges no egress target may ever be, allowlisted or not.
fn ip_is_hard_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0                                   // 0.0.0.0/8 "this network"
                || o[0] == 127                          // loopback
                || (o[0] == 169 && o[1] == 254)         // link-local incl 169.254.169.254 metadata
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)     // 192.0.0.0/24 IETF
                || (o[0] == 192 && o[1] == 0 && o[2] == 2)     // TEST-NET-1
                || (o[0] == 192 && o[1] == 88 && o[2] == 99)   // 192.88.99/24 6to4 relay anycast
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18/15 benchmarking
                || o[0] >= 224 // multicast (224/4) + reserved/broadcast (240/4, 255…)
        }
        IpAddr::V6(v6) => {
            // v4-mapped/compatible/NAT64 → apply the v4 rules to the target
            // the sandbox would actually reach.
            if let Some(v4) = embedded_ipv4(v6) {
                return ip_is_hard_blocked(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80          // fe80::/10 link-local
                || seg[0] == 0x2002                     // 2002::/16 6to4
                || (seg[0] == 0x2001 && seg[1] == 0) // 2001::/32 Teredo
        }
    }
}

/// Private-use ranges: refused for resolved names and manifest entries,
/// permitted for an admin-granted IP literal.
fn ip_is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 10                                  // 10/8 private
                || (o[0] == 172 && (16..=31).contains(&o[1])) // 172.16/12 private
                || (o[0] == 192 && o[1] == 168)         // 192.168/16 private
                || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64/10 CGNAT
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4(v6) {
                return ip_is_private(IpAddr::V4(v4));
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
        }
    }
}

fn audit(
    broker: &Broker,
    subject: &str,
    operation: String,
    status: AuditStatus,
    error: Option<String>,
) {
    let _ = broker.audit(&AuditInput {
        caretaker_id: format!("egress:{subject}"),
        subject_id: subject.to_string(),
        session_id: None,
        interface: Some("net.egress".to_string()),
        operation,
        status,
        error,
    });
}

/// Split `host:port`, honoring `[ipv6]:port`. Falls back to `default`.
fn split_host_port(s: &str, default: u16) -> (String, u16) {
    if let Some(rest) = s.strip_prefix('[') {
        // [ipv6] or [ipv6]:port
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let after = &rest[end + 1..];
            let port = after.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default);
            return (host.to_string(), port);
        }
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => (h.to_string(), p.parse().unwrap_or(default)),
        _ => (s.to_string(), default),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn policy(allow: &[&str]) -> EgressPolicy {
        EgressPolicy::new(allow.iter().map(|s| s.to_string()).collect())
    }

    /// check_host over TCP with no admin private-egress grants (the
    /// common case).
    fn check(host: &str, p: &EgressPolicy) -> Result<Target, Deny> {
        check_host(host, p, Proto::Tcp)
    }

    #[test]
    fn empty_allowlist_permits_any_name() {
        assert!(check("api.openai.com", &policy(&[])).is_ok());
        assert!(check("example.org", &policy(&[])).is_ok());
    }

    #[test]
    fn empty_allowlist_still_rejects_ip_literals() {
        // An IP literal must never be reachable under "any host".
        assert_eq!(check("1.2.3.4", &policy(&[])), Err(Deny::IpLiteralNotAllowlisted));
        assert_eq!(check("[2606:4700::1]", &policy(&[])), Err(Deny::IpLiteralNotAllowlisted));
    }

    #[test]
    fn exact_allowlist() {
        let p = policy(&["api.openai.com"]);
        assert!(check("api.openai.com", &p).is_ok());
        assert_eq!(check("evil.com", &p), Err(Deny::NotAllowlisted));
        // exact entry does not match subdomains
        assert_eq!(check("x.api.openai.com", &p), Err(Deny::NotAllowlisted));
    }

    #[test]
    fn wildcard_allowlist_matches_apex_and_subdomains() {
        for entry in ["*.openai.com", ".openai.com"] {
            let p = policy(&[entry]);
            assert!(check("openai.com", &p).is_ok(), "{entry} apex");
            assert!(check("api.openai.com", &p).is_ok(), "{entry} sub");
            assert!(check("a.b.openai.com", &p).is_ok(), "{entry} deep");
            assert_eq!(check("openai.com.evil.com", &p), Err(Deny::NotAllowlisted));
            assert_eq!(check("notopenai.com", &p), Err(Deny::NotAllowlisted));
        }
    }

    #[test]
    fn ip_literal_must_be_explicitly_allowlisted() {
        let p = policy(&["10.0.0.5"]);
        // allowlisted literal passes the *name* check (SSRF still applies later)
        assert!(check("10.0.0.5", &p).is_ok());
        assert_eq!(check("10.0.0.6", &p), Err(Deny::IpLiteralNotAllowlisted));
    }

    #[test]
    fn trailing_dot_is_ignored() {
        let p = policy(&["api.openai.com"]);
        assert!(check("api.openai.com.", &p).is_ok());
    }

    #[test]
    fn lan_reach_unlocks_private_only_for_literals() {
        // The rebinding defense, restated for the capability model. A LAN
        // capability lets an explicitly-scoped IP LITERAL sit in a private
        // range — the address is written down, nothing is resolved on the
        // grain's behalf. A NAME never gets that, even on the same
        // capability: a public name resolving to a private address is the
        // rebinding attack, and moving the private-range decision from the
        // target to the reach must not quietly drop it.
        assert!(is_ip_literal("192.168.1.50"));
        assert!(is_ip_literal("[fc00::1]"));
        assert!(!is_ip_literal("ha.example.com"));
        assert!(!is_ip_literal("192.168.1.50.evil.com"));

        // What reach_direct is handed for each: literals true, names false.
        // (ip_is_blocked with allow_private=false refuses the private
        // resolution; with true it permits it.)
        assert!(!ip_is_blocked("192.168.1.50".parse().unwrap(), true));
        assert!(ip_is_blocked("192.168.1.50".parse().unwrap(), false));
        // The hard block holds either way — a LAN capability never reaches
        // loopback or the cloud metadata endpoint.
        assert!(ip_is_blocked("127.0.0.1".parse().unwrap(), true));
        assert!(ip_is_blocked("169.254.169.254".parse().unwrap(), true));
    }

    #[test]
    fn ssrf_blocks_internal_v4() {
        for s in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(ip_is_blocked(s.parse().unwrap(), false), "{s} should be blocked");
        }
    }

    #[test]
    fn ssrf_blocks_reserved_v4_ranges() {
        // 6to4 relay anycast and the benchmarking range are hard-blocked even
        // with a grant. (TEST-NET-2/3 are left reachable on purpose — the UDP
        // any-host tests use them as unroutable public stand-ins.)
        for s in ["192.88.99.1", "198.18.0.1", "198.19.255.1"] {
            assert!(ip_is_hard_blocked(s.parse().unwrap()), "{s} should be hard-blocked");
        }
    }

    #[test]
    fn ssrf_blocks_v6_embedded_and_transition_ranges() {
        // v4-compatible (::a.b.c.d) smuggling loopback / metadata past the
        // v6 branch.
        assert!(ip_is_blocked("::7f00:1".parse().unwrap(), false)); // ::127.0.0.1
        assert!(ip_is_blocked("::a9fe:a9fe".parse().unwrap(), false)); // ::169.254.169.254
                                                                       // NAT64 well-known prefix embedding an internal v4.
        assert!(ip_is_blocked("64:ff9b::7f00:1".parse().unwrap(), false)); // loopback
        assert!(ip_is_blocked("64:ff9b::a9fe:a9fe".parse().unwrap(), false)); // metadata
                                                                              // NAT64-embedded RFC1918: private, so refused for a resolved name
                                                                              // (the default, allow_private=false) just like a bare 10.0.0.1.
        assert!(ip_is_blocked("64:ff9b::a00:1".parse().unwrap(), false));
        assert!(ip_is_private("64:ff9b::a00:1".parse().unwrap()));
        // 6to4 and Teredo transition ranges.
        assert!(ip_is_blocked("2002::1".parse().unwrap(), false));
        assert!(ip_is_blocked("2001:0:1234::1".parse().unwrap(), false));
        // A real global v6 that merely starts with 0x2001 (documentation
        // 2001:db8::/32 is fine to reach as far as SSRF is concerned).
        assert!(!ip_is_hard_blocked("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn ssrf_allows_public_v4() {
        for s in ["1.1.1.1", "8.8.8.8", "140.82.121.4", "172.15.0.1", "172.32.0.1"] {
            assert!(!ip_is_blocked(s.parse().unwrap(), false), "{s} should be allowed");
        }
    }

    #[test]
    fn ssrf_blocks_internal_v6() {
        assert!(ip_is_blocked(IpAddr::V6(Ipv6Addr::LOCALHOST), false));
        assert!(ip_is_blocked(IpAddr::V6(Ipv6Addr::UNSPECIFIED), false));
        assert!(ip_is_blocked("fc00::1".parse().unwrap(), false)); // ULA
        assert!(ip_is_blocked("fe80::1".parse().unwrap(), false)); // link-local
        assert!(ip_is_blocked("ff02::1".parse().unwrap(), false)); // multicast
                                                                   // v4-mapped metadata address
        assert!(ip_is_blocked("::ffff:169.254.169.254".parse().unwrap(), false));
    }

    #[test]
    fn ssrf_allows_public_v6() {
        assert!(!ip_is_blocked("2606:4700:4700::1111".parse().unwrap(), false));
        assert!(!ip_is_blocked(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), false));
    }

    #[test]
    fn admin_grant_unlocks_private_but_not_hard_blocked() {
        // The carve-out: merely-private ranges open up for an IP literal
        // carrying an admin private-egress grant…
        for s in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "fc00::1",
            "::ffff:192.168.1.10",
        ] {
            assert!(ip_is_blocked(s.parse().unwrap(), false), "{s} blocked without a grant");
            assert!(!ip_is_blocked(s.parse().unwrap(), true), "{s} allowed when granted");
        }
        // …but the hard block holds no matter what: loopback reaches
        // platform sockets, link-local reaches cloud metadata.
        for s in ["127.0.0.1", "169.254.169.254", "0.0.0.0", "224.0.0.1", "::1", "fe80::1"] {
            assert!(ip_is_blocked(s.parse().unwrap(), true), "{s} must stay blocked");
        }
    }

    #[test]
    fn check_host_classifies_named_vs_any_host() {
        // The name check no longer knows anything about private ranges:
        // a LAN literal in scope classifies exactly like a public one.
        // Whether the dial may LAND there is the reach's call, which is
        // what let the whole private-egress grant mechanism go away.
        let p = policy(&["192.168.1.10", "1.2.3.4", "ha.example.com"]);
        assert_eq!(check_host("192.168.1.10", &p, Proto::Tcp), Ok(Target::AllowlistedIpLiteral));
        assert_eq!(check_host("1.2.3.4", &p, Proto::Tcp), Ok(Target::AllowlistedIpLiteral));
        assert_eq!(check_host("ha.example.com", &p, Proto::Tcp), Ok(Target::AllowlistedName));
        // A literal not in scope is still refused outright.
        assert_eq!(check_host("192.168.1.11", &p, Proto::Tcp), Err(Deny::IpLiteralNotAllowlisted));
        // Under an any-host scope, names classify as AnyHostName (the one
        // class prompt mode gates) and bare literals stay refused over TCP.
        let any = policy(&[]);
        assert_eq!(check_host("anything.example", &any, Proto::Tcp), Ok(Target::AnyHostName));
        assert_eq!(
            check_host("192.168.1.10", &any, Proto::Tcp),
            Err(Deny::IpLiteralNotAllowlisted)
        );
    }

    // --- the capability layer wired into the proxy (docs/egress-caps.md) ---

    /// A broker with `alice` owning `inst-1`.
    fn owned_instance() -> (Arc<Broker>, String) {
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let db = broker.db();
        let u = crate::users::create_user(&db, "alice", "Alice", "hunter2hunter2", true).unwrap();
        crate::owners::set_owner(&broker, "inst-1", &u.id, &["owner".to_string()]).unwrap();
        (broker, u.id)
    }

    #[test]
    fn instance_cap_is_minted_from_the_manifest_and_is_idempotent() {
        let (broker, owner) = owned_instance();
        let manifest = vec!["api.example.com".to_string()];
        let id = ensure_instance_egress_cap(&broker, "inst-1", &owner, &manifest).unwrap();
        assert!(id.is_some(), "an owned instance gets a capability");
        assert_eq!(
            broker.egress_authority("inst-1").unwrap(),
            Some(EgressScope::Hosts(manifest.clone()))
        );
        // Relaunching must not mint a second one.
        assert_eq!(ensure_instance_egress_cap(&broker, "inst-1", &owner, &manifest).unwrap(), id);
    }

    #[test]
    fn an_empty_manifest_allowlist_means_any() {
        // `egress: true` — the any-host shape — survives the translation.
        let (broker, owner) = owned_instance();
        ensure_instance_egress_cap(&broker, "inst-1", &owner, &[]).unwrap();
        assert_eq!(broker.egress_authority("inst-1").unwrap(), Some(EgressScope::Any));
    }

    #[test]
    fn owner_narrowing_binds_a_grain_whose_manifest_asks_for_more() {
        // The owner's root is the ceiling: a grain gets manifest ∩ root,
        // and a manifest reaching past it is trimmed rather than failing
        // the launch.
        let (broker, user_id) = owned_instance();
        let db = broker.db();
        let user_root = crate::users::ensure_user_root_cap(&db, &user_id).unwrap();
        broker
            .mint_egress_root(
                &user_id,
                &user_id,
                &user_root,
                &EgressScope::Hosts(vec!["*.example.com".into()]),
                "platform",
                Some("egress-root"),
            )
            .unwrap();
        ensure_instance_egress_cap(
            &broker,
            "inst-1",
            &user_id,
            &["api.example.com".to_string(), "elsewhere.com".to_string()],
        )
        .unwrap();
        assert_eq!(
            broker.egress_authority("inst-1").unwrap(),
            Some(EgressScope::Hosts(vec!["api.example.com".into()])),
            "the host outside the owner's root is dropped"
        );
    }

    #[test]
    fn a_grain_with_no_capability_has_no_egress() {
        // No cap, no egress — there is nothing else to consult. A grain
        // whose owner is gone, or that never got one, is simply denied.
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        assert!(resolve_egress(&broker, "inst-x", std::path::Path::new("/tmp")).is_none());
    }

    #[test]
    fn severing_the_cap_denies() {
        // The fail-open trap this shape exists to avoid: if any second
        // authority source survived, revoking a grain's last egress cap
        // would quietly restore it.
        let (broker, owner) = owned_instance();
        let manifest = vec!["api.example.com".to_string()];
        let cap =
            ensure_instance_egress_cap(&broker, "inst-1", &owner, &manifest).unwrap().unwrap();
        assert!(resolve_egress(&broker, "inst-1", std::path::Path::new("/tmp")).is_some());

        broker.sever(&cap, "revoked").unwrap();
        assert!(
            resolve_egress(&broker, "inst-1", std::path::Path::new("/tmp")).is_none(),
            "a severed cap must leave the grain with no egress at all"
        );
    }

    #[test]
    fn capability_scope_overrides_the_manifest_at_runtime() {
        // Once a cap exists it is authoritative: narrowing it takes effect
        // even though the manifest named the wider set at launch.
        let (broker, owner) = owned_instance();
        let manifest = vec!["a.example.com".to_string(), "b.example.com".to_string()];
        let cap =
            ensure_instance_egress_cap(&broker, "inst-1", &owner, &manifest).unwrap().unwrap();
        broker
            .db()
            .with(|c| -> anyhow::Result<()> {
                c.execute(
                    "UPDATE egress_scopes SET scope_json = ?1 WHERE cap_id = ?2",
                    rusqlite::params![
                        EgressScope::Hosts(vec!["a.example.com".into()]).to_column(),
                        cap
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        let (got, _) = resolve_egress(&broker, "inst-1", std::path::Path::new("/tmp")).unwrap();
        assert_eq!(got.allow, vec!["a.example.com".to_string()]);
    }

    // --- ADMIT: the authority decision, now testable without a network ---

    fn blocked(host: &str) -> EgressDomainState {
        EgressDomainState { host: host.into(), approved: false, blocked: true }
    }
    fn approved(host: &str) -> EgressDomainState {
        EgressDomainState { host: host.into(), approved: true, blocked: false }
    }

    #[test]
    fn admit_stamps_provenance() {
        // A host the capability names explicitly is "capability"; one
        // reached under an any-host scope is "auto" (and is what prompt
        // mode gates). Admission carries nothing else — in particular no
        // private-range verdict, which now belongs entirely to the reach.
        let p = policy(&["api.example.com", "1.2.3.4"]);
        assert_eq!(admit("api.example.com", &p, &[], false, Proto::Tcp).unwrap().via, "capability");
        assert_eq!(admit("1.2.3.4", &p, &[], false, Proto::Tcp).unwrap().via, "capability");
        assert_eq!(
            admit("anything.example", &policy(&[]), &[], false, Proto::Tcp).unwrap().via,
            "auto"
        );
        // A LAN literal in scope admits like any other — the floor is the
        // reach's business, not admission's.
        let lan = policy(&["192.168.1.20"]);
        assert_eq!(admit("192.168.1.20", &lan, &[], false, Proto::Tcp).unwrap().via, "capability");
    }

    #[test]
    fn admit_blocked_ledger_entry_overrides_everything() {
        // A block beats a manifest entry AND an admin grant — it is the
        // owner's kill switch for one host, so nothing outranks it.
        let p = policy(&["api.example.com", "192.168.1.20"]);
        assert_eq!(
            admit("api.example.com", &p, &[blocked("api.example.com")], false, Proto::Tcp),
            Err(Deny::DomainBlocked)
        );
        assert_eq!(
            admit("192.168.1.20", &p, &[blocked("192.168.1.20")], false, Proto::Tcp),
            Err(Deny::DomainBlocked)
        );
    }

    #[test]
    fn admit_prompt_mode_gates_only_any_host_names() {
        let any = policy(&[]);
        let named = policy(&["api.example.com"]);
        // An any-host name needs a ledger approval in prompt mode…
        assert_eq!(
            admit("anything.example", &any, &[], true, Proto::Tcp),
            Err(Deny::ApprovalPending)
        );
        // …and passes once approved.
        let a = admit("anything.example", &any, &[approved("anything.example")], true, Proto::Tcp)
            .unwrap();
        assert_eq!(a.via, "auto");
        // A host the scope names explicitly never prompts — that consent
        // happened when the scope was set.
        assert_eq!(
            admit("api.example.com", &named, &[], true, Proto::Tcp).unwrap().via,
            "capability"
        );
    }

    #[test]
    fn admit_udp_bare_literal_refused_in_prompt_mode() {
        // A swarm of bare literals can't be parked host-by-host, so
        // prompt mode refuses outright rather than pending. (TCP never
        // reaches this class — check_host refuses unlisted literals.)
        let any = policy(&[]);
        assert_eq!(admit("9.9.9.9", &any, &[], true, Proto::Udp), Err(Deny::UdpPromptIpLiteral));
        // In auto mode the same datagram target is allowed.
        assert_eq!(admit("9.9.9.9", &any, &[], false, Proto::Udp).unwrap().via, "auto");
    }

    #[test]
    fn grantable_hosts_are_private_literals_only() {
        // Grant-time validation for the admin surface.
        assert!(private_egress_grantable("192.168.1.10").is_ok());
        assert!(private_egress_grantable("10.0.0.5").is_ok());
        assert!(private_egress_grantable("[fc00::1]").is_ok());
        // Names would re-open the rebinding vector.
        assert!(private_egress_grantable("ha.local").is_err());
        // Public addresses belong in the manifest allowlist.
        assert!(private_egress_grantable("1.2.3.4").is_err());
        // Hard-blocked addresses are never grantable.
        assert!(private_egress_grantable("127.0.0.1").is_err());
        assert!(private_egress_grantable("169.254.169.254").is_err());
    }

    #[test]
    fn ledger_entries_match_like_the_allowlist() {
        let states = vec![
            EgressDomainState { host: "tracker.example".into(), approved: false, blocked: true },
            EgressDomainState { host: "*.ads.example".into(), approved: false, blocked: true },
            EgressDomainState { host: "1.2.3.4".into(), approved: false, blocked: true },
            EgressDomainState { host: "api.example".into(), approved: true, blocked: false },
        ];
        let blocked = |h: &str| state_matches(h, &states, |s| s.blocked);
        let approved = |h: &str| state_matches(h, &states, |s| s.approved);
        assert!(blocked("tracker.example"));
        assert!(blocked("Tracker.Example.")); // case + FQDN dot
        assert!(blocked("ads.example")); // wildcard apex
        assert!(blocked("cdn.ads.example")); // wildcard sub
        assert!(blocked("1.2.3.4"));
        assert!(!blocked("nottracker.example"));
        assert!(!blocked("api.example")); // approved ≠ blocked
        assert!(approved("api.example"));
        assert!(approved("API.example."));
        assert!(!approved("tracker.example"));
        assert!(!state_matches("anything", &[], |_| true));
    }

    #[test]
    fn host_port_parsing() {
        assert_eq!(split_host_port("api.openai.com:443", 80), ("api.openai.com".into(), 443));
        assert_eq!(split_host_port("api.openai.com", 80), ("api.openai.com".into(), 80));
        assert_eq!(split_host_port("[::1]:8443", 80), ("::1".into(), 8443));
        assert_eq!(split_host_port("[2606:4700::1]", 443), ("2606:4700::1".into(), 443));
    }

    // ── End-to-end proxy path (header parse → policy → audit → reply) ──

    use darude_broker::{Broker, Db};

    fn temp_sock(tag: &str) -> std::path::PathBuf {
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("darude-egress-test-{tag}-{nanos}.sock"))
    }

    async fn connect_and_get_status(sock: &std::path::Path, request: &[u8]) -> String {
        let mut c = UnixStream::connect(sock).await.unwrap();
        c.write_all(request).await.unwrap();
        let mut buf = vec![0u8; 256];
        let n = c.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    /// A stand-in transport grain: serve one CONNECT-over-UDS request the
    /// way `egress-tailscale`/`egress-filter` do, then echo. `accept`
    /// chooses whether it answers 200 or refuses, so the proxy's handling
    /// of both is exercised against a real socket rather than a mock.
    async fn serve_fake_transport(listener: UnixListener, accept: bool) {
        let Ok((mut s, _)) = listener.accept().await else { return };
        // Read the CONNECT head.
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        while find_subslice(&buf, b"\r\n\r\n").is_none() {
            let Ok(n) = s.read(&mut tmp).await else { return };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if !accept {
            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
            return;
        }
        let _ = s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
        // Echo whatever the grain sends through the tunnel, so the test
        // can prove bytes actually traverse it.
        loop {
            let Ok(n) = s.read(&mut tmp).await else { return };
            if n == 0 {
                return;
            }
            if s.write_all(&tmp[..n]).await.is_err() {
                return;
            }
        }
    }

    /// Give `subject` a transport-reach capability pointing at
    /// `provider`, with the fake transport's socket living where the
    /// proxy will look for it. Returns the data_dir to hand `start`.
    fn seed_transport_cap(
        broker: &Broker,
        subject: &str,
        provider: &str,
        allow: &[&str],
    ) -> std::path::PathBuf {
        let db = broker.db();
        let u = crate::users::create_user(&db, "t-owner", "T", "hunter2hunter2", true).unwrap();
        // The transport root chains under the owner's cap on the provider
        // grain — holding the grain is holding the network.
        crate::owners::set_owner(broker, provider, &u.id, &["owner".to_string()]).unwrap();
        let root =
            crate::users::ensure_transport_egress_root(broker, &db, &u.id, provider).unwrap();
        let scope = if allow.is_empty() {
            EgressScope::Any
        } else {
            EgressScope::Hosts(allow.iter().map(|s| s.to_string()).collect())
        };
        broker.attenuate_egress_cap(&root, subject, &scope, None).unwrap();
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let data_dir = std::env::temp_dir().join(format!("darude-egress-dd-{nanos}"));
        std::fs::create_dir_all(data_dir.join("instances").join(provider).join("run")).unwrap();
        data_dir
    }

    /// Give `subject` an egress capability scoped to `allow` (empty =
    /// any host). The proxy takes its allowlist from the capability, so
    /// this is what used to be `start(.., EgressPolicy::new(allow), ..)`.
    fn seed_egress_cap(broker: &Broker, subject: &str, allow: &[&str]) {
        let db = broker.db();
        let u = crate::users::create_user(&db, "t-owner", "T", "hunter2hunter2", true).unwrap();
        let root = crate::users::ensure_user_egress_root(broker, &db, &u.id).unwrap();
        let scope = if allow.is_empty() {
            EgressScope::Any
        } else {
            EgressScope::Hosts(allow.iter().map(|s| s.to_string()).collect())
        };
        broker.attenuate_egress_cap(&root, subject, &scope, None).unwrap();
    }

    /// Drive the proxy over a real UDS and assert the response status for
    /// a denied target. Runs on a LocalSet because `start` uses
    /// `spawn_local`.
    async fn assert_denied(allow: &[&str], request: &[u8]) {
        let sock = temp_sock("deny");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        seed_egress_cap(&broker, "inst-test", allow);
        start(listener, broker.clone(), "inst-test".to_string(), std::path::PathBuf::from("/tmp"));
        let resp = connect_and_get_status(&sock, request).await;
        assert!(resp.contains("403"), "expected 403, got: {resp:?}");
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn aborting_the_proxy_closes_its_listener() {
        // The supervisor aborts the handle when a grain stops. That must
        // close the listening socket itself: a stranded listener per
        // restart is the fd leak that exhausted platformd's RLIMIT_NOFILE.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let sock = temp_sock("abort");
                let listener = UnixListener::bind(&sock).unwrap();
                let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
                let proxy = start(listener, broker, "inst-test".into(), "/tmp".into());
                UnixStream::connect(&sock).await.expect("proxy accepts while running");
                proxy.abort();
                let _ = proxy.await;
                let err = UnixStream::connect(&sock).await.expect_err("listener closed");
                assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
                let _ = std::fs::remove_file(&sock);
            })
            .await;
    }

    #[tokio::test]
    async fn connect_to_unlisted_host_is_denied() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(assert_denied(
                &["api.openai.com"],
                b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n",
            ))
            .await;
    }

    #[tokio::test]
    async fn connect_to_ip_literal_is_denied_under_any_host() {
        // Empty allowlist = "any host", but a bare IP literal must still
        // be refused (it bypasses name filtering).
        let local = tokio::task::LocalSet::new();
        local.run_until(assert_denied(&[], b"CONNECT 1.2.3.4:443 HTTP/1.1\r\n\r\n")).await;
    }

    #[tokio::test]
    async fn manifest_allowlisted_private_literal_is_still_denied() {
        // The load-bearing property: a manifest (author/installer-
        // controlled) naming a private literal does NOT open the LAN.
        // The literal passes the name-side allowlist, then resolves
        // blocked — only an admin private_egress row would unlock it,
        // and the test broker has none.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(assert_denied(
                &["192.168.1.10"],
                b"CONNECT 192.168.1.10:8123 HTTP/1.1\r\n\r\n",
            ))
            .await;
    }

    #[tokio::test]
    async fn admin_blocked_domain_is_denied_and_ledger_records_it() {
        // The domain ledger in action: an "any host" grain gets one of
        // its domains blocked by an admin — the proxy refuses it on the
        // next connection, and the attempt lands in the ledger as a
        // denied contact.
        let sock = temp_sock("blocked");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        broker.block_egress_domain("inst-test", "evil.example", "admin1").unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let resp = connect_and_get_status(
                    &sock,
                    b"CONNECT evil.example:443 HTTP/1.1\r\nHost: evil.example:443\r\n\r\n",
                )
                .await;
                assert!(resp.contains("403"), "expected 403, got: {resp:?}");
            })
            .await;
        let row = broker
            .list_egress_domains()
            .unwrap()
            .into_iter()
            .find(|r| r.instance_id == "inst-test" && r.host == "evil.example")
            .unwrap();
        assert_eq!(row.denied_count, 1);
        assert!(row.blocked_at.is_some());
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn prompt_mode_parks_new_domain_until_approved() {
        // The owner-prompt flow end to end: an "any host" grain in
        // prompt mode asks for a new domain — refused with the
        // approval-pending reason and parked as pending. The owner
        // approves; the next connection passes the gate (here it then
        // dies at DNS on the .invalid name, which proves the gate — an
        // unresolvable host is only reachable *after* approval) and the
        // row keeps the owner's stamp instead of re-pending.
        let sock = temp_sock("prompt");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        broker.set_egress_mode("inst-test", "prompt", "owner1").unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let req = b"CONNECT api.new-tool.invalid:443 HTTP/1.1\r\n\r\n";
                let resp = connect_and_get_status(&sock, req).await;
                assert!(
                    resp.contains("403 Egress Approval Pending"),
                    "expected approval-pending 403, got: {resp:?}"
                );
                let pending = broker.list_pending_egress().unwrap();
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0].1, "api.new-tool.invalid");

                broker
                    .approve_egress_domain("inst-test", "api.new-tool.invalid", "owner1")
                    .unwrap();
                let resp = connect_and_get_status(&sock, req).await;
                // Past the gate now: the failure is plain 403 (DNS on
                // .invalid), not approval-pending.
                assert!(resp.contains("403 Forbidden"), "expected plain 403, got: {resp:?}");
            })
            .await;
        assert!(broker.list_pending_egress().unwrap().is_empty());
        let row = broker
            .list_egress_domains()
            .unwrap()
            .into_iter()
            .find(|r| r.host == "api.new-tool.invalid")
            .unwrap();
        assert_eq!(row.approved_by.as_deref(), Some("owner1"));
        assert!(row.pending_at.is_none());
        assert_eq!(row.denied_count, 2);
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn auto_mode_denial_never_prompts() {
        // In auto mode (no egress_modes row) a policy denial records a
        // denied contact but must not park anything pending — the
        // prompt queue stays empty.
        let sock = temp_sock("auto");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &["api.openai.com"]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let resp =
                    connect_and_get_status(&sock, b"CONNECT evil.example:443 HTTP/1.1\r\n\r\n")
                        .await;
                assert!(resp.contains("403 Forbidden"), "expected 403, got: {resp:?}");
            })
            .await;
        assert!(broker.list_pending_egress().unwrap().is_empty());
        let row = broker
            .list_egress_domains()
            .unwrap()
            .into_iter()
            .find(|r| r.host == "evil.example")
            .unwrap();
        assert!(row.pending_at.is_none());
        assert_eq!(row.denied_count, 1);
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn all_mode_mutes_allowed_traffic_only() {
        // quiet=false (auto/prompt): everything records.
        assert!(should_record(false, true));
        assert!(should_record(false, false));
        // quiet=true ('all'): allowed traffic is muted, denials record.
        assert!(!should_record(true, true));
        assert!(should_record(true, false));
    }

    #[tokio::test]
    async fn all_mode_still_records_and_audits_denials() {
        // 'all' mode is a recording opt-out, not an enforcement one: a
        // denied target (here a non-allowlisted IP literal) is still
        // refused, still lands in the ledger with a denied count, and
        // never parks anything pending (there is no prompt gate to wait
        // on). The allowed-path mute is covered by should_record above —
        // exercising it live would need a reachable public upstream.
        let sock = temp_sock("allmode");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        broker.set_egress_mode("inst-test", "all", "owner1").unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let resp =
                    connect_and_get_status(&sock, b"CONNECT 1.2.3.4:443 HTTP/1.1\r\n\r\n").await;
                assert!(resp.contains("403 Forbidden"), "expected 403, got: {resp:?}");
            })
            .await;
        assert!(broker.list_pending_egress().unwrap().is_empty());
        let row = broker
            .list_egress_domains()
            .unwrap()
            .into_iter()
            .find(|r| r.instance_id == "inst-test" && r.host == "1.2.3.4")
            .unwrap();
        assert_eq!(row.denied_count, 1);
        assert!(row.pending_at.is_none());
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn udp_any_host_permits_public_literals_only() {
        let any = policy(&[]);
        // The one deliberate TCP/UDP divergence: swarm protocols
        // address peers by bare IP:port, so any-host UDP admits
        // literals (SSRF still applies at resolve time)…
        assert_eq!(check_host("1.2.3.4", &any, Proto::Udp), Ok(Target::AnyHostIpLiteral));
        // …while TCP keeps refusing them.
        assert_eq!(check_host("1.2.3.4", &any, Proto::Tcp), Err(Deny::IpLiteralNotAllowlisted));
        // Names classify the same both ways.
        assert_eq!(check_host("tracker.example", &any, Proto::Udp), Ok(Target::AnyHostName));
    }

    #[test]
    fn proto_prefixes_scope_allowlist_entries() {
        let p = policy(&["udp:tracker.example.org", "tcp:api.example.com", "both.example.com"]);
        assert_eq!(check_host("tracker.example.org", &p, Proto::Udp), Ok(Target::AllowlistedName));
        assert_eq!(check_host("tracker.example.org", &p, Proto::Tcp), Err(Deny::NotAllowlisted));
        assert_eq!(check_host("api.example.com", &p, Proto::Tcp), Ok(Target::AllowlistedName));
        assert_eq!(check_host("api.example.com", &p, Proto::Udp), Err(Deny::NotAllowlisted));
        assert!(check_host("both.example.com", &p, Proto::Udp).is_ok());
        assert!(check_host("both.example.com", &p, Proto::Tcp).is_ok());
        // A non-empty allowlist is restrictive for both transports even
        // when no entry applies to one — it never decays to any-host.
        assert_eq!(check_host("1.2.3.4", &p, Proto::Udp), Err(Deny::IpLiteralNotAllowlisted));
        // Proto-scoped IP literals work too.
        let p2 = policy(&["udp:9.9.9.9"]);
        assert_eq!(check_host("9.9.9.9", &p2, Proto::Udp), Ok(Target::AllowlistedIpLiteral));
        assert_eq!(check_host("9.9.9.9", &p2, Proto::Tcp), Err(Deny::IpLiteralNotAllowlisted));
    }

    #[tokio::test]
    async fn frame_codec_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_frame(&mut a, "example.com:6969", b"hello").await.unwrap();
        write_frame(&mut a, "1.2.3.4:6881", &[]).await.unwrap();
        drop(a);
        assert_eq!(
            read_frame(&mut b).await.unwrap(),
            Some(("example.com:6969".into(), b"hello".to_vec()))
        );
        assert_eq!(read_frame(&mut b).await.unwrap(), Some(("1.2.3.4:6881".into(), vec![])));
        assert_eq!(read_frame(&mut b).await.unwrap(), None); // clean EOF
    }

    #[tokio::test]
    async fn udp_prompt_mode_parks_names_but_refuses_literals() {
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        broker.set_egress_mode("inst-test", "prompt", "owner1").unwrap();
        let mut assoc =
            AssocState::new(broker, "inst-test".into(), std::path::PathBuf::from("/tmp"));
        let any = policy(&[]);
        // A name gates on owner approval exactly like a TCP CONNECT…
        assert_eq!(
            assoc.resolve_udp("tracker.invalid", 6969, &any, &Reach::Platform).await.unwrap_err(),
            Deny::ApprovalPending
        );
        // …a bare literal is refused outright — a swarm would flood the
        // consent queue, so it never parks.
        assert_eq!(
            assoc.resolve_udp("198.51.100.7", 6881, &any, &Reach::Platform).await.unwrap_err(),
            Deny::UdpPromptIpLiteral
        );
    }

    #[tokio::test]
    async fn associate_applies_policy_and_records_per_host() {
        // End to end over the UDS: an any-host grain opens an
        // association and sends two datagrams — one to a private
        // literal (SSRF-blocked, recorded denied) and one to a public
        // TEST-NET-2 literal (allowed under any-host UDP, recorded
        // once; the packet itself vanishes into unrouted space, which
        // is fine — recording happens before the send).
        let sock = temp_sock("assoc");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n").await.unwrap();
                let mut buf = vec![0u8; 256];
                let n = c.read(&mut buf).await.unwrap();
                let resp = String::from_utf8_lossy(&buf[..n]);
                assert!(resp.contains("200"), "expected 200, got: {resp:?}");
                write_frame(&mut c, "10.0.0.1:6881", b"x").await.unwrap();
                write_frame(&mut c, "198.51.100.7:6881", b"x").await.unwrap();
                // Repeats must not double-record (per-host dedup).
                write_frame(&mut c, "198.51.100.7:6881", b"y").await.unwrap();
                // Half-close and wait for the proxy to drain the stream
                // (its clean EOF ends the association).
                drop(c);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            })
            .await;
        let rows = broker.list_egress_domains().unwrap();
        let denied = rows.iter().find(|r| r.host == "10.0.0.1").expect("denied row");
        assert_eq!((denied.denied_count, denied.ok_count), (1, 0));
        let allowed = rows.iter().find(|r| r.host == "198.51.100.7").expect("allowed row");
        assert_eq!((allowed.ok_count, allowed.denied_count), (1, 0));
        assert_eq!(allowed.approved_by.as_deref(), Some("auto"));
    }

    #[tokio::test]
    async fn associate_in_all_mode_records_nothing_for_allowed() {
        let sock = temp_sock("assoc-all");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        broker.set_egress_mode("inst-test", "all", "owner1").unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(
                    listener,
                    broker.clone(),
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                );
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n").await.unwrap();
                let mut buf = vec![0u8; 256];
                let n = c.read(&mut buf).await.unwrap();
                assert!(String::from_utf8_lossy(&buf[..n]).contains("200"));
                write_frame(&mut c, "198.51.100.7:6881", b"x").await.unwrap();
                drop(c);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            })
            .await;
        // The swarm host left no trace — that's the point of 'all'.
        assert!(broker.list_egress_domains().unwrap().is_empty());
    }

    /// A stand-in transport that terminates ASSOCIATE the way
    /// egress-tailscale does: answer 200, then echo each frame back with
    /// the destination as the source (a "reply" from the peer).
    async fn serve_fake_transport_assoc(listener: UnixListener) {
        let Ok((s, _)) = listener.accept().await else { return };
        let (read_half, mut write_half) = s.into_split();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        let mut reader = read_half;
        while find_subslice(&buf, b"\r\n\r\n").is_none() {
            let Ok(n) = reader.read(&mut tmp).await else { return };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if write_half.write_all(b"HTTP/1.1 200 Association Established\r\n\r\n").await.is_err() {
            return;
        }
        while let Ok(Some((dest, data))) = read_frame(&mut reader).await {
            if write_frame(&mut write_half, &dest, &data).await.is_err() {
                return;
            }
        }
    }

    #[tokio::test]
    async fn transport_reach_carries_udp_associations() {
        // egress-tailscale implements ASSOCIATE precisely so UDP services
        // on the tailnet (DNS, syncthing discovery, game servers) are
        // reachable from a routed grain. The platform must relay to it —
        // admitting and auditing on the way — rather than binding a host
        // UDP socket, which would send the datagrams out the wrong
        // network entirely.
        let sock = temp_sock("tr-assoc");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-1", &["home-nas"]);
        let up_sock = data_dir.join("instances").join("prov-1").join("run").join("egress-out.sock");
        let up = UnixListener::bind(&up_sock).unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                tokio::task::spawn_local(serve_fake_transport_assoc(up));
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n").await.unwrap();
                let mut buf = vec![0u8; 128];
                let n = c.read(&mut buf).await.unwrap();
                assert!(String::from_utf8_lossy(&buf[..n]).contains("200"));

                // A destination inside the consumer's scope round-trips.
                write_frame(&mut c, "home-nas:53", b"query").await.unwrap();
                let (src, data) = read_frame(&mut c).await.unwrap().expect("a reply frame");
                assert_eq!(src, "home-nas:53");
                assert_eq!(data, b"query");
            })
            .await;
        // Audited under the CONSUMER, name-side — the platform never
        // resolved `home-nas`, which it could not have done anyway.
        let rows = broker.list_egress_domains().unwrap();
        let row = rows.iter().find(|r| r.host == "home-nas").expect("ledger row");
        assert_eq!(row.instance_id, "inst-test");
        assert_eq!((row.ok_count, row.denied_count), (1, 0));
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn transport_udp_still_enforces_the_consumers_scope() {
        // Scope is checked per datagram, so a routed grain cannot reach a
        // tailnet host its capability never named.
        let sock = temp_sock("tr-assoc-deny");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-1", &["home-nas"]);
        let up_sock = data_dir.join("instances").join("prov-1").join("run").join("egress-out.sock");
        let up = UnixListener::bind(&up_sock).unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                tokio::task::spawn_local(serve_fake_transport_assoc(up));
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n").await.unwrap();
                let mut buf = vec![0u8; 128];
                let _ = c.read(&mut buf).await.unwrap();
                write_frame(&mut c, "not-in-scope:53", b"x").await.unwrap();
                drop(c);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            })
            .await;
        let rows = broker.list_egress_domains().unwrap();
        let row = rows.iter().find(|r| r.host == "not-in-scope").expect("denial recorded");
        assert_eq!((row.ok_count, row.denied_count), (0, 1));
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn transport_reach_tunnels_through_the_provider_socket() {
        // End to end over real sockets: a grain holding a transport-reach
        // capability CONNECTs, the proxy admits + audits it under the
        // GRAIN's subject, forwards the CONNECT to the transport, and
        // splices. This is the path that replaced the raw routing splice,
        // and the difference is that everything before the splice now
        // happens.
        let sock = temp_sock("tr-ok");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-1", &["home-nas"]);
        let up_sock = data_dir.join("instances").join("prov-1").join("run").join("egress-out.sock");
        let up = UnixListener::bind(&up_sock).unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                tokio::task::spawn_local(serve_fake_transport(up, true));
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"CONNECT home-nas:22 HTTP/1.1\r\nHost: home-nas:22\r\n\r\n")
                    .await
                    .unwrap();
                let mut buf = vec![0u8; 128];
                let n = c.read(&mut buf).await.unwrap();
                assert!(
                    String::from_utf8_lossy(&buf[..n]).contains("200"),
                    "proxy should establish the tunnel"
                );
                // Bytes really traverse the transport (it echoes).
                c.write_all(b"ping").await.unwrap();
                let n = c.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"ping");
            })
            .await;
        // Audited under the CONSUMER, before the transport ever saw it —
        // the property the old splice destroyed.
        let rows = broker.list_egress_domains().unwrap();
        let row = rows.iter().find(|r| r.host == "home-nas").expect("ledger row for the consumer");
        assert_eq!(row.instance_id, "inst-test");
        assert_eq!((row.ok_count, row.denied_count), (1, 0));
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn a_stopped_transport_is_woken_on_dial() {
        // The transport isn't listening (hibernated). The proxy asks the
        // installed waker to start it — here, by binding its socket — and
        // the same connection then tunnels through, instead of a 403.
        let sock = temp_sock("tr-wake");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-wake", &["home-nas"]);
        let up_sock =
            data_dir.join("instances").join("prov-wake").join("run").join("egress-out.sock");
        let woken = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (seen, up_sock2) = (woken.clone(), up_sock.clone());
                set_transport_waker(std::rc::Rc::new(move |id: String| {
                    seen.borrow_mut().push(id);
                    let up = UnixListener::bind(&up_sock2).unwrap();
                    tokio::task::spawn_local(serve_fake_transport(up, true));
                    Box::pin(async { true })
                }));
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let mut c = UnixStream::connect(&sock).await.unwrap();
                c.write_all(b"CONNECT home-nas:22 HTTP/1.1\r\nHost: home-nas:22\r\n\r\n")
                    .await
                    .unwrap();
                let mut buf = vec![0u8; 128];
                let n = c.read(&mut buf).await.unwrap();
                assert!(
                    String::from_utf8_lossy(&buf[..n]).contains("200"),
                    "woken transport should carry the connection: {}",
                    String::from_utf8_lossy(&buf[..n])
                );
                c.write_all(b"ping").await.unwrap();
                let n = c.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"ping");
            })
            .await;
        assert_eq!(*woken.borrow(), ["prov-wake"], "woke exactly the reached transport, once");
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn transport_reach_still_enforces_the_consumers_scope() {
        // The original finding: routing used to widen a narrowly-scoped
        // grain to whatever the provider allowed. Now the consumer's own
        // scope is checked first, so a host it never named is refused
        // before the transport is dialed at all.
        let sock = temp_sock("tr-scope");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-1", &["home-nas"]);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // Note: no transport is even listening — the refusal must
                // happen at admission, not at the dial.
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let resp = connect_and_get_status(
                    &sock,
                    b"CONNECT elsewhere.example:443 HTTP/1.1\r\n\r\n",
                )
                .await;
                assert!(resp.contains("403"), "expected 403, got: {resp:?}");
            })
            .await;
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn transport_failures_deny_rather_than_falling_back() {
        // A transport that is down, or that refuses, must NOT quietly
        // send the connection out the platform's own network — that is a
        // different network than the holder was granted.
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let data_dir = seed_transport_cap(&broker, "inst-test", "prov-1", &[]);

        // (a) transport not running: no socket bound at all.
        let sock = temp_sock("tr-down");
        let listener = UnixListener::bind(&sock).unwrap();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                start(listener, broker.clone(), "inst-test".into(), data_dir.clone());
                let resp =
                    connect_and_get_status(&sock, b"CONNECT example.com:443 HTTP/1.1\r\n\r\n")
                        .await;
                assert!(resp.contains("403"), "down transport should deny, got: {resp:?}");
            })
            .await;
        let _ = std::fs::remove_file(&sock);

        // (b) transport up but refusing.
        let sock2 = temp_sock("tr-refuse");
        let listener2 = UnixListener::bind(&sock2).unwrap();
        let up_sock = data_dir.join("instances").join("prov-1").join("run").join("egress-out.sock");
        let up = UnixListener::bind(&up_sock).unwrap();
        let local2 = tokio::task::LocalSet::new();
        local2
            .run_until(async {
                tokio::task::spawn_local(serve_fake_transport(up, false));
                start(listener2, broker.clone(), "inst-test".into(), data_dir.clone());
                let resp =
                    connect_and_get_status(&sock2, b"CONNECT example.com:443 HTTP/1.1\r\n\r\n")
                        .await;
                assert!(resp.contains("403"), "refusing transport should deny, got: {resp:?}");
            })
            .await;
        let _ = std::fs::remove_file(&sock2);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn non_proxy_request_is_bad_request() {
        // An origin-form request (no absolute URI, not CONNECT) isn't a
        // proxy request — reject it rather than guessing a target.
        let sock = temp_sock("badreq");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                start(listener, broker, "inst-test".into(), std::path::PathBuf::from("/tmp"));
                let resp =
                    connect_and_get_status(&sock, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
                assert!(resp.contains("400"), "expected 400, got: {resp:?}");
            })
            .await;
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn relay_passes_bytes_both_ways_and_honours_half_close() {
        // client <-> (relay) <-> upstream, all in memory.
        let (mut client, mut client_side) = tokio::io::duplex(4096);
        let (mut upstream, mut upstream_side) = tokio::io::duplex(4096);
        let relay_task = tokio::spawn(async move {
            relay(&mut client_side, &mut upstream_side, Some(Duration::from_secs(5))).await
        });
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        upstream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        upstream.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        // Client closes its write side: upstream sees EOF, its reply still
        // gets through, and the relay ends cleanly once both sides are done.
        client.shutdown().await.unwrap();
        assert_eq!(upstream.read(&mut buf).await.unwrap(), 0);
        upstream.write_all(b"last").await.unwrap();
        upstream.shutdown().await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"last");
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        relay_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn relay_closes_a_silent_tunnel_after_the_idle_limit() {
        let (mut client, mut client_side) = tokio::io::duplex(4096);
        let (mut upstream, mut upstream_side) = tokio::io::duplex(4096);
        let relay_task = tokio::spawn(async move {
            relay(&mut client_side, &mut upstream_side, Some(Duration::from_millis(150))).await
        });
        // Traffic keeps it alive past the first window...
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            client.write_all(b"x").await.unwrap();
            let mut b = [0u8; 1];
            upstream.read_exact(&mut b).await.unwrap();
        }
        // ...then silence ends it: the relay returns TimedOut and both
        // in-memory peers observe EOF because the halves were dropped.
        let err = relay_task.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let mut b = [0u8; 1];
        assert_eq!(client.read(&mut b).await.unwrap(), 0);
        assert_eq!(upstream.read(&mut b).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn relay_without_an_idle_limit_stays_open() {
        let (mut client, mut client_side) = tokio::io::duplex(64);
        let (_upstream, mut upstream_side) = tokio::io::duplex(64);
        let relay_task =
            tokio::spawn(async move { relay(&mut client_side, &mut upstream_side, None).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!relay_task.is_finished(), "an unlimited relay must not time out");
        client.shutdown().await.unwrap();
        drop(client);
        drop(_upstream);
        let _ = relay_task.await;
    }

    #[tokio::test]
    async fn connections_past_the_grain_cap_get_503() {
        // Cap of one: the first connection (a half-sent request head, so it
        // stays open) occupies the slot; the second is refused at accept
        // without touching policy; once the first ends the slot frees up.
        let sock = temp_sock("cap");
        let listener = UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                seed_egress_cap(&broker, "inst-test", &[]);
                let limits = Limits { max_conns: 1, ..Limits::default() };
                start_with_limits(
                    listener,
                    broker,
                    "inst-test".into(),
                    std::path::PathBuf::from("/tmp"),
                    limits,
                );
                let mut first = UnixStream::connect(&sock).await.unwrap();
                first.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n").await.unwrap();
                // Let the accept loop register the first connection.
                tokio::task::yield_now().await;
                let resp =
                    connect_and_get_status(&sock, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
                assert!(resp.starts_with("HTTP/1.1 503"), "expected 503, got: {resp:?}");
                drop(first);
                // The freed slot admits the next connection, which then
                // fails on its own merits (400: not a proxy request).
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                let resp =
                    connect_and_get_status(&sock, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
                assert!(resp.starts_with("HTTP/1.1 400"), "expected 400, got: {resp:?}");
            })
            .await;
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn direct_dial_times_out_instead_of_hanging() {
        // Hermetic black hole: a listener whose accept queue is already
        // full. Linux drops the SYN of any further connection (with the
        // default tcp_abort_on_overflow=0) instead of refusing it, so the
        // dial neither completes nor fails — exactly the case the bound
        // exists for. Nothing here leaves the host.
        use socket2::{Domain, Protocol, Socket, Type};
        let listener = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        listener.bind(&"127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap().into()).unwrap();
        listener.listen(0).unwrap();
        let addr: std::net::SocketAddr = listener.local_addr().unwrap().as_socket().unwrap();
        // Fill the queue with connections nobody accepts (non-blocking,
        // so a dropped SYN among these stalls nothing).
        let fillers: Vec<Socket> = (0..16)
            .map(|_| {
                let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
                s.set_nonblocking(true).unwrap();
                let _ = s.connect(&addr.into());
                s
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = std::time::Instant::now();
        let r = timed_connect(addr, Duration::from_millis(300)).await;
        let err = r.expect_err("the dial must not complete against a full backlog");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(started.elapsed() < Duration::from_secs(5), "dial did not time out");
        drop(fillers);
        drop(listener);
    }

    #[test]
    fn limits_default_to_sane_ceilings() {
        let d = Limits::default();
        assert_eq!(d.connect_timeout, Duration::from_secs(10));
        assert_eq!(d.idle_timeout, Some(Duration::from_secs(1800)));
        assert_eq!(d.max_conns, 256);
    }
}
