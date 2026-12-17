//! XTCP control transactions, UDP rendezvous and peer sessions.
mod kcp;
mod challenge;
mod learn;
mod multi;
use crate::status::paths::ListenerSide;
use frp_wire::quic::{endpoint, Options, ALPN};
use super::{forward_backend, SessionProxies};
use crate::{
    config::{Config, NatTraversal, Visitor},
    nathole,
};
use anyhow::{ensure, Context, Result};
use frp_wire::{v1, work_v1};
use frp_wire::xtcp::CandidateKind;
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{sleep, timeout},
};
#[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
use tokio_rustls::rustls;
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
fn id() -> String {
    format!("{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn xtcp_quic_binds_to_the_negotiated_udp_port() {
        let local = (Ipv4Addr::LOCALHOST, 0);
        let listener = UdpSocket::bind(local).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected = UdpSocket::bind(local).await.unwrap();
        let other = UdpSocket::bind(local).await.unwrap();
        let peer = expected.local_addr().unwrap();
        assert_ne!(other.local_addr().unwrap().port(),peer.port());
        let mut provider = tokio::spawn(accept_peer(listener,peer,Options::default(),None));
        let mut tls = crate::tls::frp_compat_tls_client();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let client = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap()));
        let wrong = endpoint(other,None).unwrap();
        let attempt = wrong.connect_with(client.clone(),addr,"localhost").unwrap();
        tokio::select! {
            result = attempt => assert!(result.is_err()),
            _ = &mut provider => panic!("listener terminated before the expected peer connected"),
            _ = sleep(Duration::from_millis(300)) => {}
        }
        let right = endpoint(expected,None).unwrap();
        let _connection = timeout(Duration::from_secs(3),
            right.connect_with(client,addr,"localhost").unwrap()).await.unwrap().unwrap();
        let _accepted = timeout(Duration::from_secs(3),provider).await.unwrap().unwrap().unwrap();
    }

    #[test]
    fn xtcp_candidate_provenance_excludes_equally_spaced_listeners() {
        let mut p: Plan = serde_json::from_value(json!({"sid":"ok", "protocol":"kcp",
            "candidate_addrs":["192.0.2.2:5000","192.0.2.2:5017","192.0.2.2:5034"],
            "detect_behavior":{"mode":0,"role":"receiver"}})).unwrap();
        let expected = Some("192.0.2.2:5051".parse().unwrap());
        assert_eq!(p.step_target(), expected);
        p.rfrp_candidate_kind = Some(CandidateKind::Step);
        assert_eq!(p.step_target(), expected);
        for kind in [CandidateKind::Observed, CandidateKind::Listeners] {
            p.rfrp_candidate_kind = Some(kind);
            assert_eq!(p.step_target(), None);
        }
        p.rfrp_candidate_kind = Some(CandidateKind::PredictedRegular);
        assert!(p.predicted_source().is_err());
        p.candidate_addrs.truncate(1);
        assert_eq!(p.predicted_source().unwrap(), Some("predicted"));
        p.detect_behavior.mode = 4;
        assert!(p.predicted_source().is_err());
        p.detect_behavior.mode = 0;
        p.rfrp_candidate_kind = Some(CandidateKind::PredictedStep);
        p.candidate_addrs[0].set_port(1023);
        assert!(p.predicted_source().is_err());
        p.rfrp_candidate_kind = Some(CandidateKind::Step);
        assert!(p.predicted_source().is_err());
    }

    #[test]
    fn xtcp_assisted_only_accepts_directly_attached_unicast_peers() {
        let interfaces = ["10.0.2.1/24".parse().unwrap(), "10.0.3.1/24".parse().unwrap()];
        for mode in [0,2,4] {
            let plan = || serde_json::from_value::<Plan>(json!({
                "sid":"example", "protocol":"kcp", "candidate_addrs":["192.0.2.5:6000"],
                "assisted_addrs":["10.0.3.4:4000","10.0.2.0:4000","10.0.3.4:4000",
                    "10.0.2.255:4000","127.0.0.1:7000","169.254.1.5:3333","10.0.3.1:4444",
                    "10.8.3.2:4000","10.0.2.12:0","224.1.2.3:5000"],
                "detect_behavior":{"mode": mode, "role":"sender",
                    "send_random_ports": if mode == 0 {0} else {1000}},
            })).unwrap();
            let mut p = plan();
            assert_eq!(p.local_candidates(&interfaces).unwrap(), mode != 0);
            let expected: SocketAddrV4 = "10.0.3.4:4000".parse().unwrap();
            assert_eq!(p.assisted_addrs, [expected]);
            if mode == 0 {
                let peers = p.endpoints().unwrap();
                assert_eq!(peers.len(), 2);
                assert!(peers.contains(&expected));
            } else {
                assert_eq!(p.detect_behavior.mode, mode);
                assert_eq!(p.candidate_addrs, ["192.0.2.5:6000".parse::<SocketAddrV4>().unwrap()]);
            }
            let mut disabled = plan();
            assert!(!disabled.local_candidates(&[]).unwrap());
            assert!(disabled.assisted_addrs.is_empty());
            assert_eq!(disabled.endpoints().is_ok(), mode == 0);
            let mut excess = plan();
            excess.assisted_addrs = vec![expected; 17];
            assert!(excess.local_candidates(&interfaces).is_err());
        }
    }

    #[test]
    fn xtcp_regular_candidates_require_matching_stun_observations_and_bounds() {
        let plan = |mode: u32, role: &str, mapped: &[&str], ranges: Value| {
            serde_json::from_value::<Plan>(json!({
                "sid":"test", "protocol":"quic", "candidate_addrs":mapped,
                "detect_behavior":{"mode":mode, "role":role, "candidate_ports":ranges},
            })).unwrap()
        };
        let addresses = ["192.0.2.1:5000", "192.0.2.1:5002"];
        let regular = json!([{"from":4995,"to":5009}]);
        for (mode, role) in [(1,"receiver"), (3,"sender"), (3,"receiver")] {
            let peers = plan(mode, role, &addresses, regular.clone()).endpoints().unwrap();
            assert_eq!(peers.len(), 15);
            assert_eq!(peers[0].port(), 4995);
            assert_eq!(peers[14].port(), 5009);
            assert!(peers.iter().all(|a| a.ip() == &Ipv4Addr::new(192,0,2,1)));
        }
        assert_eq!(plan(1, "sender", &addresses[..1], json!([])).endpoints().unwrap().len(), 1);
        let clipped = plan(3, "sender", &["192.0.2.1:65530","192.0.2.1:65535"],
                           json!([{"from":65525,"to":65535}]));
        assert_eq!(clipped.endpoints().unwrap().len(), 11);
        let clipped = plan(1, "receiver", &["192.0.2.1:5","192.0.2.1:1"], json!([{"from":1,"to":10}]));
        assert_eq!(clipped.endpoints().unwrap().len(), 10);
        for ranges in [json!([]), json!([{"from":5000,"to":4999}]), json!([{"from":1,"to":65535}]),
                       json!([{"from":4994,"to":5008}]), json!([{"from":4995,"to":5009},{"from":5002,"to":5003}])] {
            assert!(plan(3, "receiver", &addresses, ranges).endpoints().is_err());
        }
        for (mode, role) in [(0,"receiver"), (1,"sender"), (2,"sender"), (4,"receiver"), (3,"unknown")] {
            assert!(plan(mode, role, &addresses, regular.clone()).endpoints().is_err());
        }
        for other in ["192.0.2.1:5000", "192.0.2.1:5006", "192.0.2.2:5002"] {
            assert!(plan(3, "sender", &[addresses[0], other], regular.clone()).endpoints().is_err());
        }
        let mut invalid = plan(3, "sender", &addresses, regular.clone());
        invalid.detect_behavior.send_random_ports = 1;
        assert!(invalid.endpoints().is_err());
        invalid.detect_behavior.send_random_ports = 0;
        invalid.detect_behavior.listen_random_ports = 1;
        assert!(invalid.endpoints().is_err());
        let mut budget = plan(3, "sender", &["192.0.2.1:5000","192.0.2.1:5005"], json!([{"from":4995,"to":5015}]));
        budget.assisted_addrs = (1..=12).map(|i| SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3000+i)).collect();
        assert!(budget.endpoints().is_err());
    }

    #[test]
    fn xtcp_pinned_plans_ignore_extra_destinations_and_reject_changed_ips() {
        let pinned = "192.0.2.1:7089".parse().unwrap();
        let plan = |mode: u32, role: &str| serde_json::from_value::<Plan>(json!({
            "sid":"test", "protocol":"kcp", "candidate_addrs":["192.0.2.1:7000", "192.0.2.1:7017"],
            "assisted_addrs":["192.0.2.33:7000"],
            "detect_behavior":{"mode": mode, "role":role, "read_timeout":38000,
                "send_delay_ms":3000, "send_random_ports":1000, "listen_random_ports":256,
                "candidate_ports":[{"from":1,"to":65535}]}
        })).unwrap();
        for mode in [2,4] {
            for role in ["sender","receiver"] {
                let mut p = plan(mode, role);
                assert!(p.endpoints().is_err());
                p.restrict_peer(pinned).unwrap();
                assert_eq!(p.endpoints().unwrap(), [pinned]);
                assert!(p.assisted_addrs.is_empty());
                assert_eq!(p.detect_behavior.read_timeout_ms, 5500);
                assert_eq!(p.detect_behavior.role, role);
            }
        }
        let mut different = plan(2, "sender");
        different.candidate_addrs[1].set_ip(Ipv4Addr::new(192,0,2,2));
        let error = different.restrict_peer(pinned).unwrap_err();
        assert_eq!(strategy_failure(&error), Some("peer_ip_mismatch"));
        assert!(plan(5, "sender").restrict_peer(pinned).is_err());
        assert!(plan(4, "unknown").restrict_peer(pinned).is_err());
    }

    #[test]
    fn xtcp_reads_official_timeout_and_legacy_spelling() {
        for key in ["read_timeout", "read_timeout_ms"] {
            let b: Behavior = serde_json::from_value(json!({"role":"receiver", (key):15000})).unwrap();
            assert_eq!(b.read_timeout_ms, 15000);
        }
        assert!(serde_json::from_value::<Behavior>(json!({
            "role":"receiver", "read_timeout":5000, "read_timeout_ms":15000
        })).is_err());
    }

    #[tokio::test]
    async fn xtcp_stun_reload_keeps_one_pair_per_attempt_and_handles_rollback() {
        let (control, _rx) = Control::new();
        let provider = control.clone();
        let initial = Arc::new(nathole::Settings { stun: "primary.test:3478".into(), ..Default::default() });
        let pair = Arc::new(nathole::Settings { stun: "one.test:3478".into(),
            secondary: Some("two.test:3478".into()), retry: true, ..Default::default() });
        assert_eq!(control.publish_stun(&initial, 1).revision, 1);
        let old = provider.stun();
        assert_eq!(control.publish_stun(&pair, 2).revision, 2);
        assert_eq!(control.publish_stun(&pair, 3).revision, 2);
        let current = provider.stun();
        assert_eq!(control.publish_stun(&initial, 4).revision, 4);
        assert!(old.1.same_policy(&initial) && current.1.same_policy(&pair));
        assert_eq!((old.0, current.0, provider.stun().0), (1, 2, 4));
        assert_eq!(json!(current.1.policy(current.0)), json!({"revision":2, "secondary":true, "retry":true}));
    }

    #[tokio::test]
    async fn xtcp_control_cancellation_and_out_of_order_replies() {
        let (control, mut outgoing) = Control::new();
        let start = || {
            let control = control.clone();
            tokio::spawn(async move { control.exchange(b'i', json!({"pre_check":true})).await })
        };
        let first = start();
        let (_, mut one) = outgoing.recv().await.unwrap();
        let second = start();
        let (_, mut two) = outgoing.recv().await.unwrap();
        two["error"] = "request denied".into();
        control.deliver(two);
        assert!(second.await.unwrap().is_err());
        assert!(!first.is_finished());
        one["sid"] = "first".into();
        control.deliver(one);
        assert_eq!(first.await.unwrap().unwrap()["sid"], "first");

        let cancelled = start();
        let (_, late) = outgoing.recv().await.unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert!(control.pending.lock().unwrap().is_empty());
        control.deliver(late);
    }
}

