//! Operator-approved UDP ingress. A reservation survives individual boots.
//! The public FD, peer table and all forwarding work live only on the host.
use crate::manifest::{grain_udp, valid_udp_slot, Manifest};
use anyhow::{bail, ensure, Context, Result};
use darude_broker::Db;
use darude_runtime::udp::{UdpSocket as Stream, MAX_PAYLOAD};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::HashMap,
    env, io,
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
    path::Path,
    time::{Duration, Instant},
};
use tokio::net::{UdpSocket, UnixListener};

struct Config {
    public: IpAddr,
    bind: IpAddr,
    ports: RangeInclusive<u16>,
    auto: Vec<String>,
}

impl Config {
    fn load() -> Result<Option<Self>> {
        let Ok(public) = env::var("DARUDE_UDP_ADDRESS") else { return Ok(None) };
        let public: IpAddr = public.parse().context("DARUDE_UDP_ADDRESS must be an IP address")?;
        ensure!(
            !public.is_unspecified() && !public.is_multicast(),
            "invalid advertised UDP address"
        );
        let default = if public.is_loopback() {
            public
        } else if public.is_ipv4() {
            IpAddr::from([0; 4])
        } else {
            IpAddr::from([0; 16])
        };
        let bind: IpAddr = env::var("DARUDE_UDP_BIND").map_or(Ok(default), |s| s.parse())?;
        ensure!(
            public.is_ipv4() == bind.is_ipv4() && public.is_loopback() == bind.is_loopback(),
            "UDP address and bind must match address family and loopback scope"
        );
        let range = env::var("DARUDE_UDP_PORTS").unwrap_or_else(|_| "40000-40999".into());
        let (first, last) =
            range.split_once('-').context("expected DARUDE_UDP_PORTS=first-last")?;
        let ports = first.parse()?..=last.parse()?;
        ensure!(*ports.start() >= 1024 && !ports.is_empty(), "invalid UDP port range");
        let auto = env::var("DARUDE_UDP_AUTO_GRANT")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .collect();
        Ok(Some(Self { public, bind, ports, auto }))
    }

    // Called under the control DB transaction. Never silently move a slot
    // when some other service occupies its port during hibernation.
    fn reserve(
        &self,
        c: &Connection,
        id: &str,
        slot: &str,
        automatic: bool,
    ) -> Result<Option<u16>> {
        let old: Option<(Option<u16>, bool)> = c
            .query_row(
                "SELECT port,automatic FROM udp_ingress WHERE instance_id=? AND slot=?",
                params![id, slot],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((port, was_auto)) = old {
            if automatic {
                return Ok(port);
            }
            if port.is_some() {
                if was_auto {
                    c.execute(
                        "UPDATE udp_ingress SET automatic=0 WHERE instance_id=? AND slot=?",
                        params![id, slot],
                    )?;
                }
                return Ok(port);
            }
        }
        let mut used = c.prepare_cached("SELECT 1 FROM udp_ingress WHERE port=?")?;
        for port in self.ports.clone() {
            if used.exists([port])? {
                continue;
            }
            match std::net::UdpSocket::bind((self.bind, port)) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => {}
            }
            c.execute(
                "INSERT INTO udp_ingress(instance_id,slot,port,automatic) VALUES(?,?,?,?)
                 ON CONFLICT(instance_id,slot) DO UPDATE SET
                   port=excluded.port, automatic=excluded.automatic",
                params![id, slot, port, automatic],
            )?;
            return Ok(Some(port));
        }
        bail!("no available ports in DARUDE_UDP_PORTS")
    }

    fn reconcile(
        &self,
        c: &Connection,
        id: &str,
        manifest: &Manifest,
    ) -> Result<Vec<(String, u16)>> {
        let workspace: bool = c.query_row(
            "SELECT p.origin='workspace' FROM app_instances i
            JOIN app_packages p ON p.id=i.package_id WHERE i.id=? AND i.deleted_at IS NULL",
            [id],
            |r| r.get(0),
        )?;
        let mut result = vec![];
        for slot in grain_udp(&manifest.grain) {
            let approved = workspace && self.auto.contains(&format!("{}:{slot}", manifest.id));
            let port = if approved {
                self.reserve(c, id, slot, true)?
            } else {
                c.query_row(
                    "SELECT port FROM udp_ingress WHERE instance_id=? AND slot=? AND automatic=0",
                    params![id, slot],
                    |r| r.get::<_, Option<u16>>(0),
                )
                .optional()?
                .flatten()
            };
            if let Some(port) = port.filter(|p| self.ports.contains(p)) {
                result.push((slot.clone(), port))
            }
        }
        Ok(result)
    }
}

pub(crate) fn reserve_new(c: &Connection, id: &str, manifest: &Manifest) -> Result<()> {
    if !grain_udp(&manifest.grain).is_empty() {
        if let Some(config) = Config::load()? {
            config.reconcile(c, id, manifest)?;
        }
    }
    Ok(())
}

