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
// This same shim also carries *ingress* for a foreign app that serves HTTP
// on a TCP port instead of binding the platform's `http.sock` itself (e.g. an
// OCI-image grain): with `--http-sock`/`--http-to` it binds the grain's
// `$DARUDE_HTTP_SOCKET` and forwards each connection to the app's port — the
// mirror of egress (UDS→TCP instead of TCP→UDS). It binds `http.sock` only
// once the app's port is up, so the platform's readiness signal (http.sock
// appearing) tracks the app actually serving, just like a native grain.
//
// The HTTP CONNECT listener covers every proxy-honoring HTTP client,
// but CONNECT is TCP-only. `--socks` adds a second loopback listener
// speaking SOCKS5 (RFC 1928, no auth): CONNECT is translated to the
// platform proxy's CONNECT verb, and UDP ASSOCIATE to its ASSOCIATE
// verb — a loopback UDP relay shuttles SOCKS5-encapsulated datagrams
// into the length-prefixed frames platformd's proxy speaks (see
// crates/platformd-foundation/src/egress.rs). Peer-to-peer apps
// (torrent clients speak SOCKS5 natively, UDP included) point at this
// via $DARUDE_SOCKS_PROXY. Names are never resolved here — socks5h
// semantics: the destination, name or literal, passes through for the
// platform proxy to resolve and police.
//
// Usage:
//   darude-egress-bridge \
//     [--listen 127.0.0.1:3128 --socks 127.0.0.1:3129 --uds /darude/run/egress.sock] \
//     [--http-sock /darude/run/http.sock --http-to 127.0.0.1:4096] \
//     -- <cmd> [args...]

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// PID of the supervised grain, published so the async-signal-safe
/// handler can forward a termination signal to it. 0 = not yet spawned.
static CHILD_PID: AtomicI32 = AtomicI32::new(0);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut listen = String::new();
    let mut socks = String::new();
    let mut uds = String::new();
    let mut http_sock = String::new();
    let mut http_to = String::new();
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                listen = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--socks" => {
                socks = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--uds" => {
                uds = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--http-sock" => {
                http_sock = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "--http-to" => {
                http_to = args.get(i + 1).cloned().unwrap_or_default();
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
    let egress = !listen.is_empty() || !uds.is_empty();
    let ingress = !http_sock.is_empty() || !http_to.is_empty();
    if cmd.is_empty()
        || (egress && (listen.is_empty() || uds.is_empty()))
        || (!socks.is_empty() && uds.is_empty())
        || (ingress && (http_sock.is_empty() || http_to.is_empty()))
    {
        eprintln!(
            "usage: darude-egress-bridge \
             [--listen 127.0.0.1:PORT [--socks 127.0.0.1:PORT] --uds PATH] \
             [--http-sock PATH --http-to 127.0.0.1:PORT] -- CMD [ARGS...]"
        );
        std::process::exit(2);
    }

    // 1. Bring up loopback in the (empty) netns. Best-effort: needed for the
    //    egress listener and the ingress→app dial on 127.0.0.1. Under
    //    crun/runc and gVisor the runtime already brought lo up (checked, so
    //    no spurious warning); otherwise a direct ioctl, then an `ip` binary
    //    if one exists. If all of it fails, a later bind/connect surfaces
    //    the real problem.
    if egress || ingress {
        bring_up_lo();
    }

    // 2. Egress: bind the proxy-facing TCP listener *before* spawning the
    //    grain, so the grain never races a not-yet-ready proxy endpoint, then
    //    splice each accepted TCP connection to the egress UDS.
    if egress {
        let listener = match TcpListener::bind(&listen) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("egress-bridge: cannot bind {listen}: {e}");
                std::process::exit(1);
            }
        };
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

    // 2b. SOCKS5: same discipline — bind before spawning the grain.
    if !socks.is_empty() {
        let listener = match TcpListener::bind(&socks) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("egress-bridge: cannot bind socks {socks}: {e}");
                std::process::exit(1);
            }
        };
        let uds = uds.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let tcp = match conn {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("egress-bridge: socks accept failed: {e}");
                        continue;
                    }
                };
                let uds = uds.clone();
                thread::spawn(move || {
                    let _ = socks_conn(tcp, &uds);
                });
            }
        });
    }

    // 4. Spawn the real grain. Its env already carries
    //    HTTPS_PROXY/HTTP_PROXY pointing at our listener.
    let mut child = match Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("egress-bridge: failed to exec {:?}: {e}", cmd[0]);
            std::process::exit(127);
        }
    };

    // 4b. Ingress: once the app's port is up, bind the grain's http.sock and
    //     forward each connection to it. Binding only after the app is
    //     serving means the platform's readiness signal (http.sock appearing)
    //     tracks the app — exactly as a native grain that binds http.sock
    //     when it's ready.
    if ingress {
        let http_sock = http_sock.clone();
        let http_to = http_to.clone();
        thread::spawn(move || serve_ingress(&http_sock, &http_to));
    }

    // 5. Relay termination signals to the grain. The bridge is PID 1 in
    //    the grain's pid namespace, where the kernel applies no default
    //    disposition — an unhandled SIGTERM is simply dropped — so
    //    without this the grain would never see the supervisor's
    //    graceful-stop SIGTERM and would only ever die by SIGKILL. We
    //    install the handler *after* spawning so CHILD_PID is set before
    //    any signal can be forwarded.
    CHILD_PID.store(child.id() as i32, Ordering::SeqCst);
    install_signal_forwarding();

    // 6. Wait for the grain and exit with its status. A relayed SIGTERM
    //    that the grain honors lands here as a normal exit; bwrap's
    //    --die-with-parent + --unshare-pid tear down anything left.
    match child.wait() {
        Ok(s) => std::process::exit(s.code().unwrap_or(0)),
        Err(e) => {
            eprintln!("egress-bridge: wait failed: {e}");
            std::process::exit(1);
        }
    }
}

