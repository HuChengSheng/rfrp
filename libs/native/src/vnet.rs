//! Native host-to-host IP links. A route belongs to one configured peer
//! for one authenticated work stream. Never learn addresses from traffic.
use crate::{
    codec::{read_block, write_block, Compression, Encoder, RelayStats},
    config::{ClientConfig, Encryption, Field, ServiceKind},
    private::Protocol,
    tun::{self, Device, MTU},
};
use anyhow::{ensure, Context, Result};
use ipnet::IpNet;
use portable_atomic::AtomicU64;
use rfrp_proxy::bandwidth::Limiter;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::timeout,
};

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub address: IpNet,
}

#[derive(Debug)]
pub(crate) struct RestartRequired;

impl std::fmt::Display for RestartRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("restart rfrpc to change the virtual network address or peer. Existing routes are unchanged")
    }
}
impl std::error::Error for RestartRequired {}

fn valid_network(net: IpNet) -> bool {
    match net {
        IpNet::V4(n) => {
            n.prefix_len() < 32
                && n.network().is_private()
                && n.broadcast().is_private()
                && (n.prefix_len() == 31 || (n.addr() != n.network() && n.addr() != n.broadcast()))
        }
        IpNet::V6(n) => (7..128).contains(&n.prefix_len()) && n.addr().is_unique_local(),
    }
}

pub(crate) fn validate(cfg: &ClientConfig) -> Result<()> {
    let mut peers = HashSet::new();
    let mut targets = HashSet::new();
    let services = cfg
        .services
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == ServiceKind::Vnet)
        .map(|(i, s)| (format!("services[{i}]"), s.peer));
    let access = cfg
        .access
        .iter()
        .enumerate()
        .filter(|(_, a)| a.protocol == Protocol::Vnet)
        .map(|(i, a)| (format!("access[{i}]"), a.peer));
    for (key, ip) in services.chain(access) {
        let net = cfg
            .vnet
            .context("set [vnet] address to this client's virtual IP and prefix")
            .with_context(|| Field(format!("{key}.type")))?
            .address;
        let peer = ip
            .context("set peer to the other device's virtual IP without a prefix")
            .with_context(|| Field(format!("{key}.type")))?;
        if !tun::peer_allowed(net, peer) || !peers.insert(peer) {
            return Err(anyhow::anyhow!(
                "use a unique host IP on the same virtual network, different from vnet.address"
            )
            .context(Field(format!("{key}.peer"))));
        }
    }
    for (i, entry) in cfg
        .access
        .iter()
        .enumerate()
        .filter(|(_, a)| a.protocol == Protocol::Vnet)
    {
        if !targets.insert((&entry.provider, &entry.service)) {
            return Err(
                anyhow::anyhow!("only one vnet access link per provider and service")
                    .context(Field(format!("access[{i}].service"))),
            );
        }
    }
    let Some(settings) = cfg.vnet else {
        return Ok(());
    };
    let net = settings.address;
    let check = || -> Result<()> {
        ensure!(
            cfg!(any(target_os = "linux", target_os = "macos")),
            "vnet requires a Linux or macOS client"
        );
        ensure!(
            cfg.transport.encryption == Encryption::Required,
            "vnet requires TLS 1.3. Remove encryption = 'off'"
        );
        ensure!(
            !peers.is_empty(),
            "configure at least one service or access entry with type = 'vnet'"
        );
        ensure!(
            valid_network(net),
            "use a private IPv4 or unique-local IPv6 host address with a non-default subnet prefix"
        );
        if let Ok(gateway) = cfg.server.parse::<std::net::SocketAddr>() {
            ensure!(
                !net.contains(&gateway.ip()),
                "vnet.address overlaps the gateway address. Choose a different subnet"
            );
        }
        Ok(())
    };
    check().with_context(|| Field("vnet.address".into()))
}

#[derive(Default)]
pub(crate) struct Stats {
    online: Mutex<HashMap<IpAddr, mpsc::Sender<Vec<u8>>>>,
    failures: Mutex<std::collections::BTreeMap<IpAddr, &'static str>>,
    sent: AtomicU64,
    received: AtomicU64,
    dropped: AtomicU64,
}

impl Stats {
    pub fn connected(&self, peer: IpAddr) -> bool {
        self.online.lock().unwrap().contains_key(&peer)
    }
    pub fn snapshot(&self, net: IpNet) -> serde_json::Value {
        let mut peers: Vec<_> = self.online.lock().unwrap().keys().copied().collect();
        peers.sort_unstable();
        serde_json::json!({"address":net,"mtu":MTU,"online_peers":peers,
            "peer_errors":*self.failures.lock().unwrap(),
            "sent_bytes":self.sent.load(Ordering::Relaxed),"received_bytes":self.received.load(Ordering::Relaxed),
            "dropped_packets":self.dropped.load(Ordering::Relaxed)})
    }

