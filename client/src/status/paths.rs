//! Visitor-local path observations, independent of provider UDP feedback.
use super::Status;
use crate::config::Visitor;
use crate::xtcp_retry::Opening;
use frp_wire::websocket::BoxedIo;
use serde::Serialize;
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::{
    io,
    ops::Bound::{Excluded, Unbounded},
    pin::Pin,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const PAGE: usize = 100;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    RelayOnly,
    DirectTimeout,
    DirectError,
    DirectClosed,
    FirstByteTimeout,
    FirstByteError,
    FallbackError,
}

#[derive(Clone, Serialize)]
struct Decision {
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_visitor: Option<String>,
    #[serde(flatten)]
    policy: Opening,
    path: &'static str,
    reason: Option<Reason>,
    direct_wait_ms: u64,
    elapsed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ListenerSide {
    Local,
    Peer,
    Both,
}

#[derive(Default, Serialize)]
struct Negotiation {
    attempts: u64,
    successes: u64,
    failures: u64,
    stage: Option<&'static str>,
    #[serde(skip)]
    selected: Option<(u32, &'static str)>,
    #[serde(skip)]
    source: Option<&'static str>,
    #[serde(skip)]
    extra: Option<ListenerSide>,
    #[serde(skip)]
    stun: Option<crate::nathole::Stats>,
    #[serde(skip)]
    kcp_startup_ms: Option<u64>,
    last: Option<Outcome>,
}

#[derive(Serialize)]
struct Outcome {
    success: bool,
    stage: &'static str,
    failure: Option<&'static str>,
    elapsed_ms: u64,
    mode: Option<u32>,
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listener_side: Option<ListenerSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stun: Option<crate::nathole::Stats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kcp_startup_ms: Option<u64>,
}

#[derive(Default)]
struct Counts {
    opened: u64,
    active: u64,
}

#[derive(Default)]
struct Totals {
    sent: AtomicU64,
    received: AtomicU64,
}

impl Counts {
    fn snapshot(&self, totals: &Totals) -> Value {
        json!({"opened":self.opened, "active":self.active,
               "sent_bytes":totals.sent.load(Relaxed), "received_bytes":totals.received.load(Relaxed)})
    }
}

#[derive(Default)]
struct Observations {
    last_stun_revision: Option<u64>,
    nat: Option<crate::nathole::Observation>,
    fallback_target: Option<String>,
    fallback_kind: Option<&'static str>,
    fallback_visitor: Option<String>,
    fallback_changes: u64,
    waiting: usize,
    caller_resets: u64,
    policy_cancellations: u64,
    ready: bool,
    peer_timeout: Option<u32>,
    disconnects: u64,
    last_disconnect: Option<&'static str>,
    peer_pinned: bool,
    peer_port_learning: bool,
    peer_challenge: bool,
    multi_listen: bool,
    negotiation: Negotiation,
    direct: Counts,
    fallback: Counts,
    via_xtcp: Counts,
    failed: u64,
    last: Option<Decision>,
    last_fallback: Option<Decision>,
}

pub(crate) struct VisitorPath {
    pub(crate) scheduler: Arc<crate::xtcp_retry::Scheduler>,
    target: String,
    protocol: &'static str,
    state: Mutex<Observations>,
    direct: Totals,
    fallback: Totals,
}

impl Status {
    pub(crate) fn register_path(&self, cfg: &Visitor, target: &str, fallback: Option<(String, &str)>) -> Option<Arc<VisitorPath>> {
        let registry = self.0.as_ref()?;
        let path = Arc::new(VisitorPath {
            scheduler: Arc::new(crate::xtcp_retry::Scheduler::new(cfg)),
            target: target.to_owned(),
            protocol: if cfg.protocol == "kcp" { "kcp" } else { "quic" },
            state: Mutex::new(Observations {
                peer_timeout: cfg.rfrp_peer_timeout,
                peer_pinned: cfg.nat_traversal.as_ref().is_some_and(|o| o.rfrp_peer_endpoint.is_some()),
                peer_port_learning: cfg.nat_traversal.as_ref().is_some_and(|o| o.rfrp_learn_peer_port),
                peer_challenge: cfg.nat_traversal.as_ref().is_some_and(|o| o.rfrp_peer_challenge),
                multi_listen: cfg.nat_traversal.as_ref().is_some_and(|o| o.rfrp_multi_listen),
                ..Default::default()
            }),
            direct: Totals::default(),
            fallback: Totals::default(),
        });
        path.state.lock().unwrap().set_fallback(cfg, fallback);
        registry.write().unwrap().paths.insert(cfg.name.clone(), path.clone());
        Some(path)
    }