extern "C" fn forward_signal(sig: libc::c_int) {
    // Async-signal-safe: a single `kill(2)` on the recorded child pid.
    let pid = CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn install_signal_forwarding() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            // Cast via an explicit fn pointer first (the lint dislikes a
            // direct fn-item → integer cast).
            let handler: extern "C" fn(libc::c_int) = forward_signal;
            action.sa_sigaction = handler as usize;
            libc::sigemptyset(&mut action.sa_mask);
            // No SA_RESTART: we want a pending wait() to be interruptible,
            // though we don't rely on it — the child exiting wakes wait().
            action.sa_flags = 0;
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

fn bring_up_lo() {
    // Most runtimes (crun/runc, gVisor) bring lo up themselves when
    // they create the netns — nothing to do, and importantly nothing
    // to warn about (OCI images routinely lack an `ip` binary, which
    // used to make this path warn spuriously on every crun boot).
    if lo_is_up() {
        return;
    }
    // Direct SIOCSIFFLAGS, no external binary needed (the sandbox
    // grants CAP_NET_ADMIN where the bridge is expected to do this).
    if bring_up_lo_ioctl() && lo_is_up() {
        return;
    }
    // Fall back to an `ip` binary; /sbin/ip is the path the sandbox
    // start.sh scripts use (bind-mounted from the host rootfs).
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

/// Is loopback already IFF_UP? Reads sysfs; anything unreadable or
/// unparsable counts as "down" so we still try to bring it up.
fn lo_is_up() -> bool {
    std::fs::read_to_string("/sys/class/net/lo/flags")
        .ok()
        .map(|s| iff_up(&s))
        .unwrap_or(false)
}

/// Parse a sysfs interface-flags string ("0x9\n") and test IFF_UP.
fn iff_up(flags: &str) -> bool {
    let s = flags.trim();
    let s = s.strip_prefix("0x").unwrap_or(s);
    u32::from_str_radix(s, 16).map(|f| f & 0x1 != 0).unwrap_or(false)
}

/// Set IFF_UP on lo via SIOCGIFFLAGS/SIOCSIFFLAGS on a throwaway
/// socket — the syscall `ip link set lo up` makes, minus the binary.
fn bring_up_lo_ioctl() -> bool {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return false;
        }
        let mut ifr: libc::ifreq = std::mem::zeroed();
        ifr.ifr_name[0] = b'l' as libc::c_char;
        ifr.ifr_name[1] = b'o' as libc::c_char;
        let ok = libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut ifr) == 0 && {
            ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &ifr) == 0
        };
        libc::close(fd);
        ok
    }
}

