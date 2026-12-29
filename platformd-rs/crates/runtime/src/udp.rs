//! One full-duplex stream per listener. Frames in either direction are a
//! big-endian u16 payload length, u16 peer port, peer IP octets (the listener
//! determines the family), then exactly that many payload bytes.
use bytes::{Buf, BytesMut};
use std::{
    env, io,
    net::{IpAddr, SocketAddr},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        unix::{ReadHalf, WriteHalf},
        UnixStream,
    },
};

pub const MAX_PAYLOAD: usize = 65_507;
const MAX_BATCH: usize = 256 * 1024;

pub struct UdpSocket {
    stream: UnixStream,
    public: SocketAddr,
    incoming: BytesMut,
    outgoing: Vec<u8>,
}

pub struct UdpReceiver<'a> {
    stream: ReadHalf<'a>,
    public: SocketAddr,
    incoming: &'a mut BytesMut,
}

pub struct UdpSender<'a> {
    stream: WriteHalf<'a>,
    public: SocketAddr,
    outgoing: &'a mut Vec<u8>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

impl UdpSocket {
    /// A missing grant is reported as NotFound. No network access is implied.
    pub async fn open(slot: &str) -> io::Result<Self> {
        let prefix = format!("DARUDE_UDP_{}", slot.to_ascii_uppercase());
        let path = env::var_os(format!("{prefix}_SOCKET"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no UDP grant"))?;
        let ip: IpAddr = env::var(format!("{prefix}_ADDRESS"))
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| invalid("missing UDP address"))?;
        let port = env::var(format!("{prefix}_PORT"))
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| invalid("missing UDP port"))?;
        Ok(Self::from_stream(UnixStream::connect(path).await?, SocketAddr::new(ip, port)))
    }

    pub fn public_addr(&self) -> SocketAddr {
        self.public
    }

    /// Used by the platform for the other end of the stream.
    pub fn from_stream(stream: UnixStream, public: SocketAddr) -> Self {
        Self { stream, public, incoming: BytesMut::with_capacity(65536), outgoing: Vec::new() }
    }

    /// Poll each direction independently, retaining any buffered frames.
    pub fn split(&mut self) -> (UdpReceiver<'_>, UdpSender<'_>) {
        let (read, write) = self.stream.split();
        (
            UdpReceiver { stream: read, public: self.public, incoming: &mut self.incoming },
            UdpSender { stream: write, public: self.public, outgoing: &mut self.outgoing },
        )
    }

    /// Cancellation-safe. As with UDP, a short receive buffer truncates a packet.
    pub async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.split().0.recv_from(buf).await
    }

    pub async fn send_to(&mut self, data: &[u8], peer: SocketAddr) -> io::Result<usize> {
        self.send_batch([(data, peer)]).await?;
        Ok(data.len())
    }

    /// Amortize sandbox crossings. A send cancelled midway through a stream
    /// write invalidates the connection, so drop the socket on cancellation.
    pub async fn send_batch<'a>(
        &mut self,
        packets: impl IntoIterator<Item = (&'a [u8], SocketAddr)>,
    ) -> io::Result<()> {
        self.split().1.send_batch(packets).await
    }
}

impl UdpReceiver<'_> {
    pub async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let header = if self.public.is_ipv4() { 8 } else { 20 };
        let b = &mut *self.incoming;
        loop {
            if b.len() >= header {
                let n = u16::from_be_bytes([b[0], b[1]]) as usize;
                let port = u16::from_be_bytes([b[2], b[3]]);
                if n > MAX_PAYLOAD || port == 0 {
                    return Err(invalid("invalid UDP frame"));
                }
                if b.len() >= header + n {
                    let ip = if header == 8 {
                        IpAddr::from(<[u8; 4]>::try_from(&b[4..8]).unwrap())
                    } else {
                        IpAddr::from(<[u8; 16]>::try_from(&b[4..20]).unwrap())
                    };
                    let copied = n.min(buf.len());
                    buf[..copied].copy_from_slice(&b[header..header + copied]);
                    b.advance(header + n);
                    return Ok((copied, SocketAddr::new(ip, port)));
                }
            }
            b.reserve(8192);
            if self.stream.read_buf(b).await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "UDP listener closed"));
            }
        }
    }
}

impl UdpSender<'_> {
    /// Drop the socket if a write is cancelled midway through a frame.
    pub async fn send_batch<'a>(
        &mut self,
        packets: impl IntoIterator<Item = (&'a [u8], SocketAddr)>,
    ) -> io::Result<()> {
        let out = &mut *self.outgoing;
        out.clear();
        for (data, peer) in packets {
            if data.len() > MAX_PAYLOAD
                || peer.port() == 0
                || peer.is_ipv4() != self.public.is_ipv4()
            {
                return Err(invalid("invalid UDP destination or length"));
            }
            let header = if peer.is_ipv4() { 8 } else { 20 };
            if out.len() + header + data.len() > MAX_BATCH {
                return Err(invalid("UDP batch too large"));
            }
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(&peer.port().to_be_bytes());
            match peer.ip() {
                IpAddr::V4(ip) => out.extend_from_slice(&ip.octets()),
                IpAddr::V6(ip) => out.extend_from_slice(&ip.octets()),
            }
            out.extend_from_slice(data);
        }
        self.stream.write_all(out).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn batches_keep_packet_boundaries() {
        for addr in ["192.0.2.5:4012", "[2001:db8::1]:4012"] {
            let peer = addr.parse().unwrap();
            let (a, b) = UnixStream::pair().unwrap();
            let mut tx = UdpSocket::from_stream(a, peer);
            let mut rx = UdpSocket::from_stream(b, peer);
            assert!(tx.send_to(&[0; MAX_PAYLOAD + 1], peer).await.is_err());
            tx.send_batch([(&b"abc"[..], peer), (b"", peer), (b"x", peer)]).await.unwrap();
            drop(tx);
            let mut buf = [0; 2];
            assert_eq!(rx.recv_from(&mut buf).await.unwrap(), (2, peer));
            assert_eq!(&buf, b"ab");
            assert_eq!(rx.recv_from(&mut buf).await.unwrap(), (0, peer));
            assert_eq!(rx.recv_from(&mut buf).await.unwrap(), (1, peer));
            assert_eq!(buf[0], b'x');
            assert_eq!(
                rx.recv_from(&mut buf).await.unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[tokio::test]
    async fn partial_frame_survives_cancelled_receive() {
        let peer = "192.0.2.1:4096".parse().unwrap();
        let (mut tx, stream) = UnixStream::pair().unwrap();
        let mut rx = UdpSocket::from_stream(stream, peer);
        let mut buf = [0; 4];
        tx.write_all(&[0, 4, 16, 0, 192, 0, 2, 1, 1]).await.unwrap();
        tokio::select! {
            biased;
            _ = rx.recv_from(&mut buf) => panic!("frame not complete"),
            _ = tokio::task::yield_now() => {}
        }
        tx.write_all(&[2, 3, 4]).await.unwrap();
        assert_eq!(rx.recv_from(&mut buf).await.unwrap(), (4, peer));
        assert_eq!(buf, [1, 2, 3, 4]);
        tx.write_all(&[0, 0, 0, 0, 192, 0, 2, 1]).await.unwrap();
        assert_eq!(rx.recv_from(&mut buf).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
