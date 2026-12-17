//! Offer a small set of actual STUN observations to the other endpoint.
//! The gateway cannot expand the local socket budget or supply a port range.
use super::*;
use frp_wire::xtcp::{LAN_STAGGER_MS, LAN_WAIT_MS};

fn targets(plan: &Plan, local: [SocketAddrV4; 2]) -> Result<Vec<SocketAddrV4>> {
    let b = &plan.detect_behavior;
    let peers = &plan.candidate_addrs;
    ensure!(matches!(plan.protocol.as_str(), "kcp" | "quic") && (1..=256).contains(&plan.sid.len())
            && matches!(b.mode, 0 | 2 | 4) && b.ttl <= 255 && b.send_delay_ms <= 10000
            && b.read_timeout_ms <= 40000 && b.candidate_ports.len() <= 1
            && plan.assisted_addrs.len() <= 16
            && (1..=2 + nathole::EXTRA_LIMIT).contains(&peers.len()), UnsupportedStrategy);
    let valid = |p: SocketAddrV4| nathole::usable(p) && !p.ip().is_link_local() && !p.ip().is_loopback();
    ensure!(local.into_iter().all(valid) && peers.iter().copied().all(valid), UnsupportedStrategy);
    let local_split = local[0].ip() != local[1].ip();
    let peer_split = peers.iter().any(|p| p.ip() != peers[0].ip());
    // For a split egress never interpolate across addresses. Mode 0
    // can use both sets verbatim. In modes 2/4 only the receiver can
    // have a split egress, and only a stable-IP peer can be predicted.
    if peers.len() > 2 {
        ensure!(frp_wire::xtcp::valid_listener_set(peers), UnsupportedStrategy);
    }
    if b.mode != 0 && (local_split || peer_split) {
        ensure!((local_split && !peer_split && b.role == "receiver")
                || (peer_split && !local_split && b.role == "sender"), UnsupportedStrategy);
    }
    if b.mode == 0 {
        ensure!(plan.bilateral(local) && matches!(b.role.as_str(), "sender" | "receiver")
                && b.send_random_ports == 0 && b.listen_random_ports == 0
                && b.candidate_ports.is_empty() && b.read_timeout_ms <= 20000
                && peers.iter().enumerate().all(|(i, p)| !peers[..i].contains(p)), UnsupportedStrategy);
        return Ok(peers.clone());
    }
    let reachable = |delta| if b.mode == 2 { delta == 0 } else { (1..=5).contains(&delta) };
    let own = local[0].port().abs_diff(local[1].port());
    let first = peers[0];
    let last = *peers.last().unwrap();
    match b.role.as_str() {
        "sender" if reachable(own) && peers.len() >= 2 => {
            ensure!((peer_split || first.port().abs_diff(peers[1].port()) > 5)
                    && peers.iter().enumerate().all(|(i, p)| !peers[..i].contains(p)), UnsupportedStrategy);
            Ok(peers.clone())
        }
        "receiver" if (local_split || own > 5) && peers.len() <= 2 && reachable(first.port().abs_diff(last.port())) => {
            let port = 2 * i32::from(last.port()) - i32::from(first.port());
            ensure!((1..=65535).contains(&port), UnsupportedStrategy);
            Ok(vec![SocketAddrV4::new(*last.ip(), port as u16)])
        }
        _ => Err(UnsupportedStrategy.into()),
    }
}

// A default endpoint has only its original STUN socket. Keep the v0.72.0
// roles, but never turn a gateway's random counts into sends or listeners.
// The sender can also use the exact mappings advertised by an opted-in
// multi-listener receiver. No new local sockets are needed on that side.
fn single_targets(plan: &Plan, local: [SocketAddrV4; 2]) -> Result<Vec<SocketAddrV4>> {
    let b = &plan.detect_behavior;
    ensure!(matches!(b.mode, 2 | 4) && b.send_delay_ms <= 3000, UnsupportedStrategy);
    let peers = targets(plan, local)?;
    match b.role.as_str() {
        "sender" => ensure!(b.ttl == 0 && b.listen_random_ports == 0
            && matches!(b.send_random_ports, 0 | 1000) && b.candidate_ports.is_empty(), UnsupportedStrategy),
        "receiver" => {
            ensure!(b.send_delay_ms == 0 && b.send_random_ports == 0
                && matches!(b.listen_random_ports, 0 | 256) && matches!(b.ttl, 0 | 4 | 7), UnsupportedStrategy);
            match (b.mode, b.candidate_ports.as_slice()) {
                (2, []) => {}
                (4, [range]) => {
                    let [_, last] = plan.candidate_addrs.as_slice() else { return Err(UnsupportedStrategy.into()) };
                    let last = last.port();
                    let next = peers[0].port();
                    // Stock frps offers the last mapping +/- 2. rfrps
                    // supplies the single predicted next mapping instead.
                    ensure!((range.from == last.saturating_sub(2).max(1)
                            && range.to == last.saturating_add(2))
                        || (range.from == next && range.to == next), UnsupportedStrategy);
                }
                _ => return Err(UnsupportedStrategy.into()),
            }
        }
        _ => return Err(UnsupportedStrategy.into()),
    }
    Ok(peers)
}

