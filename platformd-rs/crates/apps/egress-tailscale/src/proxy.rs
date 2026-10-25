// The forward proxy this provider serves on `egress-out.sock` — the
// data plane a routed consumer's egress splices into
// (docs/egress-providers.md). Identical in shape to egress-filter's,
// but the upstream dial goes over the TAILNET: `Device::dial_tcp`
// returns a userspace netstack stream to the tailnet peer, which we
// splice to the consumer's connection.
//
// Both platform-proxy verbs are terminated here:
//   - `CONNECT host:port`  → `dial_tcp` over the tailnet, splice.
//   - `ASSOCIATE *`        → one tailnet-side UDP socket per
//     association (`listen_packet`), relaying the platform's datagram
//     frames (see platformd-foundation/src/egress.rs) to tailnet
//     peers — MagicDNS names resolve in-process, IP literals pass
//     through. This is what makes UDP services on the tailnet (DNS,
//     WireGuard-behind-NAT, syncthing discovery, game servers)
//     reachable from a routed grain.
//
// There is deliberately no SSRF filter on either verb: the tailnet is
// the USER'S OWN network — reaching its private addresses is the whole
// point, and the credential that joins it is the user's own (the
// SSH-key authority tier, per docs/egress-providers.md). Tailnet ACLs
// are the policy layer here.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tailscale::Device;
use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::RwLock;

/// The tailscale node, once it has joined the tailnet. None until an auth
/// key is configured and registration succeeds.
pub type SharedServer = Arc<RwLock<Option<Arc<Device>>>>;

/// True while a join attempt is in flight. A grain woken by a consumer's
/// dial is listening ~2s before it has joined; a connection that arrives in
/// that window waits for the join (up to [`JOIN_WAIT`]) instead of being
/// refused.
pub type Joining = Arc<AtomicBool>;

/// How long a connection waits for an in-flight join.
pub const JOIN_WAIT: Duration = Duration::from_secs(20);

/// Serve the forward proxy on the given UDS path until the listener fails.
pub async fn serve(sock: &Path, server: SharedServer, joining: Joining) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock)?;
    tracing::info!("egress-tailscale: forward proxy on {}", sock.display());
    loop {
        let (conn, _) = listener.accept().await?;
        let (server, joining) = (server.clone(), joining.clone());
        tokio::spawn(async move {
            if let Err(e) = handle_conn(conn, server, joining).await {
                tracing::debug!("egress-tailscale: conn ended: {e}");
            }
        });
    }
}

/// The joined node, waiting out an in-flight join (bounded by `wait`).
/// None when no join is running (no key) or it didn't finish in time.
async fn joined_device(
    server: &SharedServer,
    joining: &AtomicBool,
    wait: Duration,
) -> Option<Arc<Device>> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if let Some(dev) = server.read().await.clone() {
            return Some(dev);
        }
        if !joining.load(Ordering::Acquire) || tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn handle_conn(
    mut conn: UnixStream,
    server: SharedServer,
    joining: Joining,
) -> anyhow::Result<()> {
    let head = read_request_head(&mut conn).await?;
    let associate = is_associate(&head);
    let connect = parse_connect(&head);
    if !associate && connect.is_none() {
        let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
        return Ok(());
    }
    // The node must have joined the tailnet.
    let Some(srv) = joined_device(&server, &joining, JOIN_WAIT).await else {
        let _ = conn
            .write_all(b"HTTP/1.1 503 Tailnet Not Connected\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    };
    if associate {
        return handle_associate(conn, srv).await;
    }
    let (host, port) = connect.expect("checked above");
    // Dial the target over the tailnet (userspace netstack).
    let mut up = match srv.dial_tcp(&format!("{host}:{port}")).await {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            tracing::info!(%host, %port, "egress-tailscale: tailnet dial failed: {e}");
            return Ok(());
        }
    };
    conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    tracing::info!(%host, %port, "egress-tailscale: forwarding over tailnet");
    let _ = copy_bidirectional(&mut conn, &mut up).await;
    Ok(())
}

/// Serve one UDP association: bind a tailnet-side socket, answer 200,
/// then relay the platform's datagram frames until the consumer closes
/// the stream. Inbound datagrams (replies from tailnet peers, or
/// anything else that finds the socket) are framed back with their
/// source address.
async fn handle_associate(mut conn: UnixStream, srv: Arc<Device>) -> anyhow::Result<()> {
    // Bound on this node's tailnet IPv4 address; the tailnet is
    // v4-only unless provisioned otherwise, matching the platform
    // relay's v4-only stance.
    let udp = match srv.listen_packet("udp4", "0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::info!("egress-tailscale: udp bind failed: {e}");
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            return Ok(());
        }
    };
    conn.write_all(b"HTTP/1.1 200 Association Established\r\n\r\n").await?;
    tracing::info!("egress-tailscale: udp association open");
    let (mut read_half, mut write_half) = conn.into_split();

    let inbound = {
        let udp = udp.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((src, n)) = udp.recv_from(&mut buf).await else { break };
                if write_frame(&mut write_half, &src.to_string(), &buf[..n]).await.is_err() {
                    break;
                }
            }
        })
    };

    // Destination resolution (MagicDNS or literal) cached per
    // association. Per-datagram send errors are dropped — UDP has no
    // error channel, and the tailnet ACL is the arbiter of reach.
    let mut resolved: HashMap<String, SocketAddr> = HashMap::new();
    let result = async {
        while let Some((dest, data)) = read_frame(&mut read_half).await? {
            let Some(addr) = resolve_dest(&srv, &mut resolved, &dest).await else { continue };
            let _ = udp.send_to(addr, &data).await;
        }
        Ok(())
    }
    .await;
    inbound.abort();
    result
}

