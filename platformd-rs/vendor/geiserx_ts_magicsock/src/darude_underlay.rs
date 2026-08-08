//! Darude addition. The NAT-traversal UDP underlay, over the platform's
//! SOCKS5 relay when there is no real network to bind.
//!
//! Upstream `MagicSock` binds a `tokio::net::UdpSocket` and sends disco,
//! STUN, and WireGuard datagrams straight to peer endpoints. A Darude grain
//! runs in an empty network namespace whose only route out is the platform's
//! egress proxy, so a raw socket goes nowhere: the endpoint set comes up
//! empty and every peer is reached over DERP instead of a direct path.
//!
//! The platform's egress bridge already serves a **SOCKS5 UDP ASSOCIATE**
//! relay on a loopback port (`$DARUDE_SOCKS_PROXY`), translating
//! SOCKS5-encapsulated datagrams to the platform proxy's own ASSOCIATE verb
//! over the bind-mounted UDS. So the underlay does not need a real socket —
//! it needs to speak SOCKS5 UDP to that relay. STUN sent through it is
//! reflected by the *platform's* egress endpoint, which is this node's true
//! external address; an unsolicited peer datagram to that endpoint is
//! relayed back in. That is exactly what disco needs to negotiate a direct
//! path.
//!
//! [`Underlay`] is an enum, not a trait object: there are precisely two
//! kinds (a direct socket, and the relay), so an enum keeps `MagicSock`'s
//! `Arc<Underlay>` free of `dyn`/`async-trait` machinery. [`bind_underlay`]
//! chooses between them by whether `DARUDE_SOCKS_PROXY` is set — unset (the
//! upstream default, and every test that does not opt in) is byte-for-byte
//! the old `UdpSocket::bind`.

use std::io;
use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

/// Environment variable naming the platform's SOCKS5 proxy
/// (`socks5h://127.0.0.1:PORT`). Set by the supervisor for every egress
/// grain; absent everywhere else.
const SOCKS_PROXY_ENV: &str = "DARUDE_SOCKS_PROXY";

/// The UDP underlay a [`MagicSock`](crate::MagicSock) sends and receives on.
///
/// `Direct` is upstream's real socket. `Relay` tunnels every datagram
/// through the platform's SOCKS5 UDP relay. Both expose the three-method
/// surface `MagicSock` uses — [`send_to`](Underlay::send_to),
/// [`recv_from`](Underlay::recv_from), [`local_addr`](Underlay::local_addr)
/// — so the caller never branches on which it holds.
#[derive(Debug)]
pub enum Underlay {
    /// A real host UDP socket (upstream behavior).
    Direct(UdpSocket),
    /// Datagrams relayed through the platform's SOCKS5 UDP proxy.
    Relay(Socks5Relay),
}

impl Underlay {
    /// Send `buf` to `target`. On the relay, `target` becomes the SOCKS5
    /// request header's destination and the payload rides behind it.
    pub async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        match self {
            Underlay::Direct(s) => s.send_to(buf, target).await,
            Underlay::Relay(r) => r.send_to(buf, target).await,
        }
    }

    /// Receive one datagram, returning its length and source. On the relay
    /// the source is decoded from the SOCKS5 response header, so the caller
    /// sees the true peer address, not the loopback relay's.
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        match self {
            Underlay::Direct(s) => s.recv_from(buf).await,
            Underlay::Relay(r) => r.recv_from(buf).await,
        }
    }

    /// The local address. For the relay this is the loopback socket facing
    /// the proxy — a local candidate that peers cannot reach; the reachable
    /// endpoint is the platform's, learned via STUN, exactly as upstream
    /// learns a reflexive address behind NAT.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Underlay::Direct(s) => s.local_addr(),
            Underlay::Relay(r) => r.local_addr(),
        }
    }
}

/// Build the underlay. When `DARUDE_SOCKS_PROXY` is set, tunnel through the
/// platform's SOCKS5 relay; otherwise bind `bind_addr` as a real socket,
/// which is the unchanged upstream path.
pub async fn bind_underlay(bind_addr: SocketAddr) -> io::Result<Underlay> {
    match std::env::var(SOCKS_PROXY_ENV) {
        Ok(proxy) if !proxy.trim().is_empty() => {
            let relay = Socks5Relay::open(proxy.trim()).await?;
            tracing::info!(
                proxy = %proxy.trim(),
                "magicsock underlay: routing NAT-traversal UDP through the platform SOCKS5 relay"
            );
            Ok(Underlay::Relay(relay))
        }
        _ => Ok(Underlay::Direct(UdpSocket::bind(bind_addr).await?)),
    }
}

