// darude-egress-bridge — the sandbox entrypoint for proxied-egress
// grains.
//
// A proxied-egress grain runs in an empty network namespace (lo only,
// no route out), exactly like a no-egress grain. Its *only* path to the
// outside world is a Unix-domain socket bind-mounted into its run dir,
// the host end of which is served by platformd's per-grain forward
// proxy (see crates/platformd/src/egress.rs). That proxy enforces the
// host allowlist, blocks SSRF/metadata targets, and audits every
// connection.
//
// But ordinary HTTP clients (reqwest, the OpenAI/Anthropic SDKs, …)
// speak to an HTTP proxy over TCP via the HTTPS_PROXY/HTTP_PROXY env
// vars — they can't dial a Unix socket. So this shim bridges the gap:
//
//   1. bring up `lo` in the grain's netns (CAP_NET_ADMIN is granted by
//      the sandbox),
//   2. listen on 127.0.0.1:<port> (the address the grain's
//      HTTPS_PROXY points at),
//   3. for every accepted TCP connection, splice it to the per-grain
//      egress UDS — so the grain's bytes land on platformd's proxy,
//   4. exec... actually spawn the real grain as a child and supervise
//      it; when the grain exits, exit with its status (bwrap's
//      --die-with-parent + --unshare-pid tear the rest down).
//
// Egress is thus, quite literally, a held capability: a bind-mounted
// socket. Take the socket away (don't mount it, don't run the proxy)
// and the grain physically cannot reach the network, allowlist or not.
//
// Usage:
//   darude-egress-bridge --listen 127.0.0.1:3128 --uds /darude/run/egress.sock -- <cmd> [args...]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut listen = String::new();
    let mut uds = String::new();
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                listen = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--uds" => {
                uds = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--" => {
                cmd = args[i + 1..].to_vec();
                break;
            }
            other => {
                eprintln!("egress-bridge: unexpected argument {other:?}");
                std::process::exit(2);
            }
        }
    }
    if listen.is_empty() || uds.is_empty() || cmd.is_empty() {
        eprintln!(
            "usage: darude-egress-bridge --listen 127.0.0.1:PORT --uds PATH -- CMD [ARGS...]"
        );
        std::process::exit(2);
    }

    // 1. Bring up loopback in the (empty) netns. Best-effort: the grain
    //    image always carries /sbin/ip (the workspace binds /usr ro),
    //    and a no-egress sibling grain does the same in its start.sh.
    //    If it's already up (or ip is missing), the bind below will
    //    surface the real problem.
    bring_up_lo();

    // 2. Bind the proxy-facing TCP listener *before* spawning the grain,
    //    so the grain never races a not-yet-ready proxy endpoint.
    let listener = match TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("egress-bridge: cannot bind {listen}: {e}");
            std::process::exit(1);
        }
    };

    // 3. Accept loop: splice each TCP connection to the egress UDS.
    {
        let uds = uds.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let tcp = match conn {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("egress-bridge: accept failed: {e}");
                        continue;
                    }
                };
                let uds = uds.clone();
                thread::spawn(move || splice(tcp, &uds));
            }
        });
    }

    // 4. Spawn the real grain and wait. Its env already carries
    //    HTTPS_PROXY/HTTP_PROXY pointing at our listener.
    let status = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    match status {
        Ok(s) => std::process::exit(s.code().unwrap_or(0)),
        Err(e) => {
            eprintln!("egress-bridge: failed to exec {:?}: {e}", cmd[0]);
            std::process::exit(127);
        }
    }
}

fn bring_up_lo() {
    // /sbin/ip is the path the existing start.sh scripts use; fall back
    // to a bare `ip` on PATH.
    for ip in ["/sbin/ip", "/usr/sbin/ip", "ip"] {
        let r = Command::new(ip)
            .args(["link", "set", "lo", "up"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Ok(s) = r {
            if s.success() {
                return;
            }
        }
    }
    eprintln!("egress-bridge: warning: could not bring up lo; 127.0.0.1 may be unreachable");
}

/// Pump bytes both ways between an accepted TCP connection (the grain's
/// HTTP-proxy client) and the per-grain egress UDS (platformd's proxy).
/// When either direction reaches EOF we shut down both sockets, so the
/// opposite pump's blocking `read` returns and neither thread leaks.
fn splice(tcp: TcpStream, uds_path: &str) {
    let unix = match UnixStream::connect(uds_path) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("egress-bridge: cannot reach egress proxy at {uds_path}: {e}");
            let _ = tcp.shutdown(std::net::Shutdown::Both);
            return;
        }
    };
    // Each side needs a read handle, a write handle, and a spare clone
    // used purely to force the *other* direction's read to unblock.
    let (Ok(tcp_r), Ok(tcp_sd), Ok(unix_r), Ok(unix_sd)) =
        (tcp.try_clone(), tcp.try_clone(), unix.try_clone(), unix.try_clone())
    else {
        return;
    };
    let mut tcp_w = tcp;
    let mut unix_w = unix;

    let up = thread::spawn(move || {
        pump(tcp_r, &mut unix_w);
        let _ = unix_w.shutdown(std::net::Shutdown::Write);
        let _ = tcp_sd.shutdown(std::net::Shutdown::Read);
    });
    pump(unix_r, &mut tcp_w);
    let _ = tcp_w.shutdown(std::net::Shutdown::Write);
    let _ = unix_sd.shutdown(std::net::Shutdown::Read);
    let _ = up.join();
}

fn pump<R: Read, W: Write>(mut from: R, to: &mut W) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = to.flush();
            }
        }
    }
}
