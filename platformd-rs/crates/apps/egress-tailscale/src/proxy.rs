// The CONNECT-over-UDS forward proxy this provider serves on
// `egress-out.sock` — the data plane a routed consumer's egress splices
// into (docs/egress-providers.md). Identical in shape to egress-filter's,
// but the upstream dial goes over the TAILNET: `Device::dial_tcp` returns
// a userspace netstack stream to the tailnet peer, which we splice to the
// consumer's connection.

use std::path::Path;
use std::sync::Arc;

use tailscale::Device;
use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::RwLock;

/// The tailscale node, once it has joined the tailnet. None until an auth
/// key is configured and registration succeeds.
pub type SharedServer = Arc<RwLock<Option<Arc<Device>>>>;

/// Serve the forward proxy on the given UDS path until the listener fails.
pub async fn serve(sock: &Path, server: SharedServer) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock)?;
    tracing::info!("egress-tailscale: forward proxy on {}", sock.display());
    loop {
        let (conn, _) = listener.accept().await?;
        let server = server.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(conn, server).await {
                tracing::debug!("egress-tailscale: conn ended: {e}");
            }
        });
    }
}

async fn handle_conn(mut conn: UnixStream, server: SharedServer) -> anyhow::Result<()> {
    let head = read_request_head(&mut conn).await?;
    let (host, port) = match parse_connect(&head) {
        Some(hp) => hp,
        None => {
            let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
            return Ok(());
        }
    };
    // The node must have joined the tailnet.
    let srv = server.read().await.clone();
    let Some(srv) = srv else {
        let _ = conn
            .write_all(
                b"HTTP/1.1 503 Tailnet Not Connected\r\nContent-Length: 0\r\n\r\n",
            )
            .await;
        return Ok(());
    };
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
}