/// One SOCKS5 UDP association against the platform's relay.
///
/// Per RFC 1928 the association lives as long as its TCP control
/// connection, so `_control` is held for the socket's lifetime; dropping
/// the `Socks5Relay` (e.g. on rebind) tears the association down. The relay
/// binds its own UDP endpoint (`relay`) and learns our source from our
/// first datagram, so outbound is "wrap and send to `relay`" and inbound is
/// "recv on `local`, unwrap".
#[derive(Debug)]
pub struct Socks5Relay {
    /// The loopback socket facing the relay.
    local: UdpSocket,
    /// The relay's UDP endpoint, from the ASSOCIATE reply.
    relay: SocketAddr,
    /// Held open for the association's lifetime; drop ends it.
    _control: TcpStream,
}

impl Socks5Relay {
    /// Negotiate a UDP association with the SOCKS5 proxy named by `proxy`
    /// (a `socks5h://host:port` or bare `host:port`).
    pub async fn open(proxy: &str) -> io::Result<Socks5Relay> {
        let addr = parse_proxy(proxy)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad DARUDE_SOCKS_PROXY"))?;
        let mut control = TcpStream::connect(addr).await?;

        // Greeting: one method, "no authentication".
        control.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut sel = [0u8; 2];
        control.read_exact(&mut sel).await?;
        if sel != [0x05, 0x00] {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "SOCKS5 proxy refused no-auth",
            ));
        }

        // UDP ASSOCIATE, declaring 0.0.0.0:0 (the relay learns our real
        // source from the first datagram, as clients routinely do).
        control
            .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        // Reply: VER REP RSV ATYP, then a bound address the size ATYP
        // implies, then the 2-byte port.
        let mut head = [0u8; 4];
        control.read_exact(&mut head).await?;
        if head[1] != 0x00 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("SOCKS5 UDP ASSOCIATE failed (REP={})", head[1]),
            ));
        }
        let relay = read_reply_addr(&mut control, head[3]).await?;

        let local = UdpSocket::bind::<SocketAddr>("127.0.0.1:0".parse().unwrap()).await?;
        Ok(Socks5Relay { local, relay, _control: control })
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        // SOCKS5 UDP request: RSV RSV FRAG(0) ATYP DST.ADDR DST.PORT DATA.
        let mut pkt = Vec::with_capacity(buf.len() + 22);
        pkt.extend_from_slice(&[0, 0, 0]);
        push_socks_addr(&mut pkt, target);
        pkt.extend_from_slice(buf);
        self.local.send_to(&pkt, self.relay).await?;
        // Report the payload length sent, not the wire length — callers
        // treat the return like `UdpSocket::send_to`.
        Ok(buf.len())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut scratch = [0u8; 65535];
        loop {
            let (n, from) = self.local.recv_from(&mut scratch).await?;
            // Only accept frames from the relay we associated with; ignore
            // stray loopback traffic.
            if from != self.relay {
                continue;
            }
            match parse_socks_reply(&scratch[..n]) {
                Some((src, payload)) => {
                    let len = payload.len().min(buf.len());
                    buf[..len].copy_from_slice(&payload[..len]);
                    return Ok((len, src));
                }
                // Malformed or fragmented — drop and wait for the next.
                None => continue,
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.local.local_addr()
    }
}

/// Parse `socks5h://host:port`, `socks5://host:port`, or bare `host:port`.
fn parse_proxy(proxy: &str) -> Option<SocketAddr> {
    let hostport = proxy
        .strip_prefix("socks5h://")
        .or_else(|| proxy.strip_prefix("socks5://"))
        .unwrap_or(proxy);
    hostport.parse().ok()
}

/// Append a SOCKS5 address (ATYP + addr + big-endian port) for `addr`.
fn push_socks_addr(pkt: &mut Vec<u8>, addr: SocketAddr) {
    match addr {
        SocketAddr::V4(v4) => {
            pkt.push(0x01);
            pkt.extend_from_slice(&v4.ip().octets());
        }
        SocketAddr::V6(v6) => {
            pkt.push(0x04);
            pkt.extend_from_slice(&v6.ip().octets());
        }
    }
    pkt.extend_from_slice(&addr.port().to_be_bytes());
}

