//! Public observations for SUDP visitors. Source addresses and keys stay in
//! the visitor worker. A new control session owns a new shared budget.
use super::Status;
use crate::config::Visitor;
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::{fmt::Write, ops::Bound::{Excluded, Unbounded},
          sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}}};

pub(crate) const MAX_PEERS: usize = 128;
pub(crate) const SESSION_MAX: usize = MAX_PEERS * frp_wire::session::capacity::ACTIVE_VISITORS;
pub(crate) const IDLE_SECONDS: u64 = 30;

#[derive(Clone, Copy)]
pub(crate) enum Discard {
    VisitorLimit, SessionLimit, RequestTooLarge, ReplyTooLarge, UnknownSource,
    AddressMismatch, NoCapacity, OpenError, WriteError, SendError,
}

const REASONS: [&str; 10] = [
    "visitor_limit", "session_limit", "request_too_large", "reply_too_large", "unknown_source",
    "address_mismatch", "no_capacity", "open_error", "write_error", "send_error",
];

#[derive(Default)]
pub(crate) struct Totals {
    active: AtomicUsize,
    expired: AtomicU64,
    dropped: [AtomicU64; REASONS.len()],
}

impl Totals {
    pub(crate) fn metrics(&self, out: &mut String) {
        writeln!(out, "# HELP rfrp_sudp_active_sources SUDP visitor sources including pending opens.\n\
            # TYPE rfrp_sudp_active_sources gauge\nrfrp_sudp_active_sources {}", self.active.load(Relaxed)).unwrap();
        writeln!(out, "# HELP rfrp_sudp_expired_sources_total SUDP visitor sources removed after inactivity.\n\
            # TYPE rfrp_sudp_expired_sources_total counter\nrfrp_sudp_expired_sources_total {}",
            self.expired.load(Relaxed)).unwrap();
        out.push_str("# HELP rfrp_sudp_dropped_packets_total Datagrams discarded by SUDP visitors.\n\
                      # TYPE rfrp_sudp_dropped_packets_total counter\n");
        for (reason, counter) in REASONS.iter().zip(&self.dropped) {
            writeln!(out, "rfrp_sudp_dropped_packets_total{{reason=\"{reason}\"}} {}", counter.load(Relaxed)).unwrap();
        }
    }
}

pub(crate) struct Budget {
    limit: Option<usize>,
    active: AtomicUsize,
    totals: Arc<Totals>,
}

impl Budget {
    pub(crate) fn new(limit: Option<usize>, totals: Arc<Totals>) -> Arc<Self> {
        Arc::new(Self { limit, active: AtomicUsize::new(0), totals })
    }
}

pub(crate) struct VisitorStats {
    budget: Arc<Budget>,
    target: String,
    bind_port: u16,
    packet_limit: usize,
    source_limit: AtomicUsize,
    pub(crate) listening: AtomicBool,
    pub(crate) connected: AtomicBool,
    pub(crate) streams: AtomicU64,
    pub(crate) sent: AtomicU64,
    pub(crate) received: AtomicU64,
    local: Totals,
}

impl VisitorStats {
    pub(crate) fn update_limit(&self, cfg: &Visitor) {
        self.source_limit.store(cfg.rfrp_max_sources.unwrap_or(MAX_PEERS), Relaxed);
    }

    pub(crate) fn discard(&self, reason: Discard) {
        for totals in [&self.local, self.budget.totals.as_ref()] {
            totals.dropped[reason as usize].fetch_add(1, Relaxed);
        }
    }

    pub(crate) fn expired(&self) {
        self.local.expired.fetch_add(1, Relaxed);
        self.budget.totals.expired.fetch_add(1, Relaxed);
    }

    // Each visitor has one reader, but different visitors can compete for
    // the last session slot. Reserve it before opening a new work connection.
    pub(crate) fn admit(self: &Arc<Self>) -> Option<Lease> {
        if self.local.active.load(Relaxed) >= self.source_limit.load(Relaxed) {
            self.discard(Discard::VisitorLimit);
            return None;
        }
        if self.budget.active.fetch_update(Relaxed, Relaxed, |n|
            self.budget.limit.is_none_or(|limit| n < limit).then_some(n + 1)).is_err() {
            self.discard(Discard::SessionLimit);
            return None;
        }
        self.local.active.fetch_add(1, Relaxed);
        self.budget.totals.active.fetch_add(1, Relaxed);
        Some(Lease(self.clone()))
    }

