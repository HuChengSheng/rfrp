//! One XTCP visitor's idle recovery schedule. No stream, address or secret
//! is retained here. A reader can change the policy without owning the worker.
use crate::config::Visitor;
use serde_json::{json, Value};
use std::{sync::Mutex, time::Duration};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

const HOUR: Duration = Duration::from_secs(3600);
const CREDIT: u128 = HOUR.as_nanos();
const COOLDOWN: Duration = Duration::from_secs(10);
const FAILURE_MEMORY: Duration = Duration::from_secs(60);
const REDUCED_WAIT_MS: u64 = 1000;

fn disabled(value: &bool) -> bool { !*value }

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Opening {
    pub direct_timeout_ms: u64,
    pub fast_fallback: bool,
    #[serde(skip_serializing_if = "disabled")]
    pub adaptive_fallback: bool,
    #[serde(skip_serializing_if = "disabled")]
    pub adaptive_limited: bool,
    pub server_first: bool,
    pub relay_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    opening: Opening,
    enabled: bool,
    interval: u32,
    limit: u32,
}

impl From<&Visitor> for Settings {
    fn from(cfg: &Visitor) -> Self {
        // frpc puts a 20 s deadline around openTunnel, even if the
        // configured fallback timeout is longer.
        let fallback = !cfg.fallback_to.is_empty();
        let relay_only = cfg.rfrp_relay_only;
        Self {
            opening: Opening {
                direct_timeout_ms: if relay_only { 0 } else if fallback { cfg.fallback_timeout_ms.min(20_000) } else { 20_000 },
                fast_fallback: !relay_only && fallback && cfg.rfrp_fast_fallback,
                adaptive_fallback: !relay_only && fallback && cfg.rfrp_adaptive_fallback,
                adaptive_limited: false,
                server_first: !relay_only && fallback && cfg.rfrp_server_first,
                relay_only,
            },
            enabled: cfg.keep_tunnel_open && !relay_only,
            interval: cfg.min_retry_interval.max(1),
            limit: cfg.max_retries_an_hour.max(1),
        }
    }
}

struct Schedule {
    settings: Settings,
    direct_epoch: CancellationToken,
    last: Option<Instant>,
    last_failure: Option<Instant>,
    last_trigger: Option<&'static str>,
    background: u64,
    retries: u64,
    // Debt in fractions of one retry. Refill by limit units per nanosecond.
    // This also bounds storage independently of the configured retry rate.
    debt: u128,
    accounted: Instant,
}

impl Schedule {
    fn opening(&self, now: Instant) -> Opening {
        let mut policy = self.settings.opening;
        if policy.adaptive_fallback && policy.direct_timeout_ms > REDUCED_WAIT_MS
            && self.last_failure.is_some_and(|at| now.saturating_duration_since(at) < FAILURE_MEMORY)
        {
            policy.direct_timeout_ms = REDUCED_WAIT_MS;
            policy.adaptive_limited = true;
        }
        policy
    }

    fn debt_at(&self, now: Instant) -> u128 {
        let elapsed = now.saturating_duration_since(self.accounted).as_nanos();
        self.debt.saturating_sub(elapsed * self.settings.limit as u128)
    }

    fn next(&self, now: Instant, demand: bool) -> Option<Instant> {
        if self.settings.opening.relay_only { return None; }
        let earliest = self.last.map_or(now, |last| last + COOLDOWN);
        if demand { return Some(earliest.max(now)); }
        if !self.settings.enabled { return None; }
        let interval = Duration::from_secs(self.settings.interval.into());
        let due = self.last.map_or(now, |last| last + interval);
        let limit = u128::from(self.settings.limit);
        let needed = self.debt_at(now).saturating_sub((limit - 1) * CREDIT);
        let nanos = needed.div_ceil(limit);
        let refill = Duration::new((nanos / 1_000_000_000) as u64, (nanos % 1_000_000_000) as u32);
        Some(earliest.max(due).max(now + refill))
    }

    fn begin(&mut self, now: Instant, demand: bool) -> Option<Instant> {
        if self.next(now, demand)? > now { return None; }
        let trigger = if demand {
            "demand"
        } else {
            self.background = self.background.saturating_add(1);
            // The initial open is separate from keepTunnelOpen retries in
            // frpc. Neither foreground demand nor a healthy tunnel costs credit.
            if self.last_trigger.is_none() {
                "initial"
            } else {
                self.debt = self.debt_at(now) + CREDIT;
                self.accounted = now;
                self.retries = self.retries.saturating_add(1);
                "retry"
            }
        };
        self.last_trigger = Some(trigger);
        self.last = Some(now);
        Some(now + COOLDOWN)
    }
}