    pub(crate) fn remove_visitor(&self, name: &str) {
        if let Some(registry) = &self.0 {
            let mut state = registry.write().unwrap();
            state.paths.remove(name);
            state.datagrams.remove(name);
        }
    }

    pub(crate) fn paths(&self, name: Option<&str>, after: Option<&str>) -> Value {
        let mut page = Vec::new();
        let mut stun = crate::nathole::Policy::default();
        if let Some(registry) = &self.0 {
            let registry = registry.read().unwrap();
            stun = registry.stun;
            if let Some(name) = name {
                if let Some(path) = registry.paths.get(name) {
                    page.push((name.to_owned(), path.clone()));
                }
            } else {
                let bounds = (after.map_or(Unbounded, Excluded), Unbounded);
                page.extend(registry.paths.range::<str, _>(bounds).take(PAGE + 1)
                    .map(|(key, path)| (key.clone(), path.clone())));
            }
        }
        let next_after = (page.len() > PAGE).then(|| &page[PAGE - 1].0);
        let items: Vec<_> = page.iter().take(PAGE).map(|(name, path)| {
            let mut row = path.snapshot(name);
            row["stun_policy"] = json!(stun);
            row
        }).collect();
        json!({"items":items, "next_after":next_after})
    }
}

pub(crate) struct Waiting<'a>(&'a VisitorPath);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().waiting -= 1;
    }
}

impl Observations {
    fn set_fallback(&mut self, cfg: &Visitor, fallback: Option<(String, &str)>) {
        self.fallback_kind = fallback.as_ref().map(|(_, k)| if *k == "xtcp" { "xtcp" } else { "stcp" });
        self.fallback_visitor = fallback.as_ref().map(|_| cfg.fallback_to.clone());
        self.fallback_target = fallback.map(|(name, _)| name);
    }
}

impl VisitorPath {
    pub(crate) fn rewire(&self, cfg: &Visitor, fallback: Option<(String, &str)>) {
        let mut state = self.state.lock().unwrap();
        state.set_fallback(cfg, fallback);
        state.fallback_changes = state.fallback_changes.saturating_add(1);
        self.scheduler.update(cfg.into(), false);
    }

