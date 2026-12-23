//! One authenticated work connection per mapping, remote endpoint and local destination.
//! A reply can only reach the address that opened this work connection.
use super::{budget, header, read_block, write_data, Compression, Encoder, RelayProgress, RelayStats,
    WritePhase, FIN, HEADER_LEN, SMALL_FRAME};
#[cfg(test)]
use super::write_block;
use crate::session::quic::Flow;
use crate::udp_socket::{Endpoints, PacketSocket};
use anyhow::{ensure, Context, Result};
use rfrp_proxy::bandwidth::Limiter;
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout, Instant};

pub(super) const MAX_PAYLOAD: usize = 65_507;
const IDLE: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const QUEUE_DEPTH: usize = 16;
const MAX_PEERS: usize = 128;

#[derive(Clone, Copy, serde::Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    source_packets: usize,
    source_bytes: usize,
    mapping: Limits,
    session: Limits,
}

#[derive(Clone, Copy, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
struct Limits {
    max_sources: Option<usize>,
    max_queued_packets: Option<usize>,
    max_queued_bytes: Option<usize>,
}

impl From<Limits> for budget::Limits {
    fn from(value: Limits) -> Self {
        Self {
            max_sources: value.max_sources,
            max_queued_packets: value.max_queued_packets,
            max_queued_bytes: value.max_queued_bytes,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            source_packets: QUEUE_DEPTH,
            source_bytes: 128 * 1024,
            mapping: Limits::default(),
            session: Limits::default(),
        }
    }
}

impl Settings {
    pub(crate) fn validate(&self) -> Result<()> {
        use crate::config::Field;
        let check = |key: &str, n: usize, max: usize| -> Result<()> {
            if !(1..=max).contains(&n) {
                return Err(anyhow::anyhow!("use a value between 1 and {max}")
                    .context(Field(format!("transport.udp.{key}"))));
            }
            Ok(())
        };
        check("source_packets", self.source_packets, 1024)?;
        check("source_bytes", self.source_bytes, 16 * 1024 * 1024)?;
        for (scope, limits) in [("mapping", self.mapping), ("session", self.session)] {
            if let Some(n) = limits.max_sources {
                check(&format!("{scope}.max_sources"), n, MAX_PEERS)?;
            }
            if let Some(n) = limits.max_queued_packets {
                check(&format!("{scope}.max_queued_packets"), n, MAX_PEERS * 1024)?;
            }
            if let Some(n) = limits.max_queued_bytes {
                check(&format!("{scope}.max_queued_bytes"), n, 1 << 30)?;
            }
        }
        Ok(())
    }
}

// Shared by all listeners on one control session, including replacements.
// Keep the default fast path free of cross-mapping locks.
#[derive(Default)]
pub(crate) struct Queues {
    settings: Settings,
    shared: Option<Arc<budget::Account>>,
}

impl Queues {
    pub(crate) fn new(settings: Settings) -> Self {
        let aggregate =
            settings.mapping != Limits::default() || settings.session != Limits::default();
        let shared = aggregate.then(|| budget::Account::new(settings.session.into()));
        Self { settings, shared }
    }
}

#[derive(Default)]
pub struct DatagramStats {
    settings: Settings,
    budget: Option<Arc<budget::Budget>>,
    active: std::sync::atomic::AtomicUsize,
    expired: portable_atomic::AtomicU64,
    dropped: portable_atomic::AtomicU64,
    limited: portable_atomic::AtomicU64,
}

impl DatagramStats {
    pub fn snapshot(&self) -> serde_json::Value {
        let mut row = serde_json::json!({
            "active_sources": self.active.load(Ordering::Relaxed),
            "expired_sources": self.expired.load(Ordering::Relaxed),
            "dropped_packets": self.dropped.load(Ordering::Relaxed),
            "rate_limited_packets": self.limited.load(Ordering::Relaxed),
            "source_limit": self.settings.mapping.max_sources.unwrap_or(MAX_PEERS),
            "session_limit": self.settings.session.max_sources,
            "source_packets": self.settings.source_packets,
            "source_bytes": self.settings.source_bytes,
            "packet_limit": MAX_PAYLOAD,
            "idle_seconds": IDLE.as_secs(),
        });
        if let Some(budget) = &self.budget {
            let mut stats = budget.snapshot();
            row["mapping"] = stats["proxy"].take();
            row["session"] = stats["session"].take();
            row["drops"] = stats["drops"].take();
        }
        row
    }

