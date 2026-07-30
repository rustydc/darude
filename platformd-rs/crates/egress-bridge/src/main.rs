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
// Usage:
//   darude-egress-bridge \
//     [--listen 127.0.0.1:3128 --uds /darude/run/egress.sock] \
//     [--http-sock /darude/run/http.sock --http-to 127.0.0.1:4096] \
//     -- <cmd> [args...]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// PID of the supervised grain, published so the async-signal-safe
/// handler can forward a termination signal to it. 0 = not yet spawned.
static CHILD_PID: AtomicI32 = AtomicI32::new(0);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut listen = String::new();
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
        || (ingress && (http_sock.is_empty() || http_to.is_empty()))
    {
        eprintln!(
            "usage: darude-egress-bridge \
             [--listen 127.0.0.1:PORT --uds PATH] \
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
