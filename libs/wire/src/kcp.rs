//! KCP byte streams over UDP with the FEC and stream parameters used by frp.
mod fec;

use ::kcp::Kcp;
use anyhow::{ensure, Context, Result};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{atomic::{AtomicU8, Ordering}, Arc},
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time::{interval, Instant, MissedTickBehavior},
};

pub use fec::MTU;
const BUFFER: usize = 64 * 1024;
const HALF_CLOSE_IDLE: Duration = Duration::from_secs(10);

/// Optional pre-login progress for a single physical dial. This is a timing
/// hint only. A transport acknowledgement does not authenticate the peer.
#[derive(Clone, Default)]
pub struct DialProgress(Arc<AtomicU8>);

impl DialProgress {
    const ACKED: u8 = 1;
    const DATA: u8 = 2;

    pub fn acknowledged_without_response(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::ACKED
    }
}

pub enum Profile {
    Dial,
    Listen,
    IndependentDial,
    IndependentListen,
    Peer,
}

enum Datagrams {
    Connected(UdpSocket),
    Listener {
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        input: mpsc::Receiver<Vec<u8>>,
    },
}

impl Datagrams {
    async fn receive(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self {
            Self::Connected(socket) => Ok(socket.recv(buf).await?),
            Self::Listener { input, .. } => {
                let packet = input.recv().await.context("KCP listener closed the peer")?;
                ensure!(packet.len() <= MTU, "oversized KCP datagram");
                buf[..packet.len()].copy_from_slice(&packet);
                Ok(packet.len())
            }
        }
    }
    async fn send(&self, buf: &[u8]) -> Result<()> {
        match self {
            Self::Connected(socket) => socket.send(buf).await?,
            Self::Listener { socket, peer, .. } => socket.send_to(buf, peer).await?,
        };
        Ok(())
    }
}

pub struct ByteStream {
    io: DuplexStream,
    // Closing only the write half still permits the final response to arrive.
    _lifetime: oneshot::Sender<()>,
}

impl AsyncRead for ByteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}
impl AsyncWrite for ByteStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

fn pair(
    io: Datagrams,
    conv: u32,
    profile: Profile,
    stopping: impl Fn() -> bool + Send + 'static,
    progress: Option<DialProgress>,
) -> (ByteStream, impl Future<Output = Result<()>>) {
    let (app, pipe) = tokio::io::duplex(BUFFER);
    let (lifetime, closed) = oneshot::channel();
    (
        ByteStream {
            io: app,
            _lifetime: lifetime,
        },
        transfer(io, pipe, conv, profile, closed, stopping, progress),
    )
}

pub async fn connect(
    socket: UdpSocket,
    peer: SocketAddr,
    conv: u32,
    profile: Profile,
) -> Result<ByteStream> {
    connect_with_reporter(socket, peer, conv, profile, |err| eprintln!("KCP stream ended: {err:#}")).await
}

pub async fn connect_with_reporter(
    socket: UdpSocket, peer: SocketAddr, conv: u32, profile: Profile,
    report: impl FnOnce(anyhow::Error) + Send + 'static,
) -> Result<ByteStream> {
    let (stream, pump) = connect_driver(socket, peer, conv, profile, || false).await?;
    tokio::spawn(async move {
        if let Err(error) = pump.await {
            report(error);
        }
    });
    Ok(stream)
}

/// Let the caller own the pump. Upon application shutdown, a fully dropped
/// independent connection gets one last flush without waiting for an ACK.
pub async fn connect_driver(
    socket: UdpSocket, peer: SocketAddr, conv: u32, profile: Profile,
    stopping: impl Fn() -> bool + Send + 'static,
) -> Result<(ByteStream, impl Future<Output = Result<()>> + Send + 'static)> {
    connect_driver_with_progress(socket, peer, conv, profile, stopping, None).await
}

pub async fn connect_driver_with_progress(
    socket: UdpSocket, peer: SocketAddr, conv: u32, profile: Profile,
    stopping: impl Fn() -> bool + Send + 'static, progress: Option<DialProgress>,
) -> Result<(ByteStream, impl Future<Output = Result<()>> + Send + 'static)> {
    socket.connect(peer).await?;
    Ok(pair(Datagrams::Connected(socket), conv, profile, stopping, progress))
}