    fn discard(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

// Cap waiting bytes independently of packet count. A stalled dial or a full
// work connection must not block admission on a different route.
struct Packet {
    bytes: Vec<u8>,
    _space: tokio::sync::OwnedSemaphorePermit,
    _quota: Option<budget::Lease>,
}

struct Inbox {
    tx: mpsc::Sender<Packet>,
    space: Arc<tokio::sync::Semaphore>,
}

impl Inbox {
    fn push(&self, payload: &[u8], stats: &DatagramStats) -> bool {
        if let Ok(slot) = self.tx.try_reserve() {
            if let Ok(space) = self
                .space
                .clone()
                .try_acquire_many_owned(payload.len() as u32)
            {
                let quota = if let Some(budget) = &stats.budget {
                    let Some(lease) = budget.packet(payload.len()) else {
                        stats.discard();
                        return false;
                    };
                    Some(lease)
                } else {
                    None
                };
                slot.send(Packet {
                    bytes: payload.to_vec(),
                    _space: space,
                    _quota: quota,
                });
                return true;
            }
        }
        if let Some(budget) = &stats.budget {
            budget.discard(budget::DropReason::QueueFull);
        }
        stats.discard();
        false
    }
}

pub(crate) struct Listener {
    pub(crate) stats: Arc<DatagramStats>,
    socket: Arc<ReplySocket>,
    peers: HashMap<Endpoints, Inbox>,
    buf: Vec<u8>,
}

// Replies belong to a mapping, not just a port. Rotate the outer Arc when
// reusing the bound socket so old peers cannot upgrade their weak handles.
struct ReplySocket(Arc<PacketSocket>);

pub(crate) struct Peer {
    source: Option<budget::Lease>,
    pub(crate) stats: Arc<DatagramStats>,
    socket: Weak<ReplySocket>,
    pub(crate) endpoints: Endpoints,
    queue: mpsc::Receiver<Packet>,
}

struct Active<'a>(&'a DatagramStats);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Listener {
    pub(crate) async fn bind(ip: IpAddr, port: u16) -> io::Result<Self> {
        let socket = PacketSocket::bind(ip, port).await?;
        Ok(Self {
            stats: Arc::default(),
            socket: Arc::new(ReplySocket(Arc::new(socket))),
            peers: HashMap::new(),
            buf: Vec::new(),
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.socket.0.port()
    }

    // Called on a newly bound socket, before polling its first datagram.
    pub(crate) fn attach(&mut self, queues: &Queues) {
        debug_assert!(self.peers.is_empty());
        if queues.settings == Settings::default() {
            return;
        }
        self.stats = Arc::new(DatagramStats {
            settings: queues.settings,
            budget: queues.shared.as_ref().map(|account| {
                budget::Budget::new(account.clone(), queues.settings.mapping.into())
            }),
            ..Default::default()
        });
    }

    // A new destination on the same local port must never reuse old inboxes.
    pub(crate) fn reset_peers(&mut self) {
        self.socket = Arc::new(ReplySocket(self.socket.0.clone()));
        self.peers.clear();
    }

    pub(crate) fn poll_peer(
        &mut self,
        cx: &mut TaskContext<'_>,
    ) -> Poll<io::Result<Peer>> {
        // Bound dispatch work so heartbeat and grant revocations make progress.
        for _ in 0..16 {
            let socket = &self.socket.0;
            if self.buf.is_empty() {
                std::task::ready!(socket.poll_recv_ready(cx))?;
                self.buf.resize(65_536, 0);
            }
            let Some((n, endpoints)) = std::task::ready!(socket.poll_recv(cx, &mut self.buf))? else {
                self.stats.discard();
                continue;
            };
            let payload = &self.buf[..n];
            if payload.len() > MAX_PAYLOAD || endpoints.remote.port() == 0 {
                self.stats.discard();
                continue;
            }
            if let Some(inbox) = self.peers.get(&endpoints).filter(|p| !p.tx.is_closed()) {
                inbox.push(payload, &self.stats);
                continue;
            }
            if self.peers.len() >= MAX_PEERS {
                self.peers.retain(|_, p| !p.tx.is_closed());
                if self.peers.len() >= MAX_PEERS {
                    self.stats.discard();
                    continue;
                }
            }
            let source = if let Some(budget) = &self.stats.budget {
                let Some(lease) = budget.source() else {
                    self.stats.discard();
                    continue;
                };
                Some(lease)
            } else {
                None
            };
            let (tx, queue) = mpsc::channel(self.stats.settings.source_packets);
            let inbox = Inbox {
                tx,
                space: Arc::new(tokio::sync::Semaphore::new(
                    self.stats.settings.source_bytes,
                )),
            };
            if !inbox.push(payload, &self.stats) {
                continue;
            }
            self.peers.insert(endpoints, inbox);
            let peer = Peer {
                source,
                stats: self.stats.clone(),
                socket: Arc::downgrade(&self.socket),
                endpoints,
                queue,
            };
            return Poll::Ready(Ok(peer));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

pub(crate) async fn connect(target: &str) -> io::Result<UdpSocket> {
    let mut last = None;
    for addr in tokio::net::lookup_host(target).await? {
        let bind = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        match UdpSocket::bind(bind).await {
            Ok(socket) => match socket.connect(addr).await {
                Ok(()) => return Ok(socket),
                Err(error) => last = Some(error),
            },
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no UDP backend address")
    }))
}

enum Input<'a> {
    Queue(mpsc::Receiver<Packet>),
    Backend(&'a UdpSocket),
}

impl Input<'_> {
    async fn receive(&mut self, buf: &mut Vec<u8>) -> Result<usize> {
        match self {
            Self::Queue(rx) => {
                *buf = rx.recv().await.context("UDP mapping withdrawn")?.bytes;
                Ok(buf.len())
            }
            Self::Backend(socket) => loop {
                if buf.is_empty() {
                    buf.resize(65_536, 0);
                }
                let n = socket.recv(buf).await?;
                if n <= MAX_PAYLOAD {
                    return Ok(n);
                }
            },
        }
    }
}

enum Output<'a> {
    Visitor(Weak<ReplySocket>, Endpoints),
    Backend(&'a UdpSocket),
}

impl Output<'_> {
    async fn send(&self, buf: &[u8]) -> Result<()> {
        let written = match self {
            Self::Visitor(socket, endpoints) => {
                loop {
                    let active = socket.upgrade().context("UDP mapping withdrawn")?;
                    match active.0.try_reply(buf, *endpoints) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            // Recheck the mapping after waiting for send space.
                            let listener = active.0.clone();
                            drop(active);
                            listener.writable().await?;
                        }
                        result => break result?,
                    }
                }
            }
            Self::Backend(socket) => socket.send(buf).await?,
        };
        ensure!(written == buf.len(), "incomplete UDP packet");
        Ok(())
    }
}

pub(crate) async fn relay(
    peer: Peer,
    mut wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: &RelayProgress,
    limit: Option<&Limiter>,
    packets: Option<Flow>,
) -> Result<RelayStats> {
    peer.stats.active.fetch_add(1, Ordering::Relaxed);
    let active = Active(&peer.stats);
    let expired = relay_packets(
        Input::Queue(peer.queue),
        Output::Visitor(peer.socket, peer.endpoints),
        &mut wire,
        compression,
        progress,
        Some(&peer.stats),
        limit,
        None,
        packets,
    )
    .await?;
    // Both directions, including the old queue and QUIC subscription, have
    // stopped. Return the source slot before a potentially blocked FIN.
    drop(peer.source);
    drop(active);
    if expired {
        peer.stats.expired.fetch_add(1, Ordering::Relaxed);
        finish(&mut wire, progress).await?;
    }
    Ok(progress.snapshot())
}

pub(crate) async fn relay_backend(
    socket: UdpSocket,
    mut wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    limit: Option<&Limiter>,
    proxy_header: Option<Vec<u8>>,
    packets: Option<Flow>,
) -> Result<RelayStats> {
    // Let the public listener expire the source first.
    let progress = RelayProgress::default();
    let expired = relay_packets(
        Input::Backend(&socket),
        Output::Backend(&socket),
        &mut wire,
        compression,
        &progress,
        None,
        limit,
        proxy_header,
        packets,
    )
    .await?;
    drop(socket);
    if expired {
        finish(&mut wire, &progress).await?;
    }
    Ok(progress.snapshot())
}

// Only the side whose idle timer fired sends FIN.
#[expect(clippy::too_many_arguments, reason = "the shared packet loop takes separate socket, tunnel and per-flow policy inputs")]
async fn relay_packets(
    mut input: Input<'_>,
    output: Output<'_>,
    wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: &RelayProgress,
    gateway: Option<&DatagramStats>,
    limit: Option<&Limiter>,
    mut proxy_header: Option<Vec<u8>>,
    packets: Option<Flow>,
) -> Result<bool> {
    // Debit whole datagrams. Sleeping on a queue of old packets would stall
    // other traffic and could keep an idle source alive indefinitely.
    let admitted = |n| {
        if limit.is_none_or(|bucket| bucket.try_packet(n)) {
            return true;
        }
        if let Some(stats) = gateway {
            stats.discard();
            stats.limited.fetch_add(1, Ordering::Relaxed);
        }
        false
    };
    let idle = if gateway.is_some() {
        IDLE
    } else {
        IDLE + WRITE_TIMEOUT
    };
    let (mut reader, mut writer) = tokio::io::split(wire);
    let (sender, mut queue) = packets.map(|flow| (flow.tx, flow.rx)).unzip();
    let last = Mutex::new(Instant::now());
    let outgoing = async {
        let mut buf = Vec::new();
        let mut scratch = [0; SMALL_FRAME];
        let mut encoder = Encoder::new(compression);
        let mut deadline = Instant::now() + idle;
        loop {
            let n = tokio::select! {
                n = input.receive(&mut buf) => n?,
                _ = sleep_until(deadline) => {
                    deadline = *last.lock().unwrap() + idle;
                    if deadline > Instant::now() { continue; }
                    return Ok::<_, anyhow::Error>(());
                }
            };
            if !admitted(n) {
                continue;
            }
            let packet = match &sender {
                Some(sender) => sender.send(&buf[..n], compression.enabled())?,
                None => None,
            };
            let size = if let Some(size) = packet {
                size
            } else {
                let size;
                (buf, size) =
                    timeout(WRITE_TIMEOUT, write_data(&mut writer, buf, n, &mut encoder,
                        &mut WritePhase::Boundary, &mut scratch)).await??;
                if let Some(sender) = &sender {
                    sender.record_stream_packet();
                }
                size
            };
            progress.sent_plain.fetch_add(n as u64, Ordering::Relaxed);
            progress
                .sent_framed
                .fetch_add(size as u64, Ordering::Relaxed);
            *last.lock().unwrap() = Instant::now();
        }
    };
    let incoming = async {
        let mut deliver = async |data: &[u8], size: usize| {
            if !admitted(data.len()) {
                return Ok::<_, anyhow::Error>(());
            }
            if let Some(header) = proxy_header.as_mut() {
                let head = header.len();
                if head + data.len() > MAX_PAYLOAD {
                    return Ok::<_, anyhow::Error>(());
                }
                header.extend_from_slice(data);
                timeout(WRITE_TIMEOUT, output.send(header)).await??;
                header.truncate(head);
            } else {
                timeout(WRITE_TIMEOUT, output.send(data)).await??;
            }
            progress
                .received_plain
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            progress
                .received_framed
                .fetch_add(size as u64, Ordering::Relaxed);
            *last.lock().unwrap() = Instant::now();
            Ok(())
        };
        let mut buf = Vec::new();
        loop {
            // Keep partial reliable frames alive across datagram deliveries.
            let size = {
                let read = read_block(&mut reader, &mut buf, compression.enabled(), 0..=MAX_PAYLOAD);
                tokio::pin!(read);
                if let Some(rx) = queue.as_mut() {
                    loop {
                        tokio::select! {
                            result = &mut read => break result?,
                            Some(packet) = rx.recv() => {
                                deliver(&packet, packet.len() + crate::session::quic::TAG).await?;
                            }
                        }
                    }
                } else {
                    read.await?
                }
            };
            let Some(size) = size else { break };
            deliver(&buf, size).await?;
        }
        progress
            .received_framed
            .fetch_add(HEADER_LEN as u64, Ordering::Relaxed);
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = incoming => result.map(|_| false),
        result = outgoing => result.map(|_| true),
    }
}

async fn finish(writer: &mut (impl AsyncWrite + Unpin), progress: &RelayProgress) -> Result<()> {
    timeout(WRITE_TIMEOUT, async {
        writer.write_all(&header(FIN, 0, 0)).await?;
        writer.flush().await
    }).await??;
    progress.sent_framed.fetch_add(HEADER_LEN as u64, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wildcard_keeps_two_destinations_separate_for_one_source() -> Result<()> {
        let mut listener = Listener::bind([0, 0, 0, 0].into(), 0).await?;
        let mut settings = Settings::default();
        settings.mapping.max_sources = Some(2);
        listener.attach(&Queues::new(settings));
        let client = UdpSocket::bind("127.0.0.3:0").await?;
        let [a, b, c] = [1, 2, 4].map(|last| SocketAddr::from(([127, 0, 0, last], listener.port())));
        let source = client.local_addr()?;
        client.send_to(&[], a).await?;
        client.send_to(b"b", b).await?;
        let mut first = timeout(Duration::from_secs(2),
            std::future::poll_fn(|cx| listener.poll_peer(cx))).await??;
        let mut second = timeout(Duration::from_secs(2),
            std::future::poll_fn(|cx| listener.poll_peer(cx))).await??;
        assert_eq!(first.endpoints, Endpoints { remote: source, local: a });
        assert_eq!(second.endpoints, Endpoints { remote: source, local: b });
        assert!(first.queue.try_recv()?.bytes.is_empty());
        assert_eq!(second.queue.try_recv()?.bytes, b"b");
        // The third destination must respect the existing mapping limit.
        client.send_to(b"over quota", c).await?;
        client.send_to(b"more", a).await?;
        let next = std::future::poll_fn(|cx| listener.poll_peer(cx));
        tokio::select! {
            result = next => panic!("unexpected new source: {:?}", result.map(|p| p.endpoints)),
            result = timeout(Duration::from_secs(2), first.queue.recv()) => {
                assert_eq!(result?.unwrap().bytes, b"more");
            }
        }
        assert_eq!(listener.stats.snapshot()["drops"]["proxy_sources"], 1);
        let mut buf = [0; 8];
        for (peer, expected, reply) in [(second, b, &b"two"[..]), (first, a, &[][..])] {
            Output::Visitor(peer.socket, peer.endpoints).send(reply).await?;
            let (len, addr) = timeout(Duration::from_secs(2), client.recv_from(&mut buf)).await??;
            assert_eq!(addr, expected);
            assert_eq!(&buf[..len], reply);
        }
        assert_eq!(listener.stats.snapshot()["mapping"]["active_sources"], 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_source_can_reopen_while_old_fin_is_blocked() -> Result<()> {
        let local = std::net::Ipv4Addr::LOCALHOST;
        let mut listener = Listener::bind(local.into(), 0).await?;
        let mut settings = Settings::default();
        settings.session.max_sources = Some(1);
        listener.attach(&Queues::new(settings));
        let client = UdpSocket::bind((local, 0)).await?;
        let addr = SocketAddr::new(local.into(), listener.port());
        client.send_to(b"one", addr).await?;
        let peer = std::future::poll_fn(|cx| listener.poll_peer(cx)).await?;
        let source = peer.endpoints;
        // Leave exactly enough room for the first frame, then stop reading.
        let (wire, mut remote) = tokio::io::duplex(HEADER_LEN + 3);
        let progress = RelayProgress::default();
        let work = relay(peer, wire, Compression::Off, &progress, None, None);
        tokio::pin!(work);
        assert!(futures::poll!(&mut work).is_pending());
        tokio::time::advance(IDLE).await;
        assert!(futures::poll!(&mut work).is_pending());
        assert!(listener.peers[&source].tx.is_closed(), "expired inbox still accepts packets");
        client.send_to(b"two", addr).await?;
        let mut next = timeout(Duration::from_secs(1),
            std::future::poll_fn(|cx| listener.poll_peer(cx))).await??;
        assert_eq!(next.endpoints, source);
        assert_eq!(next.queue.try_recv()?.bytes, b"two");
        // The old tunnel can still write while its FIN is backpressured.
        // Only the replacement may now deliver a reply to this address.
        write_block(&mut remote, b"old".to_vec(), 3, &mut Encoder::new(Compression::Off)).await?;
        assert!(futures::poll!(&mut work).is_pending());
        Output::Visitor(next.socket, next.endpoints).send(b"new").await?;
        let mut reply = [0; 3];
        assert_eq!(client.recv(&mut reply).await?, 3);
        assert_eq!(&reply, b"new");
        let mut buf = Vec::new();
        read_block(&mut remote, &mut buf, false, 0..=MAX_PAYLOAD).await?;
        assert_eq!(buf, b"one");
        work.await?;
        assert!(read_block(&mut remote, &mut buf, false, 0..=MAX_PAYLOAD).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn same_port_replacement_rejects_late_udp_responses() {
        let local = std::net::Ipv4Addr::LOCALHOST;
        let mut listener = Listener::bind(local.into(), 0).await.unwrap();
        let client = UdpSocket::bind((local, 0)).await.unwrap();
        let address = SocketAddr::new(local.into(), listener.port());
        client.send_to(b"one", address).await.unwrap();
        let old = std::future::poll_fn(|cx| listener.poll_peer(cx))
            .await
            .unwrap();
        listener.reset_peers();
        client.send_to(b"two", address).await.unwrap();
        let new = std::future::poll_fn(|cx| listener.poll_peer(cx))
            .await
            .unwrap();
        assert!(Output::Visitor(old.socket, old.endpoints)
            .send(b"late")
            .await
            .is_err());
        Output::Visitor(new.socket, new.endpoints)
            .send(b"new")
            .await
            .unwrap();
        let mut buf = [0; 4];
        let n = timeout(Duration::from_secs(2), client.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"new");
    }

    #[tokio::test]
    async fn empty_packet_is_not_fin_and_oversize_is_rejected_before_payload() {
        let mut bytes = Vec::new();
        write_block(&mut bytes, vec![], 0, &mut Encoder::new(Compression::Auto)).await.unwrap();
        bytes.extend(header(FIN, 0, 0));
        bytes.extend(header(super::super::RAW, MAX_PAYLOAD + 1, MAX_PAYLOAD + 1));
        let mut wire = bytes.as_slice();
        let mut buf = Vec::new();
        assert_eq!(
            read_block(&mut wire, &mut buf, false, 0..=MAX_PAYLOAD)
                .await
                .unwrap(),
            Some(HEADER_LEN)
        );
        assert_eq!(
            read_block(&mut wire, &mut buf, false, 0..=MAX_PAYLOAD)
                .await
                .unwrap(),
            None
        );
        assert!(read_block(&mut wire, &mut buf, false, 0..=MAX_PAYLOAD)
            .await
            .is_err());
        assert!(buf.is_empty());
    }

    #[test]
    fn packet_permits_are_released_on_dequeue_and_cancellation() {
        let session = budget::Account::new(budget::Limits {
            max_queued_packets: Some(2),
            ..Default::default()
        });
        let stats = |max| DatagramStats {
            budget: Some(budget::Budget::new(
                session.clone(),
                budget::Limits {
                    max_queued_packets: Some(max),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let inbox = || {
            let (tx, rx) = mpsc::channel(4);
            (
                Inbox {
                    tx,
                    space: Arc::new(tokio::sync::Semaphore::new(16)),
                },
                rx,
            )
        };
        let (a, mut rx_a) = inbox();
        let (b, rx_b) = inbox();
        let (a_stats, b_stats) = (stats(1), stats(3));
        assert!(a.push(b"test", &a_stats));
        assert!(!a.push(b"x", &a_stats));
        assert_eq!(a_stats.snapshot()["drops"]["proxy_packets"], 1);
        assert!(b.push(b"", &b_stats));
        assert!(!b.push(b"large", &b_stats));
        assert_eq!(b_stats.snapshot()["drops"]["session_packets"], 1);
        assert_eq!(b.space.available_permits(), 16);
        assert_eq!(rx_a.try_recv().unwrap().bytes, b"test");
        assert!(b.push(b"retry", &b_stats));
        assert_eq!(a_stats.snapshot()["session"]["queued_bytes"], 5);
        drop(rx_b);
        assert_eq!(a_stats.snapshot()["session"]["queued_bytes"], 0);
        assert_eq!(a_stats.snapshot()["session"]["queued_packets"], 0);
    }

    #[test]
    fn stalled_source_has_both_packet_and_byte_limits() {
        let (tx, mut rx) = mpsc::channel(2);
        let queue = Inbox {
            tx,
            space: Arc::new(tokio::sync::Semaphore::new(4)),
        };
        let stats = DatagramStats::default();
        queue.push(b"1234", &stats);
        queue.push(b"too long", &stats);
        queue.push(b"", &stats);
        queue.push(b"", &stats);
        assert_eq!(stats.snapshot()["dropped_packets"], 2);
        assert_eq!(rx.try_recv().unwrap().bytes, b"1234");
        assert_eq!(queue.space.available_permits(), 4);
        assert!(rx.try_recv().unwrap().bytes.is_empty());
    }
}