/// Resolve one frame destination ("host:port") to a socket address:
/// a literal parses directly; a name goes through the tailnet's
/// in-process MagicDNS resolve. None = undeliverable (dropped).
async fn resolve_dest(
    srv: &Device,
    cache: &mut HashMap<String, SocketAddr>,
    dest: &str,
) -> Option<SocketAddr> {
    if let Some(addr) = cache.get(dest) {
        return Some(*addr);
    }
    let addr = if let Ok(sa) = dest.parse::<SocketAddr>() {
        sa
    } else {
        let (host, port) = split_host_port(dest)?;
        match host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, port),
            Err(_) => {
                let ip = srv.resolve(&host).await.ok().flatten()?;
                SocketAddr::new(ip.into(), port)
            }
        }
    };
    cache.insert(dest.to_string(), addr);
    Some(addr)
}

// The platform proxy's datagram framing on an ASSOCIATE stream:
// [u16 addr_len][addr "host:port"][u16 data_len][data], both directions
// (destination outbound, source inbound). Mirrors
// platformd-foundation/src/egress.rs.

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

/// Is this request head an `ASSOCIATE` (the platform proxy's UDP verb)?
fn is_associate(head: &[u8]) -> bool {
    std::str::from_utf8(head)
        .ok()
        .and_then(|t| t.lines().next())
        .and_then(|l| l.split_whitespace().next())
        .map(|m| m.eq_ignore_ascii_case("ASSOCIATE"))
        .unwrap_or(false)
}

/// Read up to the end of the HTTP request head (`\r\n\r\n`), bounded.
async fn read_request_head(conn: &mut UnixStream) -> anyhow::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            anyhow::bail!("oversized request head");
        }
        if conn.read(&mut byte).await? == 0 {
            anyhow::bail!("connection closed before request head");
        }
        head.push(byte[0]);
    }
    Ok(head)
}

/// Parse a `CONNECT host:port HTTP/1.1` request line into (host, port).
fn parse_connect(head: &[u8]) -> Option<(String, u16)> {
    let text = std::str::from_utf8(head).ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("CONNECT") {
        return None;
    }
    split_host_port(parts.next()?)
}

/// Split `host:port` honoring `[ipv6]:port`.
fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port) = s.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_connect_extracts_host_port() {
        assert_eq!(
            parse_connect(b"CONNECT home-nas:22 HTTP/1.1\r\nHost: home-nas:22\r\n\r\n"),
            Some(("home-nas".to_string(), 22))
        );
        assert_eq!(
            parse_connect(b"CONNECT 100.64.0.5:443 HTTP/1.1\r\n\r\n"),
            Some(("100.64.0.5".to_string(), 443))
        );
        assert_eq!(parse_connect(b"GET / HTTP/1.1\r\n\r\n"), None);
    }

    #[tokio::test]
    async fn a_connection_waits_out_an_in_flight_join_only() {
        let server: SharedServer = Arc::new(RwLock::new(None));
        // No join running (no key): refuse at once, don't hang the caller.
        let idle = AtomicBool::new(false);
        let t = tokio::time::Instant::now();
        assert!(joined_device(&server, &idle, JOIN_WAIT).await.is_none());
        assert!(t.elapsed() < Duration::from_millis(50));
        // A join that never lands: give up at the bound.
        let joining = AtomicBool::new(true);
        let t = tokio::time::Instant::now();
        assert!(joined_device(&server, &joining, Duration::from_millis(300)).await.is_none());
        assert!(t.elapsed() >= Duration::from_millis(300));
        // The join failing mid-wait ends the wait early.
        let joining = Arc::new(AtomicBool::new(true));
        let j = joining.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            j.store(false, Ordering::Release);
        });
        let t = tokio::time::Instant::now();
        assert!(joined_device(&server, &joining, JOIN_WAIT).await.is_none());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn associate_verb_is_recognized() {
        assert!(is_associate(b"ASSOCIATE * HTTP/1.1\r\n\r\n"));
        assert!(is_associate(b"associate * HTTP/1.1\r\n\r\n"));
        assert!(!is_associate(b"CONNECT host:1 HTTP/1.1\r\n\r\n"));
        assert!(!is_associate(b""));
    }

    #[tokio::test]
    async fn frame_codec_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_frame(&mut a, "home-nas:53", b"query").await.unwrap();
        drop(a);
        assert_eq!(
            read_frame(&mut b).await.unwrap(),
            Some(("home-nas:53".into(), b"query".to_vec()))
        );
        assert_eq!(read_frame(&mut b).await.unwrap(), None);
    }
}