/// Egress: pump bytes both ways between an accepted TCP connection (the
/// grain's HTTP-proxy client) and the per-grain egress UDS (platformd's
/// proxy).
fn splice(tcp: TcpStream, uds_path: &str) {
    let unix = match UnixStream::connect(uds_path) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("egress-bridge: cannot reach egress proxy at {uds_path}: {e}");
            let _ = tcp.shutdown(Shutdown::Both);
            return;
        }
    };
    splice_duplex(tcp, unix);
}

/// A bidirectional byte stream we can clone (for the read/write split) and
/// half-close. Both `TcpStream` and `UnixStream` provide these inherently;
/// the trait lets `splice_duplex` work over either, in either direction.
trait Duplex: Read + Write + Send + Sized + 'static {
    fn dup(&self) -> std::io::Result<Self>;
    fn shut(&self, how: Shutdown) -> std::io::Result<()>;
}
impl Duplex for TcpStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn shut(&self, how: Shutdown) -> std::io::Result<()> {
        self.shutdown(how)
    }
}
impl Duplex for UnixStream {
    fn dup(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn shut(&self, how: Shutdown) -> std::io::Result<()> {
        self.shutdown(how)
    }
}

/// Pump bytes both ways between two connected streams. When either direction
/// reaches EOF we shut down both, so the opposite pump's blocking `read`
/// returns and neither thread leaks.
fn splice_duplex<A: Duplex, B: Duplex>(a: A, b: B) {
    // Each side needs a read handle, a write handle, and a spare clone used
    // purely to force the *other* direction's read to unblock.
    let (Ok(a_r), Ok(a_sd), Ok(b_r), Ok(b_sd)) = (a.dup(), a.dup(), b.dup(), b.dup()) else {
        return;
    };
    let mut a_w = a;
    let mut b_w = b;

    let up = thread::spawn(move || {
        pump(a_r, &mut b_w);
        let _ = b_w.shut(Shutdown::Write);
        let _ = a_sd.shut(Shutdown::Read);
    });
    pump(b_r, &mut a_w);
    let _ = a_w.shut(Shutdown::Write);
    let _ = b_sd.shut(Shutdown::Read);
    let _ = up.join();
}

/// Ingress: wait for the app's TCP port to come up, then bind the grain's
/// `http.sock` and forward each accepted UDS connection to the app. Binding
/// only after the port is reachable makes `http.sock` (the platform's
/// readiness signal) appear when the app is actually serving.
fn serve_ingress(sock_path: &str, tcp_addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while TcpStream::connect(tcp_addr).is_err() {
        if Instant::now() >= deadline {
            eprintln!(
                "egress-bridge: app {tcp_addr} not up after 120s; binding {sock_path} anyway"
            );
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    // Clear any stale socket from a previous run so bind() doesn't EADDRINUSE.
    let _ = std::fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("egress-bridge: cannot bind http.sock {sock_path}: {e}");
            return;
        }
    };
    for conn in listener.incoming() {
        let uds = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("egress-bridge: http.sock accept failed: {e}");
                continue;
            }
        };
        let to = tcp_addr.to_string();
        thread::spawn(move || ingress_one(uds, &to));
    }
}

/// Forward one ingress connection (a request from platformd's reverse proxy
/// on `http.sock`) to the app's TCP port, with a brief dial retry in case the
/// app is still warming up.
fn ingress_one(uds: UnixStream, tcp_addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let tcp = loop {
        match TcpStream::connect(tcp_addr) {
            Ok(t) => break t,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                eprintln!("egress-bridge: ingress dial {tcp_addr}: {e}");
                let _ = uds.shutdown(Shutdown::Both);
                return;
            }
        }
    };
    splice_duplex(uds, tcp);
}

// ── SOCKS5 (RFC 1928) ────────────────────────────────────────────────

/// A SOCKS5 reply with the given status code and a zero bind address
/// (clients ignore the bind address for CONNECT; UDP builds its own).
fn socks_reply(code: u8) -> [u8; 10] {
    [5, code, 0, 1, 0, 0, 0, 0, 0, 0]
}

