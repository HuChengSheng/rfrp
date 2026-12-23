//! Each UDP port requires its own one-use ticket and returns a fresh receipt.
//! The peer must present both receipts on its authenticated work stream.
//! Clients cannot nominate an arbitrary target address or a range of ports.
use super::lan::Interfaces;
use crate::udp_socket::PacketSocket;
use super::{Failure, Message};
use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::UdpSocket;

type Nonce = [u8; 16];
type Pair = [Nonce; 2];
type Pending = Arc<Mutex<HashMap<Nonce, Ticket>>>;

struct Ticket {
    index: usize,
    receipt: Nonce,
    observed: Option<SocketAddr>,
}

#[derive(Clone)]
pub(in crate::session) struct Broker {
    ports: [u16; 2],
    pending: Pending,
}

pub(in crate::session) struct Discovery {
    pub(in crate::session) broker: Broker,
    sockets: [PacketSocket; 2],
}

impl Discovery {
    pub(in crate::session) async fn bind(
        ip: IpAddr,
        broker: Option<Broker>,
    ) -> Result<Option<Self>> {
        let Some(broker) = broker else {
            return Ok(None);
        };
        let ports = broker.ports;
        let bind = |port| async move {
            PacketSocket::bind(ip, port).await.with_context(|| {
                format!("cannot bind direct_ports UDP {ip}:{port}. Choose a free observation port")
            })
        };
        Ok(Some(Self {
            broker,
            sockets: [bind(ports[0]).await?, bind(ports[1]).await?],
        }))
    }

    pub(in crate::session) async fn serve(this: Option<&Self>) -> Result<()> {
        let Some(this) = this else {
            return std::future::pending().await;
        };
        tokio::try_join!(this.listen(0), this.listen(1))?;
        Ok(())
    }

    async fn listen(&self, index: usize) -> Result<()> {
        let socket = &self.sockets[index];
        let mut buf = [0; 2048];
        loop {
            let (len, endpoints) = match socket.recv(&mut buf).await {
                Ok(Some(packet)) => packet,
                Ok(None) => continue,
                // ICMP errors from a previous reply can surface on a later receive.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::HostUnreachable
                            | std::io::ErrorKind::NetworkUnreachable
                    ) =>
                {
                    continue
                }
                #[cfg(windows)]
                Err(e) if e.raw_os_error() == Some(10040) => continue, // WSAEMSGSIZE
                Err(e) => return Err(e.into()),
            };
            if len != 16 {
                continue;
            }
            let Some(reply) = self.broker.observe(index, buf[..16].try_into()?, endpoints.remote) else {
                continue;
            };
            // Unreachable peers must not tear down the gateway.
            let _ = socket.reply(&reply, endpoints).await;
        }
    }
}

pub(super) struct Registration {
    broker: Broker,
    tickets: Pair,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut pending = self.broker.pending.lock().unwrap();
        for key in &self.tickets {
            pending.remove(key);
        }
    }
}

impl Broker {
    pub(in crate::session) fn new(ports: [u16; 2]) -> Self {
        Self {
            ports,
            pending: Default::default(),
        }
    }

    pub(super) fn register(&self) -> Result<Registration> {
        let mut tickets = [[0; 16]; 2];
        let mut receipts = [[0; 16]; 2];
        for value in tickets.iter_mut().chain(receipts.iter_mut()) {
            OsRng.try_fill_bytes(value)?;
        }
        let mut pending = self.pending.lock().unwrap();
        ensure!(
            tickets[0] != tickets[1] && !tickets.iter().any(|k| pending.contains_key(k)),
            "duplicate discovery ticket"
        );
        for (index, key) in tickets.iter().enumerate() {
            pending.insert(
                *key,
                Ticket {
                    index,
                    receipt: receipts[index],
                    observed: None,
                },
            );
        }
        Ok(Registration {
            broker: self.clone(),
            tickets,
        })
    }

    fn observe(&self, index: usize, key: Nonce, addr: SocketAddr) -> Option<Nonce> {
        let mut pending = self.pending.lock().unwrap();
        let ticket = pending.get_mut(&key)?;
        if ticket.index != index || ticket.observed.is_some_and(|old| old != addr) {
            return None;
        }
        ticket.observed = Some(addr);
        Some(ticket.receipt)
    }
}

impl Registration {
    pub(super) fn tickets(&self) -> Pair {
        self.tickets
    }

    pub(super) fn verify(&self, receipts: Pair) -> Result<SocketAddr, Failure> {
        let pending = self.broker.pending.lock().unwrap();
        let addr = |index: usize| {
            pending
                .get(&self.tickets[index])
                .filter(|t| t.receipt == receipts[index])
                .and_then(|t| t.observed)
                .ok_or(Failure::Discovery)
        };
        let first = addr(0)?;
        if first != addr(1)? {
            return Err(Failure::MappingChanged);
        }
        Ok(first)
    }
}

pub(super) const EXITS: usize = 3;
pub(super) type Observation = (UdpSocket, Pair);

impl Broker {
    pub(super) fn request(&self) -> Result<(Message, Vec<Registration>)> {
        let regs = (0..EXITS)
            .map(|_| self.register())
            .collect::<Result<Vec<_>>>()?;
        let tickets = regs.iter().map(Registration::tickets).collect();
        Ok((
            Message::DirectProbe {
                ports: self.ports,
                tickets,
            },
            regs,
        ))
    }
}