    fn discard(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn forward(&self, local: IpAddr, packet: &[u8]) {
        if let Some((src, dst)) = tun::endpoints(packet) {
            if src == local && packet.len() <= MTU {
                let routes = self.online.lock().unwrap();
                if let Some(tx) = routes.get(&dst) {
                    if let Ok(slot) = tx.try_reserve() {
                        slot.send(packet.to_vec());
                        return;
                    }
                }
            }
        }
        self.discard();
    }

    fn claim(&self, peer: IpAddr) -> Result<Route<'_>> {
        let (tx, rx) = mpsc::channel(32);
        let mut entries = self.online.lock().unwrap();
        ensure!(
            !entries.contains_key(&peer),
            "virtual peer already has an active link"
        );
        entries.insert(peer, tx);
        self.failures.lock().unwrap().remove(&peer);
        Ok(Route {
            stats: self,
            peer,
            rx,
        })
    }
}

struct Route<'a> {
    stats: &'a Stats,
    peer: IpAddr,
    rx: mpsc::Receiver<Vec<u8>>,
}

impl Drop for Route<'_> {
    fn drop(&mut self) {
        self.stats.online.lock().unwrap().remove(&self.peer);
    }
}

pub(crate) struct Network {
    device: Device,
    local: IpAddr,
    pub stats: Arc<Stats>,
}

#[derive(Debug)]
pub(crate) struct OpenFailed;
impl std::fmt::Display for OpenFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "cannot open [vnet] after login. Check the subnet, TUN access and network privileges",
        )
    }
}
impl std::error::Error for OpenFailed {}

impl Network {
    pub async fn open(settings: Settings, gateway: std::net::SocketAddr) -> Result<Arc<Self>> {
        let net = settings.address;
        let prepare = move || -> Result<_> {
            ensure!(
                !net.contains(&gateway.ip().to_canonical()),
                "virtual subnet overlaps the connected gateway"
            );
            // Avoid taking over a subnet already attached to this machine.
            for nic in getifaddrs::getifaddrs().context("inspect local interface networks")? {
                if !nic.flags.contains(getifaddrs::InterfaceFlags::UP) {
                    continue;
                }
                if let Some(ip) = nic.address.ip_addr() {
                    ensure!(
                        !net.contains(&ip),
                        "vnet.address overlaps an existing interface. Choose an unused subnet"
                    );
                    if let Some(mask) = nic.address.netmask() {
                        if let Ok(existing) = IpNet::with_netmask(ip, mask) {
                            ensure!(existing.prefix_len()==0 || !existing.contains(&net.addr()),"vnet.address overlaps an existing network. Choose an unused subnet");
                        }
                    }
                }
            }
            Ok(Arc::new(Self {
                device: Device::open(net)?,
                local: net.addr(),
                stats: Arc::default(),
            }))
        };
        tokio::task::spawn_blocking(prepare)
            .await
            .context("virtual network setup stopped")?
            .context(OpenFailed)
    }

    pub async fn pump(&self) -> Result<()> {
        let mut packet = vec![0u8; 65536];
        loop {
            let len = self
                .device
                .recv(&mut packet)
                .await
                .context("read vnet TUN")?;
            ensure!(len > 0, "virtual interface closed");
            self.stats.forward(self.local, &packet[..len]);
        }
    }

