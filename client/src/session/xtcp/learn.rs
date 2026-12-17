//! Opt-in, single-socket XTCP rendezvous. The reachable side learns a
//! previously unknown source port only after a fresh return-path challenge.
use super::{nathole, v1, CandidateKind, Plan, UnsupportedStrategy};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use frp_wire::xtcp::irregular;
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;
use std::{fmt, net::{Ipv4Addr, SocketAddr, SocketAddrV4}, time::Duration};
use tokio::{net::UdpSocket, time::{timeout, timeout_at, Instant}};

const HELLO: u8 = 1;
const CHALLENGE: u8 = 2;
const CONFIRM: u8 = 3;
const ACCEPT: u8 = 4;
const SIZE: usize = 1 + 16 + 16 + 32;
const WAIT: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_millis(400);
const ATTEMPTS: usize = 8;
type Nonce = [u8; 16];
type Tag = Hmac<Sha256>;

#[derive(Debug)]
pub(super) struct Deadline;

impl fmt::Display for Deadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("XTCP peer port verification timed out")
    }
}

impl std::error::Error for Deadline {}

enum Role {
    Initiate(SocketAddrV4),
    Learn([Ipv4Addr; 2]),
    Both([SocketAddrV4; 2]),
}

fn valid(addr: SocketAddrV4) -> bool {
    nathole::usable(addr) && !addr.ip().is_link_local() && !addr.ip().is_loopback()
}

pub(super) fn bilateral(plan: &Plan, local: [SocketAddrV4; 2]) -> bool {
    plan.bilateral(local) && plan.candidate_addrs.len() == 2 && plan.assisted_addrs.is_empty()
        && matches!(plan.rfrp_candidate_kind, None | Some(CandidateKind::Observed))
}

fn role(plan: &Plan, local: [SocketAddrV4; 2]) -> Result<Role> {
    let b = &plan.detect_behavior;
    ensure!(matches!(plan.protocol.as_str(), "quic" | "kcp") && (1..=256).contains(&plan.sid.len())
            && (1..=2).contains(&plan.candidate_addrs.len()) && plan.assisted_addrs.len() <= 16
            && b.candidate_ports.len() <= 1 && matches!(b.mode, 0 | 2 | 4), UnsupportedStrategy);
    let first = plan.candidate_addrs[0];
    let last = *plan.candidate_addrs.last().unwrap();
    ensure!(local.into_iter().all(valid) && valid(first) && valid(last), UnsupportedStrategy);
    if b.mode == 0 {
        ensure!(bilateral(plan, local)
                && matches!(b.role.as_str(), "sender" | "receiver") && b.ttl <= 255
                && b.send_delay_ms <= 10000 && b.read_timeout_ms <= 20000
                && b.candidate_ports.is_empty() && b.send_random_ports == 0
                && b.listen_random_ports == 0, UnsupportedStrategy);
        return Ok(Role::Both([first, last]));
    }
    let own_delta = local[0].port().abs_diff(local[1].port());
    let remote_delta = first.port().abs_diff(last.port());
    let reachable = |delta| match b.mode {
        2 => delta == 0,
        4 => (1..=5).contains(&delta),
        _ => false,
    };
    match b.role.as_str() {
        "sender" if local[0].ip() == local[1].ip() && reachable(own_delta) && irregular(first, last) => {
            Ok(Role::Learn([*first.ip(), *last.ip()]))
        }
        "receiver" if irregular(local[0], local[1]) && first.ip() == last.ip() && reachable(remote_delta) => {
            // Only one destination. Never use a coordinator's arbitrary
            // ranges, random-port counts, auxiliary addresses or timings.
            let next = 2 * i32::from(last.port()) - i32::from(first.port());
            ensure!((1..=65535).contains(&next), UnsupportedStrategy);
            Ok(Role::Initiate(SocketAddrV4::new(*last.ip(), next as u16)))
        }
        _ => Err(UnsupportedStrategy.into()),
    }
}

fn context(plan: &Plan, key: &[u8]) -> Tag {
    let mut mac = Tag::new_from_slice(key).expect("valid HMAC key length");
    mac.update(b"rfrp/xtcp/learn-port/v1\0");
    mac.update(&plan.detect_behavior.mode.to_be_bytes());
    mac.update(plan.protocol.as_bytes());
    mac.update(&[0]);
    mac.update(plan.sid.as_bytes());
    mac
}