// Every local socket gets distinct tickets. Failed probes leave holes, so
// a reply cannot accidentally select a different interface by position.
pub(super) async fn probe(
    interfaces: &Interfaces,
    gateway: SocketAddr,
    ports: [u16; 2],
    tickets: Vec<Pair>,
) -> Result<Vec<Option<Observation>>> {
    use futures::{stream::FuturesUnordered, StreamExt};
    ensure!(
        ports[0] != ports[1]
            && ports.iter().all(|p| *p >= 1024)
            && (1..=EXITS).contains(&tickets.len()),
        "invalid direct observation request"
    );
    let mut pending = FuturesUnordered::new();
    for (i, (ip, keys)) in interfaces.exits.iter().copied().zip(tickets).enumerate() {
        pending.push(async move { (i, probe_one(ip, gateway, ports, keys).await.ok()) });
    }
    let mut found = std::iter::repeat_with(|| None)
        .take(pending.len())
        .collect::<Vec<_>>();
    let end = tokio::time::Instant::now() + Duration::from_millis(900);
    let mut deadline = end;
    while let Ok(Some((i, result))) = tokio::time::timeout_at(deadline, pending.next()).await {
        if result.is_some() {
            // Give other live exits a short chance to finish. Never wait the
            // full observation budget for a disconnected secondary NIC.
            deadline = deadline.min(tokio::time::Instant::now() + Duration::from_millis(80));
        }
        found[i] = result;
    }
    Ok(found)
}

async fn probe_one(
    bind: IpAddr,
    gateway: SocketAddr,
    ports: [u16; 2],
    tickets: Pair,
) -> Result<Observation> {
    let socket = UdpSocket::bind((bind, 0)).await?;
    let mut receipts = [None; 2];
    let mut buf = [0; 2048];
    let endpoints = ports.map(|p| {
        let mut address = gateway;
        address.set_port(p);
        address
    });
    let mut retry = tokio::time::interval(Duration::from_millis(200));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = retry.tick() => {
                for index in 0..2 {
                    if receipts[index].is_none() {socket.send_to(&tickets[index],endpoints[index]).await?;}
                }
            }
            packet = socket.recv_from(&mut buf) => {
                let (len,from) = packet?;
                if len != 16 {continue;}
                if let Some(index) = endpoints.iter().position(|e| *e==from) {
                    receipts[index] = Some(buf[..16].try_into()?);
                }
                if let [Some(a),Some(b)] = receipts {return Ok((socket,[a,b]));}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn both_discovery_ports_reply_from_the_address_probed() -> Result<()> {
        let discovery = Discovery::bind([0; 4].into(), Some(Broker::new([0, 0])))
            .await?.unwrap();
        let reg = discovery.broker.register()?;
        let ports = discovery.sockets.each_ref().map(PacketSocket::port);
        let gateway = SocketAddr::from(([127, 0, 0, 2], 7443));
        tokio::select! {
            result = Discovery::serve(Some(&discovery)) => result?,
            result = tokio::time::timeout(Duration::from_secs(2),
                probe_one([127, 0, 0, 1].into(), gateway, ports, reg.tickets())) => {
                let (socket, receipts) = result??;
                assert_eq!(reg.verify(receipts).unwrap(), socket.local_addr()?);
            }
        }
        Ok(())
    }

    #[test]
    fn receipts_cannot_cross_exit_slots_and_batch_drop_releases_them() {
        let broker = Broker::new([7444, 7445]);
        let (_, regs) = broker.request().unwrap();
        assert_eq!(regs.len(), EXITS);
        let addr = "192.0.2.1:45876".parse().unwrap();
        let [a, b] = regs[1].tickets;
        let pair = [
            broker.observe(0, a, addr).unwrap(),
            broker.observe(1, b, addr).unwrap(),
        ];
        assert!(regs[0].verify(pair).is_err());
        assert_eq!(regs[1].verify(pair).unwrap(), addr);
        drop(regs);
        assert!(broker.pending.lock().unwrap().is_empty());
    }
    #[test]
    fn receipts_are_port_bound_and_cancellation_removes_tickets() {
        let broker = Broker {
            ports: [7444, 7445],
            pending: Default::default(),
        };
        let reg = broker.register().unwrap();
        let first = "127.0.0.1:12345".parse().unwrap();
        let other = "127.0.0.1:12346".parse().unwrap();
        let [a, b] = reg.tickets;
        assert!(broker.observe(1, a, first).is_none());
        let left = broker.observe(0, a, first).unwrap();
        assert_eq!(broker.observe(0, a, first), Some(left));
        assert!(broker.observe(0, a, other).is_none());
        let right = broker.observe(1, b, other).unwrap();
        assert!(matches!(reg.verify([right, left]), Err(Failure::Discovery)));
        assert!(matches!(
            reg.verify([left, right]),
            Err(Failure::MappingChanged)
        ));
        drop(reg);
        assert!(broker.pending.lock().unwrap().is_empty());
        assert!(broker.observe(0, a, first).is_none());
    }
}