pub fn accepted(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    conv: u32,
    input: mpsc::Receiver<Vec<u8>>,
) -> (ByteStream, impl Future<Output = Result<()>>) {
    accepted_transport(socket, peer, conv, input, true)
}

pub fn accepted_transport(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    conv: u32,
    input: mpsc::Receiver<Vec<u8>>,
    multiplexed: bool,
) -> (ByteStream, impl Future<Output = Result<()>>) {
    pair(
        Datagrams::Listener {
            socket,
            peer,
            input,
        },
        conv,
        if multiplexed { Profile::Listen } else { Profile::IndependentListen },
        || false,
        None,
    )
}

/// Parity packets have no conversation ID and can only be routed to an existing peer.
pub fn data_header(wire: &[u8]) -> Option<(u32, bool)> {
    let data = fec::data_payload(wire)?;
    let conv = u32::from_le_bytes(data.get(..4)?.try_into().ok()?);
    if !valid_stream_datagram(data, conv) {
        return None;
    }
    let initial = data[4] == 81 && data[12..16] == 0u32.to_le_bytes() && data[20..24] != [0; 4];
    Some((conv, initial))
}

struct Output(std::sync::mpsc::SyncSender<Vec<u8>>);
impl io::Write for Output {
    fn write(&mut self, packet: &[u8]) -> io::Result<usize> {
        self.0
            .try_send(packet.to_vec())
            .map_err(|_| io::Error::other("KCP output queue full"))?;
        Ok(packet.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn transfer(
    mut socket: Datagrams,
    pipe: DuplexStream,
    conv: u32,
    profile: Profile,
    mut closed: oneshot::Receiver<()>,
    stopping: impl Fn() -> bool,
    mut progress: Option<DialProgress>,
) -> Result<()> {
    let peer_tunnel = matches!(profile, Profile::Peer);
    let independent = matches!(profile, Profile::IndependentDial | Profile::IndependentListen);
    let (snd, rcv) = match profile {
        Profile::Dial | Profile::IndependentDial => (128u16, 512),
        Profile::Peer | Profile::Listen | Profile::IndependentListen => (1024, 1024),
    };
    let (tx, datagrams) = std::sync::mpsc::sync_channel(2048);
    let mut kcp = Kcp::new_stream(conv, Output(tx));
    kcp.set_mtu(fec::KCP_MTU)?;
    kcp.set_wndsize(snd, rcv);
    kcp.set_nodelay(true, 20, 2, true);
    let mut codec = fec::Codec::default();
    let mut udp = [0; MTU + 1];
    let mut outgoing = [0; 16 * 1024];
    let mut incoming = [0; fec::KCP_MTU];
    let mut pending = 0..0;
    let (mut read, mut write) = tokio::io::split(pipe);
    let start = Instant::now();
    let mut last_rx = start;
    let mut local_eof = false;
    let mut half_closed_at: Option<Instant> = None;
    let mut drain_deadline = None;
    let mut tick = interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if local_eof && drain_deadline.is_some() && kcp.wait_snd() == 0 {
            return Ok(());
        }
        if pending.is_empty() && drain_deadline.is_none() && kcp.peeksize().is_ok() {
            pending = 0..kcp.recv(&mut incoming)?;
            if let Some(probe) = progress.take() {
                probe.0.store(DialProgress::DATA, Ordering::Relaxed);
            }
        }
        tokio::select! {
            _ = &mut closed, if drain_deadline.is_none() => {
                drain_deadline = Some(Instant::now() + Duration::from_secs(3));
            }
            _ = tick.tick() => {
                if drain_deadline.is_some_and(|d| Instant::now() >= d) { return Ok(()); }
                // KCP has no stream FIN. A remote process may have closed its
                // UDP socket without delivering the TLS close alert. Keep
                // reading delayed responses, but reclaim stalled half-closes.
                if drain_deadline.is_none() && pending.is_empty()
                    && half_closed_at.is_some_and(|at| at.elapsed() >= HALF_CLOSE_IDLE)
                {
                    ensure!(kcp.wait_snd() == 0, "KCP half-close timed out with unacknowledged data");
                    return Ok(());
                }
                ensure!(!kcp.is_dead_link() && (!peer_tunnel || last_rx.elapsed() < Duration::from_secs(90)), "KCP peer timed out");
                // A late retransmission of close_notify can look like a new
                // connection after frps discards the previous KCP session.
                // Keep normal ACK/retry behavior for live and half-closed streams.
                let last_flush = independent && local_eof && drain_deadline.is_some() && stopping();
                kcp.update(start.elapsed().as_millis() as u32)?;
                if last_flush { kcp.flush()?; }
                while let Ok(packet) = datagrams.try_recv() {
                    for wire in codec.encode(&packet) { socket.send(&wire).await?; }
                }
                if last_flush { return Ok(()); }
            }
            count = socket.receive(&mut udp) => {
                let before = kcp.wait_snd();
                codec.receive(&udp[..count?], |packet| {
                    if valid_stream_datagram(packet, conv) && kcp.input(packet).is_ok() { last_rx = Instant::now(); }
                });
                if kcp.wait_snd() < before {
                    if let Some(probe) = &progress {
                        probe.0.store(DialProgress::ACKED, Ordering::Relaxed);
                    }
                    if half_closed_at.is_some() {
                        half_closed_at = Some(Instant::now());
                    }
                }
            }
            count = read.read(&mut outgoing), if !local_eof && kcp.wait_snd() < usize::from(snd) => {
                let count = count?;
                if count == 0 {
                    local_eof = true;
                    if independent { half_closed_at = Some(Instant::now()); }
                }
                else { ensure!(kcp.send(&outgoing[..count])? == count, "short KCP send"); }
            }
            count = write.write(&incoming[pending.clone()]), if !pending.is_empty() && drain_deadline.is_none() => {
                match count {
                    Ok(n) if n > 0 => {
                        pending.start += n;
                        if half_closed_at.is_some() { half_closed_at = Some(Instant::now()); }
                    }
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                        drain_deadline = Some(Instant::now() + Duration::from_secs(3));
                    }
                    other => { other?; anyhow::bail!("KCP reader closed"); }
                }
            }
        }
    }
}

fn valid_stream_datagram(mut data: &[u8], conv: u32) -> bool {
    if data.is_empty() {
        return false;
    }
    while data.len() >= 24 {
        if data[..4] != conv.to_le_bytes() || data[5] != 0 || !(81..=84).contains(&data[4]) {
            return false;
        }
        let length = u32::from_le_bytes(data[20..24].try_into().unwrap()) as usize;
        let Some(rest) = data[24..].get(length..) else {
            return false;
        };
        data = rest;
    }
    data.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn paired_streams(profile: Profile) -> (ByteStream, ByteStream) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (addr_a, addr_b) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let local = connect(a, addr_b, 71, profile).await.unwrap();
        let remote = connect(b, addr_a, 71, Profile::Dial).await.unwrap();
        (local, remote)
    }