pub(crate) fn change(db: &Db, id: &str, slot: &str, grant: bool) -> Result<Option<u16>> {
    ensure!(valid_udp_slot(slot), "invalid UDP slot");
    let release = crate::releases::for_instance(db, id)?.context("no installed release")?;
    if grant {
        ensure!(
            grain_udp(&release.manifest()?.grain).iter().any(|s| s == slot),
            "undeclared UDP slot"
        );
    }
    db.with(|c| {
        let tx = c.unchecked_transaction()?;
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_instances
             WHERE id=? AND release_id=? AND deleted_at IS NULL)",
            params![id, release.id],
            |r| r.get(0),
        )?;
        ensure!(current, "grain deleted or updated");
        let port = if grant {
            let config = Config::load()?.context("UDP ingress is disabled")?;
            config.reserve(&tx, id, slot, false)?
        } else {
            tx.execute(
                "INSERT INTO udp_ingress(instance_id,slot,port) VALUES(?,?,NULL)
                 ON CONFLICT(instance_id,slot) DO UPDATE SET port=NULL, automatic=0",
                params![id, slot],
            )?;
            None
        };
        tx.commit()?;
        Ok(port)
    })
}

pub(crate) struct Listener {
    pub slot: String,
    local: UnixListener,
    public: SocketAddr,
    bind: SocketAddr,
}

pub(crate) fn prepare(
    db: &Db,
    id: &str,
    manifest: &Manifest,
    dir: &Path,
    env: &mut Vec<(String, String)>,
) -> Result<Vec<Listener>> {
    if grain_udp(&manifest.grain).is_empty() {
        return Ok(vec![]);
    }
    let Some(config) = Config::load()? else { return Ok(vec![]) };
    let slots = db.with(|c| -> Result<_> {
        let tx = c.unchecked_transaction()?;
        let slots = config.reconcile(&tx, id, manifest)?;
        tx.commit()?;
        Ok(slots)
    })?;
    let mut listeners = vec![];
    for (slot, port) in slots {
        let file = format!("udp-{slot}.sock");
        let path = dir.join(&file);
        // Direct child of the host-owned run directory. Never follow a
        // grain-controlled subdirectory when clearing a stale socket.
        let _ = std::fs::remove_file(&path);
        let local = UnixListener::bind(&path)?;
        let prefix = format!("DARUDE_UDP_{}", slot.to_ascii_uppercase());
        env.extend([
            (format!("{prefix}_SOCKET"), format!("/darude/run/{file}")),
            (format!("{prefix}_ADDRESS"), config.public.to_string()),
            (format!("{prefix}_PORT"), port.to_string()),
        ]);
        listeners.push(Listener {
            slot,
            local,
            public: SocketAddr::new(config.public, port),
            bind: SocketAddr::new(config.bind, port),
        });
    }
    Ok(listeners)
}

impl Listener {
    pub async fn run(self) {
        // No packet can wake a grain. A new connection starts with no peers
        // and a fresh socket, including after a grain-side client reconnect.
        loop {
            let Ok((stream, _)) = self.local.accept().await else { break };
            let socket = match UdpSocket::bind(self.bind).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(slot=%self.slot,port=self.bind.port(),"UDP bind failed: {e}");
                    break;
                }
            };
            if let Err(e) = forward(socket, Stream::from_stream(stream, self.public)).await {
                tracing::debug!(slot=%self.slot,"UDP client disconnected: {e}");
            }
        }
    }
}

const PEER_TTL: Duration = Duration::from_secs(30);
const MAX_PEERS: usize = 512;
struct Peer {
    last: Instant,
    received: usize,
    budget: usize,
    sent: usize,
}
struct Policy {
    peers: HashMap<SocketAddr, Peer>,
    window: Instant,
    packets: usize,
    bytes: usize,
}
impl Policy {
    fn new(now: Instant) -> Self {
        Self { peers: HashMap::new(), window: now, packets: 0, bytes: 0 }
    }
    // Both directions share the listener limits. Count packets as well as
    // bytes to bound work on streams of tiny datagrams.
    fn charge(&mut self, now: Instant, n: usize) -> bool {
        if now.duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.packets = 0;
            self.bytes = 0;
            self.peers.retain(|_, p| {
                p.sent = 0;
                now.duration_since(p.last) < PEER_TTL
            });
        }
        if self.packets >= 50_000 || self.bytes + n > 40_000_000 {
            return false;
        }
        self.packets += 1;
        self.bytes += n;
        true
    }
    fn inbound(&mut self, peer: SocketAddr, n: usize, now: Instant) -> bool {
        if !self.charge(now, n)
            || (self.peers.len() >= MAX_PEERS && !self.peers.contains_key(&peer))
        {
            return false;
        }
        let p =
            self.peers.entry(peer).or_insert(Peer { last: now, received: 0, budget: 0, sent: 0 });
        if now.duration_since(p.last) >= PEER_TTL {
            p.received = 0;
            p.budget = 0;
        }
        p.last = now;
        // One large datagram must never unlock asymmetric traffic.
        p.received = (p.received + n.min(1024)).min(2048);
        p.budget = (p.budget + 3 * n).min(3 * 2048);
        true
    }
    fn reply(&mut self, peer: SocketAddr, n: usize, now: Instant) -> bool {
        if !self.charge(now, n) {
            return false;
        }
        let Some(p) = self.peers.get_mut(&peer) else { return false };
        if now.duration_since(p.last) >= PEER_TTL || p.sent + n > 4_000_000 {
            return false;
        }
        // Bound initial amplification. Larger asymmetric flows need an
        // explicitly trusted application that authenticates its clients.
        if p.received < 2048 {
            if n > p.budget {
                return false;
            }
            p.budget -= n;
        }
        p.sent += n;
        true
    }
}