/// Serve one SOCKS5 client connection: greeting (no auth), then either
/// CONNECT (→ the platform proxy's CONNECT verb) or UDP ASSOCIATE
/// (→ its ASSOCIATE verb). Anything else is "command not supported".
fn socks_conn(mut tcp: TcpStream, uds_path: &str) -> std::io::Result<()> {
    let mut hdr = [0u8; 2];
    tcp.read_exact(&mut hdr)?;
    if hdr[0] != 5 {
        return Ok(());
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    tcp.read_exact(&mut methods)?;
    tcp.write_all(&[5, 0])?; // no authentication required
    let mut req = [0u8; 4];
    tcp.read_exact(&mut req)?;
    if req[0] != 5 {
        return Ok(());
    }
    let dest = read_socks_addr(&mut tcp, req[3])?;
    match req[1] {
        1 => socks_connect(tcp, &dest, uds_path),
        3 => socks_udp(tcp, uds_path),
        _ => {
            let _ = tcp.write_all(&socks_reply(7)); // command not supported
            Ok(())
        }
    }
}

/// Read one SOCKS5 address (ATYP + addr + port) as "host:port" —
/// exactly the string the platform proxy's verbs take. Domain names
/// pass through unresolved (socks5h semantics).
fn read_socks_addr(r: &mut impl Read, atyp: u8) -> std::io::Result<String> {
    let host = match atyp {
        1 => {
            let mut a = [0u8; 4];
            r.read_exact(&mut a)?;
            format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
        }
        3 => {
            let mut len = [0u8; 1];
            r.read_exact(&mut len)?;
            let mut name = vec![0u8; len[0] as usize];
            r.read_exact(&mut name)?;
            String::from_utf8(name).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 socks name")
            })?
        }
        4 => {
            let mut a = [0u8; 16];
            r.read_exact(&mut a)?;
            format!("[{}]", std::net::Ipv6Addr::from(a))
        }
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported socks address type",
            ))
        }
    };
    let mut p = [0u8; 2];
    r.read_exact(&mut p)?;
    Ok(format!("{host}:{}", u16::from_be_bytes(p)))
}

/// Read an HTTP response head byte-by-byte (it's tiny and once per
/// connection) so nothing past the blank line is consumed — after a
/// 200 the stream belongs to the tunnel.
fn read_http_head(r: &mut impl Read) -> std::io::Result<String> {
    let mut head = Vec::with_capacity(128);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 64 * 1024 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "oversized head"));
        }
        r.read_exact(&mut b)?;
        head.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// SOCKS5 CONNECT → platform-proxy CONNECT: relay the verdict, then
/// splice. A refusal maps to "connection not allowed by ruleset" —
/// the truthful SOCKS code for a policy denial.
fn socks_connect(mut tcp: TcpStream, dest: &str, uds_path: &str) -> std::io::Result<()> {
    let mut unix = match UnixStream::connect(uds_path) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("egress-bridge: cannot reach egress proxy at {uds_path}: {e}");
            let _ = tcp.write_all(&socks_reply(1)); // general failure
            return Ok(());
        }
    };
    unix.write_all(format!("CONNECT {dest} HTTP/1.1\r\n\r\n").as_bytes())?;
    let head = read_http_head(&mut unix)?;
    if head.starts_with("HTTP/1.1 200") {
        tcp.write_all(&socks_reply(0))?;
        splice_duplex(tcp, unix);
    } else {
        let _ = tcp.write_all(&socks_reply(2)); // not allowed by ruleset
    }
    Ok(())
}