#[derive(Clone)]
pub(super) struct Control {
    send: mpsc::Sender<(u8, Value)>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    discovery: Arc<Mutex<(u64, Arc<nathole::Settings>)>>,
}
struct Transaction<'a>(&'a Control, String);
impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

impl Control {
    pub fn new() -> (Self, mpsc::Receiver<(u8, Value)>) {
        let (send, rx) = mpsc::channel(64);
        (
            Self {
                send,
                pending: Default::default(),
                discovery: Default::default(),
            },
            rx,
        )
    }
    pub(super) fn publish_stun(&self, next: &Arc<nathole::Settings>, revision: u64) -> nathole::Policy {
        let mut current = self.discovery.lock().unwrap();
        if current.0 == 0 || !current.1.same_policy(next) {
            *current = (revision, next.clone());
        }
        current.1.policy(current.0)
    }

    fn stun(&self) -> (u64, Arc<nathole::Settings>) {
        self.discovery.lock().unwrap().clone()
    }

    pub fn deliver(&self, msg: Value) {
        if let Some(tx) = msg["transaction_id"]
            .as_str()
            .and_then(|id| self.pending.lock().unwrap().remove(id))
        {
            let _ = tx.send(msg);
        }
    }
    async fn exchange(&self, kind: u8, mut msg: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        let id = id();
        {
            let mut pending = self.pending.lock().unwrap();
            ensure!(
                pending.len() < 64 && !pending.contains_key(&id),
                "XTCP transaction capacity reached"
            );
            pending.insert(id.clone(), tx);
        }
        msg["transaction_id"] = json!(id);
        let _guard = Transaction(self, id);
        self.send
            .try_send((kind, msg))
            .context("XTCP control queue unavailable")?;
        let reply = timeout(CONTROL_TIMEOUT, rx)
            .await
            .context("XTCP control response timed out")??;
        let err = reply["error"].as_str().unwrap_or_default();
        ensure!(err.is_empty(), "XTCP negotiation refused: {err}");
        Ok(reply)
    }
}

