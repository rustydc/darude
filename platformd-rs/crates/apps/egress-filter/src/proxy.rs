// The CONNECT-over-UDS forward proxy this provider serves on
// `egress-out.sock` — the data plane a routed consumer's egress splices
// into (docs/egress-providers.md).
//
// A consumer's egress client (its SSH/HTTPS proxy client) speaks the
// ordinary HTTP-CONNECT proxy protocol; the supervisor splices that
// stream, byte for byte, onto this grain's `egress-out.sock`. So here we
// terminate the CONNECT: read `CONNECT host:port`, check the owner's
// allowlist, dial the target through THIS grain's OWN egress (its
// HTTPS_PROXY / egress bridge), answer `200`, and splice. The consumer
// thus reaches only what this provider's allowlist permits and only
// through this provider's transport — attenuated, severable egress.

use std::path::Path;
use std::sync::Arc;

use tokio::io::{copy_bidirectional, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};

use crate::Allowlist;

/// Serve the forward proxy on the given UDS path until the listener
/// fails. `proxy` is this grain's own egress proxy address (its
/// HTTPS_PROXY as host:port), or None to dial directly (dev/tests).
pub async fn serve(sock: &Path, allow: Arc<Allowlist>, proxy: Option<String>) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock)?;
    tracing::info!("egress-filter: forward proxy on {}", sock.display());
    loop {
        let (conn, _) = listener.accept().await?;
        let (allow, proxy) = (allow.clone(), proxy.clone());
        tokio::spawn(async move {
            if let Err(e) = handle_conn(conn, allow, proxy).await {
                tracing::debug!("egress-filter: conn ended: {e}");
            }
        });
    }
}

async fn handle_conn(
    mut conn: UnixStream,
    allow: Arc<Allowlist>,
    proxy: Option<String>,
) -> anyhow::Result<()> {
    let req = read_request_head(&mut conn).await?;
    let (host, port) = match parse_connect(&req) {
        Some(hp) => hp,
        None => {
            let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
            return Ok(());
        }
    };
    if !allow.permits(&host) {
        // Named reason so the consumer's client error tells a human the
        // filter — not the target — refused it.
        let _ = conn
            .write_all(b"HTTP/1.1 403 Blocked by egress filter\r\nContent-Length: 0\r\n\r\n")
            .await;
        tracing::info!(%host, "egress-filter: blocked (not in allowlist)");
        return Ok(());
    }
    let mut upstream = match dial(proxy.as_deref(), &host, port).await {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            tracing::info!(%host, "egress-filter: upstream dial failed: {e}");
            return Ok(());
        }
    };
    conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    tracing::info!(%host, %port, "egress-filter: forwarding");
    let _ = copy_bidirectional(&mut conn, &mut upstream).await;
    Ok(())
}

/// Read up to the end of the HTTP request head (`\r\n\r\n`). Bounded so a
/// misbehaving client can't grow it without limit; we never over-read
/// past the head, so the tunnelled bytes stay in the stream.
async fn read_request_head(conn: &mut UnixStream) -> anyhow::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            anyhow::bail!("oversized request head");
        }
        match conn.read(&mut byte).await? {
            0 => anyhow::bail!("connection closed before request head"),
            _ => head.push(byte[0]),
        }
    }
    Ok(head)
}

/// Parse a `CONNECT host:port HTTP/1.1` request line into (host, port).
/// Only CONNECT is handled — that's what an egress client sends to an
/// HTTP proxy for an opaque byte tunnel (TLS, SSH, …).
fn parse_connect(head: &[u8]) -> Option<(String, u16)> {
    let text = std::str::from_utf8(head).ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("CONNECT") {
        return None;
    }
    let authority = parts.next()?;
    split_host_port(authority)
}

/// Split `host:port` honoring `[ipv6]:port`. A CONNECT authority always
/// carries an explicit port, so there's no default.
fn split_host_port(s: &str) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        // [ipv6]:port
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port) = s.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

/// Dial `host:port` through this grain's own egress: CONNECT through its
/// HTTPS_PROXY when set (the sandbox case), else a direct TCP connect
/// (dev/tests).
async fn dial(proxy: Option<&str>, host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let Some(proxy) = proxy else {
        return Ok(TcpStream::connect((host, port)).await?);
    };
    let mut s = TcpStream::connect(proxy).await?;
    s.write_all(
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes(),
    )
    .await?;
    let head = read_response_head(&mut s).await?;
    if !head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|c| c.starts_with('2'))
        .unwrap_or(false)
    {
        let status = head.lines().next().unwrap_or("").to_string();
        anyhow::bail!("own egress refused CONNECT {host}:{port}: {status}");
    }
    Ok(s)
}

async fn read_response_head(s: &mut TcpStream) -> anyhow::Result<String> {
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            anyhow::bail!("oversized proxy response");
        }
        match s.read(&mut byte).await? {
            0 => anyhow::bail!("proxy closed before response"),
            _ => head.push(byte[0]),
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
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
            parse_connect(b"connect api.example.com:443 HTTP/1.1\r\n\r\n"),
            Some(("api.example.com".to_string(), 443))
        );
        // IPv6 authority.
        assert_eq!(
            parse_connect(b"CONNECT [2606:4700::1]:443 HTTP/1.1\r\n\r\n"),
            Some(("2606:4700::1".to_string(), 443))
        );
        // Non-CONNECT (an origin-form GET) is refused.
        assert_eq!(parse_connect(b"GET / HTTP/1.1\r\n\r\n"), None);
        assert_eq!(parse_connect(b"CONNECT no-port HTTP/1.1\r\n\r\n"), None);
    }
}
