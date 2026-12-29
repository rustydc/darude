//! Relay terminates ICE/DTLS/SRTP here. The platform only sees datagrams.
//! Wire order is microphone, camera, display video, display audio.
//! A membership change renegotiates the whole bundle.
use super::{Calls, Peer};
use crate::App;
use anyhow::{ensure, Context};
use darude_runtime::udp::{UdpReceiver, UdpSocket, MAX_PAYLOAD};
use std::{
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use str0m::{
    change::SdpOffer,
    media::{KeyframeRequestKind, MediaKind, Mid},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc,
};
use tokio::sync::mpsc;

const CAMERA: usize = 1;
const SCREEN: usize = 2;
const SCREEN_AUDIO: usize = 3;
const TRACKS: usize = 4;

pub(super) struct Leg {
    rtc: Rtc,
    publish: [Mid; TRACKS],
    subscriptions: Vec<(String, [Mid; TRACKS])>,
    deadline: Instant,
    pending: bool,
    last_pli: [Option<Instant>; TRACKS],
}

impl Leg {
    pub(super) fn answer(
        public: SocketAddr,
        offer: &str,
        others: Vec<String>,
    ) -> anyhow::Result<(Self, String)> {
        let now = Instant::now();
        let mut rtc = Rtc::builder()
            .set_ice_lite(true)
            .clear_codecs()
            .enable_opus(true, false)
            .enable_vp8(true)
            .build(now);
        rtc.add_local_candidate(Candidate::host(public, "udp")?).context("invalid candidate")?;
        // Only accept the bounded transceiver layout used by this client.
        let mids: Vec<Mid> =
            offer.lines().filter_map(|s| s.strip_prefix("a=mid:")).map(Mid::from).collect();
        ensure!(
            mids.len() == TRACKS * (1 + others.len())
                && offer.lines().filter(|s| s.starts_with("m=")).count() == mids.len(),
            "unexpected track count"
        );
        let answer = rtc.sdp_api().accept_offer(SdpOffer::from_sdp_string(offer)?)?;
        for (i, mid) in mids.iter().enumerate() {
            let media = rtc.media(*mid).context("missing track")?;
            let expected = match i % TRACKS {
                CAMERA | SCREEN => MediaKind::Video,
                _ => MediaKind::Audio,
            };
            ensure!(media.kind() == expected && !mids[..i].contains(mid), "invalid track");
        }
        let mut tracks = mids.chunks_exact(TRACKS).map(|m| <[Mid; TRACKS]>::try_from(m).unwrap());
        let publish = tracks.next().context("missing sender tracks")?;
        let subscriptions = others.into_iter().zip(tracks).collect();
        Ok((
            Self {
                rtc,
                publish,
                subscriptions,
                deadline: now,
                pending: true,
                last_pli: [None; TRACKS],
            },
            answer.to_sdp_string(),
        ))
    }

    fn keyframe(&mut self, kind: usize) {
        if self.last_pli[kind].is_some_and(|last| last.elapsed() < Duration::from_millis(500)) {
            return;
        }
        if let Some(mut w) = self.rtc.writer(self.publish[kind]) {
            if w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok() {
                self.last_pli[kind] = Some(Instant::now());
                self.pending = true;
            }
        }
    }
}

type Packet = (Vec<u8>, SocketAddr);
type Packets = Vec<Packet>;
const BATCH: usize = 32;

// Drain str0m after each input. A frame can make another connection writable,
// so drive affected receivers again before sleeping. Only this room is visible.
fn drive(peers: &mut HashMap<i64, Peer>, now: Instant, packets: &mut Packets) -> Instant {
    let mut wake = now + Duration::from_secs(1);
    let mut events = Vec::new();
    for pass in 0..2 {
        for source in peers.values_mut() {
            let Some(leg) = source.leg.as_mut() else { continue };
            if !leg.rtc.is_alive() {
                continue;
            }
            if !leg.pending {
                if leg.deadline > now {
                    wake = wake.min(leg.deadline);
                    continue;
                }
                if leg.rtc.handle_input(Input::Timeout(now)).is_err() {
                    leg.rtc.disconnect();
                    continue;
                }
            }
            leg.pending = false;
            loop {
                match leg.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        leg.deadline = t;
                        wake = wake.min(t);
                        break;
                    }
                    Ok(Output::Transmit(d)) => {
                        if packets.len() < 512 {
                            packets.push((d.contents.into(), d.destination));
                        }
                    }
                    Ok(Output::Event(e)) => match e {
                        Event::MediaData(data) => {
                            if let Some(kind) = leg.publish.iter().position(|m| *m == data.mid) {
                                if (kind == SCREEN && !source.presenting)
                                    || (kind == SCREEN_AUDIO && !source.screen_audio)
                                {
                                    continue;
                                }
                                if matches!(kind, CAMERA | SCREEN) && !data.contiguous {
                                    leg.keyframe(kind);
                                }
                                events.push((source.id.clone(), kind, Some(data)));
                            }
                        }
                        Event::KeyframeRequest(req) => {
                            for (id, tracks) in &leg.subscriptions {
                                for kind in [CAMERA, SCREEN] {
                                    if tracks[kind] == req.mid {
                                        events.push((id.clone(), kind, None));
                                    }
                                }
                            }
                        }
                        Event::Connected => {
                            for (id, _) in &leg.subscriptions {
                                events.push((id.clone(), CAMERA, None));
                                events.push((id.clone(), SCREEN, None));
                            }
                        }
                        _ => {}
                    },
                    Err(_) => {
                        leg.rtc.disconnect();
                        break;
                    }
                }
            }
        }
        if events.is_empty() {
            break;
        }
        for (id, kind, frame) in events.drain(..) {
            for target in peers.values_mut() {
                let Some(leg) = target.leg.as_mut() else { continue };
                let Some(ref data) = frame else {
                    if target.id == id && (kind != SCREEN || target.presenting) {
                        leg.keyframe(kind);
                    }
                    continue;
                };
                if !leg.rtc.is_connected() {
                    continue;
                }
                let Some((_, tracks)) = leg.subscriptions.iter().find(|(src, _)| src == &id) else {
                    continue;
                };
                if let Some(w) = leg.rtc.writer(tracks[kind]) {
                    if let Some(pt) = w.match_params(data.params) {
                        let _ = w.write(pt, data.network_time, data.time, data.data.clone());
                        leg.pending = true;
                    }
                }
            }
        }
        if pass == 1 {
            wake = now;
        }
    }
    wake
}

