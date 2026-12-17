//! Process-local counters survive route retirement and reset on client restart.
use super::Status;
use crate::config::Config;
use serde_json::{json, Value};
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Lifecycle {
    attempts: u64,
    logins: u64,
    failures: u64,
    consecutive: u64,
    phase: Phase,
    last_failure: Option<&'static str>,
    retry: Option<Instant>,
    online: Option<Instant>,
    transport: Option<String>,
    wire: Option<&'static str>,
    fail_exit: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Starting,
    Connecting,
    Authenticating,
    Online,
    Disconnected,
    Backoff,
    Stopped,
}

impl Lifecycle {
    pub(super) fn connected(&mut self) {
        self.phase = Phase::Online;
        self.online = Some(Instant::now());
        self.logins = self.logins.saturating_add(1);
        self.consecutive = 0;
    }

    pub(super) fn disconnected(&mut self) {
        self.phase = Phase::Disconnected;
        self.online = None;
    }

    fn snapshot(&self, applied: u64) -> Value {
        let now = Instant::now();
        json!({
            "mode":"frp", "phase":self.phase, "connected":self.phase == Phase::Online,
            "transport_protocol":self.transport, "wire_protocol":self.wire,
            "login_fail_exit":self.fail_exit,
            "attempts":self.attempts, "successful_logins":self.logins,
            "reconnects":self.logins.saturating_sub(1), "failed_attempts":self.failures,
            "consecutive_failures":self.consecutive, "last_failure":self.last_failure,
            "retry_in_ms":self.retry.map(|t| t.saturating_duration_since(now).as_millis() as u64),
            "online_seconds":self.online.map(|t| now.saturating_duration_since(t).as_secs()),
            "applied_revision":applied,
        })
    }
}

impl Status {
    fn update_session(&self, update: impl FnOnce(&mut Lifecycle)) {
        if let Some(state) = &self.0 {
            update(&mut state.write().unwrap().lifecycle);
        }
    }

    pub(crate) fn connecting(&self, cfg: &Config) {
        self.update_session(|s| {
            s.attempts = s.attempts.saturating_add(1);
            s.transport.get_or_insert_with(|| cfg.protocol().to_owned());
            s.wire = Some(cfg.wire_format().version());
            s.fail_exit = cfg.login_fail_exit.unwrap_or(true);
            s.retry = None;
            s.phase = Phase::Connecting;
        });
    }

    pub(crate) fn authenticating(&self) {
        self.update_session(|s| s.phase = Phase::Authenticating);
    }

    // Only fixed diagnostic codes are exposed. Peer-provided errors can
    // contain credentials or protocol-specific details.
    pub(crate) fn ended(&self, retry: Option<Instant>, failure: Option<&'static str>) {
        self.update_session(|s| {
            let connected = matches!(s.phase, Phase::Online | Phase::Disconnected);
            if !connected {
                s.failures = s.failures.saturating_add(1);
                s.consecutive = s.consecutive.saturating_add(1);
            }
            s.last_failure = Some(failure.unwrap_or(match s.phase {
                Phase::Connecting => "transport",
                Phase::Authenticating => "login",
                _ => "session_ended",
            }));
            s.retry = retry;
            s.online = None;
            s.phase = if retry.is_some() { Phase::Backoff } else { Phase::Stopped };
        });
    }

    pub(crate) fn session(&self) -> Value {
        let Some(state) = &self.0 else { return Value::Null };
        let state = state.read().unwrap();
        let mut sample = state.lifecycle.snapshot(state.revision);
        if let Some(auth) = state.control.as_ref().and_then(|control| control.work_auth.as_ref()) {
            sample["work_credentials"] = json!(auth.snapshot());
        }
        if state.dns_revision != 0 {
            sample["dns_revision"] = state.dns_revision.into();
            sample["custom_dns"] = state.custom_dns.into();
        }
        sample
    }
}
