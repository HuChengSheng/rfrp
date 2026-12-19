//! Per-session Ping accounting. Never retain a frame, token or plugin error.
use serde_json::{json, Value};
use std::{sync::Mutex, time::Duration};
use tokio::time::Instant;

#[derive(Default)]
pub(crate) struct Heartbeat(Mutex<Sample>);

#[derive(Default, Clone, Copy)]
struct Sample {
    baseline: Option<Instant>,
    timeout: Option<Duration>,
    accepted: u64,
    rejected: u64,
}

impl Heartbeat {
    pub(crate) fn start(&self, timeout: Option<Duration>) {
        let mut state = self.0.lock().unwrap();
        state.baseline = Some(Instant::now());
        state.timeout = timeout;
    }

    pub(crate) fn record(&self, accepted: bool) {
        let mut state = self.0.lock().unwrap();
        if accepted {
            state.baseline = Some(Instant::now());
            state.accepted = state.accepted.saturating_add(1);
        } else {
            state.rejected = state.rejected.saturating_add(1);
        }
    }

    // Keep this future pinned for the life of the session. An accepted Ping
    // moves the deadline forward, so the pending sleep only ever wakes early.
    // Never hold a lock during a sleep or poll every idle session each second.
    pub(crate) async fn wait_expired(&self) {
        loop {
            let state = *self.0.lock().unwrap();
            let Some((at, limit)) = state.baseline.zip(state.timeout) else {
                return std::future::pending().await;
            };
            let Some(left) = limit.checked_sub(at.elapsed()) else { return };
            // Keep frp's strict elapsed > timeout rule at the boundary. Cap
            // individual sleeps to handle large i64 values on all platforms.
            tokio::time::sleep(left.clamp(Duration::from_millis(1), Duration::from_secs(86_400))).await;
        }
    }

