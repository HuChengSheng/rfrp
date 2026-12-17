mod accounting;
#[cfg(feature = "standalone")]
pub(crate) use accounting::is_drop_reason;
pub(crate) use accounting::{Counters, Mapping};
use accounting::{Discard, Lease};
use super::work::Dialer;
use anyhow::Result;
use frp_wire::{session::UdpMessage, Datagram, Endpoint};
use futures::{stream, AsyncReadExt, StreamExt};
use rfrp_native::codec::RelayProgress;
use std::{collections::{HashMap, hash_map::Entry}, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::UdpSocket, time::Instant};

const IDLE: Duration = Duration::from_secs(30);
pub(crate) fn default_limit() -> usize { 128 }

struct Source {
    _slot: Lease,
    address: SocketAddr,
    last_packet: Instant,
    _active: super::admin::Guard,
    progress: Arc<RelayProgress>,
    sent: u64,
    received: u64,
}

impl Source {
    fn new(dial: &Dialer, address: SocketAddr, attempt: crate::work::Observation, slot: Lease) -> Result<Self> {
        let progress = Arc::new(RelayProgress::default());
        let active = dial.track(address, progress.clone(), attempt)?;
        Ok(Self { address, last_packet: Instant::now(), _active: active, _slot: slot, progress, sent: 0, received: 0 })
    }
}

pub async fn serve(binding: crate::ports::Bound<UdpSocket>, dial: Dialer, stats: Arc<Mapping>, log: rfrp_config::logging::Log) {
    loop {
        if let Err(e) = forward(binding.socket(), &dial, &stats).await {
            log.warn(format_args!("[{}] UDP work stream: {e}", dial.name));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn forward(socket: &UdpSocket, dial: &Dialer, stats: &Arc<Mapping>) -> Result<()> {
    // A Go client only accepts StartWorkConn after it has processed NewProxyResp.
    // Leave the first datagram queued while allocating the work connection.
    let format = dial.pool.format;
    let limit = stats.packet_limit;
    let mut buf = frp_wire::udp_v1::receive_buffer(limit);
    while socket.peek_from(&mut buf).await?.0 > limit {
        socket.recv_from(&mut buf).await?;
        stats.discard(Discard::RequestTooLarge);
    }
    let (work, _permit, attempt) = dial.open(None, None).await?;
    let (reader, mut writer) = AsyncReadExt::split(work);
    let frames = stream::try_unfold(reader, |mut r| async move {
        Ok::<_, anyhow::Error>(Some((format.receive_udp(&mut r).await?, r)))
    });
    futures::pin_mut!(frames);
    let mut peers = HashMap::<Endpoint, Source>::new();
    let mut sweep = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            packet = socket.recv_from(&mut buf) => {
                let (n,peer) = packet?;
                let key = Endpoint::from_socket(peer);
                if n > limit { stats.discard(Discard::RequestTooLarge); continue; }
                // A returning source may arrive between its deadline and the
                // periodic sweep. It must acquire a fresh connection ID.
                if peers.get(&key).is_some_and(|p| p.last_packet.elapsed() >= IDLE) {
                    peers.remove(&key);
                    stats.expired();
                }
                let entry = match peers.entry(key.clone()) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => {
                        let Some(slot) = stats.admit() else { continue };
                        e.insert(Source::new(dial, peer, attempt.clone(), slot)?)
                    },
                };
                if entry.address != peer { stats.discard(Discard::AddressMismatch); continue; }
                let msg = UdpMessage::Packet(Datagram {local:None, remote:key, content:buf[..n].to_vec()});
                dial.write_payload(format.send_udp(&mut writer, msg)).await?;
                if let Some(meter) = &dial.meter { meter.record_bytes(Some(n as u64),None); }
                entry.sent = entry.sent.saturating_add(n as u64);
                entry.progress.sent(entry.sent);
                entry.last_packet = Instant::now();
            },
            Some(packet) = frames.next() => {
                let UdpMessage::Packet(d) = packet? else { continue; };
                if d.content.len() > limit { stats.discard(Discard::ReplyTooLarge); continue; }
                if let Some(entry) = peers.get_mut(&d.remote).filter(|e| e.last_packet.elapsed() < IDLE) {
                    let Ok(sent) = socket.send_to(&d.content,entry.address).await else {
                        stats.discard(Discard::SendError);
                        continue;
                    };
                    entry.received = entry.received.saturating_add(sent as u64);
                    entry.progress.received(entry.received);
                    if let Some(meter) = &dial.meter { meter.record_bytes(None,Some(sent as u64)); }
                } else { stats.discard(Discard::UnknownSource); }
            },
            _ = sweep.tick() => peers.retain(|_, item| {
                if item.last_packet.elapsed() < IDLE { true } else { stats.expired(); false }
            }),
        }
    }
}