    pub(crate) fn waiting(&self) -> Waiting<'_> {
        self.state.lock().unwrap().waiting += 1;
        Waiting(self)
    }

    pub(crate) fn policy_cancelled(&self) {
        let mut state = self.state.lock().unwrap();
        state.policy_cancellations = state.policy_cancellations.saturating_add(1);
    }

    pub(crate) fn caller_reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.caller_resets = state.caller_resets.saturating_add(1);
    }

    // Preserve all stream counters including active STCP transfers. The
    // previous negotiation no longer describes the current peer policy.
    pub(crate) fn policy_changed(&self, nat: Option<&crate::config::NatTraversal>, timeout: Option<u32>) {
        let mut state = self.state.lock().unwrap();
        state.peer_timeout = timeout;
        state.disconnects = 0;
        state.last_disconnect = None;
        state.peer_pinned = nat.is_some_and(|o| o.rfrp_peer_endpoint.is_some());
        state.peer_port_learning = nat.is_some_and(|o| o.rfrp_learn_peer_port);
        state.peer_challenge = nat.is_some_and(|o| o.rfrp_peer_challenge);
        state.multi_listen = nat.is_some_and(|o| o.rfrp_multi_listen);
        state.ready = false;
        state.negotiation = Negotiation::default();
        state.last_stun_revision = None;
        state.nat = None;
    }

    pub(crate) fn stage(&self, stage: &'static str) {
        let mut state = self.state.lock().unwrap();
        if stage == "pre_check" {
            state.nat = None;
            // One worker may serve many simultaneous stream opens.
            state.negotiation.attempts = state.negotiation.attempts.saturating_add(1);
            state.negotiation.selected = None;
            state.negotiation.source = None;
            state.negotiation.extra = None;
            state.negotiation.stun = None;
            state.negotiation.kcp_startup_ms = None;
        }
        state.negotiation.stage = Some(stage);
    }

    pub(crate) fn peer_strategy(&self, mode: u32, role: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.negotiation.stage = Some("peer");
        state.negotiation.selected = Some((mode, role));
    }

    pub(crate) fn transport(&self, source: Option<&'static str>, extra: Option<ListenerSide>) {
        let mut state = self.state.lock().unwrap();
        state.negotiation.stage = Some("transport");
        state.negotiation.source = source;
        state.negotiation.extra = extra;
    }

    pub(crate) fn stun_started(&self, revision: u64) {
        let mut state = self.state.lock().unwrap();
        state.last_stun_revision = Some(revision);
        state.negotiation.stage = Some("stun");
    }

    pub(crate) fn stun_result(&self, stats: crate::nathole::Stats, mapping: Option<crate::nathole::Mapping>,
                              show_stats: bool) {
        let mut state = self.state.lock().unwrap();
        if show_stats { state.negotiation.stun = Some(stats); }
        if let (Some(revision), Some(mapping)) = (state.last_stun_revision, mapping) {
            state.nat = Some(crate::nathole::Observation {
                revision, attempt: state.negotiation.attempts, mapping, stun: stats,
            });
        }
    }

    pub(crate) fn kcp_startup(&self, elapsed: Duration) {
        self.state.lock().unwrap().negotiation.kcp_startup_ms = Some(elapsed.as_millis() as u64);
    }

    // Only static categories belong in the public snapshot. Gateway rejection
    // text and local diagnostics may include names, addresses or credentials.
    pub(crate) fn negotiated(&self, success: bool, elapsed: Duration, failure: Option<&'static str>) {
        let mut state = self.state.lock().unwrap();
        state.ready = success;
        let negotiation = &mut state.negotiation;
        if success {
            negotiation.successes = negotiation.successes.saturating_add(1);
        } else {
            negotiation.failures = negotiation.failures.saturating_add(1);
        }
        let stage = negotiation.stage.take().unwrap_or("unknown");
        let selected = negotiation.selected.take();
        negotiation.last = Some(Outcome {
            success,
            stage,
            failure: (!success).then_some(failure.unwrap_or(stage)),
            elapsed_ms: elapsed.as_millis() as u64,
            mode: selected.map(|s| s.0),
            role: selected.map(|s| s.1),
            stun: negotiation.stun.take(),
            kcp_startup_ms: negotiation.kcp_startup_ms.take(),
            listener_side: negotiation.extra.filter(|_| success),
            port_source: if !success { None }
                else if negotiation.extra.is_some() { Some("extra_listener") }
                else { negotiation.source },
        });
    }

    pub(crate) fn closed(&self, cause: &'static str) {
        let mut state = self.state.lock().unwrap();
        if state.ready {
            state.disconnects = state.disconnects.saturating_add(1);
            state.last_disconnect = Some(cause);
            state.ready = false;
        }
    }

    fn snapshot(&self, name: &str) -> Value {
        let state = self.state.lock().unwrap();
        let (policy, keep) = self.scheduler.policy_snapshot(state.ready || state.negotiation.stage.is_some());
        json!({"name":name, "target":self.target, "protocol":self.protocol,
               "last_stun_revision":state.last_stun_revision, "nat":state.nat,
               "peer_timeout_seconds":state.peer_timeout, "disconnects":state.disconnects,
               "last_disconnect":state.last_disconnect,
               "keep_tunnel_open":keep, "waiting":state.waiting, "caller_resets":state.caller_resets,
               "policy_cancellations":state.policy_cancellations,
               "direct_timeout_ms":policy.direct_timeout_ms,
               "adaptive_fallback":policy.adaptive_fallback, "adaptive_limited":policy.adaptive_limited,
               "fallback_target":state.fallback_target, "fast_fallback":policy.fast_fallback, "ready":state.ready,
               "server_first":policy.server_first,
               "relay_only":policy.relay_only,
               "fallback_visitor":state.fallback_visitor, "fallback_kind":state.fallback_kind,
               "fallback_changes":state.fallback_changes,
               "via_xtcp":{"opened":state.via_xtcp.opened, "active":state.via_xtcp.active},
               "negotiation":state.negotiation, "peer_pinned":state.peer_pinned,
               "peer_port_learning":state.peer_port_learning,
               "peer_challenge":state.peer_challenge,
               "multi_listen":state.multi_listen,
               "direct":state.direct.snapshot(&self.direct), "fallback":state.fallback.snapshot(&self.fallback),
               "failed":state.failed, "last":state.last, "last_fallback":state.last_fallback})
    }

    fn failed(&self, reason: Reason, wait: Duration, elapsed: Duration, policy: Opening, next: Option<String>) {
        let mut state = self.state.lock().unwrap();
        state.failed = state.failed.saturating_add(1);
        state.last = Some(Decision {
            fallback_visitor: next,
            path: "failed", reason: Some(reason), policy,
            direct_wait_ms: wait.as_millis() as u64, elapsed_ms: elapsed.as_millis() as u64,
        });
    }

    fn record_open(&self, fallback: Option<Reason>, wait: Duration, elapsed: Duration, xtcp: bool, policy: Opening,
                   next: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let decision = Decision {
            fallback_visitor: next,
            path: if xtcp { "xtcp" } else { "stcp" },
            reason: fallback, policy,
            direct_wait_ms: wait.as_millis() as u64, elapsed_ms: elapsed.as_millis() as u64,
        };
        let counts = if fallback.is_some() {
            state.last_fallback = Some(decision.clone());
            if xtcp {
                state.via_xtcp.opened = state.via_xtcp.opened.saturating_add(1);
                state.via_xtcp.active += 1;
            }
            &mut state.fallback
        } else {
            &mut state.direct
        };
        counts.opened = counts.opened.saturating_add(1);
        counts.active += 1;
        state.last = Some(decision);
    }
}

