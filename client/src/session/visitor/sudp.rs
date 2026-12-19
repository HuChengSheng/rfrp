use super::{Destination, DIAL_TIMEOUT};
use crate::session::TransportStream as Stream;
use anyhow::{Context, Result};
use frp_wire::{
    session::{Format, UdpMessage},
    udp_v1,
    work_v1::WorkStream,
    Datagram, Endpoint,
};
use futures::AsyncReadExt;
use crate::status::datagrams::{Discard, Lease, VisitorStats, IDLE_SECONDS};
use std::{collections::HashMap, net::SocketAddr, sync::{Arc, Mutex, atomic::Ordering::Relaxed}, time::Duration};
use tokio::{
    net::UdpSocket,
    sync::Semaphore,
    time::{sleep, timeout, Instant},
};

const PEER_IDLE: Duration = Duration::from_secs(IDLE_SECONDS);
const FRAME_TIMEOUT: Duration = Duration::from_secs(60);

type Peers = HashMap<Endpoint, (SocketAddr, Instant, Lease)>;

fn sweep(peers: &mut Peers, stats: &VisitorStats) {
    peers.retain(|_, (_, seen, _)| {
        if seen.elapsed() < PEER_IDLE { true } else { stats.expired(); false }
    });
}

// Wire addresses can normalize IPv4-mapped IPv6. Save the address as
// received by this particular socket so its replies use the proper family.
fn remember(peers: &mut Peers, source: SocketAddr, stats: &Arc<VisitorStats>) -> bool {
    let key = Endpoint::from_socket(source);
    if let Some((original, seen, _)) = peers.get_mut(&key).filter(|p| p.1.elapsed() < PEER_IDLE) {
        if *original != source {
            stats.discard(Discard::AddressMismatch);
            return false;
        }
        *seen = Instant::now();
        return true;
    }
    sweep(peers, stats);
    let Some(lease) = stats.admit() else { return false };
    peers.insert(key, (source, Instant::now(), lease));
    true
}

fn reply_to(peers: &mut Peers, key: &Endpoint, stats: &VisitorStats) -> Option<SocketAddr> {
    let (origin, seen, _) = peers.get_mut(key)?;
    if seen.elapsed() >= PEER_IDLE {
        peers.remove(key);
        stats.expired();
        return None;
    }
    *seen = Instant::now();
    Some(*origin)
}

#[expect(clippy::too_many_arguments, reason = "the first SUDP packet borrows the receive buffer and transfers its existing source lease")]
async fn forward(
    socket: &UdpSocket,
    work: WorkStream<Stream>,
    buf: &mut [u8],
    first: (usize, SocketAddr),
    format: Format,
    limit: usize,
    stats: &Arc<VisitorStats>,
    lease: Lease,
) -> Result<()> {
    let (mut reader, mut writer) = work.split();
    let peers = Mutex::new(Peers::from([(Endpoint::from_socket(first.1), (first.1, Instant::now(), lease))]));

    let upload = async {
        let mut received = first;
        loop {
            let (n, source) = received;
            if n > limit {
                stats.discard(Discard::RequestTooLarge);
            } else if remember(&mut peers.lock().unwrap(), source, stats) {
                let packet = Datagram {
                    local: None,
                    remote: Endpoint::from_socket(source),
                    content: buf[..n].to_vec(),
                };
                let result = timeout(
                    DIAL_TIMEOUT,
                    format.send_udp(&mut writer, UdpMessage::Packet(packet)),
                ).await;
                if !matches!(result, Ok(Ok(()))) { stats.discard(Discard::WriteError); }
                result??;
                stats.sent.fetch_add(1, Relaxed);
            }
            received = socket.recv_from(buf).await?;
        }
    };
    let download = async {
        loop {
            let message = timeout(FRAME_TIMEOUT, format.receive_udp(&mut reader))
                .await
                .context("SUDP provider heartbeat timeout")??;
            let UdpMessage::Packet(packet) = message else {
                continue;
            };
            if packet.content.len() > limit {
                stats.discard(Discard::ReplyTooLarge);
                continue;
            }
            let data = packet.content;
            let origin = reply_to(&mut peers.lock().unwrap(), &packet.remote, stats);
            if let Some(origin) = origin {
                match socket.send_to(&data, origin).await {
                    Ok(_) => { stats.received.fetch_add(1, Relaxed); }
                    Err(_) => stats.discard(Discard::SendError),
                }
            } else { stats.discard(Discard::UnknownSource); }
        }
    };
    tokio::select! {
        result = upload => result,
        result = download => result,
        _ = async {
            loop {
                sleep(Duration::from_secs(1)).await;
                sweep(&mut peers.lock().unwrap(), stats);
            }
        } => unreachable!(),
    }
}

