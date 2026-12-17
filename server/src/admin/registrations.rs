//! Gateway decisions for one authenticated frp control session.
use serde_json::{json, Value};
use std::{fmt, sync::Mutex, time::{SystemTime, UNIX_EPOCH}};

#[derive(Debug)]
pub(crate) enum Rejection {
    NameConflict,
    PortLimit,
    SessionLimit(usize),
    GatewayLimit(usize),
    PortNotAllowed,
    PortAlreadyUsed,
    NoAvailablePort,
    ResponseTooLarge,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameConflict => f.write_str("name already in use"),
            Self::PortLimit => f.write_str("exceed the max_ports_per_client"),
            Self::SessionLimit(n) => write!(f, "session proxy limit reached (rfrpMaxProxiesPerClient={n})"),
            Self::GatewayLimit(n) => write!(f, "gateway proxy limit reached (rfrpMaxProxies={n})"),
            Self::PortNotAllowed => f.write_str("port not allowed"),
            Self::PortAlreadyUsed => f.write_str("port already used"),
            Self::NoAvailablePort => f.write_str("no available port"),
            Self::ResponseTooLarge => f.write_str("proxy registration reply exceeds wire limit"),
        }
    }
}

impl std::error::Error for Rejection {}

fn reason(plugin: bool, error: &anyhow::Error) -> &'static str {
    if plugin { return "plugin"; }
    match error.downcast_ref::<Rejection>() {
        Some(Rejection::NameConflict) => "name_conflict",
        Some(Rejection::PortLimit) => "port_limit",
        Some(Rejection::SessionLimit(_)) => "session_limit",
        Some(Rejection::GatewayLimit(_)) => "gateway_limit",
        Some(Rejection::PortNotAllowed) => "port_not_allowed",
        Some(Rejection::PortAlreadyUsed) => "port_in_use",
        Some(Rejection::NoAvailablePort) => "no_available_port",
        Some(Rejection::ResponseTooLarge) => "response_too_large",
        None => match error.downcast_ref::<std::io::Error>() {
            Some(e) if e.kind() == std::io::ErrorKind::AddrInUse => "port_in_use",
            Some(_) => "bind_failed",
            None => "invalid_registration",
        },
    }
}

#[derive(Default)]
pub(crate) struct Registrations(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    accepted: u64,
    rejected: u64,
    withdrawn: u64,
    last: Option<Failure>,
}

#[derive(Clone, serde::Serialize)]
struct Failure {
    name: Option<String>,
    reason: &'static str,
    occurred_unix: u64,
}

impl Registrations {
    pub(crate) fn accepted(&self) {
        let mut counts = self.0.lock().unwrap();
        counts.accepted = counts.accepted.saturating_add(1);
    }

    pub(crate) fn withdrawn(&self) {
        let mut counts = self.0.lock().unwrap();
        counts.withdrawn = counts.withdrawn.saturating_add(1);
    }

    pub(crate) fn rejected(&self, name: &str, plugin: bool, error: &anyhow::Error) {
        // Never retain the plugin body, remote error, credentials or route metadata.
        let last = Failure {
            name: (!name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control))
                .then(|| name.to_owned()),
            reason: reason(plugin, error),
            occurred_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        };
        let mut counts = self.0.lock().unwrap();
        counts.rejected = counts.rejected.saturating_add(1);
        counts.last = Some(last);
    }

    pub(super) fn snapshot(&self) -> Value {
        let counts = self.0.lock().unwrap();
        let (accepted, rejected, withdrawn, last) =
            (counts.accepted, counts.rejected, counts.withdrawn, counts.last.clone());
        drop(counts);
        json!({"accepted":accepted, "rejected":rejected, "withdrawn":withdrawn, "last_rejection":last})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{Query, State};
    use crate::transport::{Ingress, Protocol, Security};
    use std::sync::Arc;

    #[test]
    fn codes_follow_the_failure_origin_without_storing_untrusted_messages() {
        let records = Registrations::default();
        for (error, code) in [
            (Rejection::PortLimit, "port_limit"),
            (Rejection::SessionLimit(2), "session_limit"),
            (Rejection::GatewayLimit(2), "gateway_limit"),
            (Rejection::PortNotAllowed, "port_not_allowed"),
            (Rejection::PortAlreadyUsed, "port_in_use"),
            (Rejection::NoAvailablePort, "no_available_port"),
            (Rejection::ResponseTooLarge, "response_too_large"),
            (Rejection::NameConflict, "name_conflict"),
        ] {
            let err = anyhow::Error::new(error).context("private context");
            records.rejected("edge", false, &err);
            let snapshot = records.snapshot();
            assert_eq!(snapshot["last_rejection"]["reason"], code);
            assert!(!snapshot.to_string().contains("private"));
        }
        records.rejected(&"x".repeat(513), true, &anyhow::anyhow!("port not allowed"));
        let snapshot = records.snapshot();
        assert_eq!(snapshot["last_rejection"]["reason"], "plugin");
        assert!(snapshot["last_rejection"]["name"].is_null());
        assert_eq!(snapshot["rejected"], 9);
    }

    #[test]
    fn session_identity_filter_pagination_and_reconnect_are_independent() {
        let state = State::default();
        let info = json!({"mode":"frp"});
        let query = Query { command:"registrations".into(), user:Some("ops".into()),
            transport:Some("tcp".into()), ..Default::default() };
        assert!(state.snapshot(&query, &json!({"mode":"native"})).is_err());
        let _ssh = state.ssh_session("ssh", &Arc::from("shell"), &json!({"user":"ops"}),
            "127.0.0.1:3040".parse().unwrap(), None);
        let open = |n: usize| {
            let client = format!("device-{n}");
            state.frp_session(&client, &Arc::from(client.as_str()), 1, 5,
                &json!({"user":"ops","metas":{"private":"omitted"}}), Default::default(), None,
                "127.0.0.1:3041".parse().unwrap(), Ingress::stream(Protocol::Tcp, Security::Plain, true))
        };
        let mut all: Vec<_> = (0..101).map(open).collect();
        let page = state.snapshot(&query, &info).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 100);
        let (guard, old) = all.pop().unwrap();
        let query = Query { after:page["next_after"].as_u64().unwrap(), ..query };
        old.registrations.rejected("edge", true, &anyhow::anyhow!("private plugin output"));
        old.registrations.accepted();
        old.registrations.withdrawn();
        let tail = state.snapshot(&query, &info).unwrap();
        assert_eq!(tail["items"].as_array().unwrap().len(), 1);
        assert_eq!(tail["items"][0]["id"], guard.id());
        let counts = &tail["items"][0]["registrations"];
        assert_eq!(counts["accepted"], 1);
        assert_eq!(counts["withdrawn"], 1);
        assert_eq!(counts["last_rejection"]["reason"], "plugin");
        assert!(!tail.to_string().contains("private"));
        drop(guard);
        let (next, _) = open(100);
        old.registrations.accepted();
        let item = &state.snapshot(&query, &info).unwrap()["items"][0];
        assert_eq!(item["id"], next.id());
        assert_eq!(item["registrations"], json!({"accepted":0,"withdrawn":0,"rejected":0,"last_rejection":null}));
        let ssh_query = Query { command:"registrations".into(), client:Some("shell".into()), ..Default::default() };
        assert_eq!(state.snapshot(&ssh_query, &info).unwrap()["items"], json!([]));
    }
}