fn packet(context: &Tag, phase: u8, first: Nonce, second: Nonce) -> [u8; SIZE] {
    let mut wire = [0; SIZE];
    wire[0] = phase;
    wire[1..17].copy_from_slice(&first);
    wire[17..33].copy_from_slice(&second);
    let mut mac = context.clone();
    mac.update(&wire[..33]);
    wire[33..].copy_from_slice(&mac.finalize().into_bytes());
    wire
}

fn verify(context: &Tag, data: &[u8], phase: u8) -> Option<(Nonce, Nonce)> {
    if data.len() != SIZE || data[0] != phase { return None; }
    let mut mac = context.clone();
    mac.update(&data[..33]);
    mac.verify_slice(&data[33..]).ok()?;
    Some((data[1..17].try_into().ok()?, data[17..33].try_into().ok()?))
}

async fn initiate(socket: &UdpSocket, peer: SocketAddrV4, mac: &Tag) -> Result<SocketAddr> {
    let mut first = [0; 16];
    OsRng.fill_bytes(&mut first);
    let hello = packet(mac, HELLO, first, [0; 16]);
    let mut buf = [0; SIZE + 1];
    let mut reply = hello;
    let mut challenged = None;
    for _ in 0..ATTEMPTS {
        socket.send_to(&reply, peer).await?;
        let until = Instant::now() + INTERVAL;
        while Instant::now() < until {
            let Ok(result) = timeout_at(until, socket.recv_from(&mut buf)).await else { break };
            let (n, source) = result?;
            if source != SocketAddr::V4(peer) { continue; }
            if let Some(second) = challenged {
                if verify(mac, &buf[..n], ACCEPT) == Some((first, second)) { return Ok(source); }
                continue;
            }
            let Some((echo, second)) = verify(mac, &buf[..n], CHALLENGE) else { continue };
            if echo != first { continue; }
            challenged = Some(second);
            reply = packet(mac, CONFIRM, first, second);
            break;
        }
    }
    Err(Deadline.into())
}

async fn learn(socket: &UdpSocket, expected: [Ipv4Addr; 2], mac: &Tag) -> Result<SocketAddr> {
    let mut second = [0; 16];
    OsRng.fill_bytes(&mut second);
    let mut challenge = None;
    let mut replies = 0;
    let mut buf = [0; SIZE + 1];
    loop {
        let (len, source) = socket.recv_from(&mut buf).await?;
        let SocketAddr::V4(addr) = source else { continue };
        if !expected.contains(addr.ip()) || !nathole::usable(addr) { continue; }
        let data = &buf[..len];
        if let Some((peer, first)) = challenge {
            if source != peer { continue; }
            if verify(mac, data, CONFIRM) == Some((first, second)) {
                let accept = packet(mac, ACCEPT, first, second);
                socket.send_to(&accept, peer).await?;
                return Ok(peer);
            }
        }
        if replies >= ATTEMPTS { continue; }
        let Some((first, empty)) = verify(mac, data, HELLO) else { continue };
        if empty != [0; 16] { continue; }
        if *challenge.get_or_insert((source, first)) != (source, first) { continue; }
        socket.send_to(&packet(mac, CHALLENGE, first, second), source).await?;
        replies += 1;
    }
}

// A stock coordinator forwards only the two observations. Embed the
// authenticated greeting in the optional NatHoleSid nonce. Stock frpc
// echoes it unmodified. Only an exact STUN tuple can use that legacy reply.
const PREFIX: &str = "rfrp-learn-v1.";

fn directional(mac: &Tag, sender: bool) -> Tag {
    let mut bound = mac.clone();
    bound.update(&[0, u8::from(sender)]);
    bound
}

fn greeting(mac: &Tag, first: Nonce) -> String {
    format!("{PREFIX}{}", STANDARD.encode(packet(mac, HELLO, first, [0; 16])))
}

fn read_greeting(mac: &Tag, nonce: &str, transaction: &str) -> Option<Nonce> {
    let data = STANDARD.decode(nonce.strip_prefix(PREFIX)?).ok()?;
    let (first, empty) = verify(mac, &data, HELLO)?;
    (empty == [0; 16] && transaction == format!("{:032x}", u128::from_be_bytes(first))).then_some(first)
}

