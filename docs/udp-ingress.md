# UDP ingress

An application can request a named UDP listener. The platform owns the public
socket. A running grain connects to its own private Unix stream. Packets
include the peer address observed by the host in both directions. The sandbox
keeps its existing network isolation and needs no additional Linux privileges.

## Deployment

Ingress is disabled by default. Configure platformd with the numeric public
IP that clients can actually reach. For example, replace the documentation IP
in this configuration before using it.

```sh
DARUDE_UDP_ADDRESS=203.0.113.10
DARUDE_UDP_PORTS=40000-40031
DARUDE_UDP_AUTO_GRANT=relay:media
```

* Forward the inclusive UDP range unchanged to platformd through the firewall,
  NAT and any container network. Ordinary HTTP proxies do not carry this traffic.
  Keep it dedicated to Darude and outside the host's ephemeral port allocation.
  The default range is 40000–40999. Changing the range never renumbers an
  existing allocation. A reservation outside the range stays inactive.
* One address family is supported per deployment. Leave `DARUDE_UDP_BIND`
  unset for a wildcard bind in the selected family or set it to a local IP
  of that family. A loopback advertisement permits loopback testing only.
* The optional comma-separated auto-grant list matches **workspace packages
  only**, by exact application ID and slot. Uploaded packages cannot claim
  an auto-grant by reusing a name. A reserved port persists across sleep,
  process restarts and updates to the same grain. The UDP socket is active only
  while the app has connected. Incoming traffic cannot wake a sleeping grain.
* With Docker Compose, add the optional port mapping in the deployment directory.

```sh
docker compose -f docker-compose.yml -f docker-compose.udp.yml up -d
```

### Individual grants

An authenticated platform admin can POST JSON to `/api/admin/udp`.

```json
{"instanceId":"<grain ID>","slot":"media","grant":true}
```

The response includes the reserved port. Restart the grain to pick up a new
grant. A grant applies to that grain and slot across upgrades, so review
updates to a trusted application. Sending `grant: false` closes the live
listener, frees the reservation and blocks future automatic assignment for
that slot. Grant explicitly to undo this. Deleting a grain frees its ports.

### Network policy

Only grant slots to applications you trust to authenticate peers and limit
reflection. UDP source addresses can be spoofed. The host forwards only to
recently observed IP and port pairs and discards private and reserved
sources on public listeners. It forgets peers after 30 seconds without
incoming traffic. A connection starts with an empty table of up to 512 peers.
The initial reply budget is three times the inbound payload until the peer
has sent 2 KiB, counting up to 1 KiB per datagram toward the threshold.
This limits initial amplification. It cannot prove that a
peer received any packets.
Asymmetric media then has a per-peer ceiling of 4 MB/s. The listener caps
combined traffic at 50,000 packets and 40 MB per second. Overload drops packets.
The protocol does not expose arbitrary outbound access or imply an egress grant.

## Grain API

```yaml
requires:
  net:
    udp: [media]
```

Use one to four distinct lowercase names, up to 24 characters each. Start
with a letter and use letters, digits and underscores. The slot can coexist
with `requires.net.egress`. Treat missing configuration as an unavailable
optional feature. For a granted slot the supervisor injects
`DARUDE_UDP_MEDIA_SOCKET`, `DARUDE_UDP_MEDIA_ADDRESS` and `DARUDE_UDP_MEDIA_PORT`.

```rust
let mut media = darude_runtime::UdpSocket::open("media").await?;
let public = media.public_addr();
let mut packet = [0u8; 2048];
let (n, peer) = media.recv_from(&mut packet).await?;
// After checking the application protocol, send an allowed reply.
media.send_to(&packet[..n], peer).await?;
```

For fan-out, use `send_batch` with an iterator of `(&[u8], SocketAddr)`
pairs, up to 256 KiB including headers per write. Receives can be cancelled
safely. Drop the socket if a write is cancelled partway or the stream closes.
There is one active connection per slot.

For other runtimes, connect an AF_UNIX stream to the injected path. Each frame
starts with a big-endian unsigned 16-bit payload length, then a big-endian
unsigned 16-bit peer port, the peer IP (4 or 16 bytes in network order,
matching the advertised address family) and the payload. Maximum payload
is 65,507 bytes. Handle partial reads and multiple frames per read. An empty
datagram is valid. A closed stream ends the association.

## Verification

Build platformd and Relay. Run `cargo test -p darude-platformd --lib udp::tests`
in platformd-rs, then add `-- --ignored` to exercise the browser fixture.
For the full sandbox lifecycle test, package Relay and run
`python3 crates/apps/relay/tests/udp.py` from platformd-rs. Set
`RELAY_TEST_BROWSER=1` to also run a three-account call in the packaged grain.
Browser tests use Python Playwright and Chromium. If the test browser blocks
direct UDP, set `RELAY_TEST_ICE_SERVERS` to a JSON array of reachable test
TURN servers.
