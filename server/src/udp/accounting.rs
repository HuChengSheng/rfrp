//! Per-registration, per-control-session and process-wide public UDP counters.
//! Only the new-source path reserves a slot. Established peers keep forwarding
//! when another mapping in the same session has consumed the last slot.
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}};

#[derive(Clone, Copy)]
pub(super) enum Discard {
    ProxyLimit,
    SessionLimit,
    RequestTooLarge,
    ReplyTooLarge,
    UnknownSource,
    AddressMismatch,
    SendError,
}

const REASONS: [&str; 7] = ["proxy_limit", "session_limit", "request_too_large",
                            "reply_too_large", "unknown_source", "address_mismatch", "send_error"];

#[cfg(feature = "standalone")]
pub(crate) fn is_drop_reason(key: &str) -> bool { REASONS.contains(&key) }

#[derive(Default)]
pub(crate) struct Counters {
    active: AtomicUsize,
    expired: AtomicU64,
    dropped: [AtomicU64; REASONS.len()],
}

impl Counters {
    pub(crate) fn snapshot(&self) -> Value {
        let mut total = 0u64;
        let mut reasons = json!({});
        for (reason, counter) in REASONS.iter().zip(&self.dropped) {
            let n = counter.load(Relaxed);
            reasons[*reason] = n.into();
            total = total.saturating_add(n);
        }
        json!({"active_sources":self.active.load(Relaxed),"expired_sources":self.expired.load(Relaxed),
               "dropped_packets":total,"drops":reasons})
    }

    #[cfg(any(feature = "standalone", test))]
    pub(crate) fn metrics(&self, out: &mut String) {
        use std::fmt::Write;
        writeln!(out, "# HELP rfrp_udp_active_sources Public UDP sources currently tracked by the gateway.\n\
                       # TYPE rfrp_udp_active_sources gauge\nrfrp_udp_active_sources {}", self.active.load(Relaxed)).unwrap();
        writeln!(out, "# HELP rfrp_udp_expired_sources_total Public UDP sources removed after inactivity.\n\
                       # TYPE rfrp_udp_expired_sources_total counter\nrfrp_udp_expired_sources_total {}",
                 self.expired.load(Relaxed)).unwrap();
        out.push_str("# HELP rfrp_udp_dropped_packets_total Public UDP datagrams discarded by the gateway.\n\
                      # TYPE rfrp_udp_dropped_packets_total counter\n");
        for (reason, counter) in REASONS.iter().zip(&self.dropped) {
            writeln!(out, "rfrp_udp_dropped_packets_total{{reason=\"{reason}\"}} {}", counter.load(Relaxed)).unwrap();
        }
    }
}

pub(crate) struct Mapping {
    gateway: Arc<Counters>,
    session: Arc<Counters>,
    local: Counters,
    limit: usize,
    session_limit: Option<usize>,
    pub(super) packet_limit: usize,
}

impl Mapping {
    pub(crate) fn new(gateway: Arc<Counters>, session: Arc<Counters>, limit: usize,
                      session_limit: Option<usize>, packet_limit: usize) -> Arc<Self> {
        Arc::new(Self { gateway, session, local: Counters::default(), limit, session_limit, packet_limit })
    }

    fn scopes(&self) -> [&Counters; 3] { [&self.local, &self.session, &self.gateway] }

    pub(super) fn discard(&self, reason: Discard) {
        for counters in self.scopes() { counters.dropped[reason as usize].fetch_add(1, Relaxed); }
    }

    pub(super) fn expired(&self) {
        for counters in self.scopes() { counters.expired.fetch_add(1, Relaxed); }
    }

    pub(super) fn admit(self: &Arc<Self>) -> Option<Lease> {
        // One forward loop owns this mapping. Other mappings can race on
        // the shared session counter, so test and increment it atomically.
        if self.local.active.load(Relaxed) >= self.limit {
            self.discard(Discard::ProxyLimit);
            return None;
        }
        if self.session.active.fetch_update(Relaxed, Relaxed, |n|
            self.session_limit.is_none_or(|limit| n < limit).then_some(n + 1)).is_err() {
            self.discard(Discard::SessionLimit);
            return None;
        }
        self.local.active.fetch_add(1, Relaxed);
        self.gateway.active.fetch_add(1, Relaxed);
        Some(Lease(self.clone()))
    }

    pub(crate) fn snapshot(&self) -> Value {
        let mut row = self.local.snapshot();
        row["source_limit"] = self.limit.into();
        row["session_limit"] = self.session_limit.into();
        row["packet_limit"] = self.packet_limit.into();
        row["idle_seconds"] = super::IDLE.as_secs().into();
        row
    }
}

pub(super) struct Lease(Arc<Mapping>);

impl Drop for Lease {
    fn drop(&mut self) {
        for counters in self.0.scopes() { counters.active.fetch_sub(1, Relaxed); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_source_lease_is_scoped_to_the_original_mapping_and_session() {
        let gateway = Arc::new(Counters::default());
        let session = Arc::new(Counters::default());
        let make = |session| Mapping::new(gateway.clone(), session, 1, Some(1), 512);
        let first = make(session.clone());
        let second = make(session.clone());
        let old = first.admit().unwrap();
        assert!(first.admit().is_none());
        assert!(second.admit().is_none());
        let replacement = make(Arc::default());
        let live = replacement.admit().unwrap();
        assert_eq!(gateway.snapshot()["active_sources"], 2);
        drop(old);
        assert_eq!(replacement.snapshot()["active_sources"], 1);
        assert_eq!(replacement.snapshot()["dropped_packets"], 0);
        assert_eq!(first.snapshot()["drops"]["proxy_limit"], 1);
        assert_eq!(second.snapshot()["drops"]["session_limit"], 1);
        assert_eq!(session.snapshot()["dropped_packets"], 2);
        drop(second.admit().unwrap());
        drop(live);
        assert_eq!(gateway.snapshot()["active_sources"], 0);
        assert_eq!(gateway.snapshot()["expired_sources"], 0);
    }
}
