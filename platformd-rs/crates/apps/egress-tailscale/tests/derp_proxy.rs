//! The DERP fork's proxied dial, driven against a stand-in CONNECT proxy.
//!
//! CI-runnable coverage for `ts_derp::dial` (docs/tailnet-egress.md), for the
//! same reason as `underlay.rs`: the vendored fork is not a workspace member.
//!
//! Inside a grain the only route out is the platform's CONNECT proxy, which
//! refuses bare IP literals. The DERP map carries fixed v4/v6 addresses for
//! every relay, so a proxied dial must name the relay by its hostname —
//! dialing the literal is refused and the node never gets a relay.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use ts_derp::{dial::dial_server, IpUsage, ServerConnInfo};

/// Accept one CONNECT, report its request line, and answer 200.
async fn fake_proxy(listener: TcpListener) -> String {
    let (mut s, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    s.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.unwrap();
    String::from_utf8(head).unwrap().lines().next().unwrap().to_string()
}

#[tokio::test]
async fn proxied_dial_names_the_relay_not_its_fixed_addresses() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // This test binary's only test, so the process-wide env is ours.
    std::env::set_var("HTTPS_PROXY", format!("http://{}", listener.local_addr().unwrap()));
    let proxy = tokio::spawn(fake_proxy(listener));

    let mut server = ServerConnInfo::default_from_url(
        &url::Url::parse("https://derp13d.tailscale.com").unwrap(),
    )
    .unwrap();
    server.ipv4 = IpUsage::FixedAddr("192.0.2.10".parse().unwrap());
    server.ipv6 = IpUsage::FixedAddr("2001:db8::10".parse().unwrap());

    let stream = dial_server(&server).await.expect("dial").expect("a stream");
    drop(stream);
    assert_eq!(proxy.await.unwrap(), "CONNECT derp13d.tailscale.com:443 HTTP/1.1");
}