    fn snapshot(&self, name: &str) -> Value {
        let mut dropped = 0u64;
        let mut reasons = json!({});
        for (reason, counter) in REASONS.iter().zip(&self.local.dropped) {
            let n = counter.load(Relaxed);
            reasons[*reason] = n.into();
            dropped = dropped.saturating_add(n);
        }
        json!({"name":name, "target":self.target, "bind_port":self.bind_port, "packet_limit":self.packet_limit,
               "listening":self.listening.load(Relaxed), "connected":self.connected.load(Relaxed),
               "streams":self.streams.load(Relaxed), "sent_packets":self.sent.load(Relaxed),
               "received_packets":self.received.load(Relaxed), "active_sources":self.local.active.load(Relaxed),
               "source_limit":self.source_limit.load(Relaxed), "session_sources":self.budget.active.load(Relaxed),
               "session_limit":self.budget.limit, "idle_seconds":IDLE_SECONDS,
               "expired_sources":self.local.expired.load(Relaxed), "dropped_packets":dropped, "drops":reasons})
    }
}

pub(crate) struct Lease(Arc<VisitorStats>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.local.active.fetch_sub(1, Relaxed);
        self.0.budget.active.fetch_sub(1, Relaxed);
        self.0.budget.totals.active.fetch_sub(1, Relaxed);
    }
}

impl Status {
    pub(crate) fn register_datagrams(&self, cfg: &Visitor, target: &str, packet_limit: usize,
                                     budget: Arc<Budget>) -> Arc<VisitorStats> {
        let row = Arc::new(VisitorStats {
            budget, target: target.to_owned(), bind_port: cfg.bind_port as u16, packet_limit,
            source_limit: AtomicUsize::new(cfg.rfrp_max_sources.unwrap_or(MAX_PEERS)),
            listening: AtomicBool::new(false), connected: AtomicBool::new(false),
            streams: AtomicU64::default(), sent: AtomicU64::default(), received: AtomicU64::default(),
            local: Totals::default(),
        });
        if let Some(state) = &self.0 {
            state.write().unwrap().datagrams.insert(cfg.name.clone(), row.clone());
        }
        row
    }

    pub(crate) fn datagrams(&self, name: Option<&str>, after: Option<&str>) -> Value {
        const PAGE: usize = 100;
        let mut page = Vec::new();
        if let Some(state) = &self.0 {
            let state = state.read().unwrap();
            if let Some(name) = name {
                if let Some(row) = state.datagrams.get(name) { page.push((name.to_owned(), row.clone())); }
            } else {
                let range = (after.map_or(Unbounded, Excluded), Unbounded);
                page.extend(state.datagrams.range::<str, _>(range).take(PAGE + 1)
                    .map(|(name, row)| (name.clone(), row.clone())));
            }
        }
        let next_after = (page.len() > PAGE).then(|| &page[PAGE - 1].0);
        let items: Vec<_> = page.iter().take(PAGE).map(|(name, row)| row.snapshot(name)).collect();
        json!({"items":items, "next_after":next_after})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudp_old_leases_never_debit_a_replacement_or_another_session() {
        let status = Status::new(true);
        let totals = Arc::new(Totals::default());
        let budget = Budget::new(Some(1), totals.clone());
        let cfg = Visitor { name: "reader".into(), bind_port: 15353, ..Default::default() };
        let old = status.register_datagrams(&cfg, "a", 512, budget.clone());
        let held = old.admit().unwrap();
        let sibling = status.register_datagrams(&Visitor { name: "other".into(), ..cfg.clone() }, "b", 512, budget);
        assert!(sibling.admit().is_none());
        status.clear();
        let new = status.register_datagrams(&cfg, "a", 512, Budget::new(Some(1), totals.clone()));
        let live = new.admit().unwrap();
        drop(held);
        assert_eq!(totals.active.load(Relaxed), 1);
        assert_eq!(new.snapshot("reader")["session_sources"], 1);
        assert_eq!(new.snapshot("reader")["dropped_packets"], 0);
        drop(live);
        assert_eq!(totals.active.load(Relaxed), 0);
    }

    #[test]
    fn sudp_pages_are_sorted_and_bounded() {
        let status = Status::new(true);
        let budget = Budget::new(None, Arc::default());
        for n in (0..101).rev() {
            let cfg = Visitor { name: format!("v{n:03}"), ..Default::default() };
            status.register_datagrams(&cfg, "app", 512, budget.clone());
        }
        let page = status.datagrams(None, None);
        assert_eq!(page["items"].as_array().unwrap().len(), 100);
        assert_eq!(page["next_after"], "v099");
        assert_eq!(status.datagrams(None, Some("v099"))["items"][0]["name"], "v100");
        status.remove_visitor("v099");
        assert!(status.datagrams(Some("v099"), None)["items"].as_array().unwrap().is_empty());
    }
}
