// connect — dial the remote host's SSH port through the per-grain egress
// proxy's CONNECT tunnel.
//
// A proxied-egress grain lives in an empty network namespace; its only
// way out is the platform's forward proxy, reachable as an HTTP proxy on
// the supervisor-injected $HTTPS_PROXY. The proxy's CONNECT handler is a
// blind byte tunnel to any host:port — it never parses the tunneled
// protocol and doesn't restrict ports, so `CONNECT host:22` is spliced
// exactly like `:443` after the allowlist / SSRF / ledger checks
// (docs/remote-host.md). SSH is also the protocol where a
// man-in-the-middle at the proxy is moot: host-key verification is
// end-to-end, so the tunnel needs no integrity of its own.
//
// This is the same CONNECT dance ha-bridge/src/ws.rs does for HA's
// WebSocket; the returned TcpStream is the raw tunnel, handed straight
// to russh's SSH handshake.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The egress proxy address from the supervisor-injected env
/// (`http://127.0.0.1:<port>`), as `host:port`. None outside a sandbox
/// (dev/tests) — then connections go direct.
pub fn proxy_from_env() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .map(|v| {
            v.trim_start_matches("http://")
                .trim_start_matches("https://")
                .trim_end_matches('/')
                .to_string()
        })
}

/// Open a TCP stream to `host:port`, through the CONNECT proxy when one
/// is configured, else directly (dev/tests). On a proxy refusal the
/// error carries the proxy's own reason phrase verbatim — it names the
/// fix (approve the host, grant private egress).
pub async fn dial(proxy: Option<&str>, host: &str, port: u16) -> Result<TcpStream, String> {
    match proxy {
        Some(p) => connect_via_proxy(p, host, port).await,
        None => TcpStream::connect((host, port))
            .await
            .map_err(|e| format!("connect {host}:{port}: {e}")),
    }
}

/// CONNECT through the egress proxy, returning the opened tunnel.
async fn connect_via_proxy(proxy: &str, host: &str, port: u16) -> Result<TcpStream, String> {
    let mut s = TcpStream::connect(proxy).await.map_err(|e| format!("proxy {proxy}: {e}"))?;
    s.write_all(
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes(),
    )
    .await
    .map_err(|e| format!("proxy CONNECT write: {e}"))?;
    // Read the response header byte-wise up to the blank line, so no
    // tunnel bytes are ever over-read (the SSH server speaks its banner
    // first, so being exact here matters).
    let mut header = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() > 16 * 1024 {
            return Err("proxy CONNECT: oversized response header".into());
        }
        match s.read(&mut byte).await {
            Ok(0) => return Err("proxy CONNECT: connection closed".into()),
            Ok(_) => header.push(byte[0]),
            Err(e) => return Err(format!("proxy CONNECT read: {e}")),
        }
    }
    if !connect_ok(&header) {
        let status_line =
            std::str::from_utf8(&header).unwrap_or("").lines().next().unwrap_or("").to_string();
        return Err(format!("egress proxy refused CONNECT {host}:{port}: {status_line}"));
    }
    Ok(s)
}

/// True iff the proxy's CONNECT response is a 2xx ("Connection
/// established"). Pure over the raw header bytes so it's unit-tested.
fn connect_ok(header: &[u8]) -> bool {
    std::str::from_utf8(header)
        .ok()
        .and_then(|h| h.lines().next())
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|code| code.starts_with('2'))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_ok_accepts_2xx_only() {
        assert!(connect_ok(b"HTTP/1.1 200 Connection established\r\n\r\n"));
        assert!(!connect_ok(b"HTTP/1.1 403 Forbidden\r\n\r\n"));
        assert!(!connect_ok(b"HTTP/1.1 403 Egress Approval Pending\r\n\r\n"));
        assert!(!connect_ok(b"garbage"));
    }

    #[test]
    fn proxy_from_env_strips_scheme_and_slash() {
        // Not touching real process env in a way that leaks across tests:
        // exercise the transform via a stand-in of the same shape.
        fn norm(v: &str) -> &str {
            v.trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/')
        }
        assert_eq!(norm("http://127.0.0.1:3128/"), "127.0.0.1:3128");
        assert_eq!(norm("127.0.0.1:3128"), "127.0.0.1:3128");
    }
}