#[derive(Deserialize)]
struct CandidatePorts {
    from: u16,
    to: u16,
}

#[derive(Deserialize)]
struct Behavior {
    role: String,
    #[serde(default)]
    mode: u32,
    #[serde(default)]
    ttl: u32,
    #[serde(default)]
    send_delay_ms: u64,
    #[serde(default, rename = "read_timeout", alias = "read_timeout_ms")]
    read_timeout_ms: u64,
    #[serde(default)]
    candidate_ports: Vec<CandidatePorts>,
    #[serde(default)]
    send_random_ports: u32,
    #[serde(default)]
    listen_random_ports: u32,
}
#[derive(Deserialize)]
struct Plan {
    sid: String,
    protocol: String,
    #[serde(default)]
    rfrp_candidate_kind: Option<CandidateKind>,
    #[serde(default)]
    rfrp_listener_index: Option<usize>,
    candidate_addrs: Vec<SocketAddrV4>,
    #[serde(default)]
    assisted_addrs: Vec<SocketAddrV4>,
    detect_behavior: Behavior,
}

#[derive(Debug)]
struct UnsupportedStrategy;

impl std::fmt::Display for UnsupportedStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported NAT detection strategy")
    }
}

impl std::error::Error for UnsupportedStrategy {}

#[derive(Debug)]
struct PeerMismatch;

impl std::fmt::Display for PeerMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("XTCP peer IP does not match rfrpPeerEndpoint")
    }
}

impl std::error::Error for PeerMismatch {}

pub(super) fn strategy_failure(error: &anyhow::Error) -> Option<&'static str> {
    if error.is::<PeerMismatch>() { return Some("peer_ip_mismatch"); }
    if error.is::<learn::Deadline>() { return Some("peer_port_timeout"); }
    if error.is::<challenge::Deadline>() { return Some("peer_challenge_timeout"); }
    error.is::<UnsupportedStrategy>().then_some("unsupported_strategy")
}

impl Plan {
    // Both primary pairs changed irregularly. frps and rfrps start with
    // mode 0 here. Extra listener mappings do not affect classification.
    fn bilateral(&self, local: [SocketAddrV4; 2]) -> bool {
        use frp_wire::xtcp::irregular;
        self.detect_behavior.mode == 0 && irregular(local[0], local[1])
            && matches!(self.candidate_addrs.as_slice(), [a, b, ..] if irregular(*a, *b))
    }

    // An unextended frps preserves the order but has no candidate kind.
    // A marked sequence may never be inferred from unrelated listeners.
    fn step_target(&self) -> Option<SocketAddrV4> {
        if !matches!(self.rfrp_candidate_kind, None | Some(CandidateKind::Step)) {
            return None;
        }
        frp_wire::xtcp::confirmed_step(&self.candidate_addrs)
    }

