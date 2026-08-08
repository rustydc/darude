//! The SOCKS5 UDP underlay seam, driven against a stand-in relay.
//!
//! This is the CI-runnable coverage for `ts_magicsock::darude_underlay`
//! (docs/tailnet-egress.md): the vendored fork is a `[patch.crates-io]`
//! dependency, not a workspace member, so its own `#[cfg(test)]` code never
//! compiles here — but the grain is a member, so an integration test that
//! reaches the crate's public surface does.
//!
//! It exercises the exact client behavior the magicsock underlay relies on:
//! negotiate a SOCKS5 UDP association, then send and receive datagrams
//! whose true peer address survives the round trip. The relay stands in for
//! the platform egress bridge's `socks_udp` server.

use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

use ts_magicsock::darude_underlay::{Socks5Relay, Underlay};

/// A minimal SOCKS5 UDP relay: accept the greeting and ASSOCIATE, bind a
/// loopback UDP socket, and echo each datagram back with its *destination*
/// re-encoded as the source — i.e. pretend the addressed peer replied. That
/// is enough to prove the client encodes the request header, sends to the
/// relay, and decodes the true source out of the response header.
async fn fake_relay(control: TcpListener) {
    let (mut ctrl, _) = control.accept().await.unwrap();
    let mut greet = [0u8; 3];
    ctrl.read_exact(&mut greet).await.unwrap();
    assert_eq!(greet[0], 0x05, "SOCKS5 version");
    ctrl.write_all(&[0x05, 0x00]).await.unwrap(); // no-auth selected

    let mut req = [0u8; 10];
    ctrl.read_exact(&mut req).await.unwrap();
    assert_eq!(req[1], 0x03, "UDP ASSOCIATE command");

    let udp = UdpSocket::bind::<SocketAddr>("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let port = udp.local_addr().unwrap().port();
    let mut reply = vec![0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1];
    reply.extend_from_slice(&port.to_be_bytes());
    ctrl.write_all(&reply).await.unwrap();

    // Hold the control connection so the association stays "open".
    let _ctrl = ctrl;
    let mut buf = [0u8; 2048];
    loop {
        let (n, from) = match udp.recv_from(&mut buf).await {
            Ok(x) => x,
            Err(_) => return,
        };
        let p = &buf[..n];
        // Request header: RSV RSV FRAG ATYP(v4) 4·addr 2·port, then payload.
        if p.len() < 10 || p[3] != 0x01 {
            continue;
        }
        let dst = SocketAddr::from((
            std::net::Ipv4Addr::new(p[4], p[5], p[6], p[7]),
            u16::from_be_bytes([p[8], p[9]]),
        ));
        let payload = &p[10..];
        // Response header naming `dst` as the source.
        let mut resp = vec![0, 0, 0, 0x01];
        match dst {
            SocketAddr::V4(v4) => {
                resp.extend_from_slice(&v4.ip().octets());
                resp.extend_from_slice(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(_) => unreachable!("test uses v4"),
        }
        resp.extend_from_slice(payload);
        udp.send_to(&resp, from).await.unwrap();
    }
}

#[tokio::test]
async fn socks5_relay_round_trips_with_true_peer_source() {
    let listener = TcpListener::bind::<SocketAddr>("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let proxy = format!("socks5h://{}", listener.local_addr().unwrap());
    tokio::spawn(fake_relay(listener));

    // Construct the relay underlay directly, the way `bind_underlay` does
    // when DARUDE_SOCKS_PROXY is set — without depending on process env.
    let underlay = Underlay::Relay(Socks5Relay::open(&proxy).await.unwrap());

    // local_addr is the loopback socket facing the relay — a local
    // candidate, exactly as documented.
    assert!(underlay.local_addr().unwrap().ip().is_loopback());

    let peer: SocketAddr = "203.0.113.7:41641".parse().unwrap();
    underlay.send_to(b"disco-ping", peer).await.unwrap();

    let mut buf = [0u8; 64];
    let (n, src) = underlay.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"disco-ping", "payload survives the SOCKS5 round trip");
    // The decoded source is the true peer, not the loopback relay — this is
    // what lets disco attribute a reply to the right endpoint and negotiate
    // a direct path.
    assert_eq!(src, peer);
}
