use rfrp_native::codec::budget;
pub(crate) use budget::{Account, Budget, Limits};
use budget::{DropReason, Lease, Queued};
use crate::proxy_protocol::Version;
use crate::session::TransportStream as Stream;
use anyhow::Result;
use frp_wire::{
    session::{BackendReport, DialFailure, DialOutcome, Format, UdpMessage},
    udp_v1, Datagram, Endpoint,
};
use futures::{stream, AsyncReadExt, StreamExt};
use std::{collections::HashMap, net::SocketAddr, sync::{Arc, OnceLock}, time::Duration};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time::timeout};

// One work stream fixes one target address, even when it multiplexes several
// source sockets. Report the first actual send result once across all workers.
pub(crate) struct Report {
    sender: mpsc::Sender<BackendReport>,
    ticket: String,
    sent: OnceLock<()>,
}

impl Report {
    pub(crate) fn new(sender: mpsc::Sender<BackendReport>, ticket: String) -> Arc<Self> {
        Arc::new(Self { sender, ticket, sent: OnceLock::new() })
    }

    pub(crate) fn finish(&self, outcome: DialOutcome) {
        if self.sent.set(()).is_ok() {
            let _ = self.sender.try_send(BackendReport { ticket: self.ticket.clone(), outcome });
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "each UDP peer task owns its queue endpoints and source lease for the socket lifetime")]
async fn peer_worker(
    target: SocketAddr,
    peer: Endpoint,
    limit: usize,
    version: Version,
    mut incoming: mpsc::Receiver<Queued<Vec<u8>>>,
    replies: mpsc::Sender<Queued<Datagram>>,
    mut report: Option<Arc<Report>>,
    budget: Arc<Budget>,
    _source: Lease,
) -> Result<()> {
    let socket = UdpSocket::bind(if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await.inspect_err(|_| {
        budget.discard(DropReason::BackendError);
        if let Some(r) = &report { r.finish(DialOutcome::Failed(DialFailure::BindFailed)); }
    })?;
    socket.connect(target).await.inspect_err(|_| {
        budget.discard(DropReason::BackendError);
        if let Some(r) = &report { r.finish(DialOutcome::Failed(DialFailure::ConnectFailed)); }
    })?;
    let backend_max = if target.ip().to_canonical().is_ipv4() {
        frp_wire::MAX_UDP_PAYLOAD
    } else {
        u16::MAX as usize - 8
    };
    let mut first_header = version.datagram_header(SocketAddr::new(peer.ip, peer.port), target);
    let mut buf = udp_v1::receive_buffer(limit);
    loop {
        tokio::select! {
            packet = incoming.recv() => match packet {
                Some(queued) => {
                    let data = queued.take();
                    let packet = if let Some(mut packet) = first_header.take() {
                        if packet.len() + data.len() > backend_max {
                            budget.discard(DropReason::RequestTooLarge);
                            first_header = Some(packet);
                            continue;
                        }
                        packet.extend_from_slice(&data);
                        packet
                    } else {
                        data
                    };
                    let result = socket.send(&packet).await;
                    if let Some(r) = report.take() {
                        r.finish(match &result {
                            Ok(n) if *n == packet.len() => DialOutcome::DatagramSent(target),
                            _ => DialOutcome::Failed(DialFailure::SendFailed),
                        });
                    }
                    result.inspect_err(|_| budget.discard(DropReason::BackendError))?;
                }
                None => break,
            },
            size = socket.recv(&mut buf) => {
                let n = size?;
                if n > limit {
                    budget.discard(DropReason::ReplyTooLarge);
                    continue;
                }
                let Ok(slot) = replies.try_reserve() else {
                    budget.discard(DropReason::QueueFull);
                    continue;
                };
                if let Some(reply) = budget.queue_with(n, || Datagram {
                    local:None, remote:peer.clone(), content:buf[..n].to_vec(),
                }) { slot.send(reply); }
            },
            _ = tokio::time::sleep(Duration::from_secs(30)) => break,
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "the UDP work stream pins backend and wire settings while sharing the provider budget")]
pub async fn forward(
    work: frp_wire::work_v1::WorkStream<Stream>,
    target: SocketAddr,
    limit: usize,
    version: Version,
    bandwidth_limited: bool,
    format: Format,
    report: Option<Arc<Report>>,
    budget: Arc<Budget>,
) -> Result<()> {
    let limit = limit.min(format.udp_limit());
    let (reader, mut writer) = AsyncReadExt::split(work);
    let frames = stream::try_unfold(reader, |mut r| async move {
        Ok::<_, anyhow::Error>(Some((format.receive_udp(&mut r).await?, r)))
    });
    futures::pin_mut!(frames);
    let (replies, mut rx) = mpsc::channel::<Queued<Datagram>>(128);
    let mut peers = HashMap::<Endpoint, mpsc::Sender<Queued<Vec<u8>>>>::new();
    let mut workers = JoinSet::new();
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    loop {
        let reply = tokio::select! {
            Some(packet) = frames.next() => {
                let UdpMessage::Packet(d) = packet? else { continue; };
                let (peer, data) = (d.remote, d.content);
                if data.len() > limit { budget.discard(DropReason::RequestTooLarge); continue; }
                if peer.port == 0 { budget.discard(DropReason::InvalidSource); continue; }
                peers.retain(|_,tx|!tx.is_closed());
                if !peers.contains_key(&peer) && peers.len() >= 128 {
                    budget.discard(DropReason::StreamSources);
                    continue;
                }
                // A rejected first datagram must never allocate a socket or
                // consume one of the provider's source slots.
                let Some(packet) = budget.queue_with(data.len(), || data) else { continue };
                if let Some(tx) = peers.get(&peer) {
                    if tx.try_send(packet).is_err() { budget.discard(DropReason::QueueFull); }
                } else {
                    let Some(source) = budget.source() else { continue };
                    let (tx, q) = mpsc::channel(8);
                    if tx.try_send(packet).is_err() { budget.discard(DropReason::QueueFull); continue; }
                    peers.insert(peer.clone(), tx);
                    let first = report.as_ref().filter(|r| r.sent.get().is_none()).cloned();
                    workers.spawn(peer_worker(target,peer,limit,version,q,replies.clone(),first,budget.clone(),source));
                }
                continue;
            },
            Some(_) = workers.join_next(), if !workers.is_empty() => continue,
            Some(packet) = rx.recv() => UdpMessage::Packet(packet.take()),
            _ = ping.tick() => UdpMessage::Ping(serde_json::json!({})),
        };
        let send = format.send_udp(&mut writer, reply);
        if bandwidth_limited {
            // A legitimate rate wait can exceed the unthrottled frame timeout.
            send.await?;
        } else {
            timeout(Duration::from_secs(10), send).await??;
        }
    }
}