/// SOCKS5 UDP ASSOCIATE → platform-proxy ASSOCIATE: a loopback UDP
/// relay socket faces the client; datagrams are re-framed onto the
/// egress UDS. Per RFC 1928 the TCP control connection's lifetime IS
/// the association — when the client drops it, the UDS is shut down
/// and the relay unwinds. (The grain→world thread may linger blocked
/// in recv_from until the client's next stray datagram, whose UDS
/// write then fails; that's bounded and harmless — the whole netns
/// dies with the grain.)
fn socks_udp(mut control: TcpStream, uds_path: &str) -> std::io::Result<()> {
    let (udp, mut unix) = match (UdpSocket::bind(("127.0.0.1", 0)), UnixStream::connect(uds_path)) {
        (Ok(u), Ok(x)) => (u, x),
        _ => {
            let _ = control.write_all(&socks_reply(1));
            return Ok(());
        }
    };
    unix.write_all(b"ASSOCIATE * HTTP/1.1\r\n\r\n")?;
    if !read_http_head(&mut unix)?.starts_with("HTTP/1.1 200") {
        let _ = control.write_all(&socks_reply(2));
        return Ok(());
    }
    let port = udp.local_addr()?.port();
    let mut rep = vec![5, 0, 0, 1, 127, 0, 0, 1];
    rep.extend_from_slice(&port.to_be_bytes());
    control.write_all(&rep)?;

    // The client's datagram source address, learned from its first
    // packet (clients routinely declare 0.0.0.0:0 in the request).
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    // grain → world: SOCKS5-encapsulated datagrams → UDS frames.
    let (udp_out, mut unix_w, c1) = (udp.try_clone()?, unix.try_clone()?, client.clone());
    thread::spawn(move || {
        let mut buf = [0u8; 65536];
        loop {
            let Ok((n, src)) = udp_out.recv_from(&mut buf) else { break };
            *c1.lock().unwrap() = Some(src);
            let Some((dest, payload)) = parse_socks_udp(&buf[..n]) else { continue };
            if write_frame_sync(&mut unix_w, &dest, payload).is_err() {
                break;
            }
        }
    });

    // world → grain: UDS frames → SOCKS5-encapsulated datagrams.
    let (udp_in, mut unix_r, c2) = (udp.try_clone()?, unix.try_clone()?, client);
    thread::spawn(move || {
        while let Ok(Some((src, payload))) = read_frame_sync(&mut unix_r) {
            let Some(addr) = *c2.lock().unwrap() else { continue };
            if let Some(pkt) = encaps_socks_udp(&src, &payload) {
                let _ = udp_in.send_to(&pkt, addr);
            }
        }
    });

    // Hold the association open until the client closes the control
    // connection, then tear the UDS down so the relay threads unblock.
    let mut sink = [0u8; 128];
    while matches!(control.read(&mut sink), Ok(n) if n > 0) {}
    let _ = unix.shutdown(Shutdown::Both);
    Ok(())
}

/// Strip a SOCKS5 UDP request header: RSV(2) FRAG(1) ATYP ADDR PORT,
/// then the payload. Fragmented datagrams (FRAG != 0) are dropped —
/// nobody sends them.
fn parse_socks_udp(pkt: &[u8]) -> Option<(String, &[u8])> {
    if pkt.len() < 4 || pkt[2] != 0 {
        return None;
    }
    let mut cur = std::io::Cursor::new(&pkt[4..]);
    let dest = read_socks_addr(&mut cur, pkt[3]).ok()?;
    let consumed = 4 + cur.position() as usize;
    Some((dest, &pkt[consumed..]))
}

/// Build a SOCKS5 UDP response header for a datagram from `src`
/// ("ip:port", as the platform proxy frames sources).
fn encaps_socks_udp(src: &str, payload: &[u8]) -> Option<Vec<u8>> {
    let addr: SocketAddr = src.parse().ok()?;
    let mut pkt = vec![0, 0, 0]; // RSV RSV FRAG
    match addr {
        SocketAddr::V4(v4) => {
            pkt.push(1);
            pkt.extend_from_slice(&v4.ip().octets());
        }
        SocketAddr::V6(v6) => {
            pkt.push(4);
            pkt.extend_from_slice(&v6.ip().octets());
        }
    }
    pkt.extend_from_slice(&addr.port().to_be_bytes());
    pkt.extend_from_slice(payload);
    Some(pkt)
}

// The UDS datagram framing the platform proxy speaks on an ASSOCIATE
// stream: [u16 addr_len][addr "host:port"][u16 data_len][data], both
// directions (destination outbound, source inbound). Mirrors the async
// codec in crates/platformd-foundation/src/egress.rs.

fn write_frame_sync(w: &mut impl Write, addr: &str, data: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4 + addr.len() + data.len());
    buf.extend_from_slice(&(addr.len() as u16).to_be_bytes());
    buf.extend_from_slice(addr.as_bytes());
    buf.extend_from_slice(&(data.len() as u16).to_be_bytes());
    buf.extend_from_slice(data);
    w.write_all(&buf)
}