pub(super) async fn single(discovery: &nathole::Discovery, plan: &Plan, secret: &str, prefer_lan: bool, step_enabled: bool)
    -> Result<(SocketAddr, Option<&'static str>, Option<ListenerSide>)> {
    let candidates = single_targets(plan, discovery.mapped);
    let b = &plan.detect_behavior;
    let key = v1::stream_key(secret.as_bytes());
    let sockets = [&discovery.socket];
    let start = tokio::time::Instant::now();
    if prefer_lan {
        let local = Behavior {
            mode: 0, role: b.role.clone(), ttl: 0, send_delay_ms: b.send_delay_ms.min(250),
            read_timeout_ms: b.read_timeout_ms.min(5000), candidate_ports: vec![],
            send_random_ports: 0, listen_random_ports: 0,
        };
        // A filtered interface or an overlapping private subnet can make
        // every LAN address unreachable. Give the LAN both roles' initial
        // stagger plus a response window. With no validated WAN alternative,
        // retain the full LAN timeout and never widen the selected addresses.
        let lan = super::exchange(&sockets, &plan.sid, &key, &plan.assisted_addrs, &[], &local);
        if candidates.is_err() {
            return lan.await.map(|(peer, _)| (peer, Some("assisted"), None));
        }
        // frps v0.72.0 holds the sender's plan for one extra second.
        // Its receiver plan carries a 256-listener hint, unlike rfrps.
        let wait_ms = LAN_WAIT_MS + if b.role == "receiver" && b.listen_random_ports == 256 { 1000 } else { 0 };
        if let Ok(Ok((peer, _))) = timeout(Duration::from_millis(wait_ms), lan).await {
            return Ok((peer, Some("assisted"), None));
        }
    }
    let mut candidates = candidates?;
    // A stock frps selects mode 2 or 4 for one stable/small mapping
    // and one large step. Keep its validated role, deadlines and socket.
    let step = if step_enabled && b.role == "sender" && !prefer_lan
        && (b.mode == 2 || frp_wire::xtcp::regular_next(&discovery.mapped).is_some())
    {
        plan.step_target()
    } else { None };
    if let Some(peer) = step {
        candidates = vec![peer];
    }
    let delay = if prefer_lan && b.role == "sender" {
        // Preserve the coordinator's original start time. Allow the receiver
        // to leave the LAN phase and open its mapping before a short send.
        b.send_delay_ms.saturating_sub(start.elapsed().as_millis() as u64).max(LAN_STAGGER_MS)
    } else { b.send_delay_ms };
    let behavior = Behavior {
        mode: b.mode, role: b.role.clone(), ttl: 0, send_delay_ms: delay,
        read_timeout_ms: 5500 - b.send_delay_ms, candidate_ports: vec![],
        send_random_ports: 0, listen_random_ports: 0,
    };
    // Stock frpc applies the sender delay to LAN and WAN together. Its
    // LAN request may arrive after we start opening the external mapping.
    // Keep listening on the same socket for the exact checked LAN sources,
    // without sending another LAN request or extending the deadline.
    let late_lan = if prefer_lan && b.role == "receiver" {
        plan.assisted_addrs.as_slice()
    } else { &[] };
    let (peer, _) = tokio::time::timeout_at(start + Duration::from_millis(5500),
        super::exchange(&sockets, &plan.sid, &key, &candidates, late_lan, &behavior))
        .await.context("XTCP peer discovery timed out")??;
    if matches!(peer, SocketAddr::V4(addr) if late_lan.contains(&addr) && !candidates.contains(&addr)) {
        return Ok((peer, Some("assisted"), None));
    }
    if step.is_some() { return Ok((peer, Some("predicted_step"), None)); }
    let extra = candidates.iter().skip(2).any(|&p| peer == SocketAddr::V4(p));
    let source = if b.mode == 4 && b.role == "receiver" { "predicted" } else { "observed" };
    Ok((peer, Some(source), extra.then_some(ListenerSide::Peer)))
}