pub(crate) struct Step {
    next: Option<String>,
    policy: Opening,
    path: Arc<VisitorPath>,
    reason: Option<Reason>,
    start: tokio::time::Instant,
    wait: Duration,
}

impl Step {
    pub(crate) fn new(path: Arc<VisitorPath>, reason: Option<Reason>, start: tokio::time::Instant, policy: Opening) -> Self {
        let next = reason.and_then(|_| path.state.lock().unwrap().fallback_visitor.clone());
        let wait = if policy.relay_only { Duration::ZERO } else { start.elapsed() };
        Self { path, reason, start, wait, policy, next }
    }

    pub(crate) fn failed(steps: Vec<Self>, tried_stcp: bool) {
        let last = steps.len().saturating_sub(1);
        for (index, step) in steps.into_iter().enumerate() {
            let reason = if index == last && !tried_stcp {
                step.reason.unwrap_or(Reason::DirectError)
            } else { Reason::FallbackError };
            step.path.failed(reason, step.wait, step.start.elapsed(), step.policy, step.next);
        }
    }

    pub(crate) fn opened(mut steps: Vec<Self>, io: BoxedIo, xtcp: bool) -> BoxedIo {
        if steps.is_empty() { return io; }
        for step in &mut steps {
            step.path.record_open(step.reason, step.wait, step.start.elapsed(), xtcp, step.policy, step.next.take());
        }
        Box::new(Observed { io, steps, xtcp })
    }

