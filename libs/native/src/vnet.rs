//! Native host-to-host IP links. A route belongs to one configured peer
//! for one authenticated link. Never learn addresses from traffic.
mod io;
use self::io::Link;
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

const SINGLE_QUEUE: usize = 32;
const MAIN_QUEUE: usize = 128;
const UDP_QUEUE: usize = 32;
const BATCH: usize = 16;
const READ_AHEAD: usize = 16 * 1024;
// Admission budget for a burst, not a guarantee of timer resolution.
const WAIT_BUDGET: Duration = Duration::from_micros(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Single,
    Main,
    Udp,
}

// Called after the IP length and endpoint checks. Keep all fragments (including
// the first) and all IPv6 extension headers on the same ordinary path.
fn is_udp(packet: &[u8]) -> bool {
    let offset = match packet.first().map(|b| b >> 4) {
        Some(4)
            if packet.len() >= 20 && packet[9] == 17 && packet[6] & 0x3f == 0 && packet[7] == 0 =>
        {
            let len = usize::from(packet[0] & 15) * 4;
            if len < 20 {
                return false;
            }
            len
        }
        Some(6) if packet.len() >= 40 && packet[6] == 17 => 40,
        _ => return false,
    };
    packet.get(offset..).is_some_and(|udp| {
        udp.len() >= 8 && usize::from(u16::from_be_bytes([udp[4], udp[5]])) == udp.len()
    })
}

impl Lane {
    fn accepts(self, packet: &[u8]) -> bool {
        self == Self::Single || is_udp(packet) == (self == Self::Udp)
    }
}

struct RouteTx {
    main: mpsc::Sender<Vec<u8>>,
    udp: Option<mpsc::Sender<Vec<u8>>>,
}

impl RouteTx {
    fn select(&self, packet: &[u8]) -> (&mpsc::Sender<Vec<u8>>, Lane) {
        if let Some(udp) = &self.udp {
            if is_udp(packet) {
                return (udp, Lane::Udp);
            }
            return (&self.main, Lane::Main);
        }
        (&self.main, Lane::Single)
    }
}

#[derive(Default)]
pub(crate) struct Stats {
    sole_peer: bool,
    online: Mutex<HashMap<IpAddr, RouteTx>>,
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

