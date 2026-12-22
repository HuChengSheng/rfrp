//! TCP dials and per-source UDP socket associations. Only the gateway stamps time and order. Data from
//! the client never determines routing or admission.
use super::*;
use serde_json::{json, Value};
use std::{io, sync::Mutex, time::{SystemTime, UNIX_EPOCH}};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Failure {
    Refused,
    Timeout,
    Unreachable,
    ConnectFailed,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Connected(SocketAddr),
    Failed(Failure),
}

impl Outcome {
    pub(super) fn failed(error: &anyhow::Error) -> Self {
        let failure = match error.downcast_ref::<io::Error>().map(io::Error::kind) {
            Some(io::ErrorKind::ConnectionRefused) => Failure::Refused,
            Some(io::ErrorKind::TimedOut) => Failure::Timeout,
            Some(io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable) => Failure::Unreachable,
            _ if error.is::<tokio::time::error::Elapsed>() => Failure::Timeout,
            _ => Failure::ConnectFailed,
        };
        Self::Failed(failure)
    }

    fn consistent(self, ready: bool) -> bool {
        match self {
            Self::Failed(_) => !ready,
            Self::Connected(addr) => ready && addr.port() != 0 && !addr.ip().is_unspecified()
                && !addr.ip().is_multicast() && !matches!(addr, SocketAddr::V4(a) if a.ip().is_broadcast()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct BackendObservation {
    received_unix: u64,
    outcome: Outcome,
}

impl BackendObservation {
    pub fn snapshot(self, scope: &str) -> Value {
        let mut value = json!({"source":"client","scope":scope,"received_unix":self.received_unix});
        match self.outcome {
            Outcome::Connected(addr) => {
                value["status"] = "connected".into();
                value["address"] = addr.to_string().into();
            }
            Outcome::Failed(error) => {
                value["status"] = "failed".into();
                value["error"] = json!(error);
            }
        }
        value
    }
}

/// Owned by one registration, including across in-flight CLI queries.
#[derive(Default)]
pub struct BackendMapping(Mutex<Option<(u64, BackendObservation)>>);

impl BackendMapping {
    pub(super) fn record(&self, sequence: u64, ready: bool, report: Option<Outcome>) -> Option<BackendObservation> {
        let outcome = report.filter(|r| r.consistent(ready))?;
        let obs = BackendObservation {
            received_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            outcome,
        };
        let mut current = self.0.lock().unwrap();
        if current.is_none_or(|(seq, _)| sequence > seq) {
            *current = Some((sequence, obs));
        }
        Some(obs)
    }

    pub fn snapshot(&self) -> Value {
        let latest = *self.0.lock().unwrap();
        latest.map_or_else(|| json!({"source":"client","scope":"latest","status":"unreported"}),
                           |(_, obs)| obs.snapshot("latest"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_stay_on_their_own_connection_and_registration() {
        let mapping = BackendMapping::default();
        let success = |text: &str| Some(Outcome::Connected(text.parse().unwrap()));
        for invalid in ["0.0.0.0:80", "[::]:80", "127.0.0.1:0", "224.0.0.2:90", "255.255.255.255:80"] {
            assert!(mapping.record(1, true, success(invalid)).is_none());
        }
        assert!(mapping.record(1, false, success("127.0.0.1:6000")).is_none());
        assert!(mapping.record(1, true, Some(Outcome::Failed(Failure::Refused))).is_none());
        assert_eq!(mapping.snapshot()["status"], "unreported");
        mapping.record(2, false, Some(Outcome::Failed(Failure::Refused)));
        let early = mapping.record(1, true, success("[::1]:8080")).unwrap();
        assert_eq!(early.snapshot("connection")["address"], "[::1]:8080");
        assert_eq!(mapping.snapshot()["error"], "refused");
        assert!(mapping.snapshot().get("address").is_none());
        assert_eq!(BackendMapping::default().snapshot()["status"], "unreported");
        assert!(serde_json::from_value::<Outcome>(json!({"failed":"private diagnostic"})).is_err());
    }

    #[test]
    fn default_frames_do_not_disclose_backend_capability() {
        let ready: Message = serde_json::from_value(json!({
            "type":"ready","version":VERSION,"work_format":WORK_FORMAT,"pool_limit":4,"run":"x"
        })).unwrap();
        assert!(serde_json::to_value(ready).unwrap().get("backend_reports").is_none());
        let login = json!({"type":"login","version":VERSION,"work_format":WORK_FORMAT,"services":[
            {"name":"docs","port":6000}
        ]});
        let work = json!({"type":"work","version":VERSION,"run":"x","ticket":"y","service":"docs","backend_ready":true});
        for raw in [login,work] {
            let message: Message = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(serde_json::to_value(message).unwrap(), raw);
        }
    }
}
