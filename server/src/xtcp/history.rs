//! XTCP history is advisory: eviction must never invalidate a live negotiation.
use super::{Attempt, Candidates};
use lru::LruCache;
use serde_json::{json, Value};
use std::{net::Ipv4Addr, num::NonZeroUsize, time::Duration};
use tokio::{sync::watch, time::Instant};

const MAX_PATHS: usize = 4096;
const MAX_REPORTS: usize = 1024;
const REPORT_WINDOW: Duration = Duration::from_secs(45);
const BATCH: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Network {
    ip: Ipv4Addr,
    ip_changed: bool,
    alternate_ip: Option<Ipv4Addr>,
    port_changed: bool,
    regular: bool,
    public: bool,
    pinned: bool,
    learn_port: bool,
    challenge: bool,
    multi_listen: bool,
    confirmed_step: bool,
    pair_listener: bool,
    ordinary_pair: bool,
    irregular: bool,
}

impl Network {
    fn from_candidates(peer: &Candidates) -> Self {
        let first = peer.mapped_addrs[0];
        let mut low = first.port();
        let mut high = low;
        let mut ip_changed = false;
        let mut public = false;
        // Extra sockets have unrelated local ports. They must not alter
        // the primary pair's NAT class or the identity of its history.
        let primary = if peer.rfrp_multi_listen { &peer.mapped_addrs[..2] } else { &peer.mapped_addrs[..] };
        for addr in primary {
            low = low.min(addr.port());
            high = high.max(addr.port());
            ip_changed |= addr.ip() != first.ip();
            public |= peer.assisted_addrs.iter().any(|a| a.ip() == addr.ip());
        }
        let ordinary_pair = peer.mapped_addrs.len() <= 2 && peer.ordinary();
        let learn_port = peer.rfrp_learn_peer_port && peer.mapped_addrs.len() == 2;
        Self {
            ip: *first.ip(),
            ip_changed,
            alternate_ip: (ip_changed && (ordinary_pair || peer.rfrp_multi_listen || peer.rfrp_peer_challenge || learn_port))
                .then(|| *peer.mapped_addrs[1].ip()),
            port_changed: low != high,
            regular: peer.regular_range().is_some(),
            public,
            pinned: peer.rfrp_pinned_peer,
            learn_port,
            challenge: peer.rfrp_peer_challenge && peer.mapped_addrs.len() == 2,
            multi_listen: peer.rfrp_multi_listen,
            confirmed_step: peer.rfrp_confirmed_step,
            pair_listener: peer.rfrp_pair_listener,
            // Fixed observations may already have been compacted to one
            // address. Preserve their shared strategy history.
            ordinary_pair,
            irregular: if peer.rfrp_multi_listen || learn_port {
                frp_wire::xtcp::irregular(first, peer.mapped_addrs[1])
            } else {
                !ip_changed && peer.mapped_addrs.len() == 2 && high - low > 5
            },
        }
    }