/// Read the ASSOCIATE reply's bound address (ATYP already consumed) off the
/// control stream: the relay's UDP endpoint to send datagrams to.
async fn read_reply_addr(control: &mut TcpStream, atyp: u8) -> io::Result<SocketAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let ip = match atyp {
        0x01 => {
            let mut b = [0u8; 4];
            control.read_exact(&mut b).await?;
            std::net::IpAddr::V4(Ipv4Addr::from(b))
        }
        0x04 => {
            let mut b = [0u8; 16];
            control.read_exact(&mut b).await?;
            std::net::IpAddr::V6(Ipv6Addr::from(b))
        }
        // Domain names in the reply are not something the platform relay
        // emits (it binds 127.0.0.1); refuse rather than guess.
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SOCKS5 ASSOCIATE reply used an unexpected address type",
            ))
        }
    };
    let mut port = [0u8; 2];
    control.read_exact(&mut port).await?;
    Ok(SocketAddr::new(ip, u16::from_be_bytes(port)))
}

/// Strip a SOCKS5 UDP response header (RSV RSV FRAG ATYP ADDR PORT),
/// returning the encapsulated source and payload. `None` if truncated or
/// fragmented (`FRAG != 0`).
fn parse_socks_reply(pkt: &[u8]) -> Option<(SocketAddr, &[u8])> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    if pkt.len() < 4 || pkt[2] != 0 {
        return None;
    }
    let (ip, addr_len) = match pkt[3] {
        0x01 => {
            if pkt.len() < 4 + 4 + 2 {
                return None;
            }
            let b: [u8; 4] = pkt[4..8].try_into().ok()?;
            (std::net::IpAddr::V4(Ipv4Addr::from(b)), 4)
        }
        0x04 => {
            if pkt.len() < 4 + 16 + 2 {
                return None;
            }
            let b: [u8; 16] = pkt[4..20].try_into().ok()?;
            (std::net::IpAddr::V6(Ipv6Addr::from(b)), 16)
        }
        _ => return None,
    };
    let port_at = 4 + addr_len;
    let port = u16::from_be_bytes([pkt[port_at], pkt[port_at + 1]]);
    Some((SocketAddr::new(ip, port), &pkt[port_at + 2..]))
}

/// Bind a fresh underlay for the given local port preference, choosing the
/// relay or a direct socket the same way [`bind_underlay`] does. Used by
/// `MagicSock::rebind`. On the relay path the port preference is moot — a
/// new association gets a fresh platform endpoint, which is the mapping
/// change a rebind is meant to pick up.
pub async fn rebind_underlay(prefer_port: u16, want_v6: bool) -> io::Result<Underlay> {
    if let Ok(proxy) = std::env::var(SOCKS_PROXY_ENV) {
        if !proxy.trim().is_empty() {
            return Ok(Underlay::Relay(Socks5Relay::open(proxy.trim()).await?));
        }
    }
    Ok(Underlay::Direct(rebind_direct(prefer_port, want_v6).await?))
}

/// The upstream direct-rebind dance, factored out so [`rebind_underlay`]
/// can fall back to it. Prefer the same local port; drop to ephemeral if
/// taken; honor the IPv4-only-by-default family choice.
async fn rebind_direct(prefer_port: u16, want_v6: bool) -> io::Result<UdpSocket> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let v4 = |p: u16| SocketAddr::from((Ipv4Addr::UNSPECIFIED, p));
    let v6 = |p: u16| SocketAddr::from((Ipv6Addr::UNSPECIFIED, p));
    if !want_v6 {
        return match UdpSocket::bind(v4(prefer_port)).await {
            Ok(s) => Ok(s),
            Err(_) if prefer_port != 0 => UdpSocket::bind(v4(0)).await,
            Err(e) => Err(e),
        };
    }
    if let Ok(s) = UdpSocket::bind(v6(prefer_port)).await {
        return Ok(s);
    }
    if let Ok(s) = UdpSocket::bind(v6(0)).await {
        return Ok(s);
    }
    UdpSocket::bind(v4(0)).await
}