    fn totals(&self) -> &Totals {
        if self.reason.is_some() { &self.path.fallback } else { &self.path.direct }
    }
}

// Count only bytes accepted by the application-facing stream. A cancelled
// transfer still drops this guard and retains bytes transferred before cancel.
struct Observed {
    io: BoxedIo,
    steps: Vec<Step>,
    xtcp: bool,
}

impl Drop for Observed {
    fn drop(&mut self) {
        for step in &self.steps {
            let mut state = step.path.state.lock().unwrap();
            if step.reason.is_some() {
                state.fallback.active -= 1;
                if self.xtcp { state.via_xtcp.active -= 1; }
            } else { state.direct.active -= 1; }
        }
    }
}

impl AsyncRead for Observed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result {
            for step in &self.steps {
                step.totals().received.fetch_add((buf.filled().len() - before) as u64, Relaxed);
            }
        }
        result
    }
}

impl AsyncWrite for Observed {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result {
            for step in &self.steps { step.totals().sent.fetch_add(n as u64, Relaxed); }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    impl VisitorPath {
        fn opened(self: &Arc<Self>, io: BoxedIo, reason: Option<Reason>, wait: Duration, elapsed: Duration) -> BoxedIo {
            let start = tokio::time::Instant::now() - elapsed;
            let policy = self.scheduler.opening();
            Step::opened(vec![Step { path: self.clone(), reason, start, wait, policy, next: None }], io, reason.is_none())
        }
    }

    #[test]
    fn xtcp_visitor_observation_tracks_one_attempt_and_clears_on_rewire() {
        let registry = Status::new(true);
        let cfg = Visitor { name: "visit".into(), ..Default::default() };
        let path = registry.register_path(&cfg, "app", None).unwrap();
        let pair = ["192.0.2.1:5000".parse().unwrap(), "192.0.2.2:5001".parse().unwrap()];
        let mapping = crate::nathole::Mapping::from_pair(pair);
        path.stage("pre_check");
        path.stun_started(5);
        path.stun_result(Default::default(), Some(mapping), false);
        path.stage("coordination");
        path.negotiated(false, Duration::ZERO, None);
        let sample = path.snapshot("visit");
        assert_eq!(sample["nat"]["behavior"], "BehaviorBothChanged");
        assert_eq!(sample["nat"]["ports_difference"], 0);
        assert_eq!(sample["nat"]["regular_ports_change"], false);
        assert_eq!(sample["nat"]["attempt"], 1);
        assert_eq!(sample["nat"]["revision"], 5);
        assert!(!sample.to_string().contains("192.0.2."));
        path.stage("pre_check");
        assert!(path.snapshot("visit")["nat"].is_null());
        path.stun_started(6);
        path.stun_result(Default::default(), Some(mapping), true);
        path.policy_changed(None, None);
        assert!(path.snapshot("visit")["nat"].is_null());
    }

    #[test]
    fn xtcp_rewire_preserves_decision_attribution_and_direct_state() {
        let registry = Status::new(true);
        let mut cfg = Visitor { name: "visit".into(), fallback_to: "old".into(),
            fallback_timeout_ms: 200, ..Default::default() };
        let path = registry.register_path(&cfg, "app", Some(("old-target".into(), "stcp"))).unwrap();
        path.negotiated(true, Duration::ZERO, None);
        let step = Step::new(path.clone(), Some(Reason::DirectTimeout),
            tokio::time::Instant::now(), path.scheduler.opening());
        cfg.fallback_to = "new".into();
        cfg.fallback_timeout_ms = 500;
        path.rewire(&cfg, Some(("new-target".into(), "xtcp")));
        let io = Step::opened(vec![step], Box::new(tokio::io::empty()), false);
        let row = path.snapshot("visit");
        assert_eq!(row["fallback_visitor"], "new");
        assert_eq!(row["fallback_kind"], "xtcp");
        assert_eq!(row["fallback_target"], "new-target");
        assert_eq!(row["direct_timeout_ms"], 500);
        assert_eq!(row["last_fallback"]["fallback_visitor"], "old");
        assert_eq!(row["last_fallback"]["direct_timeout_ms"], 200);
        cfg.fallback_to.clear();
        path.rewire(&cfg, None);
        drop(io);
        let row = path.snapshot("visit");
        assert_eq!(row["ready"], true);
        assert_eq!(row["fallback_changes"], 2);
        assert_eq!(row["fallback"]["active"], 0);
        assert_eq!(row["direct_timeout_ms"], 20_000);
        assert!(row["fallback_visitor"].is_null() && row["fallback_target"].is_null());
        assert_eq!(row["last_fallback"]["fallback_visitor"], "old");
    }

