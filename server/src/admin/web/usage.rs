//! Only the Web console keeps these process-local summaries. No request
//! bodies, backend addresses, auth metadata or open resources are retained.
use super::super::{Activity, ProxyType};
use super::{Record, State};
use crate::admin::Registry;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RECENT: usize = 1024;
const RETENTION: Duration = Duration::from_secs(900);
const PAGE: usize = 100;

#[derive(Default)]
pub(in crate::admin) struct Usage {
    recent: VecDeque<(Instant, u64, Value)>,
}

impl Registry {
    pub(in crate::admin) fn enable_usage(&mut self) {
        self.usage.get_or_insert_with(Usage::default);
        self.ports.get_or_insert_with(Default::default);
    }
}

impl Usage {
    pub(in crate::admin) fn close(&mut self, kind: ProxyType, row: &Record, (up, down): (u64, u64)) {
        let Some(id) = row.value["id"].as_u64() else {
            return;
        };
        let mut snapshot = json!({
            "id": id, "client_id": row.client_id.as_ref(), "type": kind.as_str(),
            "closed_unix": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        });
        for field in [
            "since_unix",
            "run_id",
            "proxy",
            "mapping_id",
            "port",
            "peer",
            "visitor_client_id",
            "auth_method",
            "compression_enabled",
            "provider_compression",
            "access_compression",
            "private_path",
            "compression",
            "http_version",
            "http_kind",
            "flow_id",
        ] {
            if let Some(value) = row.value.get(field) {
                snapshot[field] = value.clone();
            }
        }
        row.project_compression(&mut snapshot);
        if snapshot.get("auth_method").is_some() {
            snapshot["user"] = row.value["user"].clone();
        } else if let Some(user) = &row.user {
            snapshot["user"] = user.as_ref().into();
        }
        if let Some(local) = row.local_name() {
            snapshot["local_name"] = local.into();
        }
        if matches!(&row.activity, Activity::Traffic(progress, _) if progress.shared_http()) {
            snapshot["shared_http"] = true.into();
        } else {
            snapshot["traffic"] = if kind == ProxyType::Sudp {
                json!({"sent_framed":up, "received_framed":down})
            } else {
                json!({"sent_plain":up, "received_plain":down})
            };
        }
        if self.recent.len() >= RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back((Instant::now(), id, snapshot));
    }

    pub(super) fn closed(&self, id: u64) -> Option<Value> {
        self.recent
            .iter()
            .rev()
            .find(|(at, n, _)| *n == id && at.elapsed() < RETENTION)
            .map(|(_, _, row)| row.clone())
    }

    fn expire(&mut self) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _, _)| at.elapsed() >= RETENTION)
        {
            self.recent.pop_front();
        }
    }
}

impl State {
    pub(crate) fn expire_connection_details(&self) {
        if let Some(usage) = self.inner.lock().unwrap().usage.as_mut() {
            usage.expire();
        }
    }

    pub(crate) fn port_traffic(&self, port: Option<u16>, after: u16) -> Value {
        let totals = self.inner.lock().unwrap().port_totals(port, after, PAGE);
        // Never split several protocols for a single port across pages.
        let mut items = Vec::new();
        let mut last = 0;
        let mut next = None;
        for ((port, kind), value) in totals {
            if items.len() >= PAGE && port != last {
                next = Some(last);
                break;
            }
            last = port;
            items.push(json!({"port":port, "type":kind, "traffic":value}));
        }
        json!({"items":items, "next_after":next, "instance_id":self.instance.as_ref()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::Kind;

    #[test]
    fn closing_a_flow_settles_it_once_and_keeps_only_public_fields() {
        let state = State::default();
        state.inner.lock().unwrap().enable_usage();
        let progress = std::sync::Arc::new(rfrp_native::codec::RelayProgress::default());
        let flow = state.record_with_activity(
            Kind::Connection(ProxyType::Tcp),
            json!({
                "port":53, "run_id":"a", "proxy":"dns", "metadatas":{"secret":"hidden"}
            }),
            "client".into(),
            None,
            Activity::Traffic(progress.clone(), crate::admin::TrafficSource::Native),
        );
        let id = flow.id();
        progress.sent(13);
        progress.received(47);
        assert_eq!(state.port_traffic(None, 0)["items"][0]["traffic"]["up"], 13);
        drop(flow);
        let udp = state.record(
            Kind::Connection(ProxyType::Udp),
            json!({"port":53,"run_id":"a","proxy":"other"}),
            "client".into(),
            None,
        );
        let rows = state.port_traffic(Some(53), 0);
        let tcp = &rows["items"][0]["traffic"];
        assert_eq!(
            tcp,
            &json!({"up":13,"down":47,"completed":1,"active":0,"mappings":0})
        );
        assert_eq!(rows["items"][1]["traffic"]["active"], 1);
        drop(udp);
        let mut registry = state.inner.lock().unwrap();
        let usage = registry.usage.as_mut().unwrap();
        let old = usage.closed(id).unwrap();
        assert!(!old.to_string().contains("hidden"));
        usage.recent.front_mut().unwrap().0 -= RETENTION;
        usage.expire();
        assert!(usage.closed(id).is_none());
        drop(registry);
        assert_eq!(state.port_traffic(Some(53), 0)["items"][0]["traffic"]["down"], 47);
    }
}