    fn fixed(self) -> bool {
        !self.ip_changed && !self.port_changed
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Path {
    scope: [u8; 32],
    provider: Network,
    visitor: Network,
}

impl Path {
    pub(super) fn new(scope: [u8; 32], provider: &Candidates, visitor: &Candidates) -> Self {
        Self {
            scope,
            provider: Network::from_candidates(provider),
            visitor: Network::from_candidates(visitor),
        }
    }

    fn mode(self) -> Mode {
        // A change of egress address rules out a regular port sequence.
        // A challenge sender can confirm either of a stock receiver's
        // two observed IPs. It still needs one stable or regular exit.
        let challenge = |a: Network, b: Network| a.challenge && (a.fixed() || a.regular)
            && b.ordinary_pair && (b.irregular || b.ip_changed);
        let can_challenge = challenge(self.provider, self.visitor) || challenge(self.visitor, self.provider);
        if can_challenge || ((self.provider.ordinary_pair || self.provider.multi_listen)
            && (self.visitor.ordinary_pair || self.visitor.multi_listen)) {
            let (a,b) = (self.provider, self.visitor);
            if (a.ip_changed && b.fixed()) || (b.ip_changed && a.fixed()) {
                return Mode::OneIrregular;
            }
            if (a.ip_changed && b.regular) || (b.ip_changed && a.regular) {
                return Mode::IrregularRegular;
            }
        }
        // A multi-listener receiver advertises exact mapped addresses. A
        // standard frpc sender can consume them without protocol extensions.
        let multiple = |a: Network, b: Network| a.irregular && a.multi_listen
            && !b.pinned && !b.learn_port && !b.challenge;
        if (self.provider.ordinary_pair && self.visitor.ordinary_pair)
            || (self.provider.pinned && self.visitor.pinned)
            || (self.provider.learn_port && self.visitor.learn_port)
            || can_challenge
            || multiple(self.provider, self.visitor) || multiple(self.visitor, self.provider) {
            let (a, b) = (self.provider, self.visitor);
            if (a.irregular && b.fixed()) || (b.irregular && a.fixed()) {
                return Mode::OneIrregular;
            }
            if (a.irregular && b.regular) || (b.irregular && a.regular) {
                return Mode::IrregularRegular;
            }
        }
        match (self.provider.regular, self.visitor.regular) {
            (true, true) => Mode::BothRegular,
            (true, false) if self.visitor.fixed() => Mode::OneRegular,
            (false, true) if self.provider.fixed() => Mode::OneRegular,
            _ => Mode::Fixed,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Mode {
    Fixed = 0,
    OneRegular = 1,
    OneIrregular = 2,
    BothRegular = 3,
    IrregularRegular = 4,
}

#[derive(Clone, Copy)]
pub(super) struct Choice {
    path: Path,
    generation: u64,
    index: usize,
}

// Preserve the v0.72.0 mode-0 strategy indices. Stagger the first six
// senders on the endpoint instead of blocking the gateway control loop.
const FIXED: [(bool, u8, u32); 10] = [
    // provider sends, receiver TTL, sender delay (ms)
    (true, 7, 250), (false, 7, 250),
    (true, 4, 250), (false, 4, 250),
    (true, 0, 250), (false, 0, 250),
    (true, 0, 5000), (true, 0, 10000),
    (false, 0, 5000), (false, 0, 10000),
];

impl Choice {
    // Only pair two explicitly capable endpoints. Keep the raw lists in
    // both offers so the peers can independently verify the selected slot.
    pub(super) fn listener_pair(self, provider: &Candidates, visitor: &Candidates) -> Option<usize> {
        if self.path.mode() != Mode::Fixed || !provider.rfrp_pair_listener || !visitor.rfrp_pair_listener {
            return None;
        }
        let listeners = if provider.rfrp_confirmed_step && visitor.rfrp_multi_listen {
            visitor
        } else if visitor.rfrp_confirmed_step && provider.rfrp_multi_listen {
            provider
        } else { return None };
        let count = listeners.mapped_addrs.len().saturating_sub(2);
        (count > 0).then(|| self.index % count)
    }

    pub(super) fn plans(self, provider: &Candidates, visitor: &Candidates) -> (Value, Value) {
        use frp_wire::xtcp::{LAN_STAGGER_MS, LAN_WAIT_MS};
        let mut owner = self.behavior(true, visitor);
        let mut reader = self.behavior(false, provider);
        // Only the endpoints know their interface masks. A receiver may
        // spend the first LAN window on a candidate the sender has already
        // rejected. Coordinate the original send, including stock frpc, via
        // its existing delay field. Never retain interface hints in history.
        if matches!(self.path.mode(), Mode::OneIrregular | Mode::IrregularRegular)
            && self.path.provider.ordinary_pair && self.path.visitor.ordinary_pair
            && !provider.assisted_addrs.is_empty() && !visitor.assisted_addrs.is_empty()
        {
            let sender = if owner["role"] == "sender" { &mut owner } else { &mut reader };
            sender["send_delay_ms"] = (LAN_WAIT_MS + LAN_STAGGER_MS).into();
        }
        (owner, reader)
    }

    fn behavior(self, provider: bool, peer: &Candidates) -> Value {
        let mode = self.path.mode();
        let (provider_sends, ttl, delay) = match mode {
            Mode::Fixed => FIXED[self.index],
            Mode::OneRegular => (
                self.path.provider.regular,
                [7, 4, 0][self.index / 2],
                [250, 2000][self.index % 2],
            ),
            Mode::BothRegular => (self.index < 3, [7, 4, 0][self.index % 3], 250),
            Mode::OneIrregular | Mode::IrregularRegular => (
                self.path.provider.fixed() || self.path.provider.regular, 0, 250,
            ),
        };
        let sender = provider == provider_sends;
        let mut behavior = if sender {
            json!({"mode":mode as u8, "role":"sender", "send_delay_ms":delay, "read_timeout":5000})
        } else {
            json!({"mode":mode as u8, "role":"receiver", "ttl":ttl, "read_timeout":5000 + delay})
        };
        if mode == Mode::BothRegular || (mode == Mode::OneRegular && !sender) {
            if let Some((from, to)) = peer.regular_range() {
                behavior["candidate_ports"] = json!([{"from":from, "to":to}]);
            }
        }
        // A stock receiver needs the next regular mapping, even when
        // neither peer uses a Rust extension. Compute it from this session,
        // never from a prior session's port number.
        let receiver = if provider { self.path.provider } else { self.path.visitor };
        if mode == Mode::IrregularRegular && !sender && (peer.rfrp_peer_challenge || receiver.ordinary_pair) {
            if let [a, b] = peer.mapped_addrs.as_slice() {
                let next = 2 * i32::from(b.port()) - i32::from(a.port());
                if (1..=65535).contains(&next) {
                    behavior["candidate_ports"] = json!([{"from":next,"to":next}]);
                }
            }
        }
        behavior
    }
}

struct Scores {
    updated: Instant,
    generation: u64,
    values: [i8; FIXED.len()],
}

struct Outstanding {
    created: Instant,
    owner: String,
    alive: watch::Receiver<()>,
    choice: Choice,
    attempt: Attempt,
}

pub(super) struct History {
    retention: Duration,
    generation: u64,
    paths: LruCache<Path, Scores>,
    reports: LruCache<String, Outstanding>,
}

impl History {
    pub(super) fn new(retention: Duration) -> Self {
        Self {
            retention,
            generation: 0,
            paths: LruCache::new(NonZeroUsize::new(MAX_PATHS).unwrap()),
            reports: LruCache::new(NonZeroUsize::new(MAX_REPORTS).unwrap()),
        }
    }

    pub(super) fn select(&mut self, path: Path) -> Choice {
        let now = Instant::now();
        let mode = path.mode();
        if !self.paths.peek(&path).is_some_and(|s| now - s.updated < self.retention) {
            self.generation = self.generation.wrapping_add(1);
            let values = if mode == Mode::Fixed {
                // When both sides have irregular observations, use the
                // explicitly opted-in endpoint as the initial sender. A
                // failed attempt can still rotate through ordinary roles.
                let preferred = |a: Network, b: Network| a.challenge && b.ordinary_pair
                    && (a.irregular || a.ip_changed) && (b.irregular || b.ip_changed);
                FIXED.map(|(provider_sends, _, _)| {
                    i8::from(if preferred(path.provider, path.visitor) {
                        provider_sends
                    } else if preferred(path.visitor, path.provider) || path.provider.public {
                        !provider_sends
                    } else {
                        path.visitor.public && provider_sends
                    })
                })
            } else {
                [0; FIXED.len()]
            };
            self.paths.put(path, Scores { updated: now, generation: self.generation, values });
        }
        let scores = self.paths.get_mut(&path).unwrap();
        scores.updated = now;
        // Pick the first maximum. Unreported attempts must also try a different
        // strategy next time. Rebase equally to avoid underflow after many misses.
        let count = match mode {
            Mode::Fixed => FIXED.len(),
            Mode::OneRegular | Mode::BothRegular => 6,
            Mode::OneIrregular | Mode::IrregularRegular => 1,
        };
        let values = &mut scores.values[..count];
        let index = (0..count).min_by_key(|&i| -values[i]).unwrap();
        if values[index] <= -32 {
            values.iter_mut().for_each(|v| *v += 32);
        }
        values[index] -= 1;
        Choice { path, generation: scores.generation, index }
    }

    pub(super) fn expect(&mut self, sid: &str, owner: &str, alive: watch::Receiver<()>, choice: Choice, attempt: Attempt) {
        self.reports.put(sid.to_owned(), Outstanding {
            created: Instant::now(), owner: owner.to_owned(), alive, choice, attempt,
        });
    }

    pub(super) fn report(&mut self, sid: &str, owner: &str, success: bool) -> Option<(u8, usize)> {
        let pending = self.reports.peek(sid)?;
        if pending.owner != owner || !pending.attempt.delivered() {
            return None;
        }
        let report = self.reports.pop(sid)?;
        let now = Instant::now();
        if now - report.created >= REPORT_WINDOW || report.alive.has_changed().is_err() {
            return None;
        }
        let Choice { path, generation, index } = report.choice;
        let scores = self.paths.peek(&path)?;
        if scores.generation != generation || now - scores.updated >= self.retention {
            return None;
        }
        if success {
            let scores = self.paths.get_mut(&path)?;
            scores.values[index] = (scores.values[index] + 2).min(10);
            scores.updated = now;
        }
        let mode = path.mode() as u8;
        report.attempt.reported(success, mode, index, report.created);
        Some((mode, index))
    }

    pub(super) fn prune_batch(&mut self) -> bool {
        let now = Instant::now();
        for _ in 0..BATCH {
            if self.reports.peek_lru().is_some_and(|(_, r)| now - r.created >= REPORT_WINDOW) {
                self.reports.pop_lru();
            } else if self.paths.peek_lru().is_some_and(|(_, s)| now - s.updated >= self.retention) {
                self.paths.pop_lru();
            } else {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    const HOUR: Duration = Duration::from_secs(3600);

    fn sent() -> Attempt {
        let attempt = Attempt::new(Default::default(), "quic");
        attempt.sent();
        attempt.sent();
        attempt
    }

    fn path(id: u32) -> Path {
        let provider = Candidates::parse(&json!({"mapped_addrs":["192.0.2.2:8080"]})).unwrap();
        let visitor = Candidates::parse(&json!({"mapped_addrs":["192.0.2.3:9090"]})).unwrap();
        let mut scope = [0; 32];
        scope[..4].copy_from_slice(&id.to_be_bytes());
        Path::new(scope, &provider, &visitor)
    }

    #[test]
    fn mode_zero_cycles_all_roles_and_timing_without_score_underflow() {
        let mut history = History::new(HOUR);
        let key = path(0);
        let peer = Candidates::parse(&json!({"mapped_addrs":["192.0.2.2:8080"]})).unwrap();
        for i in 0..5000 {
            let choice = history.select(key);
            assert_eq!(choice.index, i % 10);
            let sender = choice.behavior(matches!(choice.index, 0 | 2 | 4 | 6 | 7), &peer);
            let receiver = choice.behavior(!matches!(choice.index, 0 | 2 | 4 | 6 | 7), &peer);
            assert_eq!(sender["role"], "sender");
            assert_eq!(receiver["role"], "receiver");
            assert_eq!(sender["read_timeout"], 5000);
            assert_eq!(receiver["read_timeout"], 5000 + sender["send_delay_ms"].as_u64().unwrap());
            assert_eq!(receiver["ttl"], [7,7,4,4,0,0,0,0,0,0][i % 10]);
        }
    }

    #[test]
    fn public_receiver_preference_and_network_scope() {
        let mut history = History::new(HOUR);
        let mut key = path(0);
        assert_eq!(history.select(key).index, 0);
        assert_eq!(history.select(path(1)).index, 0);
        let mapped = |ports: [u16; 2], assisted: Vec<&str>| {
            Network::from_candidates(&Candidates::parse(&json!({
                "mapped_addrs":ports.map(|p| format!("192.0.2.2:{p}")),
                "assisted_addrs":assisted,
            })).unwrap())
        };
        key.provider = mapped([9000, 9000], vec![]);
        assert_eq!(history.select(key).index, 1);
        key.provider = mapped([9000, 9005], vec![]);
        assert!(key.provider.regular);
        assert_eq!(history.select(key).index, 0);
        key.provider = mapped([9000, 9006], vec![]);
        assert!(!key.provider.regular);
        assert_eq!(history.select(key).index, 0);
        key.provider = mapped([9000, 9000], vec!["192.0.2.2:9999"]);
        assert_eq!(history.select(key).index, 1);
        assert_eq!(history.select(key).index, 3);
    }

    fn observed(ip: &str, ports: &[u16]) -> Candidates {
        let addresses: Vec<_> = ports.iter().map(|p| format!("{ip}:{p}")).collect();
        Candidates::parse(&json!({"mapped_addrs":addresses})).unwrap()
    }

    #[test]
    fn xtcp_step_only_supplies_a_single_candidate_to_an_ordinary_fixed_peer() {
        let fixed = observed("192.0.2.1", &[5000,5000]);
        let peer = observed("192.0.2.2", &[8000,8017,8034]);
        let original = peer.mapped_addrs.clone();
        assert_eq!(peer.offers(&fixed).0.mapped_addrs, original);
        let mut req = json!({"mapped_addrs":original, "rfrp_confirmed_step":true});
        let peer = Candidates::parse(&req).unwrap();
        assert_eq!(peer.offers(&observed("192.0.2.1", &[5000,5011])).0.mapped_addrs, original);
        assert_eq!(peer.offers(&fixed).0.mapped_addrs, ["192.0.2.2:8051".parse::<std::net::SocketAddrV4>().unwrap()]);
        assert_eq!(peer.mapped_addrs, original);
        req["rfrp_multi_listen"] = true.into();
        assert!(Candidates::parse(&req).is_err());
        req["rfrp_multi_listen"] = false.into();
        req["mapped_addrs"][2] = "192.0.2.2:8035".into();
        assert!(Candidates::parse(&req).is_err());
    }

    #[test]
    fn xtcp_listener_pair_requires_both_capabilities_and_a_live_slot() {
        let mut history = History::new(HOUR);
        let mut step = observed("192.0.2.1", &[6000,6017,6034]);
        step.rfrp_confirmed_step = true;
        step.rfrp_pair_listener = true;
        let mut listeners = observed("192.0.2.2",&[7000,7017,7100,7200]);
        listeners.rfrp_multi_listen = true;
        let mut select = |p: &Candidates, v: &Candidates| {
            history.select(Path::new([0;32], p, v)).listener_pair(p,v)
        };
        assert_eq!(select(&step, &listeners), None);
        listeners.rfrp_pair_listener = true;
        for (a,b) in [(&step,&listeners),(&listeners,&step)] {
            assert_eq!(select(a,b), Some(0));
            assert_eq!(select(a,b), Some(1));
            assert_eq!(select(a,b), Some(0));
        }
        assert_eq!(select(&step,&step), None);
        assert_eq!(select(&listeners,&listeners), None);
        listeners.mapped_addrs.truncate(2);
        assert_eq!(select(&step,&listeners), None);
        assert!(Candidates::parse(&json!({"mapped_addrs":["192.0.2.1:3000"],
            "rfrp_pair_listener":true})).is_err());
    }

    #[test]
    fn xtcp_step_pairs_both_orders_with_small_steps_without_rewriting_evidence() {
        use frp_wire::xtcp::CandidateKind;
        let mut step = observed("192.0.2.1", &[6000,6017,6034]);
        step.rfrp_confirmed_step = true;
        for (b, target) in [(4995,4990),(5001,5002)] {
            let small = observed("192.0.2.2", &[5000,b]);
            let (a,z) = step.offers(&small);
            let (y,x) = small.offers(&step);
            assert_eq!(a.kind, CandidateKind::PredictedStep);
            assert_eq!(z.kind, CandidateKind::PredictedRegular);
            assert_eq!(a.mapped_addrs, x.mapped_addrs);
            assert_eq!(z.mapped_addrs, y.mapped_addrs);
            assert_eq!(a.mapped_addrs[0].port(), 6051);
            assert_eq!(z.mapped_addrs[0].port(), target);
            assert!(Path::new([0;32],&small,&step).mode() == Mode::Fixed);
        }
        for ports in [[65530,65534],[1030,1025],[5000,5006]] {
            let small = observed("192.0.2.2",&ports);
            let (a,b) = step.offers(&small);
            assert_eq!(a.mapped_addrs, step.mapped_addrs);
            assert_eq!(b.mapped_addrs, small.mapped_addrs);
        }
        let mut listeners = observed("192.0.2.2",&[7000,7017,7034]);
        listeners.rfrp_multi_listen = true;
        let (a,b) = step.offers(&listeners);
        assert_eq!(a.kind, CandidateKind::Step);
        assert_eq!(b.kind, CandidateKind::Listeners);
        assert_eq!(b.mapped_addrs, listeners.mapped_addrs);
    }

    #[test]
    fn xtcp_lan_window_follows_current_advertisements_and_only_the_sender() {
        let mut history = History::new(HOUR);
        for ports in [[7100,7100], [7100,7101]] {
            let mut steady = observed("192.0.2.1",&ports);
            let mut irregular = observed("192.0.2.2",&[5000,5017]);
            for (a,b,delay) in [(true,true,750),(false,true,250),(true,false,250),(false,false,250)] {
                steady.assisted_addrs = a.then(|| "10.1.0.1:6000".parse().unwrap()).into_iter().collect();
                irregular.assisted_addrs = b.then(|| "10.1.0.2:5000".parse().unwrap()).into_iter().collect();
                for (p,v,first) in [(&steady,&irregular,true), (&irregular,&steady,false)] {
                    let choice = history.select(Path::new([7;32], p, v));
                    let (provider,visitor) = choice.plans(p, v);
                    let (sender,receiver) = if first { (provider, visitor) } else { (visitor, provider) };
                    assert_eq!(receiver, choice.behavior(!first,&steady));
                    let mut expected = choice.behavior(first,&irregular);
                    expected["send_delay_ms"] = delay.into();
                    assert_eq!(sender,expected);
                }
            }
        }
        let mut fixed = observed("192.0.2.1",&[7100,7100]);
        fixed.assisted_addrs.push("10.1.0.1:6000".parse().unwrap());
        let choice = history.select(Path::new([3;32], &fixed, &fixed));
        assert_eq!(choice.plans(&fixed,&fixed),
                   (choice.behavior(true,&fixed),choice.behavior(false,&fixed)));
    }

    #[test]
    fn mode_one_assigns_the_regular_side_to_send_and_updates_its_range() {
        let fixed = observed("192.0.2.3", &[3700, 3700]);
        let regular = observed("192.0.2.2", &[4700, 4701]);
        let moved = observed("192.0.2.2", &[8100, 8095]);
        for provider_sends in [true, false] {
            let mut history = History::new(HOUR);
            let path = |peer: &Candidates| if provider_sends {
                Path::new([1; 32], peer, &fixed)
            } else {
                Path::new([1; 32], &fixed, peer)
            };
            for i in 0..6 {
                let choice = history.select(path(&regular));
                assert_eq!(choice.index, i);
                let sender = choice.behavior(provider_sends, &fixed);
                let receiver = choice.behavior(!provider_sends, &regular);
                let delay = [250, 2000][i % 2];
                let ttl = [7, 4, 0][i / 2];
                assert_eq!(sender, json!({"mode":1, "role":"sender",
                    "send_delay_ms":delay, "read_timeout":5000}));
                assert_eq!(receiver, json!({"mode":1, "role":"receiver",
                    "ttl":ttl, "read_timeout":5000 + delay,
                    "candidate_ports":[{"from":4695, "to":4707}]}));
            }
            let next = history.select(path(&moved));
            assert_eq!(history.paths.len(), 1);
            assert_eq!(next.index, 0);
            assert_eq!(next.behavior(!provider_sends, &moved)["candidate_ports"],
                       json!([{"from":8085, "to":8105}]));
        }
    }

    #[test]
    fn mode_three_bounds_both_ranges_and_reverses_roles_without_underflow() {
        let provider = observed("192.0.2.2", &[65533, 65535]);
        let visitor = observed("192.0.2.3", &[4, 1]);
        let mut history = History::new(HOUR);
        let key = Path::new([2; 32], &provider, &visitor);
        for i in 0..2000 {
            let choice = history.select(key);
            assert_eq!(choice.index, i % 6);
            if i >= 6 { continue; }
            let p = choice.behavior(true, &visitor);
            let v = choice.behavior(false, &provider);
            assert_eq!(p["candidate_ports"], json!([{"from":1, "to":9}]));
            assert_eq!(v["candidate_ports"], json!([{"from":65528, "to":65535}]));
            let (sender, receiver) = if i < 3 { (p, v) } else { (v, p) };
            assert_eq!(sender["mode"], 3);
            assert_eq!(receiver["mode"], 3);
            assert_eq!(sender["role"], "sender");
            assert_eq!(receiver["role"], "receiver");
            assert_eq!(sender["send_delay_ms"], 250);
            assert_eq!(receiver["ttl"], [7, 4, 0][i % 3]);
            assert_eq!(receiver["read_timeout"], 5250);
        }
    }

    #[test]
    fn xtcp_multi_egress_history_follows_primary_pairs_only() {
        let split = |ip: &str, extra: &str| Candidates::parse(&json!({
            "mapped_addrs":["192.0.2.1:6000",format!("{ip}:6000"),extra],
            "rfrp_multi_listen": true
        }));
        let a = split("192.0.2.2","192.0.2.1:6020").unwrap();
        let b = split("192.0.2.2","192.0.2.2:6080").unwrap();
        let c = split("192.0.2.3","192.0.2.3:6020").unwrap();
        assert!(split("192.0.2.2","192.0.2.3:6010").is_err());
        assert!(split("192.0.2.2","192.0.2.2:6000").is_err());
        assert!(split("169.254.3.4","192.0.2.1:6030").is_err());
        let key = |peer: &Candidates| Path::new([0;32],&a,peer);
        assert!(key(&a) == key(&b) && key(&b) != key(&c));
        assert!(!key(&a).visitor.port_changed);
        let mut history = History::new(HOUR);
        assert_eq!(key(&b).mode() as u8,0);
        assert_eq!(history.select(key(&a)).index,0);
        assert_eq!(history.select(key(&b)).index,1);
        assert_eq!(history.select(key(&c)).index,0);
        for (ports, mode) in [([7100,7100],2),([7100,7103],4)] {
            let mut other = observed("192.0.2.4",&ports);
            for multi in [true,false] {
                other.rfrp_multi_listen = multi;
                let choice = history.select(key(&other));
                let policy = choice.behavior(false,&a);
                assert_eq!(policy["mode"],mode);
                assert_eq!(policy["role"],"sender");
                assert!(policy.get("candidate_ports").is_none());
                assert!(policy.get("send_random_ports").is_none());
            }
        }
    }

    #[test]
    fn multi_listener_selects_receiver_for_standard_or_upgraded_sender() {
        let mapped = |ports: &[u16]| serde_json::json!({
            "mapped_addrs": ports.iter().map(|p| format!("192.0.2.4:{p}")).collect::<Vec<_>>(),
            "rfrp_multi_listen": true
        });
        let receiver = Candidates::parse(&mapped(&[7000,7030,8000,9000])).unwrap();
        for (ports, mode) in [([4100,4100], 2), ([4100,4101], 4)] {
            let mut sender = observed("192.0.2.2", &ports);
            for multi in [false, true] {
                sender.rfrp_multi_listen = multi;
                let mut history = History::new(HOUR);
                let choice = history.select(Path::new([0;32], &receiver, &sender));
                let policy = choice.behavior(false, &receiver);
                assert_eq!(policy["mode"], mode);
                assert_eq!(policy["role"], "sender");
                assert!(policy.get("send_random_ports").is_none());
            }
        }
        for bad in [&[7000][..], &[7000,7000,7001], &[7000,7030,7000], &[7000,7030,1,2,3,4,5]] {
            assert!(Candidates::parse(&mapped(bad)).is_err());
        }
    }

    #[test]
    fn xtcp_challenge_mode_zero_prefers_opted_in_sender_for_both_roles() {
        let mut sender = observed("192.0.2.1", &[5000, 5041]);
        sender.rfrp_peer_challenge = true;
        let receiver = observed("192.0.2.2", &[7100, 7111]);
        for provider in [true, false] {
            let (a, b) = if provider { (&sender, &receiver) } else { (&receiver, &sender) };
            let mut history = History::new(HOUR);
            let path = Path::new([0; 32], a, b);
            let choice = history.select(path);
            assert_eq!(choice.index, usize::from(!provider));
            let policy = choice.behavior(provider, &receiver);
            assert_eq!(policy["mode"], 0);
            assert_eq!(policy["role"], "sender");
            assert!(policy.get("send_random_ports").is_none());
            assert!((0..10).any(|_| history.select(path).behavior(provider, &receiver)["role"] == "receiver"));
        }
        let mut plain = observed("192.0.2.1", &[5000, 5041]);
        let default_role = |v: &Candidates| History::new(HOUR).select(Path::new([0; 32], &receiver, v)).index;
        assert_eq!(default_role(&plain), 0);
        plain.rfrp_peer_challenge = true;
        plain.mapped_addrs[1].set_port(5000);
        assert_eq!(Path::new([0; 32], &receiver, &plain).mode() as u8, 2);
    }

    #[test]
    fn xtcp_challenge_allows_only_a_stock_split_receiver() {
        let mut split = observed("192.0.2.3", &[7100, 7100]);
        split.mapped_addrs[1].set_ip(Ipv4Addr::new(192, 0, 2, 5));
        for (ports, mode) in [([8100, 8100], 2), ([8100, 8096], 4)] {
            let mut sender = observed("192.0.2.4", &ports);
            sender.rfrp_peer_challenge = true;
            for owner in [true, false] {
                let (p, v) = if owner { (&sender, &split) } else { (&split, &sender) };
                let choice = History::new(HOUR).select(Path::new([0; 32], p, v));
                let policy = choice.behavior(owner, &split);
                assert_eq!(policy["mode"], mode);
                assert_eq!(policy["role"], "sender");
                assert!(policy.get("send_random_ports").is_none());
                assert_eq!(choice.behavior(!owner, &sender)["role"], "receiver");
            }
            split.rfrp_learn_peer_port = true;
            assert_eq!(Path::new([0; 32], &sender, &split).mode() as u8, 0);
            split.rfrp_learn_peer_port = false;
        }
    }

    #[test]
    fn xtcp_challenge_only_selects_a_single_stock_receiver_destination() {
        let mut changed = observed("192.0.2.3", &[7100,7147]);
        for (ports, mode, target) in [([8100,8100], 2, None), ([8100,8096], 4, Some(8092))] {
            let mut sender = observed("192.0.2.4", &ports);
            sender.rfrp_peer_challenge = true;
            for provider_sends in [true, false] {
                let (p,v) = if provider_sends { (&sender,&changed) } else { (&changed,&sender) };
                let choice = History::new(HOUR).select(Path::new([0;32],p,v));
                let policy = choice.behavior(!provider_sends,&sender);
                assert_eq!(policy["mode"],mode);
                assert_eq!(policy["role"],"receiver");
                assert_eq!(policy.get("candidate_ports").cloned(),target.map(|n| json!([{"from":n,"to":n}])));
                assert!(policy.get("listen_random_ports").is_none());
                assert!(choice.behavior(provider_sends,&changed).get("send_random_ports").is_none());
            }
            changed.rfrp_peer_challenge = true;
            assert_eq!(Path::new([0;32],&sender,&changed).mode() as u8,0);
            changed.rfrp_peer_challenge = false;
        }
        assert!(Candidates::parse(&json!({"mapped_addrs":["192.0.2.4:9999"],
            "rfrp_peer_challenge":true,"rfrp_multi_listen":true})).is_err());
    }

    #[test]
    fn xtcp_learning_separates_exit_pairs_and_never_predicts_across_ips() {
        let mut changing = observed("192.0.2.1", &[7000, 7001]);
        changing.rfrp_learn_peer_port = true;
        changing.mapped_addrs[1].set_ip(Ipv4Addr::new(192, 0, 2, 2));
        for (ports, mode) in [([8000,8000], 2), ([8000,8003], 4), ([8000,8020], 0)] {
            let mut other = observed("192.0.2.4", &ports);
            assert_eq!(Path::new([0;32], &changing, &other).mode() as u8, 0);
            other.rfrp_learn_peer_port = true;
            let path = Path::new([0;32], &changing, &other);
            assert_eq!(path.mode() as u8, mode);
            assert_eq!(Path::new([0;32], &other, &changing).mode() as u8, mode);
            changing.mapped_addrs[1].set_ip(Ipv4Addr::new(192, 0, 2, 3));
            assert!(Path::new([0;32], &changing, &other) != path);
            changing.mapped_addrs[1].set_ip(Ipv4Addr::new(192, 0, 2, 2));
        }
    }

    #[test]
    fn learning_requires_two_opt_ins_and_keeps_the_fixed_policy_separate() {
        let mut irregular = observed("192.0.2.3", &[7100,7147]);
        irregular.rfrp_learn_peer_port = true;
        for (ports, expected) in [([8100,8100], 2), ([8100,8096], 4)] {
            let mut reachable = observed("192.0.2.4", &ports);
            let mode = |a: &Candidates, b: &Candidates| Path::new([1;32], a, b).mode() as u8;
            assert_eq!(mode(&irregular, &reachable), 0);
            reachable.rfrp_pinned_peer = true;
            assert_eq!(mode(&irregular, &reachable), 0);
            reachable.rfrp_pinned_peer = false;
            reachable.rfrp_learn_peer_port = true;
            assert_eq!(mode(&irregular, &reachable), expected);
            assert_eq!(mode(&reachable, &irregular), expected);
        }
        assert!(Candidates::parse(&json!({"mapped_addrs":["192.0.2.3:9999"],
            "rfrp_pinned_peer":true, "rfrp_learn_peer_port":true})).is_err());
    }

    #[test]
    fn pinned_roles_require_mutual_support_and_two_consistent_observations() {
        let mut history = History::new(HOUR);
        for (ports, mode) in [([4100,4100], 2), ([4100,4101], 4)] {
            let mut other = observed("192.0.2.2", &ports);
            let mut changing = observed("192.0.2.3", &[7000, 7017]);
            changing.rfrp_pinned_peer = true;
            assert_eq!(Path::new([0; 32], &other, &changing).mode() as u8, 0);
            other.rfrp_pinned_peer = true;
            for (provider, visitor, role) in [(&other, &changing, "sender"), (&changing, &other, "receiver")] {
                let path = Path::new([0; 32], provider, visitor);
                for _ in 0..40 {
                    let choice = history.select(path);
                    let plan = choice.behavior(true, visitor);
                    assert_eq!(plan["mode"], mode);
                    assert_eq!(plan["role"], role);
                    assert_eq!(choice.index, 0);
                    assert_ne!(choice.behavior(false, provider)["role"], role);
                    for key in ["candidate_ports", "send_random_ports", "listen_random_ports"] {
                        assert!(plan.get(key).is_none());
                    }
                }
            }
            changing.mapped_addrs.push("192.0.2.3:7032".parse().unwrap());
            assert_eq!(Path::new([0; 32], &other, &changing).mode() as u8, 0);
        }
    }

    #[test]
    fn xtcp_single_irregular_pair_uses_stock_roles_without_random_ports() {
        let mut history = History::new(HOUR);
        let irregular = observed("192.0.2.3", &[7200,7206]);
        for (ports, mode, target) in [([4000,4000],2,None),([4000,4005],4,Some(4010)),
                                        ([4200,4199],4,Some(4198)),([65530,65535],4,None)] {
            let other = observed("192.0.2.2", &ports);
            for owner_sends in [true, false] {
                let (p,v) = if owner_sends { (&other,&irregular) } else { (&irregular,&other) };
                let choice = history.select(Path::new([3;32],p,v));
                let sender = choice.behavior(owner_sends,&irregular);
                let receiver = choice.behavior(!owner_sends,&other);
                assert_eq!(sender["mode"], mode);
                assert_eq!(sender["role"], "sender");
                assert_eq!(receiver["mode"], mode);
                assert_eq!(receiver["role"], "receiver");
                assert_eq!(receiver.get("candidate_ports").cloned(), target.map(|n| json!([{"from":n,"to":n}])));
                assert!(sender.get("candidate_ports").is_none());
                for plan in [sender,receiver] {
                    assert!(plan.get("listen_random_ports").is_none());
                    assert!(plan.get("send_random_ports").is_none());
                }
            }
        }
    }

    #[test]
    fn xtcp_egress_change_uses_stock_roles_and_keeps_address_pairs_separate() {
        let mut history = History::new(HOUR);
        for port in [7201,7202,7230] {
            let pair = |ip: &str| Candidates::parse(&json!({
                "mapped_addrs":["192.0.2.3:7201",format!("{ip}:{port}")]
            })).unwrap();
            let changed = pair("192.0.2.4");
            for (ports,mode) in [([4000,4000],2), ([4000,4002],4)] {
                let steady = observed("192.0.2.1",&ports);
                for sender in [true, false] {
                    let (p,v) = if sender { (&steady,&changed) } else { (&changed,&steady) };
                    let choice = history.select(Path::new([3;32], p, v));
                    let send = choice.behavior(sender, &changed);
                    let recv = choice.behavior(!sender, &steady);
                    assert_eq!(send["mode"],mode);
                    assert_eq!(send["role"],"sender");
                    assert_eq!(recv["role"],"receiver");
                    assert!(send.get("candidate_ports").is_none());
                    assert!(send.get("send_random_ports").is_none());
                    assert!(recv.get("listen_random_ports").is_none());
                    assert_eq!(recv.get("candidate_ports").cloned(),
                        (mode == 4).then(|| json!([{"from":4004,"to":4004}])));
                }
                assert!(Path::new([3;32], &steady, &changed) != Path::new([3;32], &steady, &pair("192.0.2.5")));
                let mut pinned = pair("192.0.2.4");
                pinned.rfrp_pinned_peer = true;
                assert_eq!(Path::new([3;32], &steady, &pinned).mode() as u8, 0);
            }
        }
    }

    #[test]
    fn ambiguous_observations_never_expand_peer_candidates() {
        let mut history = History::new(HOUR);
        let regular = observed("192.0.2.2", &[3700, 3701]);
        let changed_ip = Candidates::parse(&json!({
            "mapped_addrs":["192.0.2.3:7201", "192.0.2.4:7202", "192.0.2.3:7203"]
        })).unwrap();
        for peer in [
            changed_ip,
            observed("192.0.2.3", &[7200,7206,7212]),
            observed("192.0.2.3", &[7200, 7200, 7201]),
            observed("192.0.2.3", &[7200, 7201, 7202]),
        ] {
            let choice = history.select(Path::new([3; 32], &regular, &peer));
            for plan in [choice.behavior(true, &peer), choice.behavior(false, &regular)] {
                assert_eq!(plan["mode"], 0);
                assert!(plan.get("candidate_ports").is_none());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn regular_feedback_uses_the_delivered_mode_and_index_across_retries() {
        let mut history = History::new(HOUR);
        let (_owner, alive) = watch::channel(());
        let provider = observed("192.0.2.2", &[3200, 3201]);
        let feedback = super::super::Feedback::default();
        for (mode, visitor) in [(1, observed("192.0.2.3", &[6200, 6200])),
                                (3, observed("192.0.2.3", &[6200, 6201]))] {
            let key = Path::new([4; 32], &provider, &visitor);
            for (index, success) in [(0, false), (1, true)] {
                let choice = history.select(key);
                assert_eq!(choice.index, index);
                let attempt = Attempt::new(feedback.clone(), "kcp");
                attempt.sent();
                history.expect("sid", "owner", alive.clone(), choice, attempt.clone());
                assert_eq!(history.report("sid", "owner", success), None);
                attempt.sent();
                assert_eq!(history.report("sid", "other", success), None);
                assert_eq!(history.report("sid", "owner", success), Some((mode, index)));
                assert_eq!(history.report("sid", "owner", success), None);
                assert_eq!(feedback.snapshot()["last_report"], json!({
                    "mode":mode, "index":index, "protocol":"kcp", "success":success, "elapsed_ms":0
                }));
            }
            assert_eq!(history.select(key).index, 1);
        }
        assert_eq!(feedback.snapshot()["attempts"], 4);
        assert_eq!(feedback.snapshot()["successes"], 2);
        assert_eq!(feedback.snapshot()["failures"], 2);
    }

    #[tokio::test(start_paused = true)]
    async fn out_of_order_reports_deadline_and_idle_expiry() {
        let mut history = History::new(HOUR);
        let (_tx, alive) = watch::channel(());
        let key = path(0);
        let first = history.select(key);
        let second = history.select(key);
        history.expect("a", "owner", alive.clone(), first, sent());
        history.expect("b", "owner", alive.clone(), second, sent());
        advance(REPORT_WINDOW - Duration::from_millis(1)).await;
        assert_eq!(history.report("b", "owner", true), Some((0, 1)));
        advance(Duration::from_millis(1)).await;
        assert_eq!(history.report("a", "owner", true), None);
        assert_eq!(history.select(key).index, 1);
        advance(HOUR).await;
        assert_eq!(history.select(key).index, 0);
        for i in 0..50 {
            let choice = history.select(key);
            history.expect("ok", "owner", alive.clone(), choice, sent());
            assert_eq!(history.report("ok", "owner", true), Some((0, 1)), "round {i}");
        }
        assert_eq!(history.paths.peek(&key).unwrap().values[1], 10);
    }

    #[tokio::test(start_paused = true)]
    async fn eviction_and_cleanup_never_reward_a_recreated_path() {
        let mut history = History::new(HOUR);
        let (_tx, alive) = watch::channel(());
        let first = history.select(path(0));
        history.expect("stale", "owner", alive.clone(), first, sent());
        for i in 1..=MAX_PATHS {
            history.select(path(i as u32));
        }
        let fresh = history.select(path(0));
        assert_eq!(history.paths.len(), MAX_PATHS);
        assert_eq!(history.report("stale", "owner", true), None);
        assert_eq!(history.select(path(0)).index, 1);
        for i in 0..=MAX_REPORTS {
            history.expect(&i.to_string(), "owner", alive.clone(), fresh, sent());
        }
        assert_eq!(history.reports.len(), MAX_REPORTS);
        assert_eq!(history.report("0", "owner", true), None);
        advance(REPORT_WINDOW).await;
        assert!(history.prune_batch());
        assert_eq!(history.reports.len(), MAX_REPORTS - BATCH);
        while history.prune_batch() {}
        assert!(history.reports.is_empty());
        assert_eq!(history.paths.len(), MAX_PATHS);
        advance(HOUR).await;
        history.select(path(0));
        while history.prune_batch() {}
        assert_eq!(history.paths.len(), 1);
        assert_eq!(history.select(path(0)).index, 1);
    }
}