    fn predicted_source(&self) -> Result<Option<&'static str>> {
        let source = match self.rfrp_candidate_kind {
            Some(CandidateKind::Step) => {
                ensure!(self.step_target().is_some() && self.assisted_addrs.is_empty(), UnsupportedStrategy);
                return Ok(None);
            }
            Some(CandidateKind::PredictedStep) => "predicted_step",
            Some(CandidateKind::PredictedRegular) => "predicted",
            _ => return Ok(None),
        };
        let [peer] = self.candidate_addrs.as_slice() else { return Err(UnsupportedStrategy.into()) };
        ensure!(self.detect_behavior.mode == 0 && self.assisted_addrs.is_empty()
                && nathole::usable(*peer) && peer.port() >= 1024
                && !peer.ip().is_loopback() && !peer.ip().is_link_local(), UnsupportedStrategy);
        Ok(Some(source))
    }

    // Only try an assisted address on a directly attached network. The
    // coordinator cannot use this path to name a routed third-party network.
    fn local_candidates(&mut self, interfaces: &[ipnet::Ipv4Net]) -> Result<bool> {
        ensure!(self.assisted_addrs.len() <= 16, "invalid assisted candidate count");
        self.assisted_addrs.retain(|peer| {
            let ip = peer.ip();
            nathole::usable(*peer) && !ip.is_loopback() && !ip.is_link_local()
                && !interfaces.iter().any(|n| n.addr() == *ip)
                && interfaces.iter().any(|n| n.contains(ip) && (n.prefix_len() == 31 ||
                    (n.network() != *ip && n.broadcast() != *ip)))
        });
        self.assisted_addrs.sort_unstable();
        self.assisted_addrs.dedup();
        let b = &self.detect_behavior;
        if !matches!(b.mode, 2 | 4) || self.assisted_addrs.is_empty() {
            return Ok(false);
        }
        // A shared prefix is not proof of reachability. Retain the original
        // observations so a blocked LAN cannot mask a valid ordinary plan.
        ensure!(matches!(self.protocol.as_str(), "quic" | "kcp") && (1..=256).contains(&self.sid.len())
                && matches!(b.role.as_str(), "sender" | "receiver")
                && (1..=2).contains(&self.candidate_addrs.len())
                && self.candidate_addrs.iter().copied().all(nathole::usable)
                && b.send_delay_ms <= 10000 && b.read_timeout_ms <= 40000
                && b.ttl <= 255 && b.candidate_ports.len() <= 1, UnsupportedStrategy);
        Ok(true)
    }

    // The operator supplies the complete destination locally. A coordinator
    // cannot change it, add assisted addresses or increase the socket budget.
    // frps may request a much longer wait in modes 2/4. Bound the lifetime of
    // this one socket independently, retaining the stagger between the roles.
    fn restrict_peer(&mut self, peer: SocketAddrV4) -> Result<()> {
        let b = &mut self.detect_behavior;
        ensure!(matches!(b.mode, 0..=4) && matches!(b.role.as_str(), "sender" | "receiver"),
                UnsupportedStrategy);
        ensure!(nathole::usable(peer) && !peer.ip().is_link_local()
                && (1..=2).contains(&self.candidate_addrs.len())
                && self.candidate_addrs.iter().all(|a| nathole::usable(*a) && a.ip() == peer.ip()),
                PeerMismatch);
        ensure!(b.send_delay_ms <= 10000 && b.read_timeout_ms <= 40000 && b.ttl <= 255,
                "invalid NAT timing");
        ensure!(self.assisted_addrs.len() <= 16 && b.candidate_ports.len() <= 1,
                "invalid peer candidate count");
        b.send_delay_ms = b.send_delay_ms.min(250);
        b.read_timeout_ms = if b.read_timeout_ms == 0 { 5000 } else { b.read_timeout_ms.min(5500) };
        b.ttl = 0;
        b.candidate_ports.clear();
        b.send_random_ports = 0;
        b.listen_random_ports = 0;
        // Keep the actual negotiated mode in the path record. Internally
        // reuse the single-candidate send/receive checks for this socket.
        b.mode = 0;
        self.assisted_addrs.clear();
        self.candidate_addrs = vec![peer];
        Ok(())
    }

    // Validate before doing any I/O. Never use an arbitrary range supplied
    // by a coordinator. Require the peer's two observed mappings to justify
    // exactly the bounded window used by v0.72.0.
    fn endpoints(&self) -> Result<Vec<SocketAddrV4>> {
        let behavior = &self.detect_behavior;
        ensure!(
            matches!(self.protocol.as_str(), "quic" | "kcp")
                && !self.sid.is_empty() && self.sid.len() <= 256,
            "invalid XTCP rendezvous"
        );
        ensure!(
            matches!(behavior.mode, 0 | 1 | 3)
                && matches!(behavior.role.as_str(), "sender" | "receiver")
                && behavior.send_random_ports == 0 && behavior.listen_random_ports == 0,
            UnsupportedStrategy
        );
        ensure!(
            behavior.ttl <= 255 && behavior.send_delay_ms <= 10000 && behavior.read_timeout_ms <= 20000,
            "invalid NAT timing"
        );
        ensure!(
            !self.candidate_addrs.is_empty()
                && self.candidate_addrs.len() + self.assisted_addrs.len() <= 32,
            "invalid peer candidate count"
        );
        ensure!(self.candidate_addrs.iter().chain(&self.assisted_addrs).copied().all(nathole::usable),
                "invalid peer endpoint");
        let sender = behavior.role == "sender";
        let ranged = behavior.mode == 3 || (behavior.mode == 1 && !sender);
        let mut peers = Vec::new();
        if ranged {
            let [a, b] = self.candidate_addrs.as_slice() else {
                anyhow::bail!("expected two XTCP mapping observations");
            };
            let delta = a.port().abs_diff(b.port());
            ensure!(a.ip() == b.ip() && (1..=5).contains(&delta),
                    "XTCP mappings do not justify a regular port range");
            let [range] = behavior.candidate_ports.as_slice() else {
                anyhow::bail!("expected a single XTCP candidate range");
            };
            ensure!(range.from == b.port().saturating_sub(delta + 5).max(1)
                    && range.to == b.port().saturating_add(delta + 5),
                    "XTCP candidate range differs from the observed mappings");
            peers.extend((range.from..=range.to).map(|port| SocketAddrV4::new(*b.ip(), port)));
        } else {
            ensure!(behavior.candidate_ports.is_empty(), "unexpected XTCP candidate range");
            peers.extend_from_slice(&self.candidate_addrs);
        }
        if sender {
            peers.extend_from_slice(&self.assisted_addrs);
        }
        peers.sort_unstable();
        peers.dedup();
        ensure!(peers.len() <= 32, "XTCP candidate budget exceeded");
        Ok(peers)
    }
}