// The negotiated index is relative to the extra bindings, not to the
// two primary STUN observations. An invalid index must never widen I/O.
fn paired_target(plan: &Plan, slot: usize, local_step: bool, local_extras: usize)
    -> Result<(SocketAddrV4, ListenerSide)>
{
    ensure!(slot < nathole::EXTRA_LIMIT && plan.detect_behavior.mode == 0
            && plan.assisted_addrs.is_empty(), UnsupportedStrategy);
    plan.endpoints()?;
    match plan.rfrp_candidate_kind {
        Some(CandidateKind::Step) if !local_step && slot < local_extras => {
            let target = plan.step_target().ok_or(UnsupportedStrategy)?;
            Ok((target, ListenerSide::Local))
        }
        Some(CandidateKind::Listeners) if local_step && local_extras == 0 => {
            ensure!(frp_wire::xtcp::valid_listener_set(&plan.candidate_addrs), UnsupportedStrategy);
            let target = *plan.candidate_addrs.get(slot + 2).ok_or(UnsupportedStrategy)?;
            Ok((target, ListenerSide::Peer))
        }
        _ => Err(UnsupportedStrategy.into()),
    }
}

pub(super) async fn paired(discovery: &mut nathole::Discovery, plan: &Plan,
                            options: Option<&NatTraversal>, secret: &str, slot: usize)
    -> Result<(SocketAddr, ListenerSide)>
{
    let options = options.ok_or(UnsupportedStrategy)?;
    let local_step = discovery.confirmed_third.is_some();
    ensure!(if local_step { options.rfrp_stun_third.is_some() } else { options.rfrp_multi_listen },
            UnsupportedStrategy);
    let (target, side) = paired_target(plan, slot, local_step, discovery.extra.len())?;
    if !local_step {
        discovery.socket = discovery.extra.swap_remove(slot).socket;
    }
    discovery.extra.clear();
    let key = v1::stream_key(secret.as_bytes());
    let (peer, _) = super::exchange(&[&discovery.socket], &plan.sid, &key, &[target], &[],
                                    &plan.detect_behavior).await?;
    Ok((peer, side))
}