    #[tokio::test(start_paused = true)]
    async fn independent_half_close_allows_delayed_responses_then_reclaims() {
        use tokio::time::{advance, timeout};
        for profile in [Profile::IndependentListen, Profile::IndependentDial] {
            let (mut local, mut remote) = paired_streams(profile).await;
            advance(HALF_CLOSE_IDLE * 2).await;
            local.write_all(b"request").await.unwrap();
            local.shutdown().await.unwrap();
            let mut request = [0; 7];
            timeout(Duration::from_secs(1), remote.read_exact(&mut request)).await.unwrap().unwrap();
            assert_eq!(&request, b"request");
            // Total response latency exceeds the budget. Each fragment
            // advances the response so the stream must remain readable.
            for part in 1u8..=3 {
                advance(Duration::from_secs(6)).await;
                remote.write_all(&[part; 1024]).await.unwrap();
                let mut got = [0; 1024];
                timeout(Duration::from_secs(1), local.read_exact(&mut got)).await.unwrap().unwrap();
                assert_eq!(got, [part; 1024]);
            }
            let start = Instant::now();
            let n = timeout(HALF_CLOSE_IDLE + Duration::from_secs(1), local.read(&mut [0])).await.unwrap().unwrap();
            assert_eq!(n, 0);
            assert!(start.elapsed() >= HALF_CLOSE_IDLE - Duration::from_millis(100));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shared_transports_do_not_inherit_independent_half_close_limit() {
        for profile in [Profile::Dial, Profile::Listen, Profile::Peer] {
            let (mut local, mut remote) = paired_streams(profile).await;
            local.shutdown().await.unwrap();
            tokio::task::yield_now().await;
            tokio::time::advance(HALF_CLOSE_IDLE * 2).await;
            remote.write_all(b"ok").await.unwrap();
            let mut got = [0; 2];
            tokio::time::timeout(Duration::from_secs(1), local.read_exact(&mut got)).await.unwrap().unwrap();
            assert_eq!(&got, b"ok");
        }
    }

    #[tokio::test]
    async fn dial_progress_distinguishes_silence_ack_and_response() {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = a.local_addr().unwrap();
        let progress = DialProgress::default();
        let (mut client, pump) = connect_driver_with_progress(
            a, b.local_addr().unwrap(), 71, Profile::IndependentDial, || false, Some(progress.clone()),
        ).await.unwrap();
        let driver = tokio::spawn(pump);
        client.write_all(b"hello").await.unwrap();
        let mut packet = [0; MTU];
        tokio::time::timeout(Duration::from_secs(1), b.peek(&mut packet)).await.unwrap().unwrap();
        assert!(!progress.acknowledged_without_response());
        let mut server = connect(b, addr, 71, Profile::Listen).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut buf = [0; 5];
            server.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            while !progress.acknowledged_without_response() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            server.write_all(b"reply").await.unwrap();
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"reply");
            assert!(!progress.acknowledged_without_response());
            drop(client);
            driver.await.unwrap().unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_independent_dial_flushes_once_without_peer_ack() {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut writer, pump) = connect_driver(
            a, b.local_addr().unwrap(), 39, Profile::IndependentDial, || true,
        ).await.unwrap();
        writer.write_all(b"final").await.unwrap();
        drop(writer);
        tokio::time::timeout(Duration::from_millis(500), pump).await.unwrap().unwrap();
        let mut packet = [0; MTU];
        let n = tokio::time::timeout(Duration::from_millis(500), b.recv(&mut packet))
            .await.unwrap().unwrap();
        assert_eq!(data_header(&packet[..n]), Some((39, true)));
        assert!(fec::data_payload(&packet[..n]).unwrap().ends_with(b"final"));
        assert_eq!(b.try_recv(&mut packet).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn dropping_writer_still_delivers_queued_control_bytes() {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (addr_a, addr_b) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let mut writer = connect(a, addr_b, 39, Profile::Dial).await.unwrap();
        let mut reader = connect(b, addr_a, 39, Profile::Listen).await.unwrap();
        let bytes = vec![0x5b; BUFFER];
        writer.write_all(&bytes).await.unwrap();
        drop(writer);
        let mut got = vec![0; BUFFER];
        tokio::time::timeout(Duration::from_secs(3), reader.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, got);
    }

    #[test]
    fn admission_requires_matching_data_shard_and_initial_push() {
        let mut payload = vec![0u8; 25];
        payload[..4].copy_from_slice(&77u32.to_le_bytes());
        payload[4] = 81;
        payload[20] = 1;
        let wire = fec::Codec::default().encode(&payload).remove(0);
        assert_eq!(data_header(&wire), Some((77, true)));
        let mut later = wire.clone();
        later[20] = 1;
        assert_eq!(data_header(&later), Some((77, false)));
        let mut parity = wire.clone();
        parity[4] = 0xf2;
        assert_eq!(data_header(&parity), None);
        assert_eq!(data_header(&wire[..12]), None);
    }
}