async fn prepare(
    stun: &nathole::Settings,
    options: Option<&NatTraversal>,
    msg: &mut Value,
    report: impl FnOnce(nathole::Stats, Option<nathole::Mapping>, bool),
) -> Result<nathole::Discovery> {
    let local = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0);
    let third = options.and_then(|o| o.rfrp_stun_third);
    let assisted = third.is_none() && !options.is_some_and(|o| o.disable_assisted_addrs
        || o.rfrp_peer_endpoint.is_some() || o.rfrp_learn_peer_port || o.rfrp_multi_listen || o.rfrp_peer_challenge);
    let mut stats = nathole::Stats::default();
    let multi = options.is_some_and(|o| o.rfrp_multi_listen);
    let mut discovery = stun.discover(local, assisted, &mut stats).await;
    if let (Some(third), Ok(result)) = (third, &mut discovery) {
        result.confirm_step(third, &mut stats).await;
    }
    if multi {
        if let Ok(result) = &mut discovery {
            result.additional_bindings(&mut stats).await;
        }
    }
    report(stats, discovery.as_ref().ok().map(|d| nathole::Mapping::from_pair(d.mapped)),
           stun.retry || multi || third.is_some() || stun.secondary.is_some());
    let result = discovery?;
    msg["mapped_addrs"] = json!(result.mapped);
    if let Some(third) = result.confirmed_third {
        // The gateway receives actual observations only, never a prediction.
        msg["rfrp_confirmed_step"] = true.into();
        msg["rfrp_pair_listener"] = true.into();
        msg["mapped_addrs"] = json!([result.mapped[0], result.mapped[1], third]);
    } else if multi {
        msg["rfrp_multi_listen"] = true.into();
        msg["rfrp_pair_listener"] = true.into();
        msg["mapped_addrs"] = json!(result.mapped.iter().copied()
            .chain(result.extra.iter().map(|e| e.mapped)).collect::<Vec<_>>());
    } else if options.is_some_and(|o| o.rfrp_peer_endpoint.is_some()) {
        // Only advertise the capability. Never publish the local allowlist.
        msg["rfrp_pinned_peer"] = true.into();
    } else if options.is_some_and(|o| o.rfrp_learn_peer_port) {
        msg["rfrp_learn_peer_port"] = true.into();
    } else if options.is_some_and(|o| o.rfrp_peer_challenge) {
        msg["rfrp_peer_challenge"] = true.into();
    } else if !result.local.is_empty() {
        let port = result.socket.local_addr()?.port();
        msg["assisted_addrs"] = json!(result.local.iter().map(|n|
            SocketAddrV4::new(n.addr(), port)).collect::<Vec<_>>());
    }
    Ok(result)
}

async fn punch(discovery: &mut nathole::Discovery, mut plan: Plan, secret: &str,
               options: Option<&NatTraversal>) -> Result<(SocketAddr, Option<&'static str>, Option<ListenerSide>)> {
    let predicted = plan.predicted_source()?;
    if let Some(slot) = plan.rfrp_listener_index {
        let (peer, side) = multi::paired(discovery, &plan, options, secret, slot).await?;
        return Ok((peer, None, Some(side)));
    }
    let extra_candidates = plan.detect_behavior.mode == 0 && plan.candidate_addrs.len() > 2
        && matches!(plan.rfrp_candidate_kind, None | Some(CandidateKind::Listeners));
    if plan.detect_behavior.mode == 0 && plan.candidate_addrs.len() > 2 {
        ensure!(frp_wire::xtcp::valid_listener_set(&plan.candidate_addrs), UnsupportedStrategy);
    }
    if options.is_some_and(|o| o.rfrp_multi_listen)
        && (matches!(plan.detect_behavior.mode, 2 | 4) || plan.bilateral(discovery.mapped)) {
        let (peer, side) = multi::exchange(discovery, &plan, secret).await?;
        return Ok((peer, None, side));
    }
    discovery.extra.clear();
    let socket = &discovery.socket;
    if options.is_some_and(|o| o.rfrp_learn_peer_port)
        && (matches!(plan.detect_behavior.mode, 2 | 4) || learn::bilateral(&plan, discovery.mapped))
    {
        let (peer, source) = learn::exchange(socket, &plan, secret.as_bytes(), discovery.mapped).await?;
        return Ok((peer, Some(source), None));
    }
    if options.is_some_and(|o| o.rfrp_peer_challenge)
        && (matches!(plan.detect_behavior.mode, 2 | 4) || challenge::bilateral(&plan, discovery.mapped))
    {
        let (peer, source) = challenge::exchange(socket, &plan, secret.as_bytes(), discovery.mapped).await?;
        return Ok((peer, Some(source), None));
    }
    let prefer_lan = if let Some(peer) = options.and_then(|o| o.rfrp_peer_endpoint) {
        plan.restrict_peer(peer)?;
        false
    } else { plan.local_candidates(&discovery.local)? };
    if matches!(plan.detect_behavior.mode, 2 | 4) {
        let step_enabled = options.is_some_and(|o| o.rfrp_stun_third.is_some());
        return multi::single(discovery, &plan, secret, prefer_lan, step_enabled).await;
    }
    let key = &v1::stream_key(secret.as_bytes());
    let mut candidates = plan.endpoints()?;
    // Both sides must have measured a consistent progression. Mode 0
    // carries the original ordered mappings through both frps and rfrps.
    // Use exactly one candidate so the first peer send consumes the next
    // allocation. The normal SID, transaction and source checks still apply.
    if discovery.confirmed_third.is_some() && plan.detect_behavior.mode == 0 {
        if let Some(target) = plan.step_target() {
            let (source, _) = exchange(&[socket], &plan.sid, key, &[target], &[], &plan.detect_behavior).await?;
            return Ok((source, Some("predicted_step"), None));
        }
    }
    candidates.sort_by_key(|peer| !plan.assisted_addrs.contains(peer));
    let behavior = &plan.detect_behavior;
    let (source, _) = exchange(&[socket], &plan.sid, key, &candidates, &plan.assisted_addrs, behavior).await?;
    let assisted = matches!(source, SocketAddr::V4(addr) if
        plan.assisted_addrs.contains(&addr) && !plan.candidate_addrs.contains(&addr));
    let extra = extra_candidates && plan.candidate_addrs[2..].iter()
        .any(|addr| source == SocketAddr::V4(*addr));
    Ok((source, assisted.then_some("assisted").or(predicted), extra.then_some(ListenerSide::Peer)))
}