pub(super) async fn exchange(
    discovery: &mut nathole::Discovery, plan: &Plan, secret: &str,
) -> Result<(SocketAddr, Option<ListenerSide>)> {
    let candidates = targets(plan, discovery.mapped)?;
    let b = &plan.detect_behavior;
    let behavior = Behavior {
        mode: b.mode, role: b.role.clone(), ttl: 0, send_delay_ms: b.send_delay_ms.min(250),
        read_timeout_ms: 5500, candidate_ports: vec![], send_random_ports: 0, listen_random_ports: 0,
    };
    let mut sockets = vec![&discovery.socket];
    // At most five local sockets and six remote observations. An answer
    // selects both the receiving socket and the original remote tuple.
    if b.mode == 0 || b.role == "receiver" {
        sockets.extend(discovery.extra.iter().map(|e| &e.socket));
    }
    let key = v1::stream_key(secret.as_bytes());
    let (peer, index) = super::exchange(&sockets, &plan.sid, &key, &candidates, &[], &behavior).await?;
    let peer_extra = matches!(plan.rfrp_candidate_kind, None | Some(CandidateKind::Listeners))
        && candidates.iter().skip(2).any(|&addr| peer == SocketAddr::V4(addr));
    let side = match (index > 0, peer_extra) {
        (true, true) => Some(ListenerSide::Both),
        (true, false) => Some(ListenerSide::Local),
        (false, true) => Some(ListenerSide::Peer),
        (false, false) => None,
    };
    if index > 0 {
        discovery.socket = discovery.extra.swap_remove(index - 1).socket;
    }
    discovery.extra.clear();
    Ok((peer, side))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xtcp_paired_target_rejects_stale_slots_and_unmarked_lists() {
        let mut plan: Plan = serde_json::from_value(json!({
            "sid":"example","protocol":"quic","detect_behavior":{"mode":0,"role":"sender"},
            "candidate_addrs":["192.0.2.1:6000","192.0.2.1:6017","192.0.2.1:6034"]
        })).unwrap();
        assert!(paired_target(&plan,0,true,0).is_err());
        plan.rfrp_candidate_kind = Some(CandidateKind::Listeners);
        assert_eq!(paired_target(&plan,0,true,0).unwrap().0.port(),6034);
        assert!(paired_target(&plan,1,true,0).is_err());
        assert!(paired_target(&plan,usize::MAX,true,0).is_err());
        assert!(paired_target(&plan,0,false,1).is_err());
        plan.rfrp_candidate_kind = Some(CandidateKind::Step);
        assert_eq!(paired_target(&plan,0,false,1).unwrap().0.port(),6051);
        assert!(paired_target(&plan,1,false,1).is_err());
        assert!(paired_target(&plan,0,true,0).is_err());
        plan.detect_behavior.send_random_ports = 1;
        assert!(paired_target(&plan,0,false,1).is_err());
        plan.detect_behavior.send_random_ports = 0;
        plan.candidate_addrs[2].set_port(6033);
        assert!(paired_target(&plan,0,false,1).is_err());
    }

    #[test]
    fn xtcp_single_checks_roles_observations_and_ignores_random_budgets() {
        let plan = |mode, role: &str, ports: &[u16]| serde_json::from_value::<Plan>(json!({
            "sid":"session", "protocol":"kcp", "candidate_addrs":ports.iter()
                .map(|p| format!("192.0.2.3:{p}")).collect::<Vec<_>>(),
            "detect_behavior":{"mode":mode, "role":role,"read_timeout":38000}
        })).unwrap();
        let local = |p| [5000,p].map(|port| SocketAddrV4::new(Ipv4Addr::new(192,0,2,2),port));
        for (mode, step) in [(2,0),(4,5)] {
            let mut sender = plan(mode, "sender", &[4000,4020]);
            sender.detect_behavior.send_delay_ms = 3000;
            sender.detect_behavior.send_random_ports = 1000;
            assert_eq!(single_targets(&sender,local(5000+step)).unwrap(),sender.candidate_addrs);
            assert!(single_targets(&sender,local(5020)).is_err());
            sender.detect_behavior.listen_random_ports = 256;
            assert!(single_targets(&sender,local(5000+step)).is_err());
            sender.detect_behavior.listen_random_ports = 0;
            sender.candidate_addrs[1].set_ip(Ipv4Addr::new(192,0,2,4));
            assert_eq!(single_targets(&sender,local(5000+step)).unwrap(),sender.candidate_addrs);
            assert_eq!(targets(&sender,local(5000+step)).unwrap(),sender.candidate_addrs);
        }
        let mut receiver = plan(2,"receiver",&[6000]);
        receiver.detect_behavior.listen_random_ports = 256;
        assert_eq!(single_targets(&receiver,local(5020)).unwrap(), receiver.candidate_addrs);
        receiver.detect_behavior.mode = 4;
        assert!(single_targets(&receiver,local(5020)).is_err());
        let mut regular = plan(4, "receiver", &[6000,5995]);
        for (from,to,valid) in [(5993,5997,true),(5990,5990,true),(5989,5989,false),(1,65535,false)] {
            regular.detect_behavior.candidate_ports = vec![CandidatePorts { from,to }];
            let result = single_targets(&regular,local(5020));
            assert_eq!(result.is_ok(),valid);
            if valid { assert_eq!(result.unwrap(), ["192.0.2.3:5990".parse::<SocketAddrV4>().unwrap()]); }
        }
        let mut overflow = plan(4,"receiver",&[65530,65535]);
        overflow.detect_behavior.candidate_ports = vec![CandidatePorts { from:65533, to:65535 }];
        assert!(single_targets(&overflow,local(5020)).is_err());
    }

    #[test]
    fn xtcp_split_egress_only_accepts_two_intact_observations_on_receiver_side() {
        for mode in [2,4] {
            let steady = [5000, if mode == 2 { 5000 } else { 5002 }]
                .map(|p| SocketAddrV4::new(Ipv4Addr::new(192,0,2,1),p));
            for port in [6000,6001,6020] {
                let split = ["192.0.2.2:6000".parse().unwrap(),SocketAddrV4::new(Ipv4Addr::new(192,0,2,3),port)];
                let mut sender: Plan = serde_json::from_value(json!({
                    "sid":"test", "protocol":"quic", "candidate_addrs":split,
                    "detect_behavior":{"mode":mode, "role":"sender"}
                })).unwrap();
                assert_eq!(single_targets(&sender,steady).unwrap(), split);
                assert!(single_targets(&sender,split).is_err());
                sender.candidate_addrs.push("192.0.2.4:6010".parse().unwrap());
                assert!(single_targets(&sender,steady).is_err());
                sender.candidate_addrs.pop();
                sender.candidate_addrs[1].set_ip(Ipv4Addr::LOCALHOST);
                assert!(single_targets(&sender,steady).is_err());
                let mut receiver: Plan = serde_json::from_value(json!({
                    "sid":"test", "protocol":"kcp", "candidate_addrs":steady,
                    "detect_behavior":{"mode":mode, "role":"receiver"}
                })).unwrap();
                if mode == 4 {
                    receiver.detect_behavior.candidate_ports.push(CandidatePorts {from:5000,to:5004});
                }
                let expected = if mode == 2 { 5000 } else { 5004 };
                assert_eq!(single_targets(&receiver,split).unwrap(), [SocketAddrV4::new(*steady[0].ip(), expected)]);
                receiver.candidate_addrs[1].set_ip(Ipv4Addr::new(192,0,2,5));
                assert!(single_targets(&receiver,split).is_err());
            }
        }
    }

    #[test]
    fn xtcp_split_multi_uses_exact_addresses_and_rejects_unobserved_egress() {
        let own = ["192.0.2.3:6100","192.0.2.4:6100"].map(|p| p.parse().unwrap());
        let mut plan: Plan = serde_json::from_value(json!({
            "sid":"test","protocol":"kcp",
            "candidate_addrs":["192.0.2.1:5900","192.0.2.2:5901","192.0.2.2:6200",
                               "192.0.2.1:6200","192.0.2.1:6201","192.0.2.2:6201"],
            "detect_behavior":{"mode":0,"role":"sender"}
        })).unwrap();
        for role in ["sender", "receiver"] {
            plan.detect_behavior.role = role.to_string();
        assert!(plan.bilateral(own));
            assert_eq!(targets(&plan,own).unwrap(),plan.candidate_addrs);
            let last = plan.candidate_addrs[5];
            for bad in ["192.0.2.2:5901","192.0.2.5:6310","192.0.2.1:0","127.0.0.1:6300"] {
                plan.candidate_addrs[5] = bad.parse().unwrap();
                assert!(targets(&plan,own).is_err());
            }
            plan.candidate_addrs[5] = last;
        }
        plan.detect_behavior.role = "sender".into();
        plan.detect_behavior.mode = 2;
        assert_eq!(single_targets(&plan,[own[0];2]).unwrap(),plan.candidate_addrs);
        assert!(targets(&plan,own).is_err());
        plan.detect_behavior.mode = 4;
        let regular = [own[0],SocketAddrV4::new(*own[0].ip(),6101)];
        assert_eq!(single_targets(&plan,regular).unwrap(),plan.candidate_addrs);
        plan.candidate_addrs.push("192.0.2.2:6202".parse().unwrap());
        assert!(targets(&plan,regular).is_err());
    }

    #[test]
    fn xtcp_bilateral_requires_two_irregular_observations_and_exact_targets() {
        let local = [5000, 5030].map(|p| SocketAddrV4::new(Ipv4Addr::new(192,0,2,2),p));
        for role in ["sender", "receiver"] {
            let mut plan: Plan = serde_json::from_value(json!({
                "sid":"test", "protocol":"kcp", "candidate_addrs":["192.0.2.1:4020","192.0.2.1:4000",
                    "192.0.2.1:5000","192.0.2.1:5001","192.0.2.1:5002","192.0.2.1:5003"],
                "detect_behavior":{"role":role,"ttl":7,"read_timeout":5000}
            })).unwrap();
            assert_eq!(targets(&plan, local).unwrap(), plan.candidate_addrs);
        assert!(!plan.bilateral([local[0]; 2]));
            plan.detect_behavior.send_random_ports = 1;
            assert!(targets(&plan,local).is_err());
            plan.detect_behavior.send_random_ports = 0;
            plan.detect_behavior.candidate_ports.push(CandidatePorts { from:4000, to:4001 });
            assert!(targets(&plan,local).is_err());
            plan.detect_behavior.candidate_ports.clear();
            plan.candidate_addrs.push("192.0.2.1:5011".parse().unwrap());
            assert!(targets(&plan,local).is_err());
            plan.candidate_addrs.pop();
            plan.candidate_addrs[4].set_ip(Ipv4Addr::new(192,0,2,3));
            assert!(targets(&plan,local).is_err());
            plan.candidate_addrs[4] = plan.candidate_addrs[2];
            assert!(targets(&plan,local).is_err());
            plan.candidate_addrs.truncate(2);
            plan.candidate_addrs[0].set_port(4005);
        assert!(!plan.bilateral(local));
        }
    }

    #[tokio::test]
    async fn xtcp_multi_drops_unused_listeners_on_success_and_cancellation() {
        use tokio::time::Duration;
        let key = v1::stream_key(b"isolated-rendezvous-test");
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST,0)).await.unwrap();
        let SocketAddr::V4(addr) = peer.local_addr().unwrap() else { unreachable!() };
        for cancel in [false, true] {
            let main = UdpSocket::bind((Ipv4Addr::LOCALHOST,0)).await.unwrap();
            let extra = UdpSocket::bind((Ipv4Addr::LOCALHOST,0)).await.unwrap();
            let addresses = [main.local_addr().unwrap(), extra.local_addr().unwrap()];
            let task = tokio::spawn({
                let behavior: Behavior = serde_json::from_value(json!({
                    "role":"receiver","mode":2,"read_timeout":2000
                })).unwrap();
                async move {
                    let result = super::super::exchange(&[&main, &extra], "new", &key, &[addr], &[], &behavior).await;
                    result.map(|(_, i)| i)
                }
            });
            let mut buf = [0;1024];
            for _ in 0..2 {
                timeout(Duration::from_secs(1), peer.recv_from(&mut buf)).await.unwrap().unwrap();
            }
            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                for (index, sid) in [(0, "stale"), (1, "new")] {
                    let packet = v1::encode_nat_sid(json!({"sid":sid,"transaction_id":"t"}), &key).unwrap();
                    peer.send_to(&packet, addresses[index]).await.unwrap();
                }
                assert_eq!(task.await.unwrap().unwrap(), 1);
                let (_, reply) = timeout(Duration::from_secs(1), peer.recv_from(&mut buf)).await.unwrap().unwrap();
                assert_eq!(reply, addresses[1]);
            }
            for address in addresses { UdpSocket::bind(address).await.unwrap(); }
        }
    }

    #[test]
    fn xtcp_multi_only_accepts_bounded_same_ip_observations() {
        let plan = |mode, role: &str, ports: &[u16]| serde_json::from_value::<Plan>(json!({
            "sid":"test", "protocol":"quic",
            "candidate_addrs":ports.iter().map(|p| format!("192.0.2.1:{p}")).collect::<Vec<_>>(),
            "detect_behavior":{"mode":mode,"role":role,"send_random_ports":1000,
                               "listen_random_ports":256,"candidate_ports":[{"from":1,"to":65535}]}
        })).unwrap();
        let local = |p| [5000, p].map(|port| SocketAddrV4::new(Ipv4Addr::new(192,0,2,2),port));
        let valid = [4000,4020,5100,5200,5300,5400];
        for (mode, port) in [(2,5000), (4,5003)] {
            let mut sender = plan(mode, "sender", &valid);
            assert_eq!(targets(&sender, local(port)).unwrap(), sender.candidate_addrs);
            sender.candidate_addrs[2].set_ip(Ipv4Addr::new(192,0,2,9));
            assert!(targets(&sender, local(port)).is_err());
            for bad in [&[0,4020][..], &[4000], &[4000,4001], &[4000,4020,4020],
                        &[4000,4020,5100,5200,5300,5400,5500]] {
                assert!(targets(&plan(mode, "sender", bad), local(port)).is_err());
            }
        }
        for (mode, ports, next) in [(2,vec![6000],6000), (4,vec![5000,4995],4990)] {
            let targets = targets(&plan(mode,"receiver",&ports),local(5020)).unwrap();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].port(), next);
        }
        assert!(targets(&plan(4,"receiver",&[65534,65535]),local(5020)).is_err());
    }
}