pub(crate) struct Scheduler {
    inner: Mutex<Schedule>,
    changed: Notify,
}

impl Scheduler {
    pub(crate) fn new(cfg: &Visitor) -> Self {
        Self {
            inner: Mutex::new(Schedule {
                settings: cfg.into(), direct_epoch: CancellationToken::new(),
                last: None, last_failure: None, last_trigger: None, background: 0,
                retries: 0, debt: 0, accounted: Instant::now(),
            }),
            changed: Notify::new(),
        }
    }

    pub(crate) fn update(&self, settings: Settings, new_peer: bool) {
        let mut state = self.inner.lock().unwrap();
        if new_peer || state.settings.opening.relay_only != settings.opening.relay_only {
            // Pending opens and established direct streams belong to the
            // policy that admitted them. A rollback is also a new policy.
            state.direct_epoch.cancel();
            state.direct_epoch = CancellationToken::new();
        }
        // A change to foreground waiting alone must leave the timer,
        // accumulated debt and cooldown untouched.
        if new_peer || !settings.opening.adaptive_fallback {
            state.last_failure = None;
        }
        state.settings.opening = settings.opening;
        if !new_peer && settings == state.settings { return; }
        let now = Instant::now();
        // Charge elapsed time at the old rate. A toggle or a change to the
        // peer must not grant another free warmup or reset the consumed credit.
        state.debt = state.debt_at(now).min(u128::from(settings.limit) * CREDIT);
        state.accounted = now;
        state.settings = settings;
        if new_peer { state.last = None; }
        drop(state);
        self.changed.notify_one();
    }

    pub(crate) async fn due(&self, demand: bool) {
        loop {
            let next = self.inner.lock().unwrap().next(Instant::now(), demand);
            if next.is_some_and(|at| at <= Instant::now()) { return; }
            tokio::select! {
                biased;
                _ = self.changed.notified() => {}
                // Both can become ready before this task is polled. Recheck
                // the current policy after either wakeup, including a disable.
                _ = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {}
            }
        }
    }

    pub(crate) fn begin(&self, now: Instant, demand: bool) -> Option<Instant> {
        // Check the latest policy again in case the timer raced a reload.
        self.inner.lock().unwrap().begin(now, demand)
    }

    pub(crate) fn negotiated(&self, success: bool) {
        let mut state = self.inner.lock().unwrap();
        state.last_failure = (!success && state.settings.opening.adaptive_fallback).then(Instant::now);
    }

    pub(crate) fn admission(&self) -> (Opening, CancellationToken) {
        let state = self.inner.lock().unwrap();
        (state.opening(Instant::now()), state.direct_epoch.clone())
    }

    #[cfg(test)]
    pub(crate) fn opening(&self) -> Opening {
        self.admission().0
    }

    #[cfg(test)]
    fn snapshot(&self, busy: bool) -> Value { self.policy_snapshot(busy).1 }