async fn exchange(
    sockets: &[&UdpSocket], sid: &str, key: &[u8; 16], candidates: &[SocketAddrV4],
    assisted: &[SocketAddrV4], behavior: &Behavior,
) -> Result<(SocketAddr, usize)> {
    use futures::{stream::FuturesUnordered, StreamExt};
    let sender = behavior.role == "sender";
    let transaction = id();
    let packet = v1::encode_nat_sid(json!({"transaction_id":transaction, "sid":sid}), key)?;
    if sender {
        sleep(Duration::from_millis(behavior.send_delay_ms)).await;
    }
    let mut pending = FuturesUnordered::new();
    for (index, &socket) in sockets.iter().enumerate() {
        let original_ttl = socket.ttl()?;
        if behavior.ttl > 0 {
            socket.set_ttl(behavior.ttl)?;
        }
        let mut sent = false;
        for (i, addr) in candidates.iter().enumerate() {
            if i != 0 && !behavior.candidate_ports.is_empty() {
                sleep(Duration::from_millis(2)).await;
            }
            sent |= socket.send_to(&packet, addr).await.is_ok();
        }
        if behavior.ttl > 0 {
            socket.set_ttl(original_ttl)?;
        }
        if sent || (!sender && matches!(behavior.mode, 2 | 4) && !assisted.is_empty()) {
            let transaction = &transaction;
            pending.push(async move {
                let source = receive_peer(socket, sid, key, candidates, assisted, sender, transaction).await?;
                Ok::<_, anyhow::Error>((source, index))
            });
        }
    }
    ensure!(!pending.is_empty(), "no reachable XTCP candidate");
    let read_ms = if behavior.read_timeout_ms == 0 {
        5000
    } else {
        behavior.read_timeout_ms
    };
    timeout(Duration::from_millis(read_ms), async {
        while let Some(result) = pending.next().await {
            if result.is_ok() || pending.is_empty() { return result; }
        }
        anyhow::bail!("no remaining XTCP listeners")
    })
    .await
    .context("XTCP peer discovery timed out")?
}

async fn receive_peer(
    socket: &UdpSocket, sid: &str, key: &[u8; 16], candidates: &[SocketAddrV4],
    assisted: &[SocketAddrV4], sender: bool, transaction: &str,
) -> Result<SocketAddr> {
        let mut buf = [0; 1025];
        loop {
            let (len, source) = socket.recv_from(&mut buf).await?;
            let SocketAddr::V4(addr) = source else {
                continue;
            };
            if !candidates.contains(&addr) && !assisted.contains(&addr) {
                continue;
            }
            let Ok(mut msg) = v1::decode_nat_sid(&mut buf[..len], key) else {
                continue;
            };
            if msg["sid"].as_str() != Some(sid) {
                continue;
            }
            let is_response = msg["response"].as_bool().unwrap_or(false);
            if sender {
                if !is_response || msg["transaction_id"].as_str() != Some(transaction) {
                    continue;
                }
            } else {
                if is_response {
                    continue;
                }
                msg["response"] = true.into();
                socket
                    .send_to(&v1::encode_nat_sid(msg, key)?, source)
                    .await?;
            }
            return Ok(source);
        }
}

pub(super) type PeerStream = Box<dyn work_v1::WorkIo>;

#[derive(Clone)]
pub(super) enum Tunnel {
    Quic(quinn::Connection),
    Kcp(kcp::Client),
}

impl Tunnel {
    pub fn revoke(&self) {
        match self {
            Self::Quic(c) => c.close(0u8.into(), b"XTCP policy changed"),
            Self::Kcp(c) => c.revoke(),
        }
    }

    pub async fn open(&self) -> Result<PeerStream> {
        match self {
            Self::Quic(conn) => {
                let (mut send, recv) = conn.open_bi().await?;
                // Quinn 0.11 queues an empty STREAM frame on write(&[]).
                // The peer can accept the stream before any application
                // payload, without a FIN or bytes reaching the backend.
                send.write(&[]).await?;
                Ok(Box::new(tokio::io::join(recv, send).compat()))
            }
            Self::Kcp(conn) => {
                let mut stream = conn.open().await?;
                // yamux 0.14 attaches SYN to the first DATA frame, even
                // with a zero-length body. write_all(&[]) would skip it.
                futures::AsyncWriteExt::write(&mut stream, &[]).await?;
                Ok(Box::new(stream))
            }
        }
    }
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Quic(c) => c.close_reason().is_some(),
            Self::Kcp(c) => c.is_closed(),
        }
    }
    pub async fn closed(&self) {
        match self {
            Self::Quic(c) => {
                c.closed().await;
            }
            Self::Kcp(c) => c.closed().await,
        }
    }
    pub fn close_cause(&self) -> &'static str {
        match self {
            Self::Kcp(c) => c.close_cause(),
            Self::Quic(c) => match c.close_reason() {
                Some(quinn::ConnectionError::TimedOut) => "quic_idle_timeout",
                Some(quinn::ConnectionError::Reset) => "quic_reset",
                _ => "quic_closed",
            },
        }
    }
}

pub(super) async fn connect(
    control: &Control,
    options: Options,
    cfg: &Visitor,
    target: &str,
    log: &rfrp_config::logging::Log,
    path: Option<&crate::status::paths::VisitorPath>,
) -> Result<Tunnel> {
    if let Some(path) = path { path.stage("pre_check"); }
    control
        .exchange(b'i', json!({"proxy_name":target, "pre_check":true}))
        .await?;
    let timestamp = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let protocol = if cfg.protocol.is_empty() {
        "quic"
    } else {
        cfg.protocol.as_str()
    };
    let mut msg = json!({"proxy_name":target, "protocol":protocol, "timestamp":timestamp,
        "sign_key":v1::token_key(&cfg.secret_key, timestamp)});
    // Pin both observations, DNS and all retransmissions to the same policy.
    let (revision, stun) = control.stun();
    if let Some(path) = path { path.stun_started(revision); }
    let mut discovery = prepare(&stun, cfg.nat_traversal.as_ref(), &mut msg, |stats, mapping, show| {
        if let Some(path) = path { path.stun_result(stats, mapping, show); }
    }).await?;
    if let Some(path) = path { path.stage("coordination"); }
    let plan: Plan = serde_json::from_value(control.exchange(b'i', msg).await?)?;
    ensure!(
        plan.protocol == protocol,
        "gateway selected a different XTCP protocol"
    );
    if let Some(path) = path {
        match plan.detect_behavior.role.as_str() {
            "sender" => path.peer_strategy(plan.detect_behavior.mode, "sender"),
            "receiver" => path.peer_strategy(plan.detect_behavior.mode, "receiver"),
            _ => path.stage("peer"),
        }
    }
    let (peer, source, extra) = punch(&mut discovery, plan, &cfg.secret_key, cfg.nat_traversal.as_ref()).await?;
    let udp = discovery.socket;
    if let Some(path) = path { path.transport(source, extra); }
    if protocol == "kcp" {
        let started = tokio::time::Instant::now();
        let result = kcp::Client::connect(udp, peer, log, cfg.rfrp_peer_timeout).await;
        if let Some(path) = path { path.kcp_startup(started.elapsed()); }
        return result.map(Tunnel::Kcp);
    }
    let mut tls = crate::tls::frp_compat_tls_client();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut client = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    client.transport_config(peer_transport(options, cfg.rfrp_peer_timeout)?);
    let endpoint = endpoint(udp, None)?;
    Ok(Tunnel::Quic(
        timeout(
            HANDSHAKE_TIMEOUT,
            endpoint.connect_with(client, peer, &peer.ip().to_string())?,
        )
        .await??,
    ))
}

