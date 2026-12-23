//! Process totals and live progress share the registry's ownership boundary.
use super::{live, Activity, Kind, LiveCounts, ProxyType, Record, Registry};
use rfrp_native::codec::RelayStats;

#[cfg(any(feature = "standalone", test))]
pub(super) mod ports;

#[derive(Clone)]
pub(super) enum TrafficSource {
    Native,
    Ssh,
    Compat(crate::work::Observation),
}

#[derive(Clone, Copy, Default)]
pub(super) struct TrafficTotals {
    pub native: RelayStats,
    pub ssh: [u64; 2],
}

impl TrafficTotals {
    fn add(&mut self, source: &TrafficSource, bytes: RelayStats) {
        match source {
            TrafficSource::Native => {
                let n = &mut self.native;
                n.sent_plain = n.sent_plain.saturating_add(bytes.sent_plain);
                n.received_plain = n.received_plain.saturating_add(bytes.received_plain);
                n.sent_framed = n.sent_framed.saturating_add(bytes.sent_framed);
                n.received_framed = n.received_framed.saturating_add(bytes.received_framed);
            }
            TrafficSource::Ssh => {
                self.ssh[0] = self.ssh[0].saturating_add(bytes.sent_plain);
                self.ssh[1] = self.ssh[1].saturating_add(bytes.received_plain);
            }
            TrafficSource::Compat(_) => {}
        }
    }
}

pub(super) struct GatewayStats {
    pub sampled_at: u64,
    pub revisions: live::Revisions,
    pub sessions: usize,
    pub native_sessions: usize,
    pub proxies: usize,
    pub connections: usize,
    pub by_type: [LiveCounts; ProxyType::ALL.len()],
    pub traffic: TrafficTotals,
}

impl Record {
    fn progress(&self) -> RelayStats {
        match &self.activity {
            Activity::Traffic(progress, _) => progress.snapshot(),
            _ => RelayStats::default(),
        }
    }
}

impl Registry {
    // Called exactly once after removing a connection, under the same lock.
    // Completion callbacks run separately and must not also settle these bytes.
    pub(super) fn settle_connection(&mut self, row: &Record) {
        let bytes = row.progress();
        if let Activity::Traffic(_, source) = &row.activity {
            self.closed.add(source, bytes);
        }
        #[cfg(any(feature = "standalone", test))]
        {
            let (up, down) = (bytes.sent_plain, bytes.received_plain);
            if let Some(ports) = &mut self.ports {
                ports.close(row, up, down);
            }
            if let (Some(usage), Kind::Connection(kind)) = (&mut self.usage, row.kind) {
                usage.close(kind, row, (up, down));
            }
        }
    }

    pub(super) fn stats(&self, native: bool) -> GatewayStats {
        let mut stats = GatewayStats {
            sampled_at: live::now_ms(),
            revisions: self.revisions,
            sessions: self.sessions.len(),
            native_sessions: self.native_sessions,
            proxies: self.proxies.len(),
            connections: self.connections.len(),
            by_type: self.by_type,
            traffic: self.closed,
        };
        if native {
            for row in self.connections.values() {
                if let Activity::Traffic(progress, source) = &row.activity {
                    stats.traffic.add(source, progress.snapshot());
                }
                // An idle pooled HTTP stream still owns all its previous bytes.
                if row.idle_http() {
                    if let Kind::Connection(ty) = row.kind {
                        stats.by_type[ty as usize].connections -= 1;
                        stats.connections -= 1;
                    }
                }
            }
        }
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::State;
    use rfrp_native::{codec::RelayProgress, session::Events};
    use serde_json::json;
    use std::sync::{Arc, Barrier};

    #[test]
    fn callbacks_and_concurrent_retirement_preserve_one_copy_of_each_flow() {
        let state = State::default();
        let _session = state.session("run", "client");
        let mut guards = Vec::new();
        let peer = "127.0.0.1:12345".parse().unwrap();
        for i in 0..128 {
            let progress = Arc::new(RelayProgress::default());
            guards.push(state.connection_with_progress("run", "test", peer, false, progress.clone()));
            progress.sent(7);
            progress.received(11);
            // Both callbacks can happen before or after the registry guard drops.
            if i % 2 == 0 {
                state.completed(&progress.snapshot());
            } else {
                state.interrupted(&progress.snapshot());
            }
        }
        let check = || {
            let stats = state.inner.lock().unwrap().stats(true);
            assert_eq!(stats.traffic.native.sent_plain, 7 * 128);
            assert_eq!(stats.traffic.native.received_plain, 11 * 128);
            stats.connections
        };
        assert_eq!(check(), 128);
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..128 {
                    check();
                }
            });
            start.wait();
            drop(guards);
        });
        assert_eq!(check(), 0);
        assert!(state.inner.lock().unwrap().ports.is_none());
    }

    #[test]
    fn ssh_and_compatibility_bytes_are_separate_from_native_totals() {
        let state = State::default();
        let flow = |source, n| {
            let progress = Arc::new(RelayProgress::default());
            progress.sent(n);
            state.record_with_activity(
                Kind::Connection(ProxyType::Tcp),
                json!({"port":6000, "run_id":"run", "proxy":"site"}),
                "client".into(),
                None,
                Activity::Traffic(progress, source),
            )
        };
        let rows = [
            flow(TrafficSource::Ssh, 5),
            flow(TrafficSource::Native, 7),
            flow(TrafficSource::Compat(Default::default()), 13),
        ];
        let check = || {
            let stats = state.inner.lock().unwrap().stats(true);
            assert_eq!(stats.traffic.ssh, [5, 0]);
            assert_eq!(stats.traffic.native.sent_plain, 7);
            assert_eq!(stats.traffic.native.sent_framed, 0);
        };
        check();
        drop(rows);
        check();
    }

    #[test]
    fn retired_ports_survive_reuse_and_protocols_stay_on_the_same_page() {
        let state = State::default();
        state.inner.lock().unwrap().enable_usage();
        let flow = |port, ty, bytes| {
            let progress = Arc::new(RelayProgress::default());
            progress.received(bytes);
            state.record_with_activity(
                Kind::Connection(ty),
                json!({"port":port, "run_id":"run", "proxy":"service"}),
                "client".into(),
                None,
                Activity::Traffic(progress, TrafficSource::Native),
            )
        };
        for port in 1..=101 {
            drop(flow(port, ProxyType::Tcp, 12));
        }
        let _private = flow(0, ProxyType::Ptcp, 0);
        let _udp = flow(100, ProxyType::Udp, 15);
        let _tcp = flow(100, ProxyType::Tcp, 21);
        let first = state.port_traffic(None, 0);
        assert_eq!(first["next_after"], 100);
        assert_eq!(first["items"].as_array().unwrap().len(), 101);
        assert_eq!(first["items"][99]["traffic"]["down"], 33);
        assert_eq!(first["items"][100]["traffic"]["down"], 15);
        assert_eq!(state.port_traffic(None, 100)["items"][0]["port"], 101);
        assert_eq!(state.port_traffic(Some(0), 0)["items"], json!([]));
    }
}