fn read_frame_sync(r: &mut impl Read) -> std::io::Result<Option<(String, Vec<u8>)>> {
    let mut len = [0u8; 2];
    match r.read_exact(&mut len) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut addr = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut addr)?;
    r.read_exact(&mut len)?;
    let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut data)?;
    let addr = String::from_utf8(addr)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 frame addr"))?;
    Ok(Some((addr, data)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iff_up_parses_sysfs_flag_strings() {
        assert!(iff_up("0x9\n")); // lo's usual UP|LOOPBACK
        assert!(iff_up("0x1"));
        assert!(iff_up("3"));
        assert!(!iff_up("0x8")); // LOOPBACK but not UP
        assert!(!iff_up("0x0"));
        assert!(!iff_up("")); // unreadable counts as down
        assert!(!iff_up("garbage"));
    }

    #[test]
    fn socks_addr_parses_all_atyps() {
        // ATYP 1: IPv4 + port
        let mut c = std::io::Cursor::new(vec![1u8, 2, 3, 4, 0x1a, 0xe1]);
        assert_eq!(read_socks_addr(&mut c, 1).unwrap(), "1.2.3.4:6881");
        // ATYP 3: domain name (proxy-side resolution — passes through)
        let mut v = vec![11u8];
        v.extend_from_slice(b"example.com");
        v.extend_from_slice(&6969u16.to_be_bytes());
        let mut c = std::io::Cursor::new(v);
        assert_eq!(read_socks_addr(&mut c, 3).unwrap(), "example.com:6969");
        // ATYP 4: IPv6, bracketed for the host:port form
        let mut v = vec![0u8; 16];
        v[15] = 1;
        v.extend_from_slice(&53u16.to_be_bytes());
        let mut c = std::io::Cursor::new(v);
        assert_eq!(read_socks_addr(&mut c, 4).unwrap(), "[::1]:53");
        // Unknown ATYP is an error, not garbage.
        let mut c = std::io::Cursor::new(vec![0u8; 8]);
        assert!(read_socks_addr(&mut c, 9).is_err());
    }

    #[test]
    fn socks_udp_encaps_roundtrip() {
        // A datagram the platform frames as coming from 9.9.9.9:6881,
        // encapsulated for the SOCKS client, parses back out.
        let pkt = encaps_socks_udp("9.9.9.9:6881", b"payload").unwrap();
        assert_eq!(&pkt[..4], &[0, 0, 0, 1]); // RSV RSV FRAG ATYP=v4
        let (dest, data) = parse_socks_udp(&pkt).unwrap();
        assert_eq!(dest, "9.9.9.9:6881");
        assert_eq!(data, b"payload");
        // Fragmented datagrams are dropped.
        let mut frag = pkt.clone();
        frag[2] = 1;
        assert!(parse_socks_udp(&frag).is_none());
        // Unparsable source (a name) can't be encapsulated.
        assert!(encaps_socks_udp("not-an-ip:1", b"").is_none());
    }

    #[test]
    fn frame_sync_roundtrip() {
        let mut buf = Vec::new();
        write_frame_sync(&mut buf, "example.com:6969", b"hi").unwrap();
        write_frame_sync(&mut buf, "1.2.3.4:6881", &[]).unwrap();
        let mut c = std::io::Cursor::new(buf);
        assert_eq!(
            read_frame_sync(&mut c).unwrap(),
            Some(("example.com:6969".into(), b"hi".to_vec()))
        );
        assert_eq!(read_frame_sync(&mut c).unwrap(), Some(("1.2.3.4:6881".into(), vec![])));
        assert_eq!(read_frame_sync(&mut c).unwrap(), None);
    }

    // The bidirectional splice underpins both egress (TCP↔UDS) and ingress
    // (UDS↔TCP). Exercise it over two UnixStream pairs: bytes written to one
    // external end must appear at the other, in both directions, and closing
    // an end must tear the splice down (so the thread joins).
    #[test]
    fn splice_duplex_pumps_both_ways() {
        let (mut ext_a, a) = UnixStream::pair().unwrap();
        let (b, mut ext_b) = UnixStream::pair().unwrap();
        let h = thread::spawn(move || splice_duplex(a, b));

        ext_a.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        ext_b.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        ext_b.write_all(b"pong").unwrap();
        let mut buf2 = [0u8; 4];
        ext_a.read_exact(&mut buf2).unwrap();
        assert_eq!(&buf2, b"pong");

        drop(ext_a);
        drop(ext_b);
        h.join().unwrap();
    }
}