// Only the peer transport gets these settings. The control connection may
// have different idle and keepalive requirements.
fn quic_timing(options: Options, seconds: Option<u32>) -> (Duration, Option<Duration>) {
    let Some(seconds) = seconds else { return (options.idle(), options.keepalive()); };
    let idle = options.idle().min(Duration::from_secs(seconds.into()));
    let ping = options.keepalive().map_or(idle / 3, |period| period.min(idle / 3));
    (idle, Some(ping))
}

fn peer_transport(options: Options, seconds: Option<u32>) -> Result<Arc<quinn::TransportConfig>> {
    let mut transport = options.transport()?;
    if seconds.is_some() {
        let (idle, ping) = quic_timing(options, seconds);
        let inner = Arc::get_mut(&mut transport).context("shared XTCP QUIC settings")?;
        inner.max_idle_timeout(Some(idle.try_into()?)).keep_alive_interval(ping);
    }
    Ok(transport)
}

pub(super) async fn provide(
    control: Control,
    config: Arc<Config>,
    proxies: Arc<SessionProxies>,
    backend: Arc<super::Backend>,
    start: Value,
    sid: String,
) -> Result<()> {
    ensure!(!sid.is_empty() && sid.len() <= 256, "invalid XTCP notice");
    let name = start["proxy_name"].as_str().context("missing XTCP name")?;
    let proxy = &backend.proxy;
    let stats = config.status.xtcp_provider(name, backend.generation);
    let (revision, stun) = control.stun();
    let attempt = stats.as_ref().map(|stats| stats.begin(revision));
    let mut stage = "stun";
    let mut retired = backend.retired.subscribe();
    let key = v1::stream_key(proxy.secret_key.as_bytes());
    let negotiate = async {
        let mut msg = json!({"proxy_name":name, "sid":sid});
        let mut discovery = prepare(&stun, proxy.nat_traversal.as_ref(), &mut msg, |stats, mapping, _| {
            if let (Some(attempt), Some(mapping)) = (&attempt, mapping) { attempt.observed(mapping, stats); }
        }).await?;
        stage = "coordination";
        let plan: Plan = serde_json::from_value(control.exchange(b'n', msg).await?)?;
        ensure!(plan.sid == sid, "XTCP provider session mismatch");
        let use_kcp = plan.protocol == "kcp";
        stage = "peer";
        let peer = punch(&mut discovery, plan, &proxy.secret_key, proxy.nat_traversal.as_ref()).await;
        let _ = control
            .send
            .try_send((b'6', json!({"sid":sid, "success":peer.is_ok()})));
        let (peer, _, _) = peer?;
        if let Some(attempt) = &attempt { attempt.matched(); }
        stage = "transport";
        let udp = discovery.socket;
        Ok::<_, anyhow::Error>(if use_kcp {
            Provider::Kcp(kcp::Server::accept(udp, peer, &config.log, proxy.rfrp_peer_timeout).await?)
        } else {
            Provider::Quic(accept_peer(udp, peer, config.transport.quic, proxy.rfrp_peer_timeout).await?)
        })
    };
    let result = tokio::select! {
        biased;
        _ = retired.wait_for(|state| *state != super::RouteState::Active) => return Ok(()),
        connection = negotiate => connection,
    };
    let mut conn = match result {
        Ok(conn) => conn,
        Err(error) => {
            if let Some(attempt) = attempt { attempt.failed(strategy_failure(&error).unwrap_or(stage)); }
            return Err(error);
        }
    };
    let mut tunnel = attempt.map(|a| a.established(matches!(conn, Provider::Kcp(_))));
    let mut flows = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = retired.wait_for(|state| *state == super::RouteState::Removed) => break,
            Some(done) = flows.join_next(), if !flows.is_empty() => {
                if let Err(error) = done? { config.log.warn(format_args!("XTCP backend stream ended: {error:#}")); }
            }
            opened = conn.next() => {
                if !matches!(opened, Ok(Some(_))) {
                    if let Some(tunnel) = &mut tunnel { tunnel.ended(conn.close_cause(opened.as_ref().err())); }
                }
                let Some(stream) = opened? else { return Ok(()) };
                let Ok(permit) = proxies.xtcp_streams.clone().try_acquire_owned() else {
                    if let Some(stats) = &stats { stats.rejected(); }
                    continue;
                };
                // The peer tunnel is an idle transport, not a transfer. Only
                // accepted streams pin it. Refuse later opens individually so
                // the KCP driver continues serving already accepted streams.
                let transfer = config.stream_transfers.as_ref().map(|tracker| tracker.token());
                let Some(current) = proxies.get(name) else { continue };
                if !current.retired.same_channel(&backend.retired) { break; }
                if !current.available.load(std::sync::atomic::Ordering::Acquire) {
                    if let Some(stats) = &stats { stats.rejected(); }
                    continue;
                }
                let stats = stats.clone();
                let flow = stats.as_ref().map(|s| s.stream());
                let start = start.clone();
                let config = config.clone();
                flows.spawn(async move {
                    let _transfer = transfer;
                    let _permit = permit;
                    let name = start["proxy_name"].as_str().context("missing proxy name")?;
                    let proxy = &current.proxy;
                    let work = work_v1::wrap_client(stream, proxy.transport.use_compression,
                        proxy.transport.use_encryption.then_some(key), current.limiter.as_ref());
                    let work = crate::status::provider::Metered::new(work.compat(), stats);
                    let result = forward_backend(work, &current, name, &start, &config, None).await;
                    if let Some(flow) = flow {
                        if result.is_err() { flow.error(); }
                    }
                    result
                });
            }
        }
    }
    if let Some(tunnel) = &mut tunnel { tunnel.ended("withdrawn"); }
    flows.shutdown().await;
    conn.revoke().await;
    Ok(())
}

