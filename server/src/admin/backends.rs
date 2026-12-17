//! Optional per-assignment observations. Tickets stay within the issuing
//! control session. A late result never looks up a mapping by its name.
use frp_wire::session::{BackendReport, DialOutcome};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

const LIMIT: usize = 256;
const TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(crate) struct Session(Arc<Mutex<Pending>>);

#[derive(Default)]
struct Pending {
    sequence: u64,
    tickets: HashMap<String, (Instant, Arc<Attempt>)>,
}

#[derive(Default)]
pub(crate) struct Mapping {
    datagram: bool,
    latest: Mutex<Option<(u64, Observation)>>,
}

impl Mapping {
    pub(crate) fn for_kind(kind: super::ProxyType) -> Self {
        Self { datagram: matches!(kind, super::ProxyType::Udp | super::ProxyType::Sudp), ..Self::default() }
    }
}

pub(crate) struct Attempt {
    sequence: u64,
    mapping: Arc<Mapping>,
    outcome: OnceLock<Observation>,
}

#[derive(Clone, Copy)]
struct Observation {
    time: u64,
    outcome: DialOutcome,
}

impl Session {
    pub(crate) fn issue(&self, mapping: &Arc<Mapping>) -> Option<(String, Arc<Attempt>)> {
        let mut pending = self.0.lock().unwrap();
        let now = Instant::now();
        if pending.tickets.len() >= LIMIT {
            pending.tickets.retain(|_, (deadline, _)| *deadline > now);
            if pending.tickets.len() >= LIMIT { return None; }
        }
        let ticket = format!("{:032x}", rand::random::<u128>());
        if pending.tickets.contains_key(&ticket) { return None; }
        pending.sequence = pending.sequence.checked_add(1)?;
        let attempt = Arc::new(Attempt {
            sequence: pending.sequence,
            mapping: mapping.clone(),
            outcome: OnceLock::new(),
        });
        pending.tickets.insert(ticket.clone(), (now + TTL, attempt.clone()));
        Some((ticket, attempt))
    }

    pub(crate) fn accept(&self, input: Value) {
        let Ok(report) = serde_json::from_value::<BackendReport>(input) else { return };
        if let DialOutcome::Connected(addr) | DialOutcome::DatagramSent(addr) = report.outcome {
            if addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast() { return; }
        }
        let mut pending = self.0.lock().unwrap();
        let Some((_, attempt)) = pending.tickets.get(&report.ticket) else { return };
        match report.outcome {
            DialOutcome::Connected(_) if attempt.mapping.datagram => return,
            DialOutcome::DatagramSent(_) if !attempt.mapping.datagram => return,
            _ => {}
        }
        let (expires, attempt) = pending.tickets.remove(&report.ticket).unwrap();
        drop(pending);
        if Instant::now() >= expires { return; }
        let observation = Observation {
            time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            outcome: report.outcome,
        };
        let _ = attempt.outcome.set(observation);
        let mut latest = attempt.mapping.latest.lock().unwrap();
        if latest.as_ref().is_none_or(|(seq, _)| *seq < attempt.sequence) {
            *latest = Some((attempt.sequence, observation));
        }
    }
}

#[derive(Clone)]
pub(super) enum View {
    Mapping(Arc<Mapping>),
    Connection(Arc<Attempt>),
}

impl View {
    pub(super) fn snapshot(&self) -> Value {
        let (result, scope) = match self {
            Self::Mapping(m) => (m.latest.lock().unwrap().map(|(_, obs)| obs), "latest"),
            Self::Connection(a) => (a.outcome.get().copied(),
                if a.mapping.datagram { "work_stream" } else { "connection" }),
        };
        let Some(obs) = result else {
            return json!({"source":"client","scope":scope,"status":"unreported"});
        };
        let mut data = json!({"source":"client","scope":scope,"received_unix":obs.time});
        match obs.outcome {
            DialOutcome::Connected(addr) => {
                data["status"] = "connected".into();
                data["address"] = addr.to_string().into();
            }
            DialOutcome::DatagramSent(addr) => {
                data["status"] = "datagram_sent".into();
                data["address"] = addr.to_string().into();
            }
            DialOutcome::Failed(error) => {
                data["status"] = "failed".into();
                data["error"] = json!(error);
            }
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn success(ticket: &str, port: u16) -> Value {
        json!({"ticket":ticket,"outcome":{"connected":format!("127.0.0.1:{port}")}})
    }

    #[test]
    fn results_are_session_local_single_use_and_monotonic() {
        let session = Session::default();
        let original = Arc::new(Mapping::default());
        let replacement = View::Mapping(Arc::default());
        let (first, a) = session.issue(&original).unwrap();
        let (second, b) = session.issue(&original).unwrap();
        let view = View::Mapping(original);
        Session::default().accept(success(&first, 10));
        session.accept(success(&first, 0));
        session.accept(json!({"ticket":first, "outcome":{"failed":"raw text"}}));
        assert_eq!(view.snapshot()["status"], "unreported");
        session.accept(json!({"ticket":second,"outcome":{"failed":"refused"}}));
        session.accept(success(&second, 32));
        session.accept(success(&first, 31));
        assert_eq!(View::Connection(a).snapshot()["address"], "127.0.0.1:31");
        assert_eq!(View::Connection(b).snapshot()["error"], "refused");
        assert_eq!(view.snapshot()["error"], "refused");
        assert_eq!(replacement.snapshot()["status"], "unreported");
    }

    #[tokio::test(start_paused = true)]
    async fn unused_tickets_are_bounded_and_expire() {
        let session = Session::default();
        let mapping = Arc::new(Mapping::default());
        let (key, live) = session.issue(&mapping).unwrap();
        for _ in 1..LIMIT { assert!(session.issue(&mapping).is_some()); }
        assert!(session.issue(&mapping).is_none());
        tokio::time::advance(TTL).await;
        session.accept(success(&key, 123));
        assert_eq!(View::Connection(live).snapshot()["status"], "unreported");
        assert!(session.issue(&mapping).is_some());
        assert!(session.issue(&mapping).is_some());
        assert_eq!(session.0.lock().unwrap().tickets.len(), 2);
    }

    #[test]
    fn datagram_work_is_shared_and_cannot_claim_a_tcp_connection() {
        let session = Session::default();
        let tcp = Arc::new(Mapping::default());
        let (stream_key, stream) = session.issue(&tcp).unwrap();
        let sent = |key: &str| json!({"ticket":key,"outcome":{"datagram_sent":"[::1]:8080"}});
        session.accept(sent(&stream_key));
        assert_eq!(View::Connection(stream).snapshot()["status"], "unreported");
        for kind in [super::super::ProxyType::Udp, super::super::ProxyType::Sudp] {
            let mapping = Arc::new(Mapping::for_kind(kind));
            let (key, work) = session.issue(&mapping).unwrap();
            let first = View::Connection(work.clone());
            let second = View::Connection(work);
            session.accept(success(&key, 8888));
            assert_eq!(first.snapshot()["status"], "unreported");
            session.accept(sent(&key));
            assert_eq!(first.snapshot(), second.snapshot());
            assert_eq!(first.snapshot()["scope"], "work_stream");
            assert_eq!(first.snapshot()["status"], "datagram_sent");
            assert_eq!(View::Mapping(mapping).snapshot()["address"], "[::1]:8080");
        }
    }
}
