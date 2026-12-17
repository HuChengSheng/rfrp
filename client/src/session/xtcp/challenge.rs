//! Opt-in sender for stock frpc receivers with changing UDP ports.
//! A receiver sends NatHoleSid first. Only its observed source may be
//! challenged, and a fresh transaction must come back on the same tuple.
use super::{id, nathole, v1, CandidateKind, Plan, UnsupportedStrategy};
use anyhow::{ensure, Result};
use serde_json::json;
use std::{fmt, net::{Ipv4Addr, SocketAddr, SocketAddrV4}, time::Duration};
use tokio::{net::UdpSocket, time::{timeout, Instant}};

const WAIT: Duration = Duration::from_secs(5);
const MAX_PACKETS: usize = 512;

#[derive(Debug)]
pub(super) struct Deadline;

impl fmt::Display for Deadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("XTCP peer did not complete the NatHoleSid challenge")
    }
}

impl std::error::Error for Deadline {}

// Stock frps assigns mode 0 when both primary pairs are irregular. Only
// the sender can require a fresh reply from a stock frpc receiver.
pub(super) fn bilateral(plan: &Plan, local: [SocketAddrV4; 2]) -> bool {
    plan.detect_behavior.role == "sender" && plan.candidate_addrs.len() == 2
        && matches!(plan.rfrp_candidate_kind, None | Some(CandidateKind::Observed))
        && plan.bilateral(local)
}

fn expected_ips(plan: &Plan, local: [SocketAddrV4; 2]) -> Result<[Ipv4Addr; 2]> {
    let b = &plan.detect_behavior;
    let [a, z] = plan.candidate_addrs.as_slice() else { return Err(UnsupportedStrategy.into()) };
    let usable = |addr: SocketAddrV4| nathole::usable(addr) && !addr.ip().is_link_local() && !addr.ip().is_loopback();
    let step = local[0].port().abs_diff(local[1].port());
    let supported = if b.mode == 0 {
        bilateral(plan, local) && b.send_random_ports == 0 && b.read_timeout_ms <= 20000
            && b.send_delay_ms <= 10000
    } else {
        local[0].ip() == local[1].ip() && matches!((b.mode, step), (2, 0) | (4, 1..=5))
            && b.send_delay_ms <= 3000 && matches!(b.send_random_ports, 0 | 1000)
    };
    ensure!(matches!(plan.protocol.as_str(), "quic" | "kcp") && (1..=256).contains(&plan.sid.len())
            && b.role == "sender" && b.candidate_ports.is_empty() && b.listen_random_ports == 0
            && plan.assisted_addrs.len() <= 16 && b.ttl == 0 && b.read_timeout_ms <= 40000
            && supported && local.into_iter().all(usable)
            && usable(*a) && usable(*z) && frp_wire::xtcp::irregular(*a, *z),
            UnsupportedStrategy);
    Ok([*a.ip(), *z.ip()])
}

async fn confirm(socket: &UdpSocket, ips: [Ipv4Addr; 2], sid: &str, key: &[u8; 16],
                 send_at: Instant, observed: &[SocketAddrV4]) -> Result<(SocketAddr, &'static str)> {
    let mut buf = [0; 1025];
    let mut peer = None;
    let mut pending = None;
    for _ in 0..MAX_PACKETS {
        let (len, source) = if pending.is_none() && (peer.is_some() || !observed.is_empty()) {
            // Drain other announcements during the stagger. Leaving the
            // socket queue full can drop the reply to the actual challenge.
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(send_at) => {
                    let challenge = id();
                    let packet = v1::encode_nat_sid(json!({"sid":sid, "transaction_id":challenge}), key)?;
                    if let Some(target) = peer {
                        socket.send_to(&packet, target).await?;
                    } else {
                        // No incoming request. Preserve regular mode 0 for
                        // a strict NAT that needs an outbound packet first.
                        let mut sent = false;
                        for target in observed {
                            sent |= socket.send_to(&packet, target).await.is_ok();
                        }
                        ensure!(sent, "no reachable XTCP candidate");
                    }
                    pending = Some(challenge);
                    continue;
                }
                received = socket.recv_from(&mut buf) => received?,
            }
        } else {
            socket.recv_from(&mut buf).await?
        };
        let SocketAddr::V4(addr) = source else { continue };
        // Both STUN exits may announce. Once selected, only the original
        // tuple can answer, even if the other IP is also in this plan.
        if !ips.contains(addr.ip()) || !nathole::usable(addr) || peer.is_some_and(|p| source != p) {
            continue;
        }
        let Ok(msg) = v1::decode_nat_sid(&mut buf[..len], key) else { continue };
        if msg["sid"].as_str() != Some(sid) { continue; }
        let Some(transaction) = msg["transaction_id"].as_str() else { continue };
        if let Some(challenge) = &pending {
            if msg["response"] == true && transaction == challenge {
                if peer.is_some() {
                    return Ok((source, "frp_challenge"));
                }
                if observed.contains(&addr) {
                    return Ok((source, "observed"));
                }
            }
        } else if msg.get("response").is_none_or(|v| v == false)
            && (16..=64).contains(&transaction.len()) && transaction.bytes().all(|v| v.is_ascii_hexdigit()) {
            // Do not reflect the request. A stock receiver echoes our
            // transaction ID with response=true and then starts the transport.
            peer = Some(source);
        }
    }
    Err(Deadline.into())
}