enum Provider {
    #[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
    Quic(s2n_quic::Connection),
    #[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
    Quic(quinn::Connection),
    Kcp(kcp::Server),
}

impl Provider {
    fn close_cause(&self, error: Option<&anyhow::Error>) -> &'static str {
        match self {
            Self::Kcp(conn) => conn.close_cause(),
            #[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
            Self::Quic(conn) => {
                if conn.query_event_context(|ctx: &quic_events::Close| ctx.idle).unwrap_or(false)
                    || matches!(error.and_then(|e| e.downcast_ref::<s2n_quic::connection::Error>()),
                                Some(s2n_quic::connection::Error::IdleTimerExpired { .. })) {
                    "quic_idle_timeout"
                } else if error.is_some() { "quic_error" } else { "quic_closed" }
            }
            #[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
            Self::Quic(conn) => match conn.close_reason() {
                Some(quinn::ConnectionError::TimedOut) => "quic_idle_timeout",
                _ if error.is_some() => "quic_error",
                _ => "quic_closed",
            },
        }
    }

    async fn revoke(self) {
        match self {
            #[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
            Self::Quic(conn) => conn.close(0u32.into()),
            #[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
            Self::Quic(conn) => conn.close(0u8.into(), b"XTCP route withdrawn"),
            Self::Kcp(conn) => conn.revoke().await,
        }
    }

    async fn next(&mut self) -> Result<Option<PeerStream>> {
        match self {
            Self::Quic(conn) => Ok(peer_stream(conn)
                .await?
                .map(|s| Box::new(TokioAsyncReadCompatExt::compat(s)) as PeerStream)),
            Self::Kcp(conn) => Ok(conn.next().await.map(|s| Box::new(s) as PeerStream)),
        }
    }
}

// s2n maps an expired idle timer to a normal end of the incoming stream
// list. Record the precise event on this connection, never on the listener.
#[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
mod quic_events {
    use s2n_quic::provider::event::{events, Subscriber};

    pub(super) struct Monitor;
    pub(super) struct Close { pub(super) idle: bool }

    impl Subscriber for Monitor {
        type ConnectionContext = Close;

        fn create_connection_context(&mut self, _: &events::ConnectionMeta, _: &events::ConnectionInfo) -> Close {
            Close { idle: false }
        }

        fn on_connection_closed(&mut self, ctx: &mut Close, _: &events::ConnectionMeta, event: &events::ConnectionClosed) {
            ctx.idle = matches!(event.error, s2n_quic::connection::Error::IdleTimerExpired { .. });
        }
    }
}

// Official frpc 0.72.0 sends the UDP endpoint (including the port) as SNI.
// s2n-tls accepts this on the dedicated single-certificate XTCP listener.
#[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
async fn accept_peer(udp: UdpSocket, peer: SocketAddr, options: Options, seconds: Option<u32>) -> Result<s2n_quic::Connection> {
    use s2n_quic::provider::{io::tokio::Builder, tls::default::Server};
    udp.connect(peer).await?;
    let io = Builder::default()
        .with_rx_socket(udp.into_std()?)?
        .build()?;
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let tls = Server::builder()
        .with_application_protocols([ALPN])?
        .with_certificate(
            cert.cert.pem().as_str(),
            cert.key_pair.serialize_pem().as_str(),
        )?
        .build()?;
    let (idle, ping) = quic_timing(options, seconds);
    let mut limits = s2n_quic::provider::limits::Limits::default()
        .with_max_idle_timeout(idle)?
        .with_max_open_remote_bidirectional_streams(options.streams())?;
    if let Some(interval) = ping {
        limits = limits.with_max_keep_alive_period(interval)?;
    }
    let mut server = s2n_quic::Server::builder()
        .with_event(quic_events::Monitor)?
        .with_limits(limits)?
        .with_io(io)?
        .with_tls(tls)?
        .start()
        .map_err(|error| anyhow::anyhow!("start XTCP QUIC server: {error}"))?;
    let mut conn = timeout(HANDSHAKE_TIMEOUT, server.accept())
        .await?
        .context("XTCP listener stopped")?;
    ensure!(conn.remote_addr()? == peer, "unexpected XTCP peer");
    conn.keep_alive(ping.is_some())?;
    Ok(conn)
}

#[cfg(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu")))]
async fn peer_stream(
    conn: &mut s2n_quic::Connection,
) -> Result<Option<s2n_quic::stream::BidirectionalStream>> {
    Ok(conn.accept_bidirectional_stream().await?)
}

#[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
async fn accept_peer(udp: UdpSocket, peer: SocketAddr, options: Options, seconds: Option<u32>) -> Result<quinn::Connection> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let pk = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], pk.into())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    server.migration(false);
    server.transport_config(peer_transport(options, seconds)?);
    let endpoint = endpoint(udp, Some(server))?;
    let conn = timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            let incoming = endpoint.accept().await.context("XTCP endpoint closed")?;
            if incoming.remote_address() == peer {
                return Ok::<_, anyhow::Error>(incoming.await?);
            }
            incoming.ignore();
        }
    })
    .await
    .context("XTCP QUIC peer did not connect")??;
    endpoint.set_server_config(None);
    Ok(conn)
}

#[cfg(not(any(all(unix, target_has_atomic = "64"), all(windows, target_env = "gnu"))))]
async fn peer_stream(
    conn: &mut quinn::Connection,
) -> Result<Option<tokio::io::Join<quinn::RecvStream, quinn::SendStream>>> {
    match conn.accept_bi().await {
        Ok((send, recv)) => Ok(Some(tokio::io::join(recv, send))),
        Err(
            quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed,
        ) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
