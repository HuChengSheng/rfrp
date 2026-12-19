//! LAN candidates are hints. Only a bilateral exchange of independent
//! challenges over the authenticated work streams can authorize QUIC.
use super::{recv, send, Message, Wire};
use crate::config::ClientConfig;
use anyhow::{bail, ensure, Result};
use ipnet::IpNet;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use tokio::{net::UdpSocket, time::timeout};

type Token = [u8; 16];
const MAX_INTERFACES: usize = 8;
pub(super) const MAX_PAIRS: usize = 3;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session) struct Candidate {
    address: SocketAddr,
    prefix: u8,
}

impl Candidate {
    fn accepts(self, peer: SocketAddr) -> bool {
        IpNet::new(self.address.ip(), self.prefix)
            .is_ok_and(|net| eligible(self.address) && valid_network(net) && neighbor(net, peer))
    }
}

fn valid_network(net: IpNet) -> bool {
    match net {
        IpNet::V4(n) => {
            n.prefix_len() < 32
                && n.network().is_private()
                && n.broadcast().is_private()
                && (n.prefix_len() == 31 || (n.addr() != n.network() && n.addr() != n.broadcast()))
        }
        IpNet::V6(n) => {
            (7..128).contains(&n.prefix_len())
                && n.addr().is_unique_local()
                && (n.prefix_len() == 127 || n.addr() != n.network())
        }
    }
}

fn eligible(addr: SocketAddr) -> bool {
    addr.port() >= 1024
        && match addr {
            SocketAddr::V4(v) => v.ip().is_private(),
            SocketAddr::V6(v) => v.ip().is_unique_local() && v.scope_id() == 0 && v.flowinfo() == 0,
        }
}

fn neighbor(net: IpNet, peer: SocketAddr) -> bool {
    eligible(peer) && crate::tun::peer_allowed(net, peer.ip())
}

pub(super) struct Interfaces {
    networks: Vec<IpNet>,
    pub exits: Vec<IpAddr>,
}

fn egress(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            !a.is_link_local()
                && !a.is_broadcast()
                && !a.is_unspecified()
                && !a.is_loopback()
                && !a.is_multicast()
        }
        IpAddr::V6(a) => a.is_unique_local() || (a.segments()[0] & 0xe000) == 0x2000,
    }
}