pub(super) async fn exchange(socket: &UdpSocket, plan: &Plan, secret: &[u8],
                             mapped: [SocketAddrV4; 2]) -> Result<(SocketAddr, &'static str)> {
    ensure!(secret.len() >= 16, "XTCP peer challenge requires a configured key");
    let ips = expected_ips(plan, mapped)?;
    let key = v1::stream_key(secret);
    // A stock receiver finishes its initial sends before it starts
    // collecting replies from its listeners. An early answer can be
    // discarded. Only the sender delay is honored, never target counts.
    let mode_zero = plan.detect_behavior.mode == 0;
    let observed = if mode_zero { plan.candidate_addrs.as_slice() } else { &[] };
    // frps already staggered the two plans when delay is zero. Allow
    // queued announcements to be read before sending to observed ports.
    let delay = Duration::from_millis(plan.detect_behavior.send_delay_ms.max(if mode_zero { 50 } else { 0 }));
    timeout(delay + WAIT, confirm(socket, ips, &plan.sid, &key, Instant::now() + delay, observed))
        .await.map_err(|_| Deadline)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xtcp_challenge_requires_sender_and_matching_observations() {
        let local = |p| [5100, p].map(|port| SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port));
        let mut p: Plan = serde_json::from_value(json!({
            "protocol":"quic", "sid":"session", "candidate_addrs":["192.0.2.2:6000","192.0.2.2:6020"],
            "detect_behavior":{"mode":2, "role":"sender","send_random_ports":1000,"read_timeout":35000}
        })).unwrap();
        let first = Ipv4Addr::new(192, 0, 2, 2);
        let second = Ipv4Addr::new(192, 0, 2, 3);
        assert_eq!(expected_ips(&p, local(5100)).unwrap(), [first; 2]);
        assert!(expected_ips(&p, local(5101)).is_err());
        p.detect_behavior.mode = 4;
        assert!(expected_ips(&p, local(5095)).is_ok());
        assert!(expected_ips(&p, local(5106)).is_err());
        p.detect_behavior.role = "receiver".into();
        assert!(expected_ips(&p, local(5101)).is_err());
        p.detect_behavior.role = "sender".into();
        p.candidate_addrs[1].set_port(6005);
        assert!(expected_ips(&p, local(5101)).is_err());
        p.candidate_addrs[1].set_ip(second);
        for port in [6000, 6001, 6020] {
            p.candidate_addrs[1].set_port(port);
            assert_eq!(expected_ips(&p, local(5101)).unwrap(), [first, second]);
        }
        p.candidate_addrs[1].set_ip(Ipv4Addr::LOCALHOST);
        assert!(expected_ips(&p, local(5101)).is_err());
        p.candidate_addrs[1].set_ip(second);
        p.candidate_addrs.push(SocketAddrV4::new(second, 6030));
        assert!(expected_ips(&p, local(5101)).is_err());
    }

    #[tokio::test]
    async fn xtcp_challenge_mode_zero_only_trusts_observed_replies_without_a_request() {
        timeout(Duration::from_secs(2), async {
            let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let listener = bind().await.unwrap();
            let peer = bind().await.unwrap();
            let other = bind().await.unwrap();
            let target = listener.local_addr().unwrap();
            let SocketAddr::V4(addr) = peer.local_addr().unwrap() else { unreachable!() };
            let key = v1::stream_key(b"challenge-test-secret");
            let observed = [addr];
            let wait = confirm(&listener, [Ipv4Addr::LOCALHOST; 2], "current", &key, Instant::now(), &observed);
            tokio::pin!(wait);
            let mut buf = [0;1025];
            let n = tokio::select! {
                _ = &mut wait => panic!("accepted before reply"),
                result = peer.recv(&mut buf) => result.unwrap(),
            };
            let mut challenge = v1::decode_nat_sid(&mut buf[..n], &key).unwrap();
            challenge["response"] = true.into();
            let answer = v1::encode_nat_sid(challenge, &key).unwrap();
            other.send_to(&answer, target).await.unwrap();
            assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
            peer.send_to(&answer, target).await.unwrap();
            assert_eq!(wait.await.unwrap(), (SocketAddr::V4(addr), "observed"));
        }).await.unwrap();
    }

    #[test]
    fn xtcp_challenge_mode_zero_requires_two_irregular_pairs_and_sender() {
        let local = [5000, 5020].map(|p| SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), p));
        let mut p: Plan = serde_json::from_value(json!({
            "protocol":"kcp", "sid":"session", "candidate_addrs":["192.0.2.2:6000","192.0.2.2:6020"],
            "detect_behavior":{"mode":0, "role":"sender","read_timeout":5000}
        })).unwrap();
        assert!(expected_ips(&p, local).is_ok());
        assert!(!bilateral(&p, [local[0]; 2]));
        p.detect_behavior.send_random_ports = 1000;
        assert!(expected_ips(&p, local).is_err());
        p.detect_behavior.send_random_ports = 0;
        p.detect_behavior.role = "receiver".into();
        assert!(!bilateral(&p, local));
        p.detect_behavior.role = "sender".into();
        p.rfrp_candidate_kind = Some(CandidateKind::Listeners);
        assert!(!bilateral(&p, local));
        p.rfrp_candidate_kind = Some(CandidateKind::Observed);
        p.candidate_addrs[1].set_port(6001);
        assert!(!bilateral(&p, local));
        p.candidate_addrs[1].set_ip(Ipv4Addr::new(192, 0, 2, 3));
        assert!(expected_ips(&p, local).is_ok());
    }

    #[tokio::test]
    async fn xtcp_challenge_requires_a_fresh_reply_from_the_original_tuple() {
        timeout(Duration::from_secs(2), async {
            let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
            let listener = bind().await.unwrap();
            let peer = bind().await.unwrap();
            let other = bind().await.unwrap();
            let target = listener.local_addr().unwrap();
            let key = v1::stream_key(b"challenge-test-secret");
            let send_at = Instant::now() + Duration::from_millis(60);
            let alternate = Ipv4Addr::new(127, 0, 0, 2);
            let alternate_socket = UdpSocket::bind((alternate, peer.local_addr().unwrap().port())).await.unwrap();
            let outside = UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 3), 0)).await.unwrap();
            let wait = confirm(&listener, [alternate, Ipv4Addr::LOCALHOST], "new", &key, send_at, &[]);
            tokio::pin!(wait);
            let send = |sid: &str, tx: &str, response: bool| v1::encode_nat_sid(
                json!({"sid":sid,"transaction_id":tx,"response":response}), &key).unwrap();
            let old = id();
            for packet in [send("old", &old, false), send("new", &old, true), send("new", "", false), vec![0;64]] {
                other.send_to(&packet, target).await.unwrap();
            }
            let request = send("new", &old, false);
            outside.send_to(&request, target).await.unwrap();
            peer.send_to(&request, target).await.unwrap();
            let mut buf = [0;1025];
            let n = tokio::select! {
                _ = &mut wait => panic!("accepted before reply"),
                result = peer.recv(&mut buf) => result.unwrap(),
            };
            let challenge = v1::decode_nat_sid(&mut buf[..n], &key).unwrap();
            assert!(Instant::now() >= send_at);
            let fresh = challenge["transaction_id"].as_str().unwrap();
            assert_ne!(fresh, old);
            let answer = send("new", fresh, true);
            alternate_socket.send_to(&answer, target).await.unwrap();
            other.send_to(&answer, target).await.unwrap();
            for packet in [request, send("new", &old, true), send("old", fresh, true)] {
                peer.send_to(&packet, target).await.unwrap();
            }
            assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
            assert!(peer.try_recv(&mut buf).is_err() && other.try_recv(&mut buf).is_err());
            assert!(outside.try_recv(&mut buf).is_err() && alternate_socket.try_recv(&mut buf).is_err());
            peer.send_to(&answer, target).await.unwrap();
            assert_eq!(wait.await.unwrap(), (peer.local_addr().unwrap(), "frp_challenge"));
        }).await.unwrap();
    }
}
