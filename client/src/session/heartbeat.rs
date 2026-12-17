//! Application Ping/Pong deadlines are independent of yamux and TCP keepalives.
use super::{authenticate_scoped, AuthScope, Config};
use serde_json::{json, Value};
use std::{sync::Mutex, time::Duration};
use tokio::time::Instant;

pub(crate) struct Heartbeat {
    interval: Option<Duration>,
    timeout: Option<Duration>,
    started: Instant,
    sample: Mutex<Sample>,
}

#[derive(Clone, Copy, Default)]
struct Sample {
    sent: u64,
    received: u64,
    auth_failures: u64,
    last_frame: Option<Instant>,
    last_pong: Option<Instant>,
}

impl Heartbeat {
    pub(super) fn new(interval: i64, timeout: i64) -> Self {
        let positive = |n| (n > 0).then(|| Duration::from_secs(n as u64));
        let interval = positive(interval);
        Self {
            interval, timeout: interval.and(positive(timeout)),
            started: Instant::now(), sample: Mutex::default(),
        }
    }

    pub(super) fn frame(&self, pong: bool) {
        let mut state = self.sample.lock().unwrap();
        state.last_frame = Some(Instant::now());
        if pong {
            state.received = state.received.saturating_add(1);
            state.last_pong = state.last_frame;
        }
    }

    pub(super) fn sent(&self) {
        let mut state = self.sample.lock().unwrap();
        state.sent = state.sent.saturating_add(1);
    }

    // This future stays pinned across unrelated control messages. A slow
    // credential source must not block the reader or reset the Pong deadline.
    pub(super) async fn next_ping(&self, config: &Config, first: bool) -> Value {
        let Some(interval) = self.interval else { return std::future::pending().await };
        if !first { tokio::time::sleep(interval).await; }
        let mut retry = Duration::from_secs(1);
        loop {
            let mut ping = json!({});
            if !config.auth.additional_scopes.contains(&AuthScope::HeartBeats)
                || authenticate_scoped(&mut ping, config).await.is_ok() {
                return ping;
            }
            {
                let mut state = self.sample.lock().unwrap();
                state.auth_failures = state.auth_failures.saturating_add(1);
            }
            config.log.warn(format_args!("heartbeat credentials unavailable, skipping Ping"));
            tokio::time::sleep(retry).await;
            retry = retry.saturating_mul(2).min(interval);
        }
    }

    pub(super) async fn expired(&self) {
        let Some(limit) = self.timeout else { return std::future::pending().await };
        loop {
            let at = self.sample.lock().unwrap().last_pong.unwrap_or(self.started);
            let Some(remaining) = limit.checked_sub(at.elapsed()) else { return };
            // Preserve frp's strict elapsed > timeout boundary.
            tokio::time::sleep(remaining.max(Duration::from_millis(1))).await;
        }
    }

    pub(crate) fn snapshot(&self) -> Value {
        let state = *self.sample.lock().unwrap();
        let now = Instant::now();
        let age = |at| now.saturating_duration_since(at);
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let elapsed = age(state.last_pong.unwrap_or(self.started));
        json!({
            "interval_seconds": self.interval.map(|n| n.as_secs()),
            "timeout_seconds": self.timeout.map(|n| n.as_secs()),
            "sent":state.sent, "received":state.received, "auth_failures":state.auth_failures,
            "last_pong_ms_ago":state.last_pong.map(age).map(millis),
            "last_control_ms_ago":state.last_frame.map(age).map(millis),
            "remaining_ms":self.timeout.map(|limit| millis(limit.saturating_sub(elapsed))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn disabled_sending_and_disabled_deadlines_are_distinct() {
        for (interval, timeout) in [(-1, 1), (0, 0), (1, -1)] {
            let hb = Heartbeat::new(interval, timeout);
            let mut deadline = Box::pin(hb.expired());
            assert!(futures::poll!(&mut deadline).is_pending());
            advance(Duration::from_secs(180)).await;
            assert!(futures::poll!(&mut deadline).is_pending());
            let row = hb.snapshot();
            assert!(row["timeout_seconds"].is_null() && row["remaining_ms"].is_null());
            assert_eq!(row["interval_seconds"].is_null(), interval <= 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pongs_extend_deadline_during_idle_periods_then_silence_expires() {
        let hb = Heartbeat::new(1, 3);
        let mut deadline = Box::pin(hb.expired());
        for _ in 0..5 {
            hb.sent();
            advance(Duration::from_secs(1)).await;
            hb.frame(true);
            assert!(futures::poll!(&mut deadline).is_pending());
        }
        assert_eq!(hb.snapshot()["received"], 5);
        advance(Duration::from_secs(3)).await;
        assert!(futures::poll!(&mut deadline).is_pending());
        advance(Duration::from_millis(2)).await;
        assert!(futures::poll!(&mut deadline).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn other_control_traffic_does_not_renew_pong_deadline() {
        let hb = Heartbeat::new(1, 2);
        let mut deadline = Box::pin(hb.expired());
        assert!(futures::poll!(&mut deadline).is_pending());
        for _ in 0..9 {
            advance(Duration::from_millis(250)).await;
            hb.frame(false);
        }
        let row = hb.snapshot();
        assert!(row["last_pong_ms_ago"].is_null());
        assert_eq!(row["last_control_ms_ago"], 0);
        assert_eq!(row["remaining_ms"], 0);
        assert!(futures::poll!(&mut deadline).is_ready());
    }
}