    #[test]
    fn xtcp_disconnect_is_distinct_from_failure_and_survives_recovery() {
        let registry = Status::new(true);
        let cfg = Visitor { name: "visit".into(), rfrp_peer_timeout: Some(5), ..Default::default() };
        let path = registry.register_path(&cfg, "app", None).unwrap();
        path.negotiated(false, Duration::ZERO, None);
        path.closed("quic_closed");
        assert_eq!(path.snapshot("visit")["disconnects"], 0);
        path.negotiated(true, Duration::ZERO, None);
        path.closed("quic_idle_timeout");
        path.closed("quic_closed");
        path.negotiated(true, Duration::ZERO, None);
        let row = path.snapshot("visit");
        assert_eq!(row["peer_timeout_seconds"], 5);
        assert_eq!(row["disconnects"], 1);
        assert_eq!(row["last_disconnect"], "quic_idle_timeout");
        assert_eq!(row["ready"], true);
        path.policy_changed(None, None);
        let row = path.snapshot("visit");
        assert_eq!(row["disconnects"], 0);
        assert!(row["peer_timeout_seconds"].is_null() && row["last_disconnect"].is_null());
    }

    #[test]
    fn xtcp_strategy_belongs_to_one_negotiation_only() {
        let registry = Status::new(true);
        let cfg = Visitor { name: "visit".into(), ..Default::default() };
        let path = registry.register_path(&cfg, "app", None).unwrap();
        path.stage("pre_check");
        path.peer_strategy(3, "receiver");
        path.stage("transport");
        path.negotiated(true, Duration::from_millis(19), None);
        path.closed("quic_idle_timeout");
        path.stage("pre_check");
        let row = path.snapshot("visit");
        assert_eq!(row["negotiation"]["last"], json!({"mode":3,"role":"receiver",
            "success":true,"stage":"transport","failure":null,"elapsed_ms":19}));
        assert_eq!(row["negotiation"]["attempts"], 2);
        assert_eq!(row["negotiation"]["stage"], "pre_check");
        assert_eq!(row["negotiation"]["successes"], 1);
        assert_eq!(row["negotiation"]["failures"], 0);
        path.stage("stun");
        path.negotiated(false, Duration::from_secs(3), None);
        let row = path.snapshot("visit");
        assert_eq!(row["negotiation"]["last"], json!({"mode":null,"role":null,
            "success":false,"stage":"stun","failure":"stun","elapsed_ms":3000}));
        assert_eq!(row["negotiation"]["attempts"], 2);
        assert_eq!(row["negotiation"]["failures"], 1);
    }