    fn forward(&self, local: IpAddr, packet: &[u8]) -> Option<mpsc::Sender<Vec<u8>>> {
        if let Some((src, dst)) = tun::endpoints(packet) {
            if src == local && packet.len() <= MTU {
                let routes = self.online.lock().unwrap();
                if let Some(tx) = routes.get(&dst) {
                    let (sender, lane) = tx.select(packet);
                    match sender.try_reserve() {
                        Ok(slot) => {
                            slot.send(packet.to_vec());
                            return None;
                        }
                        Err(mpsc::error::TrySendError::Full(_))
                            if self.sole_peer && lane == Lane::Main =>
                        {
                            return Some(sender.clone());
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        self.discard();
        None
    }

    async fn wait_for_slot(
        &self,
        tx: mpsc::Sender<Vec<u8>>,
        packet: &[u8],
        until: tokio::time::Instant,
    ) {
        // Keep the original sender. A new route to the same IP cannot inherit a pending packet.
        match tokio::time::timeout_at(until, tx.reserve()).await {
            Ok(Ok(slot)) => {
                slot.send(packet.to_vec());
            }
            _ => self.discard(),
        }
    }

    fn claim(&self, peer: IpAddr, split: bool) -> Result<Route<'_>> {
        let (main, rx) = mpsc::channel(if split { MAIN_QUEUE } else { SINGLE_QUEUE });
        let (udp, udp_rx) = split.then(|| mpsc::channel(UDP_QUEUE)).unzip();
        let mut entries = self.online.lock().unwrap();
        ensure!(
            !entries.contains_key(&peer),
            "virtual peer already has an active link"
        );
        entries.insert(peer, RouteTx { main, udp });
        self.failures.lock().unwrap().remove(&peer);
        Ok(Route {
            stats: self,
            peer,
            rx,
            udp: udp_rx,
        })
    }
}

struct Route<'a> {
    stats: &'a Stats,
    peer: IpAddr,
    rx: mpsc::Receiver<Vec<u8>>,
    udp: Option<mpsc::Receiver<Vec<u8>>>,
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
    pub async fn open(
        settings: Settings,
        gateway: std::net::SocketAddr,
        cfg: &ClientConfig,
    ) -> Result<Arc<Self>> {
        // VNET peers are fixed until restart. Never wait on a shared device,
        // even if its other configured peers happen to be offline.
        let sole_peer = cfg
            .services
            .iter()
            .filter(|s| s.kind == ServiceKind::Vnet)
            .count()
            + cfg
                .access
                .iter()
                .filter(|a| a.protocol == Protocol::Vnet)
                .count()
            == 1;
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
                device: Device::native(net)?,
                local: net.addr(),
                stats: Arc::new(Stats {
                    sole_peer,
                    ..Stats::default()
                }),
            }))
        };
        let network = tokio::task::spawn_blocking(prepare)
            .await
            .context("virtual network setup stopped")?
            .context(OpenFailed)?;
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        {
            use crate::diagnostics::{Fields, Level};
            let mode = if network.device.offload().is_some() {
                "tun_offload"
            } else {
                "tun_plain"
            };
            cfg.logger
                .event(Level::Debug, "vnet_interface", Fields::code(mode));
        }
        Ok(network)
    }

    pub async fn pump(&self) -> Result<()> {
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        if let Some(device) = self.device.offload() {
            use futures::StreamExt;
            use tun_rs::async_framed::{BytesCodec, DeviceFramedRead};
            // The framed reader expands the current GSO record when very
            // small segments exceed the normal 128-slot split buffer.
            let mut packets = DeviceFramedRead::new(device, BytesCodec::new());
            let mut deadline = None;
            let mut remaining = 0;
            while let Some(packet) = packets.next().await {
                let packet = packet.context("read VNET TUN segments")?;
                if remaining == 0 {
                    deadline = None;
                    remaining = tun_rs::IDEAL_BATCH_SIZE;
                    tokio::task::consume_budget().await;
                }
                remaining -= 1;
                if let Some(tx) = self.stats.forward(self.local, &packet) {
                    let until =
                        *deadline.get_or_insert_with(|| tokio::time::Instant::now() + WAIT_BUDGET);
                    if tokio::time::Instant::now() < until {
                        self.stats.wait_for_slot(tx, &packet, until).await;
                    } else {
                        self.stats.discard();
                    }
                }
            }
            anyhow::bail!("virtual interface closed");
        }
        let mut packet = vec![0u8; 65536];
        loop {
            let len = self
                .device
                .recv(&mut packet)
                .await
                .context("read vnet TUN")?;
            ensure!(len > 0, "virtual interface closed");
            if let Some(tx) = self.stats.forward(self.local, &packet[..len]) {
                let until = tokio::time::Instant::now() + WAIT_BUDGET;
                self.stats.wait_for_slot(tx, &packet[..len], until).await;
            }
        }
    }

    pub async fn link(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        peer: IpAddr,
        compression: Compression,
        limit: Option<&Limiter>,
    ) -> Result<RelayStats> {
        self.link_with_udp(stream, None, peer, compression, limit)
            .await
    }

    pub async fn link_with_udp<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut stream: S,
        udp: Option<S>,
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
        let mut route = self.stats.claim(peer, udp.is_some())?;
        let link = Link {
            net: self,
            peer,
            compression,
            limit,
        };
        let mut main_stats = RelayStats::default();
        if let (Some(stream_udp), Some(rx)) = (udp, route.udp.as_mut()) {
            let mut udp_stats = RelayStats::default();
            // A single lease owns both streams. Poll entire loops so a blocked
            // main write cannot stall UDP, or restart a partially consumed frame.
            tokio::select! {
                result = link.run(stream, &mut route.rx, Lane::Main, &mut main_stats) => result?,
                result = link.run(stream_udp, rx, Lane::Udp, &mut udp_stats) => result?,
            }
            main_stats.sent_plain += udp_stats.sent_plain;
            main_stats.sent_framed += udp_stats.sent_framed;
            main_stats.received_plain += udp_stats.received_plain;
            main_stats.received_framed += udp_stats.received_framed;
        } else {
            link.run(stream, &mut route.rx, Lane::Single, &mut main_stats)
                .await?;
        }
        Ok(main_stats)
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
    write_block(
        stream,
        request,
        expected.len(),
        &mut Encoder::new(Compression::Off),
    )
    .await?;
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
    fn udp_classification_is_symmetric_and_keeps_fragments_together() {
        let mut p = packet(1, 2);
        p.resize(28, 0);
        p[3] = 28;
        p[9] = 17;
        p[25] = 8;
        assert!(is_udp(&p));
        assert!(Lane::Udp.accepts(&p) && !Lane::Main.accepts(&p));
        assert!(Lane::Single.accepts(&p));
        p[6] = 0x40;
        assert!(is_udp(&p));
        p[6] = 0x20;
        assert!(!is_udp(&p));
        p[6] = 0;
        p[7] = 1;
        assert!(!is_udp(&p));
        p[7] = 0;
        p[0] = 0x46;
        p.splice(20..20, [1, 1, 1, 1]);
        p[3] = 32;
        assert!(is_udp(&p));
        for end in 0..p.len() {
            assert!(!is_udp(&p[..end]));
        }
        p[29] = 10;
        assert!(!is_udp(&p));
        let mut v6 = [0u8; 48];
        v6[0] = 0x60;
        v6[5] = 8;
        v6[6] = 17;
        v6[45] = 8;
        assert!(is_udp(&v6));
        for kind in [0, 6, 43, 44, 58, 60] {
            v6[6] = kind;
            assert!(Lane::Main.accepts(&v6) && !Lane::Udp.accepts(&v6));
        }
    }

    #[test]
    fn split_queues_do_not_borrow_slots_or_survive_revocation() {
        let stats = Stats::default();
        let mut route = stats.claim(ip(2), true).unwrap();
        let ordinary = packet(1, 2);
        let mut udp = ordinary.clone();
        udp.resize(28, 0);
        udp[3] = 28;
        udp[9] = 17;
        udp[25] = 8;
        for _ in 0..=MAIN_QUEUE {
            stats.forward(ip(1), &ordinary);
        }
        for _ in 0..=UDP_QUEUE {
            stats.forward(ip(1), &udp);
        }
        assert_eq!(route.rx.len(), MAIN_QUEUE);
        assert_eq!(route.udp.as_ref().unwrap().len(), UDP_QUEUE);
        assert_eq!(route.udp.as_mut().unwrap().try_recv().unwrap(), udp);
        assert_eq!(route.rx.try_recv().unwrap(), ordinary);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 2);
        let old = stats.online.lock().unwrap()[&ip(2)].main.clone();
        drop(route);
        let mut replacement = stats.claim(ip(2), false).unwrap();
        assert!(old.try_send(ordinary).is_err());
        stats.forward(ip(1), &udp);
        assert_eq!(replacement.rx.try_recv().unwrap(), udp);
    }

    #[test]
    fn full_queue_and_stale_routes_are_isolated() {
        let stats = Stats::default();
        let first = stats.claim(ip(2), false).unwrap();
        assert!(stats.claim(ip(2), false).is_err());
        let mut other = stats.claim(ip(3), false).unwrap();
        for _ in 0..=SINGLE_QUEUE {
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
    async fn waiting_packet_does_not_follow_a_replaced_route() {
        let stats = Stats {
            sole_peer: true,
            ..Stats::default()
        };
        let route = stats.claim(ip(2), true).unwrap();
        let data = packet(1, 2);
        for _ in 0..MAIN_QUEUE {
            assert!(stats.forward(ip(1), &data).is_none());
        }
        let pending = stats.forward(ip(1), &data).unwrap();
        drop(route);
        let mut new = stats.claim(ip(2), true).unwrap();
        stats
            .wait_for_slot(
                pending,
                &data,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert!(new.rx.try_recv().is_err());
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 1);
        for _ in 0..MAIN_QUEUE {
            assert!(stats.forward(ip(1), &data).is_none());
        }
        let pending = stats.forward(ip(1), &data).unwrap();
        new.rx.try_recv().unwrap();
        stats
            .wait_for_slot(
                pending,
                &data,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert_eq!(new.rx.len(), MAIN_QUEUE);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 1);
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