    pub async fn link(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        peer: IpAddr,
        compression: Compression,
        limit: Option<&Limiter>,
    ) -> Result<RelayStats> {
        let confirmation = timeout(
            Duration::from_secs(5),
            confirm(&mut stream, self.local, peer),
        )
        .await
        .context("virtual peer confirmation timeout")
        .and_then(|result| result);
        if let Err(error) = confirmation {
            let reason = "vnet peer confirmation failed. Check both vnet.address and peer values";
            self.stats.failures.lock().unwrap().insert(peer, reason);
            return Err(error.context(reason));
        }
        let mut route = self.stats.claim(peer)?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut sent_plain = 0;
        let mut sent_framed = 0;
        let mut received_plain = 0;
        let mut received_framed = 0;
        let outgoing = async {
            let mut encoder = Encoder::new(compression);
            while let Some(packet) = route.rx.recv().await {
                let n = packet.len();
                if limit.is_some_and(|bucket| !bucket.try_packet(n)) {
                    self.stats.discard();
                    continue;
                }
                let (_, size) = timeout(
                    Duration::from_secs(10),
                    write_block(&mut writer, packet, n, &mut encoder),
                )
                .await??;
                sent_plain += n as u64;
                sent_framed += size as u64;
                self.stats.sent.fetch_add(n as u64, Ordering::Relaxed);
            }
            Ok::<_, anyhow::Error>(())
        };
        let incoming = async {
            let mut packet = Vec::with_capacity(MTU);
            while let Some(size) =
                read_block(&mut reader, &mut packet, compression.enabled(), 20..=MTU).await?
            {
                received_framed += size as u64;
                if !accepts(&packet, peer, self.local)
                    || limit.is_some_and(|b| !b.try_packet(packet.len()))
                {
                    self.stats.discard();
                    continue;
                }
                let written = self.device.send(&packet).await.context("write vnet TUN")?;
                ensure!(written == packet.len(), "short virtual packet write");
                received_plain += written as u64;
                self.stats
                    .received
                    .fetch_add(written as u64, Ordering::Relaxed);
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {result=outgoing=>result?,result=incoming=>result?}
        Ok(RelayStats {
            sent_plain,
            sent_framed,
            received_plain,
            received_framed,
        })
    }
}

fn accepts(packet: &[u8], peer: IpAddr, local: IpAddr) -> bool {
    packet.len() <= MTU && tun::endpoints(packet) == Some((peer, local))
}

fn hello(local: IpAddr, peer: IpAddr) -> Vec<u8> {
    let mut msg = b"rfrp/vnet/1".to_vec();
    for ip in [local, peer] {
        match ip {
            IpAddr::V4(v) => msg.extend(v.octets()),
            IpAddr::V6(v) => msg.extend(v.octets()),
        }
    }
    msg
}

async fn confirm(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    local: IpAddr,
    peer: IpAddr,
) -> Result<()> {
    let expected = hello(peer, local);
    let request = hello(local, peer);
    write_block(stream, request, expected.len(), &mut Encoder::new(Compression::Off)).await?;
    let mut reply = Vec::new();
    read_block(stream, &mut reply, false, expected.len()..=expected.len()).await?;
    ensure!(
        reply == expected,
        "vnet peer address mismatch. Check both vnet.address and peer values"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 42, 0, last])
    }

    fn packet(src: u8, dst: u8) -> Vec<u8> {
        let mut buf = vec![0u8; 20];
        buf[0] = 0x45;
        buf[3] = 20;
        buf[12..16].copy_from_slice(&[10, 42, 0, src]);
        buf[16..20].copy_from_slice(&[10, 42, 0, dst]);
        buf
    }

    #[test]
    fn both_endpoints_and_declared_packet_size_must_match() {
        assert!(accepts(&packet(2, 1), ip(2), ip(1)));
        assert!(!accepts(&packet(3, 1), ip(2), ip(1)));
        assert!(!accepts(&packet(2, 3), ip(2), ip(1)));
        let mut p = packet(2, 1);
        p[3] = 21;
        assert!(!accepts(&p, ip(2), ip(1)));
        let mut v6 = vec![0; 40];
        v6[0] = 0x60;
        v6[8] = 0xfd;
        v6[23] = 2;
        v6[24] = 0xfd;
        v6[39] = 1;
        let (local, peer) = ("fd00::1".parse().unwrap(), "fd00::2".parse().unwrap());
        assert!(accepts(&v6, peer, local));
        v6[23] = 3;
        assert!(!accepts(&v6, peer, local));
    }

    #[test]
    fn full_queue_and_stale_routes_are_isolated() {
        let stats = Stats::default();
        let first = stats.claim(ip(2)).unwrap();
        assert!(stats.claim(ip(2)).is_err());
        let mut other = stats.claim(ip(3)).unwrap();
        for _ in 0..33 {
            stats.forward(ip(1), &packet(1, 2));
        }
        stats.forward(ip(1), &packet(9, 3));
        stats.forward(ip(1), &packet(1, 3));
        assert_eq!(other.rx.try_recv().unwrap(), packet(1, 3));
        assert!(other.rx.try_recv().is_err());
        drop(first);
        stats.forward(ip(1), &packet(1, 2));
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 3);
        assert!(!stats.connected(ip(2)));
        assert!(stats.connected(ip(3)));
    }

    #[tokio::test]
    async fn route_confirmation_pins_both_addresses() {
        for visitor in [2, 3] {
            let (mut a, mut b) = tokio::io::duplex(128);
            let (left, right) = tokio::join!(
                confirm(&mut a, ip(1), ip(2)),
                confirm(&mut b, ip(visitor), ip(1))
            );
            assert_eq!(left.is_ok(), visitor == 2);
            assert_eq!(right.is_ok(), visitor == 2);
        }
    }

    #[test]
    fn restrict_connected_subnets_to_private_hosts() {
        for net in ["10.0.0.1/24", "172.16.5.0/31", "fd42::1/64"] {
            assert!(valid_network(net.parse().unwrap()), "{net}");
        }
        for net in [
            "10.0.0.0/24",
            "10.0.0.255/24",
            "10.0.0.2/0",
            "10.0.0.2/32",
            "192.0.2.2/24",
            "fd42::1/0",
            "2001:db8::1/64",
            "fd42::1/128",
        ] {
            assert!(!valid_network(net.parse().unwrap()), "{net}");
        }
    }
}