    pub(crate) fn policy_snapshot(&self, busy: bool) -> (Opening, Value) {
        let state = self.inner.lock().unwrap();
        let now = Instant::now();
        let remaining = u128::from(state.settings.limit).saturating_sub(state.debt_at(now).div_ceil(CREDIT));
        let next = if busy { None } else { state.next(now, false) };
        (state.opening(now), json!({
            "enabled":state.settings.enabled, "min_retry_interval":state.settings.interval,
            "max_retries_an_hour":state.settings.limit, "background_attempts":state.background,
            "background_retries":state.retries, "last_trigger":state.last_trigger,
            "available_retries":remaining as u32,
            "next_in_ms":next.map(|at| at.saturating_duration_since(now).as_nanos().div_ceil(1_000_000) as u64),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    fn visitor(limit: u32, interval: u32) -> Visitor {
        Visitor { keep_tunnel_open: true, max_retries_an_hour: limit, min_retry_interval: interval,
                  ..Visitor::default() }
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_adaptive_wait_is_local_to_recent_negotiation_failures() {
        let mut cfg = visitor(2, 15);
        cfg.fallback_to = "backup".into();
        cfg.fallback_timeout_ms = 8000;
        let scheduler = Scheduler::new(&cfg);
        scheduler.negotiated(false);
        assert_eq!(scheduler.opening().direct_timeout_ms, 8000);
        cfg.rfrp_adaptive_fallback = true;
        scheduler.update((&cfg).into(), false);
        let pending = scheduler.opening();
        assert!(!pending.adaptive_limited);
        let keep = scheduler.snapshot(false);
        scheduler.negotiated(false);
        let capped = scheduler.opening();
        assert!(capped.adaptive_limited);
        assert_eq!(capped.direct_timeout_ms, 1000);
        assert_eq!(pending.direct_timeout_ms, 8000);
        assert_eq!(scheduler.snapshot(false), keep);
        advance(Duration::from_secs(59)).await;
        assert_eq!(scheduler.policy_snapshot(false).0, capped);
        advance(Duration::from_secs(1)).await;
        assert_eq!(scheduler.opening(), pending);
        scheduler.negotiated(false);
        scheduler.negotiated(true);
        assert_eq!(scheduler.opening(), pending);
        scheduler.negotiated(false);
        cfg.fallback_timeout_ms = 300;
        scheduler.update((&cfg).into(), false);
        assert_eq!(scheduler.opening().direct_timeout_ms, 300);
        assert!(!scheduler.opening().adaptive_limited);
        cfg.fallback_timeout_ms = 8000;
        scheduler.update((&cfg).into(), true);
        assert_eq!(scheduler.opening(), pending);
        scheduler.negotiated(false);
        cfg.rfrp_relay_only = true;
        scheduler.update((&cfg).into(), false);
        assert!(!scheduler.opening().adaptive_fallback);
        assert_eq!(scheduler.opening().direct_timeout_ms, 0);
        cfg.rfrp_relay_only = false;
        scheduler.update((&cfg).into(), false);
        assert_eq!(scheduler.opening(), pending);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_wait_reload_preserves_deadlines_and_retry_credit() {
        let mut cfg = visitor(2, 15);
        cfg.fallback_timeout_ms = 75;
        let scheduler = Scheduler::new(&cfg);
        assert_eq!(scheduler.opening().direct_timeout_ms, 20_000);
        cfg.fallback_to = "backup".into();
        scheduler.update((&cfg).into(), false);
        let waiting = scheduler.opening();
        assert_eq!(waiting.direct_timeout_ms, 75);
        assert!(scheduler.begin(Instant::now(), false).is_some());
        tokio::time::advance(Duration::from_secs(15)).await;
        assert!(scheduler.begin(Instant::now(), false).is_some());
        let previous = scheduler.snapshot(false);
        assert_eq!(previous["available_retries"], 1);
        cfg.fallback_timeout_ms = 60_000;
        cfg.rfrp_fast_fallback = true;
        cfg.rfrp_server_first = true;
        scheduler.update((&cfg).into(), false);
        assert_eq!(scheduler.snapshot(false), previous);
        assert_eq!(scheduler.opening(), Opening { direct_timeout_ms: 20_000, fast_fallback: true, adaptive_fallback: false, adaptive_limited: false, server_first: true, relay_only: false });
        assert_eq!(waiting, Opening { direct_timeout_ms: 75, fast_fallback: false, adaptive_fallback: false, adaptive_limited: false, server_first: false, relay_only: false });
        assert!(scheduler.begin(Instant::now(), true).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_peer_replacement_revokes_old_admissions_even_after_rollback() {
        let mut cfg = visitor(2, 10);
        let scheduler = Scheduler::new(&cfg);
        let first = scheduler.admission().1;
        scheduler.begin(Instant::now(), false).unwrap();
        advance(COOLDOWN).await;
        scheduler.begin(Instant::now(), false).unwrap();
        cfg.min_retry_interval = 25;
        scheduler.update((&cfg).into(), false);
        assert!(!first.is_cancelled());
        // The address restriction can change without changing retry settings.
        scheduler.update((&cfg).into(), true);
        let second = scheduler.admission().1;
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        scheduler.update((&cfg).into(), true);
        assert!(first.is_cancelled() && second.is_cancelled());
        assert!(!scheduler.admission().1.is_cancelled());
        assert_eq!(scheduler.snapshot(false)["available_retries"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_relay_only_stops_demand_and_warmup_without_refilling_credit() {
        let mut cfg = visitor(2, 10);
        cfg.fallback_to = "backup".into();
        cfg.fallback_timeout_ms = 1000;
        cfg.rfrp_server_first = true;
        cfg.rfrp_fast_fallback = true;
        let scheduler = Scheduler::new(&cfg);
        let (_, original) = scheduler.admission();
        assert!(scheduler.begin(Instant::now(), false).is_some());
        advance(COOLDOWN).await;
        assert!(scheduler.begin(Instant::now(), false).is_some());
        cfg.rfrp_relay_only = true;
        scheduler.update((&cfg).into(), true);
        assert!(original.is_cancelled());
        advance(COOLDOWN).await;
        assert_eq!(scheduler.opening(), Opening { direct_timeout_ms: 0, fast_fallback: false, adaptive_fallback: false, adaptive_limited: false, server_first: false, relay_only: true });
        assert!(scheduler.begin(Instant::now(), true).is_none());
        assert!(scheduler.begin(Instant::now(), false).is_none());
        assert!(scheduler.snapshot(false)["next_in_ms"].is_null());
        assert_eq!(scheduler.snapshot(false)["available_retries"], 1);
        cfg.rfrp_relay_only = false;
        scheduler.update((&cfg).into(), true);
        assert!(original.is_cancelled() && !scheduler.admission().1.is_cancelled());
        assert!(scheduler.opening().server_first && scheduler.opening().fast_fallback);
        assert!(scheduler.begin(Instant::now(), false).is_some());
        assert_eq!(scheduler.snapshot(false)["available_retries"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_retry_first_warmup_and_foreground_do_not_consume_credit() {
        let timer = Scheduler::new(&visitor(1, 1));
        assert!(timer.begin(Instant::now(), false).is_some());
        assert_eq!(timer.snapshot(false)["available_retries"], 1);
        assert_eq!(timer.snapshot(false)["next_in_ms"], 10000);
        advance(COOLDOWN).await;
        assert!(timer.begin(Instant::now(), false).is_some());
        assert_eq!(timer.snapshot(false)["next_in_ms"], 3600000);
        advance(COOLDOWN).await;
        assert!(timer.begin(Instant::now(), true).is_some());
        assert_eq!(timer.snapshot(false)["next_in_ms"], 3590000);
        assert!(timer.snapshot(true)["next_in_ms"].is_null());
        assert_eq!(timer.snapshot(false)["background_retries"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_retry_replenishes_one_credit_at_a_time_and_honors_boundaries() {
        let timer = Scheduler::new(&visitor(2, 15));
        for _ in 0..3 {
            assert!(timer.begin(Instant::now(), false).is_some());
            advance(Duration::from_secs(15)).await;
        }
        assert_eq!(timer.snapshot(false)["next_in_ms"], 1770000);
        advance(Duration::from_secs(1770) - Duration::from_nanos(1)).await;
        assert!(timer.begin(Instant::now(), false).is_none());
        advance(Duration::from_nanos(1)).await;
        assert!(timer.begin(Instant::now(), false).is_some());
        assert_eq!(timer.snapshot(false)["next_in_ms"], 1800000);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_retry_reload_retains_debt_and_recomputes_deadline() {
        let mut cfg = visitor(1, 90);
        let timer = Scheduler::new(&cfg);
        timer.begin(Instant::now(), false).unwrap();
        advance(Duration::from_secs(12)).await;
        cfg.min_retry_interval = 12;
        timer.update((&cfg).into(), false);
        timer.begin(Instant::now(), false).unwrap();
        cfg.keep_tunnel_open = false;
        timer.update((&cfg).into(), false);
        assert!(timer.snapshot(false)["next_in_ms"].is_null());
        advance(Duration::from_secs(30)).await;
        cfg.keep_tunnel_open = true;
        timer.update((&cfg).into(), true);
        assert!(timer.begin(Instant::now(), false).is_none());
        assert_eq!(timer.snapshot(false)["next_in_ms"], 3570000);
        cfg.max_retries_an_hour = 2;
        timer.update((&cfg).into(), false);
        timer.begin(Instant::now(), false).unwrap();
        assert_eq!(timer.snapshot(false)["next_in_ms"], 1785000);
        assert_eq!(timer.snapshot(false)["background_attempts"], 3);
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_retry_disable_cancels_sleep_and_rejects_a_stale_wakeup() {
        let mut cfg = visitor(8, 100);
        let timer = Scheduler::new(&cfg);
        timer.begin(Instant::now(), false).unwrap();
        let wait = timer.due(false);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        cfg.keep_tunnel_open = false;
        timer.update((&cfg).into(), false);
        advance(Duration::from_secs(101)).await;
        assert!(futures::poll!(&mut wait).is_pending());
        assert!(timer.begin(Instant::now(), false).is_none());
        cfg.keep_tunnel_open = true;
        timer.update((&cfg).into(), false);
        wait.await;
        assert!(timer.begin(Instant::now(), false).is_some());
    }
}