    #[test]
    fn xtcp_shared_failure_counts_once_and_clears_on_recovery() {
        let registry = Status::new(true);
        let cfg = Visitor { name: "visit".into(), ..Default::default() };
        let path = registry.register_path(&cfg, "app", Some(("standby".into(), "stcp"))).unwrap();
        path.stage("pre_check");
        path.peer_strategy(2, "receiver");
        path.negotiated(false, Duration::from_millis(45), Some("unsupported_strategy"));
        for _ in 0..3 {
            let (local, _) = duplex(1);
            drop(path.opened(Box::new(local), Some(Reason::DirectError), Duration::ZERO, Duration::ZERO));
        }
        let row = path.snapshot("visit");
        assert_eq!(row["negotiation"], json!({"attempts":1,"failures":1,"successes":0,"stage":null,
            "last":{"success":false,"mode":2,"role":"receiver","stage":"peer",
                    "failure":"unsupported_strategy","elapsed_ms":45}}));
        assert_eq!(row["failed"], 0);
        assert_eq!(row["fallback"]["opened"], 3);
        path.stage("pre_check");
        path.stage("transport");
        path.negotiated(true, Duration::from_millis(3), None);
        let row = path.snapshot("visit");
        assert_eq!(row["negotiation"]["attempts"], 2);
        assert_eq!(row["negotiation"]["failures"], 1);
        assert_eq!(row["negotiation"]["successes"], 1);
        assert!(row["negotiation"]["last"]["failure"].is_null());
        assert_eq!(row["last_fallback"]["reason"], "direct_error");
        let fresh = registry.register_path(&cfg, "app", Some(("standby".into(), "stcp"))).unwrap();
        assert_eq!(fresh.snapshot("visit")["negotiation"], json!({
            "attempts":0,"failures":0,"successes":0,"stage":null,"last":null
        }));
    }

    #[test]
    fn xtcp_paths_paginate_and_clear_with_the_session() {
        let cfg = Visitor { name: "private".into(), ..Default::default() };
        assert!(Status::new(false).register_path(&cfg, "test", None).is_none());
        let registry = Status::new(true);
        for n in (0..=PAGE).rev() {
            let cfg = Visitor { name: format!("v{n:03}"), ..Default::default() };
            registry.register_path(&cfg, "test", None);
        }
        let first = registry.paths(None, None);
        assert_eq!(first["items"].as_array().unwrap().len(), PAGE);
        assert_eq!(first["next_after"], "v099");
        registry.remove_visitor("v099");
        let second = registry.paths(None, first["next_after"].as_str());
        assert_eq!(second["items"][0]["name"], "v100");
        assert_eq!(second["items"].as_array().unwrap().len(), 1);
        assert!(second["next_after"].is_null());
        registry.clear();
        assert!(registry.paths(None, None)["items"].as_array().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_paths_short_io_cancellation_and_late_drop() {
        let registry = Status::new(true);
        let cfg = Visitor { name: "visit".into(), ..Default::default() };
        let path = registry.register_path(&cfg, "app", Some(("other".into(), "stcp"))).unwrap();
        let (local, mut peer) = duplex(3);
        let mut stream = path.opened(Box::new(local), Some(Reason::DirectTimeout),
            Duration::from_millis(10), Duration::from_millis(12));
        assert_eq!(stream.write(b"partial").await.unwrap(), 3);
        assert!(futures::poll!(std::pin::pin!(stream.write(b"pending"))).is_pending());
        peer.write_all(b"ok").await.unwrap();
        let mut bytes = [0; 4];
        let mut buf = ReadBuf::new(&mut bytes);
        buf.put_slice(b"x");
        futures::future::poll_fn(|cx| Pin::new(&mut stream).poll_read(cx, &mut buf)).await.unwrap();
        assert_eq!(buf.filled(), b"xok");
        let row = path.snapshot("visit");
        assert_eq!(row["fallback"], json!({"active":1,"opened":1,"sent_bytes":3,"received_bytes":2}));
        assert_eq!(row["last"]["direct_wait_ms"], 10);
        assert_eq!(row["last"]["elapsed_ms"], 12);
        let fresh = registry.register_path(&cfg, "replacement", None).unwrap();
        let (local, _) = duplex(1);
        let active = fresh.opened(Box::new(local), None, Duration::ZERO, Duration::ZERO);
        drop(stream);
        assert_eq!(path.snapshot("visit")["fallback"]["active"], 0);
        let row = &registry.paths(Some("visit"), None)["items"][0];
        assert_eq!(row["direct"]["active"], 1);
        assert_eq!(row["fallback"]["opened"], 0);
        drop(active);
        let mut byte = [0];
        peer.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte[0], b'p');
    }
}