pub(super) async fn serve(
    socket: UdpSocket,
    target: &Destination,
    name: &str,
    limit: usize,
    capacity: &Semaphore,
    stats: Arc<VisitorStats>,
) {
    stats.listening.store(true, Relaxed);
    let mut buf = udp_v1::receive_buffer(limit);
    loop {
        let first = match socket.recv_from(&mut buf).await {
            Ok(packet) if packet.0 <= limit => packet,
            Ok(_) => { stats.discard(Discard::RequestTooLarge); continue; }
            Err(e) => {
                target.log.warn(format_args!("[{name}] SUDP receive failed: {e}"));
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(_slot) = capacity.try_acquire() else {
            stats.discard(Discard::NoCapacity);
            continue;
        };
        let Some(lease) = stats.admit() else { continue };
        let result = async {
            let work = target.open().await.inspect_err(|_| stats.discard(Discard::OpenError))?;
            stats.streams.fetch_add(1, Relaxed);
            stats.connected.store(true, Relaxed);
            forward(&socket, work, &mut buf, first, target.format, limit, &stats, lease).await
        }
        .await;
        stats.connected.store(false, Relaxed);
        if let Err(error) = result {
            target.log.warn(format_args!("[{name}] SUDP visitor stream closed: {error:#}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::datagrams::{Budget, MAX_PEERS};

    fn visitor() -> Arc<VisitorStats> {
        crate::status::Status::default().register_datagrams(&Default::default(), "test", 512,
            Budget::new(None, Arc::default()))
    }

    #[test]
    fn replies_require_a_live_origin_on_this_stream() {
        let stats = visitor();
        let original: SocketAddr = "[::ffff:127.0.0.1]:3000".parse().unwrap();
        let normalized = Endpoint::from_socket("127.0.0.1:3000".parse().unwrap());
        let other = Endpoint::from_socket("127.0.0.1:3001".parse().unwrap());
        let mut peers = Peers::new();
        assert!(remember(&mut peers, original, &stats));
        assert_eq!(reply_to(&mut peers, &normalized, &stats), Some(original));
        assert_eq!(reply_to(&mut peers, &other, &stats), None);
        assert_eq!(reply_to(&mut Peers::new(), &normalized, &stats), None);
        peers.get_mut(&normalized).unwrap().1 = Instant::now() - PEER_IDLE;
        assert_eq!(reply_to(&mut peers, &normalized, &stats), None);
        assert!(peers.is_empty());
    }

    #[test]
    fn admission_reuses_expired_slots_and_isolates_local_addresses() {
        let stats = visitor();
        let mut peers = Peers::new();
        for port in 1..=MAX_PEERS {
            assert!(remember(
                &mut peers,
                SocketAddr::from(([127, 0, 0, 1], port as u16)), &stats
            ));
        }
        let extra: SocketAddr = "[::1]:3000".parse().unwrap();
        assert!(!remember(&mut peers, extra, &stats));
        let first: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let alias: SocketAddr = "[::ffff:127.0.0.1]:1".parse().unwrap();
        assert!(!remember(&mut peers, alias, &stats));
        assert_eq!(
            reply_to(&mut peers, &Endpoint::from_socket(first), &stats),
            Some(first)
        );
        peers.get_mut(&Endpoint::from_socket(first)).unwrap().1 = Instant::now() - PEER_IDLE;
        assert!(remember(&mut peers, extra, &stats));
        assert_eq!(
            reply_to(&mut peers, &Endpoint::from_socket(extra), &stats),
            Some(extra)
        );
        assert_eq!(reply_to(&mut peers, &Endpoint::from_socket(first), &stats), None);
        assert_eq!(peers.len(), MAX_PEERS);
    }
}