// RFC 8489 Binding discovery. ICE checks carry USERNAME and integrity
// attributes and must go through str0m's authenticated ICE processing.
fn binding(data: &[u8], source: SocketAddr) -> Option<Vec<u8>> {
    if data.len() != 20 || data[..8] != [0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let (family, bytes) = match source.ip() {
        std::net::IpAddr::V4(ip) => (1, ip.octets().to_vec()),
        std::net::IpAddr::V6(ip) => (2, ip.octets().to_vec()),
    };
    let n = bytes.len() as u8;
    let mut out = vec![1, 1, 0, n + 8];
    out.extend_from_slice(&data[4..20]);
    out.extend_from_slice(&[0, 32, 0, n + 4, 0, family]);
    out.extend_from_slice(&(source.port() ^ 0x2112).to_be_bytes());
    out.extend(bytes.iter().zip(&data[4..]).map(|(a, b)| a ^ b));
    Some(out)
}

fn input(calls: &mut Calls, public: SocketAddr, source: SocketAddr, bytes: &[u8]) {
    let Ok(contents) = bytes.try_into() else { return };
    let packet = Input::Receive(
        Instant::now(),
        Receive { proto: Protocol::Udp, source, destination: public, contents },
    );
    for leg in calls.rooms.values_mut().flat_map(|r| r.values_mut()).filter_map(|p| p.leg.as_mut())
    {
        if leg.rtc.is_alive() && leg.rtc.accepts(&packet) {
            let _ = leg.rtc.handle_input(packet);
            leg.pending = true;
            return;
        }
    }
}

async fn run(app: &App, mut socket: UdpSocket) -> std::io::Result<()> {
    let public = socket.public_addr();
    let (incoming, mut outgoing) = socket.split();
    // Several simultaneous streams can fill the proxy in both directions.
    // Keep processing inbound media and ICE while a batch is being written.
    let (tx, mut rx) = mpsc::channel::<Packet>(8 * BATCH);
    let send = async {
        let mut batch = Packets::with_capacity(BATCH);
        while rx.recv_many(&mut batch, BATCH).await > 0 {
            outgoing.send_batch(batch.iter().map(|(data, peer)| (data.as_slice(), *peer))).await?;
            batch.clear();
        }
        Ok(())
    };
    tokio::select! {
        result = send => result,
        result = receive(app, public, incoming, tx) => result,
    }
}

async fn receive(
    app: &App,
    public: SocketAddr,
    mut incoming: UdpReceiver<'_>,
    tx: mpsc::Sender<Packet>,
) -> std::io::Result<()> {
    let mut buf = vec![0; MAX_PAYLOAD];
    let mut packets = Packets::new();
    let mut since_yield = 0;
    let mut sweep = Instant::now();
    loop {
        let now = Instant::now();
        if now >= sweep {
            app.expire_calls();
            sweep = now + Duration::from_secs(1);
        }
        let mut deadline = sweep;
        for peers in app.calls.borrow_mut().rooms.values_mut() {
            deadline = deadline.min(drive(peers, now, &mut packets));
        }
        // Bound latency under overload by shedding packets as UDP would.
        for packet in packets.drain(..) {
            let _ = tx.try_send(packet);
            // Buffered reads can otherwise fill the entire queue before
            // the writer gets polled, even when the socket is writable.
            since_yield += 1;
            if since_yield == BATCH {
                tokio::task::yield_now().await;
                since_yield = 0;
            }
        }
        tokio::select! {
            result = incoming.recv_from(&mut buf) => {
                let (n, source) = result?;
                if let Some(reply) = binding(&buf[..n], source) {
                    packets.push((reply, source));
                } else {
                    input(&mut app.calls.borrow_mut(), public, source, &buf[..n]);
                }
            }
            _ = tokio::time::sleep_until(deadline.into()) => {}
        }
    }
}

pub async fn start(app: Rc<App>) {
    if std::env::var_os("DARUDE_UDP_MEDIA_SOCKET").is_none() {
        return;
    }
    let socket = match UdpSocket::open("media").await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("media unavailable: {e}");
            return;
        }
    };
    str0m::crypto::from_feature_flags().install_process_default();
    app.calls.borrow_mut().public = Some(socket.public_addr());
    tokio::task::spawn_local(async move {
        if let Err(e) = run(&app, socket).await {
            eprintln!("media listener closed: {e}")
        }
        let mut calls = app.calls.borrow_mut();
        calls.public = None;
        for p in calls.rooms.values_mut().flat_map(|room| room.values_mut()) {
            p.leg = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stun_discovery_uses_observed_port_and_ip_only() {
        let mut packet =
            [0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let a = binding(&packet, "192.0.2.1:50000".parse().unwrap()).unwrap();
        assert_eq!(&a[4..20], &packet[4..]);
        assert_eq!(&a[26..], &[0xe2, 0x42, 0xe1, 0x12, 0xa6, 0x43]);
        let b = binding(&packet, "[2001:db8::3]:8".parse().unwrap()).unwrap();
        assert_eq!(b.len(), 44);
        assert_eq!(&b[20..28], &[0, 32, 0, 20, 0, 2, 0x21, 0x1a]);
        assert_eq!(b[43], 15);
        packet[3] = 4;
        assert!(binding(&packet, "127.0.0.1:20".parse().unwrap()).is_none());
    }
}