// Either end can be the reachable one. Both start from the exact STUN
// tuples and can act as the challenger. Never learn a new source from
// a legacy echo, an unsolicited CHALLENGE or a previous session.
async fn rendezvous(socket: &UdpSocket, plan: &Plan, peers: [SocketAddrV4; 2],
                    mac: &Tag, key: &[u8; 16]) -> Result<(SocketAddr, &'static str)> {
    let sender = plan.detect_behavior.role == "sender";
    let tx = directional(mac, sender);
    let rx = directional(mac, !sender);
    let mut first = [0; 16];
    let mut second = [0; 16];
    OsRng.fill_bytes(&mut first);
    OsRng.fill_bytes(&mut second);
    let transaction = format!("{:032x}", u128::from_be_bytes(first));
    let hello = v1::encode_nat_sid(serde_json::json!({
        "sid":plan.sid, "transaction_id":transaction, "nonce":greeting(&tx, first)
    }), key)?;
    let mut buf = [0; 1025];
    let mut selected = None;
    let mut incoming = None;
    let mut outgoing = None;
    let mut replies = 0;
    for _ in 0..ATTEMPTS {
        if let Some(target) = selected {
            if let Some(nonce) = outgoing {
                socket.send_to(&packet(&tx, CONFIRM, first, nonce), target).await?;
            } else if let Some(nonce) = incoming {
                socket.send_to(&packet(&tx, CHALLENGE, nonce, second), target).await?;
            }
        } else {
            let mut sent = false;
            for target in peers {
                sent |= socket.send_to(&hello, target).await.is_ok();
            }
            ensure!(sent, "no reachable XTCP observation");
        }
        let until = Instant::now() + INTERVAL;
        while Instant::now() < until {
            let Ok(result) = timeout_at(until, socket.recv_from(&mut buf)).await else { break };
            let (size, source) = result?;
            let SocketAddr::V4(addr) = source else { continue };
            if !nathole::usable(addr) || selected.is_some_and(|p| p != source)
                || !peers.iter().any(|p| p.ip() == addr.ip()) { continue; }
            let observed = peers.contains(&addr);
            let data = &mut buf[..size];
            if let Some(nonce) = incoming {
                if verify(&rx, data, CONFIRM) == Some((nonce, second)) {
                    socket.send_to(&packet(&tx, ACCEPT, nonce, second), source).await?;
                    return Ok((source, if observed { "observed" } else { "verified_source" }));
                }
            }
            if let Some(nonce) = outgoing {
                if verify(&rx, data, ACCEPT) == Some((first, nonce)) {
                    return Ok((source, "observed"));
                }
            }
            if replies >= ATTEMPTS { continue; }
            if let Some((echo, nonce)) = verify(&rx, data, CHALLENGE) {
                if !observed || echo != first || outgoing.is_some_and(|old| old != nonce) { continue; }
                selected = Some(source);
                outgoing = Some(nonce);
                socket.send_to(&packet(&tx, CONFIRM, first, nonce), source).await?;
                replies += 1;
                continue;
            }
            let Ok(mut msg) = v1::decode_nat_sid(data, key) else { continue };
            if msg["sid"].as_str() != Some(plan.sid.as_str()) { continue; }
            let Some(tid) = msg["transaction_id"].as_str() else { continue };
            if msg["response"] == true {
                if observed && selected.is_none() && sender && tid == transaction {
                    return Ok((source, "observed"));
                }
                continue;
            }
            if msg.get("response").is_some_and(|r| r != false) { continue; }
            let nonce = msg["nonce"].as_str().unwrap_or_default();
            if nonce.starts_with(PREFIX) {
                let Some(remote) = read_greeting(&rx, nonce, tid) else { continue };
                if incoming.is_some_and(|old| old != remote) { continue; }
                selected = Some(source);
                incoming = Some(remote);
                socket.send_to(&packet(&tx, CHALLENGE, remote, second), source).await?;
                replies += 1;
            } else if observed && selected.is_none() && !sender && (16..=64).contains(&tid.len())
                && tid.bytes().all(|v| v.is_ascii_hexdigit()) {
                msg["response"] = true.into();
                socket.send_to(&v1::encode_nat_sid(msg, key)?, source).await?;
                return Ok((source, "observed"));
            }
        }
    }
    Err(Deadline.into())
}