    pub(super) fn snapshot(&self) -> Value {
        let state = *self.0.lock().unwrap();
        let elapsed = state.baseline.map(|at| at.elapsed());
        let remaining = state.timeout.zip(elapsed).map(|(limit, age)| limit.saturating_sub(age));
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        json!({
            "started": state.baseline.is_some(),
            "timeout_seconds": state.timeout.map(|t| t.as_secs()),
            "accepted": state.accepted,
            "rejected": state.rejected,
            "last_accepted_ms_ago": elapsed.filter(|_| state.accepted != 0).map(millis),
            "remaining_ms": remaining.map(millis),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{Query, State};
    use crate::transport::{Ingress, Protocol, Security};
    use std::sync::Arc;

    #[test]
    fn native_probes_are_scoped_to_the_control_session_without_ssh() {
        use rfrp_native::session::{Events, PoolStats};
        let state = State::default();
        let info = json!({"mode":"native"});
        let q = Query { command: "heartbeats".into(), ..Default::default() };
        let _ssh = state.ssh_session("ssh", &Arc::from("ops"), &Value::Null, "127.0.0.1:22".parse().unwrap(), None);
        let owner = state.session_with_account("a", "desk", Arc::new(PoolStats::default()),
            None, Some("lab"), "token", &["6000".to_owned()]);
        let page = state.snapshot(&q, &info).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        let item = &page["items"][0];
        assert_eq!(item["client_id"], "desk");
        assert_eq!(item["user"], "lab");
        assert!(item.get("allow_ports").is_none());
        assert_eq!(item["heartbeat"]["sent"], 0);
        assert!(item["heartbeat"]["last_pong_ms_ago"].is_null());
        let clients = Query { command: "clients".into(), ..Default::default() };
        let page = state.snapshot(&clients, &info).unwrap();
        assert_eq!(page["native_sessions_used"], 1);
        assert_eq!(page["items"].as_array().unwrap().len(), 2);
        assert!(page["items"][0].get("registered_services").is_none());
        drop(owner);
        assert_eq!(state.snapshot(&clients, &info).unwrap()["native_sessions_used"], 0);
        assert_eq!(state.snapshot(&q, &info).unwrap()["items"], json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn projection_follows_session_ids_across_pages_and_reconnections() {
        let state = State::default();
        let info = json!({"mode": "frp"});
        let query = Query { command: "heartbeats".into(), transport: Some("kcp".into()), ..Default::default() };
        let empty = state.snapshot(&query, &json!({"mode": "native"})).unwrap();
        assert_eq!(empty["items"], json!([]));
        assert_eq!(empty["mode"], "native");
        let open = |n: usize| {
            let name = format!("client-{n}");
            let (guard, stats) = state.frp_session(&name, &Arc::from(name.as_str()), 1, 5,
                &json!({"metas":{"untrusted":"private"}}), Default::default(), None,
                "127.0.0.1:1234".parse().unwrap(), Ingress::stream(Protocol::Kcp, Security::Tls(None), false));
            stats.heartbeat.start(Some(Duration::from_secs(3)));
            (guard, stats)
        };
        let mut sessions: Vec<_> = (0..101).map(open).collect();
        let first = state.snapshot(&query, &info).unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), 100);
        assert!(!first.to_string().contains("private"));
        let cursor = first["next_after"].as_u64().unwrap();
        let (mut guard, old) = sessions.pop().unwrap();
        old.heartbeat.record(false);
        let tail = Query { after: cursor, ..query };
        let last = state.snapshot(&tail, &info).unwrap();
        assert_eq!(last["items"].as_array().unwrap().len(), 1);
        assert!(last["next_after"].is_null());
        assert_eq!(last["items"][0]["id"], guard.id());
        assert_eq!(last["items"][0]["heartbeat"]["rejected"], 1);
        guard.heartbeat_timeout();
        drop(guard);
        let (replacement, _) = open(100);
        old.heartbeat.record(true);
        let new = state.snapshot(&tail, &info).unwrap();
        assert_eq!(new["items"][0]["id"], replacement.id());
        assert_eq!(new["items"][0]["heartbeat"]["accepted"], 0);
        assert_eq!(new["items"][0]["heartbeat"]["rejected"], 0);
        assert!(new["items"][0]["heartbeat"]["last_accepted_ms_ago"].is_null());
        let events = state.snapshot(&Query { command: "events".into(),
            client: Some("client-100".into()), ..Default::default() }, &info).unwrap();
        let rows = &events["items"];
        assert_eq!(rows[1]["resource_id"], last["items"][0]["id"]);
        assert_eq!(rows[1]["disconnect_reason"], "heartbeat_timeout");
        assert!(rows[0].get("disconnect_reason").is_none());
        assert!(rows[2].get("disconnect_reason").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_ping_cannot_extend_deadline() {
        let hb = Heartbeat::default();
        assert_eq!(hb.snapshot()["started"], false);
        hb.start(Some(Duration::from_secs(5)));
        let deadline = hb.wait_expired();
        tokio::pin!(deadline);
        assert!(futures::poll!(&mut deadline).is_pending());
        assert!(hb.snapshot()["last_accepted_ms_ago"].is_null());
        tokio::time::advance(Duration::from_secs(3)).await;
        hb.record(true);
        tokio::time::advance(Duration::from_secs(4)).await;
        hb.record(false);
        assert_eq!(hb.snapshot(), json!({
            "started": true, "accepted": 1, "rejected": 1, "last_accepted_ms_ago": 4000,
            "timeout_seconds": 5, "remaining_ms": 1000,
        }));
        assert!(futures::poll!(&mut deadline).is_pending());
        tokio::time::advance(Duration::from_millis(1000)).await;
        assert!(futures::poll!(&mut deadline).is_pending());
        tokio::time::advance(Duration::from_millis(2)).await;
        assert!(futures::poll!(&mut deadline).is_ready());
        assert_eq!(hb.snapshot()["remaining_ms"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_timeout_has_no_countdown_or_expiry() {
        let hb = Heartbeat::default();
        hb.start(None);
        hb.record(false);
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert!(futures::poll!(Box::pin(hb.wait_expired())).is_pending());
        assert!(hb.snapshot()["last_accepted_ms_ago"].is_null());
        hb.record(true);
        assert!(hb.snapshot()["remaining_ms"].is_null());
        assert_eq!(hb.snapshot()["accepted"], 1);
    }
}