impl Interfaces {
    pub async fn discover(gateway: SocketAddr, cfg: &ClientConfig) -> Self {
        let pin = cfg.transport.source_ip.map(|ip| ip.to_canonical());
        let unspecified = if gateway.is_ipv4() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        // A connected UDP socket asks the OS for its preferred local address
        // without sending packets or creating an external observation.
        let preferred = async {
            let route = UdpSocket::bind((unspecified, 0)).await.ok()?;
            route.connect(gateway).await.ok()?;
            Some(route.local_addr().ok()?.ip().to_canonical())
        };
        let primary = match pin {
            Some(ip) => ip,
            None => preferred.await.unwrap_or(unspecified),
        };
        let vnet = cfg.vnet.map(|v| v.address);
        let (networks, exits) = timeout(
            Duration::from_millis(250),
            tokio::task::spawn_blocking(move || {
                use getifaddrs::InterfaceFlags;
                let mut networks = Vec::new();
                let mut exits = vec![primary];
                if let Ok(iter) = getifaddrs::getifaddrs() {
                    for nic in iter {
                        if !nic.flags.contains(InterfaceFlags::UP)
                            || nic.flags.contains(InterfaceFlags::LOOPBACK)
                        {
                            continue;
                        }
                        let Some(ip) = nic.address.ip_addr() else {
                            continue;
                        };
                        if pin.is_some_and(|p| p != ip) || vnet.is_some_and(|net| net.contains(&ip))
                        {
                            continue;
                        }
                        // Public and host-route addresses may be usable for
                        // gateway observations, never as private LAN hints.
                        if pin.is_none()
                            && !gateway.ip().is_loopback()
                            && gateway.is_ipv4() == ip.is_ipv4()
                            && egress(ip)
                            && !exits.contains(&ip)
                            && exits.len() < super::discovery::EXITS
                        {
                            exits.push(ip);
                        }
                        let Some(mask) = nic.address.netmask() else {
                            continue;
                        };
                        let Ok(network) = IpNet::with_netmask(ip, mask) else {
                            continue;
                        };
                        if valid_network(network) {
                            networks.push(network);
                        }
                    }
                }
                networks.sort_by_key(|net| {
                    (
                        net.addr() != primary,
                        net.addr(),
                        std::cmp::Reverse(net.prefix_len()),
                    )
                });
                networks.dedup_by_key(|net| net.addr());
                networks.truncate(MAX_INTERFACES);
                (networks, exits)
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| (Vec::new(), vec![primary]));
        Self { networks, exits }
    }

    pub async fn sockets(&self) -> Vec<Option<Local>> {
        let mut locals = Vec::new();
        for net in &self.networks {
            if let Ok(local) = Local::bind(*net).await {
                locals.push(Some(local));
            }
        }
        locals
    }
}

pub(super) struct Local {
    pub socket: UdpSocket,
    pub candidate: Candidate,
}

impl Local {
    async fn bind(network: IpNet) -> Result<Self> {
        let socket = UdpSocket::bind((network.addr(), 0)).await?;
        if network.addr().is_ipv4() {
            socket.set_ttl(1)?;
        } else {
            socket2::SockRef::from(&socket).set_unicast_hops_v6(1)?;
        }
        let address = socket.local_addr()?;
        ensure!(eligible(address), "invalid local address");
        Ok(Self {
            socket,
            candidate: Candidate {
                address,
                prefix: network.prefix_len(),
            },
        })
    }

    pub async fn check(
        &self,
        peer: SocketAddr,
        challenge: Token,
        interfaces: &Interfaces,
    ) -> Option<Token> {
        if !self.candidate.accepts(peer)
            || interfaces
                .networks
                .iter()
                .any(|net| net.addr() == peer.ip())
        {
            return None;
        }
        check_path(&self.socket, peer, challenge, false).await
    }
}

pub(super) async fn check_path(
    socket: &UdpSocket,
    peer: SocketAddr,
    challenge: Token,
    mapped: bool,
) -> Option<Token> {
    if !usable_peer(peer) {
        return None;
    }
    // A small UDP echo can succeed on a path that cannot carry a QUIC
    // Initial. Check that size before consuming a multi-exit socket.
    // LAN hints have not been observed by the gateway, so keep them small.
    let mut packet = [0u8; 1200];
    packet[..16].copy_from_slice(&challenge);
    let payload = if mapped { &packet[..] } else { &packet[..16] };
    let mut buf = [0u8; 2048];
    for _ in 0..3 {
        socket.send_to(payload, peer).await.ok()?;
        let receive = async {
            loop {
                let (size, from) = socket.recv_from(&mut buf).await.ok()?;
                if size == payload.len() && from == peer && buf[..16] != challenge {
                    return buf[..16].try_into().ok();
                }
            }
        };
        if let Ok(Some(receipt)) = timeout(Duration::from_millis(80), receive).await {
            // Our first transmission may have preceded the peer's NAT binding.
            // Repeat the original token once to the already nominated address;
            // never reflect the received payload or reply to its source.
            if mapped {
                let _ = socket.send_to(payload, peer).await;
            }
            return Some(receipt);
        }
    }
    None
}

pub(super) fn usable_peer(peer: SocketAddr) -> bool {
    peer.port() != 0
        && !peer.ip().is_unspecified()
        && !peer.ip().is_multicast()
        && !matches!(peer.ip().to_canonical(),IpAddr::V4(ip) if ip.is_broadcast())
}

async fn exchange(
    wire: &mut Wire,
    local: usize,
    address: SocketAddr,
    challenge: Token,
) -> Result<Option<Token>> {
    send(
        wire,
        &Message::DirectPathProbe {
            local,
            address,
            challenge,
        },
    )
    .await?;
    let Message::DirectPathReceipt { receipt } = recv(wire).await? else {
        bail!("missing direct path receipt")
    };
    Ok(receipt)
}

pub(super) async fn reachable(
    provider: &mut Wire,
    visitor: &mut Wire,
    left: &super::Endpoint,
    right: &super::Endpoint,
) -> Result<bool> {
    let (mut x, mut y) = ([0; 16], [0; 16]);
    OsRng.try_fill_bytes(&mut x)?;
    OsRng.try_fill_bytes(&mut y)?;
    let (from_visitor, from_provider) = tokio::try_join!(
        exchange(provider, left.local, right.address, x),
        exchange(visitor, right.local, left.address, y)
    )?;
    Ok(from_visitor == Some(y) && from_provider == Some(x))
}

async fn candidates(wire: &mut Wire) -> Result<(Vec<Candidate>, Vec<u8>)> {
    send(wire, &Message::DirectLanRequest {}).await?;
    let Message::DirectLanCandidate {
        candidates,
        certificate,
    } = recv(wire).await?
    else {
        bail!("missing private LAN candidates")
    };
    ensure!(
        candidates.len() <= MAX_INTERFACES
            && certificate.len() <= 1024
            && (candidates.is_empty() == certificate.is_empty()),
        "invalid private LAN candidates"
    );
    Ok((candidates, certificate))
}

// Match actual on-link subnets. Never cross-product probe every address.
// Prefer the control route, then independent alternatives.
fn pairs(left: &[Candidate], right: &[Candidate]) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    for (a, l) in left.iter().enumerate() {
        if let Some((b, _)) = right.iter().enumerate().find(|(b, r)| {
            !result.iter().any(|&(_, index)| index == *b)
                && l.accepts(r.address)
                && r.accepts(l.address)
        }) {
            result.push((a, b));
            if result.len() == MAX_PAIRS {
                break;
            }
        }
    }
    result
}

pub(super) async fn confirm(provider: &mut Wire, visitor: &mut Wire) -> Result<bool> {
    let ((left, left_cert), (right, right_cert)) =
        tokio::try_join!(candidates(provider), candidates(visitor))?;
    let start = tokio::time::Instant::now();
    for (a, b) in pairs(&left, &right) {
        if start.elapsed() >= Duration::from_secs(2) {
            break;
        }
        let one = super::Endpoint {
            local: a,
            address: left[a].address,
            certificate: left_cert.clone(),
        };
        let two = super::Endpoint {
            local: b,
            address: right[b].address,
            certificate: right_cert.clone(),
        };
        if reachable(provider, visitor, &one, &two).await?
            && super::attempt(provider, visitor, &one, &two, true).await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returning_own_challenge_does_not_prove_connectivity() {
        async fn reflect(mut wire: Wire, addr: &str) -> Result<()> {
            assert!(matches!(recv(&mut wire).await?, Message::DirectLanRequest {}));
            send(
                &mut wire,
                &Message::DirectLanCandidate {
                    candidates: vec![Candidate {
                        address: addr.parse()?,
                        prefix: 24,
                    }],
                    certificate: vec![1],
                },
            )
            .await?;
            let Message::DirectPathProbe { challenge, .. } = recv(&mut wire).await? else {
                bail!("expected LAN challenge")
            };
            send(
                &mut wire,
                &Message::DirectPathReceipt {
                    receipt: Some(challenge),
                },
            )
            .await
        }
        let (a, b) = tokio::io::duplex(2048);
        let (c, d) = tokio::io::duplex(2048);
        let mut left: Wire = Box::new(a);
        let mut right: Wire = Box::new(c);
        let (path, _, _) = tokio::try_join!(
            confirm(&mut left, &mut right),
            reflect(Box::new(b), "192.168.1.10:45123"),
            reflect(Box::new(d), "192.168.1.11:45123"),
        )
        .unwrap();
        assert!(!path);
    }

    #[test]
    fn only_neighbors_on_the_selected_private_interface_are_eligible() {
        let net = "192.168.2.11/24".parse().unwrap();
        assert!(neighbor(net, "192.168.2.12:48000".parse().unwrap()));
        for addr in [
            "192.168.2.11:48000",
            "192.168.2.12:53",
            "192.168.2.0:48000",
            "192.168.2.255:48000",
            "192.168.3.12:48000",
            "127.0.0.1:48000",
            "169.254.1.1:48000",
            "224.0.0.1:48000",
            "203.0.113.5:48000",
        ] {
            assert!(!neighbor(net, addr.parse().unwrap()), "{addr}");
        }
        assert!(neighbor(
            "10.0.0.2/31".parse().unwrap(),
            "10.0.0.3:60000".parse().unwrap()
        ));
    }

    #[test]
    fn pairing_checks_both_prefixes_and_rejects_non_local_ipv6() {
        let at = |s: &str, prefix| Candidate {
            address: s.parse().unwrap(),
            prefix,
        };
        let a = at("[fd91::a]:3000", 64);
        let b = at("[fd91::b]:3001", 64);
        let v4 = at("192.168.2.2:3000", 24);
        let c = at("192.168.2.3:3001", 24);
        assert_eq!(pairs(&[v4, a], &[b, c]), vec![(0, 1), (1, 0)]);
        for other in [
            at("[fd91::a]:3001", 64),
            at("[fd91:1::b]:3001", 64),
            at("[fd91::b]:80", 64),
            at("[fd91::b]:3001", 128),
            at("[fd91::b]:3001", 0),
            at("[fe80::1]:3001", 64),
            at("[2001:db8::1]:3001", 64),
            at("[ff02::1]:3001", 64),
        ] {
            assert!(pairs(&[a], &[other]).is_empty());
        }
    }
}