pub(super) async fn exchange(socket: &UdpSocket, plan: &Plan, key: &[u8],
                             mapped: [SocketAddrV4; 2]) -> Result<(SocketAddr, &'static str)> {
    ensure!(key.len() >= 16, "XTCP peer verification requires a configured key");
    let role = role(plan, mapped)?;
    let mac = context(plan, key);
    timeout(WAIT, async {
        match role {
            Role::Initiate(peer) => {
                let source = if plan.detect_behavior.mode == 2 { "observed" } else { "predicted" };
                Ok((initiate(socket, peer, &mac).await?, source))
            }
            Role::Learn(ips) => Ok((learn(socket, ips, &mac).await?, "verified_source")),
            Role::Both(peers) => rendezvous(socket, plan, peers, &mac, &v1::stream_key(key)).await,
        }
    }).await.map_err(|_| Deadline)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(mode: u32, role: &str, ports: [u16; 2]) -> Plan {
        serde_json::from_value(json!({
            "sid":"session", "protocol":"quic",
            "candidate_addrs":ports.map(|p| format!("192.0.2.1:{p}")),
            "detect_behavior":{"role":role, "mode":mode, "send_random_ports":1000, "listen_random_ports":256},
        })).unwrap()
    }

    #[test]
    fn port_policy_checks_both_observations_and_derives_only_one_destination() {
        let local = [5000, 5034].map(|p| SocketAddrV4::new(Ipv4Addr::new(192,0,2,2), p));
        for (mode, ports, expected) in [(2,[5010,5010],5010), (4,[3000,3004],3008), (4,[5010,5005],5000)] {
            let p = plan(mode, "receiver", ports);
            let Role::Initiate(peer) = role(&p, local).unwrap() else { panic!() };
            assert_eq!(peer.port(), expected);
            assert!(matches!(role(&plan(mode, "sender", [7000,7088]),
                ports.map(|port| SocketAddrV4::new(*local[0].ip(), port))), Ok(Role::Learn(_))));
        }
        for ports in [[1,1], [2,1], [65530,65535], [3000,3006]] {
            assert!(role(&plan(4, "receiver", ports), local).is_err());
        }
        let mut p = plan(2, "receiver", [4000,4000]);
        p.candidate_addrs[1].set_ip(Ipv4Addr::new(192,0,2,3));
        assert!(role(&p, local).is_err());
        assert!(role(&plan(2, "sender", [7000,7031]), local).is_err());
    }

    #[test]
    fn xtcp_learning_checks_egress_separately_from_port_steps() {
        let local = [5000, 5017].map(|p| SocketAddrV4::new(Ipv4Addr::new(192,0,2,2), p));
        let mut p = plan(0, "receiver", [4000, 4000]);
        p.candidate_addrs[1].set_ip(Ipv4Addr::new(192,0,2,3));
        assert!(role(&p, local).is_err());
        p.detect_behavior.send_random_ports = 0;
        p.detect_behavior.listen_random_ports = 0;
        assert!(matches!(role(&p, local), Ok(Role::Both(_))));
        assert!(role(&p, [local[0]; 2]).is_err());
        p.rfrp_candidate_kind = Some(CandidateKind::Listeners);
        assert!(role(&p, local).is_err());
        p.rfrp_candidate_kind = None;
        p.detect_behavior.mode = 2;
        assert!(role(&p, local).is_err());
        p.detect_behavior.role = "sender".into();
        let Role::Learn(ips) = role(&p, [local[0]; 2]).unwrap() else { panic!() };
        assert_ne!(ips[0], ips[1]);
        p.candidate_addrs[1].set_ip(Ipv4Addr::LOCALHOST);
        assert!(role(&p, [local[0]; 2]).is_err());
    }

    #[tokio::test]
    async fn xtcp_bilateral_learning_rejects_reflection_and_wrong_tuple() {
        timeout(Duration::from_secs(2), async {
            let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let listener = bind().await.unwrap();
            let observed = bind().await.unwrap();
            let other = bind().await.unwrap();
            let remote = bind().await.unwrap();
            let target = listener.local_addr().unwrap();
            let observed_addr = |s: &UdpSocket| match s.local_addr().unwrap() {
                SocketAddr::V4(a) => a, _ => unreachable!(),
            };
            let peers = [observed_addr(&observed), observed_addr(&other)];
            let p = plan(0, "sender", [4000, 4028]);
            let mac = context(&p, &[7; 32]);
            let rx = directional(&mac, false);
            let key = v1::stream_key(&[7; 32]);
            let wait = rendezvous(&listener, &p, peers, &mac, &key);
            tokio::pin!(wait);
            let mut buf = [0; 1025];
            let n = tokio::select! {
                _ = &mut wait => panic!("accepted before a reply"),
                data = observed.recv(&mut buf) => data.unwrap(),
            };
            remote.send_to(&buf[..n], target).await.unwrap();
            let mut hello = v1::decode_nat_sid(&mut buf[..n], &key).unwrap();
            hello["response"] = true.into();
            remote.send_to(&v1::encode_nat_sid(hello, &key).unwrap(), target).await.unwrap();
            assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
            assert!(remote.try_recv(&mut buf).is_err());
            let nonce = [3;16];
            let hello = serde_json::json!({"sid":p.sid, "nonce":greeting(&rx, nonce),
                "transaction_id":format!("{:032x}", u128::from_be_bytes(nonce))});
            remote.send_to(&v1::encode_nat_sid(hello, &key).unwrap(), target).await.unwrap();
            let n = tokio::select! {
                _ = &mut wait => panic!("accepted without returned challenge"),
                data = remote.recv(&mut buf) => data.unwrap(),
            };
            let (first, second) = verify(&directional(&mac, true), &buf[..n], CHALLENGE).unwrap();
            assert_eq!(first, nonce);
            let answer = packet(&rx, CONFIRM, first, second);
            other.send_to(&answer, target).await.unwrap();
            remote.send_to(&packet(&rx, CONFIRM, first, [0;16]), target).await.unwrap();
            assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
            remote.send_to(&answer, target).await.unwrap();
            assert_eq!(wait.await.unwrap(), (remote.local_addr().unwrap(), "verified_source"));
        }).await.unwrap();
    }

    #[test]
    fn tags_bind_session_transport_phase_and_mode() {
        let mut p = plan(2, "sender", [4000,4100]);
        let tag = context(&p, &[7;32]);
        let wire = packet(&tag, HELLO, [3;16], [0;16]);
        assert!(verify(&tag, &wire, HELLO).is_some());
        assert!(verify(&tag, &wire, CONFIRM).is_none());
        assert!(verify(&tag, &wire[1..], HELLO).is_none());
        assert!(verify(&context(&p, &[8;32]), &wire, HELLO).is_none());
        let mut modified = wire;
        modified[8] ^= 1;
        assert!(verify(&tag, &modified, HELLO).is_none());
        p.protocol = "kcp".into();
        assert!(verify(&context(&p, &[7;32]), &wire, HELLO).is_none());
        p.protocol = "quic".into();
        p.detect_behavior.mode = 4;
        assert!(verify(&context(&p, &[7;32]), &wire, HELLO).is_none());
        p.detect_behavior.mode = 2;
        p.sid = "another-session".into();
        assert!(verify(&context(&p, &[7;32]), &wire, HELLO).is_none());
    }

    #[tokio::test]
    async fn return_path_rejects_replay_and_a_different_source_port() {
        timeout(Duration::from_secs(2), async {
            let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let listener = bind().await.unwrap();
            let peer = bind().await.unwrap();
            let other = bind().await.unwrap();
            let target = listener.local_addr().unwrap();
            let tag = context(&plan(2, "sender", [4100,4200]), &[9;32]);
            let wait = learn(&listener, [Ipv4Addr::LOCALHOST; 2], &tag);
            tokio::pin!(wait);
            let first = [3;16];
            let hello = packet(&tag, HELLO, first, [0;16]);
            peer.send_to(&hello, target).await.unwrap();
            let mut buf = [0;SIZE];
            tokio::select! {
                _ = &mut wait => panic!("accepted without challenge"),
                challenge = peer.recv(&mut buf) => assert_eq!(challenge.unwrap(), SIZE),
            }
            let (echo, second) = verify(&tag, &buf, CHALLENGE).unwrap();
            assert_eq!(echo, first);
            let confirm = packet(&tag, CONFIRM, first, second);
            other.send_to(&confirm, target).await.unwrap();
            peer.send_to(&packet(&tag, CONFIRM, first, [1;16]), target).await.unwrap();
            assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
            peer.send_to(&confirm, target).await.unwrap();
            assert_eq!(wait.await.unwrap(), peer.local_addr().unwrap());
            assert_eq!(peer.recv(&mut buf).await.unwrap(), SIZE);
            assert_eq!(verify(&tag, &buf, ACCEPT), Some((first,second)));
        }).await.unwrap();
    }
}