async fn forward(socket: UdpSocket, mut stream: Stream) -> io::Result<()> {
    let public = stream.public_addr();
    let mut policy = Policy::new(Instant::now());
    let mut rx = vec![0u8; 128 * 1024];
    let mut tx = vec![0u8; MAX_PAYLOAD];
    let mut batch: Vec<(std::ops::Range<usize>, SocketAddr)> = Vec::with_capacity(32);
    let (mut from_grain, mut to_grain) = stream.split();
    loop {
        // Keep draining replies even while writing to the grain. Otherwise a
        // busy grain and the host can both block on full stream buffers.
        {
            let next_batch = async {
                if !batch.is_empty() {
                    let packets = batch.iter().map(|(range, addr)| (&rx[range.clone()], *addr));
                    tokio::time::timeout(Duration::from_secs(2), to_grain.send_batch(packets))
                        .await??;
                }
                socket.readable().await
            };
            // Never cancel a partially written batch to process a reply.
            tokio::pin!(next_batch);
            loop {
                tokio::select! {
                    ready = &mut next_batch => {
                        ready?;
                        break;
                    }
                    r = from_grain.recv_from(&mut tx) => {
                        let (n, peer) = r?;
                        if policy.reply(peer, n, Instant::now()) {
                            // No unbounded write queue for real-time packets.
                            if let Err(e) = socket.try_send_to(&tx[..n], peer) {
                                if e.kind() == io::ErrorKind::WouldBlock {
                                    socket.writable().await?;
                                    let _ = socket.try_send_to(&tx[..n], peer);
                                }
                            }
                        }
                    }
                }
                tokio::task::consume_budget().await;
            }
        }
        let mut used = 0;
        batch.clear();
        for _ in 0..32 {
            if rx.len() - used < 65536 {
                break;
            }
            let (n, peer) = match socket.try_recv_from(&mut rx[used..]) {
                Ok(packet) => packet,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            };
            if n > MAX_PAYLOAD
                || peer.port() == 0
                || peer.ip().is_loopback() != public.ip().is_loopback()
                || (!public.ip().is_loopback() && crate::egress::ip_is_blocked(peer.ip(), false))
            {
                continue;
            }
            if policy.inbound(peer, n, Instant::now()) {
                batch.push((used..used + n, peer));
                used += n;
            }
        }
        // A buffered Unix stream need not hit a Tokio readiness point.
        tokio::task::consume_budget().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "build darude-relay first; requires Chromium and Python Playwright"]
    async fn relay_browser() {
        let listener = UnixListener::bind(
            std::env::temp_dir().join(format!("udp-{}.sock", uuid::Uuid::new_v4())),
        )
        .unwrap();
        let path = listener.local_addr().unwrap().as_pathname().unwrap().to_owned();
        let addr = UdpSocket::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let proxy = Listener { slot: "media".into(), local: listener, public: addr, bind: addr };
        let handle = tokio::spawn(proxy.run());
        let result = tokio::process::Command::new("python3")
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../apps/relay"))
            .env("RELAY_TEST_UDP_SOCKET", &path)
            .env("RELAY_TEST_UDP_PORT", addr.port().to_string())
            .arg("tests/calls.py")
            .status()
            .await
            .unwrap();
        handle.abort();
        let _ = std::fs::remove_file(path);
        assert!(result.success());
    }

    #[test]
    fn reservations_are_unique_durable_and_releasable() {
        let path = env::temp_dir().join(format!("darude-udp-{}", uuid::Uuid::new_v4()));
        let db = Db::open(&path).unwrap();
        let cfg = Config {
            public: "127.0.0.1".parse().unwrap(),
            bind: "127.0.0.1".parse().unwrap(),
            ports: 41000..=41100,
            auto: vec!["relay:media".into()],
        };
        let manifest =
            crate::manifest::parse(include_str!("../../apps/relay/darude.app.yaml")).unwrap();
        let a = db.with(|c| {
            c.execute_batch(
                "INSERT INTO app_packages
                 (id,source_url,source_ref,resolved_commit,manifest_json,created_at,origin)
                 VALUES ('p','file://test','local','local','{}',1,'workspace');
                 INSERT INTO app_instances
                 (id,package_id,name,state_path,route_path,status,created_at)
                 VALUES ('a','p','a','a','a','installed',1),('b','p','b','b','b','installed',1);",
            )
            .unwrap();
            let a = cfg.reconcile(c, "a", &manifest).unwrap();
            assert_eq!(a.len(), 1);
            assert_ne!(a, cfg.reconcile(c, "b", &manifest).unwrap());
            a
        });
        drop(db);
        let db = Db::open(&path).unwrap();
        db.with(|c| {
            let slots = |id| cfg.reconcile(c, id, &manifest).unwrap();
            assert_eq!(slots("a"), a);
            c.execute("UPDATE app_packages SET origin='upload'", []).unwrap();
            assert!(slots("a").is_empty());
            c.execute("UPDATE app_packages SET origin='workspace'", []).unwrap();
            c.execute("UPDATE udp_ingress SET port=NULL,automatic=0 WHERE instance_id='a'", [])
                .unwrap();
            assert!(slots("a").is_empty());
            assert!(cfg.reserve(c, "a", "media", false).unwrap().is_some());
            c.execute("UPDATE app_instances SET deleted_at=1 WHERE id='a'", []).unwrap();
            let count: i64 =
                c.query_row("SELECT COUNT(*) FROM udp_ingress", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 1);
        });
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn filters_unsolicited_amplified_and_expired_replies() {
        let now = Instant::now();
        let mut policy = Policy::new(now);
        let peer = "192.0.2.8:4500".parse().unwrap();
        assert!(!policy.reply(peer, 1, now));
        assert!(policy.inbound(peer, 20, now));
        assert!(policy.reply(peer, 32, now));
        assert!(!policy.reply(peer, 32, now));
        assert!(!policy.reply("192.0.2.8:4501".parse().unwrap(), 1, now));
        assert!(!policy.reply(peer, 1, now + PEER_TTL));
        assert!(policy.inbound(peer, 4096, now + PEER_TTL));
        assert!(!policy.reply(peer, 8192, now + PEER_TTL));
        assert!(policy.inbound(peer, 1024, now + PEER_TTL));
        assert!(policy.reply(peer, 8192, now + PEER_TTL));
    }

    #[tokio::test]
    async fn forwards_replies_even_when_the_grain_is_not_reading() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let peer = client.local_addr().unwrap();
        let (host, grain) = UnixStream::pair().unwrap();
        // Saturate just the host-to-grain direction before forwarding starts.
        host.writable().await.unwrap();
        loop {
            match host.try_write(&[0; 8192]) {
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        let mut stream = Stream::from_stream(grain, addr);
        client.send_to(b"ping", addr).await.unwrap();
        socket.readable().await.unwrap();
        let task = tokio::spawn(forward(socket, Stream::from_stream(host, addr)));
        // Let the forwarder observe the peer and block on the full stream.
        tokio::task::yield_now().await;
        stream.send_to(b"pong", peer).await.unwrap();
        let mut buf = [0; 4];
        let reply = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buf)).await;
        task.abort();
        assert_eq!(reply.unwrap().unwrap(), (4, addr));
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn returns_packets_to_distinct_observed_peers_and_closes_on_revoke() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let (host, grain) = UnixStream::pair().unwrap();
        let mut stream = Stream::from_stream(grain, addr);
        let task = tokio::spawn(forward(socket, Stream::from_stream(host, addr)));
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut data = [0; 10];
            let mut peers = Vec::new();
            for byte in [1, 2] {
                let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                client.send_to(&[byte], addr).await.unwrap();
                let (n, peer) = stream.recv_from(&mut data).await.unwrap();
                assert_eq!((n, peer, data[0]), (1, client.local_addr().unwrap(), byte));
                peers.push(client);
            }
            stream
                .send_batch([
                    (&b"2"[..], peers[1].local_addr().unwrap()),
                    (b"1", peers[0].local_addr().unwrap()),
                ])
                .await
                .unwrap();
            for (i, client) in peers.iter().enumerate() {
                let (n, from) = client.recv_from(&mut data).await.unwrap();
                assert_eq!((n, from, data[0]), (1, addr, b'1' + i as u8));
            }
            task.abort();
            assert!(stream.recv_from(&mut data).await.is_err());
            UdpSocket::bind(addr).await.unwrap();
        })
        .await
        .unwrap();
    }
}
