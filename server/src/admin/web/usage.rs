//! Only the Web console keeps these process-local summaries. No request
//! bodies, backend addresses, auth metadata or open resources are retained.
use super::super::{Activity, ProxyType};
use super::{Record, State};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RECENT: usize = 1024;
const RETENTION: Duration = Duration::from_secs(900);
const PAGE: usize = 100;
type Key = (u16, &'static str);

#[derive(Default, Clone, Copy, Serialize)]
struct Totals {
    up: u64,
    down: u64,
    active: u64,
    completed: u64,
    mappings: u64,
}

impl Totals {
    fn add(&mut self, bytes: (u64, u64), active: bool) {
        self.up = self.up.saturating_add(bytes.0);
        self.down = self.down.saturating_add(bytes.1);
        self.active += u64::from(active);
        self.completed = self.completed.saturating_add(u64::from(!active));
    }
}

#[derive(Default)]
pub(in crate::admin) struct Usage {
    totals: BTreeMap<Key, Totals>,
    recent: VecDeque<(Instant, u64, Value)>,
}

fn bytes(row: &Record) -> (u64, u64) {
    if let Activity::Traffic(progress, _) = &row.activity {
        let stats = progress.snapshot();
        (stats.sent_plain, stats.received_plain)
    } else {
        (0, 0)
    }
}

fn key(row: &Record) -> Option<Key> {
    let port = u16::try_from(row.value["port"].as_u64()?).ok()?;
    let ty = ProxyType::parse(row.value["type"].as_str()?).ok()?;
    (port != 0).then_some((port, ty.as_str()))
}

impl Usage {
    pub(in crate::admin) fn close(&mut self, kind: ProxyType, row: &Record) {
        let (up, down) = bytes(row);
        if let Some(k) = key(row) {
            self.totals.entry(k).or_default().add((up, down), false);
        }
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
        // Take current and closed values under the same lock so a connection
        // closing mid-snapshot can contribute exactly once.
        let registry = self.inner.lock().unwrap();
        let mut totals = BTreeMap::<Key, Totals>::new();
        let include = |p: u16| p > after && port.is_none_or(|wanted| wanted == p);
        if let Some(usage) = &registry.usage {
            for (&k, &v) in usage.totals.range((port.unwrap_or(after), "")..) {
                if port.is_some_and(|p| k.0 > p) {
                    break;
                }
                if include(k.0) {
                    totals.insert(k, v);
                }
                if port.is_none() && totals.len() > PAGE + ProxyType::ALL.len() {
                    break;
                }
            }
        }
        for row in registry.proxies.values() {
            if let Some(k) = key(row).filter(|k| include(k.0)) {
                totals.entry(k).or_default().mappings += 1;
            }
        }
        for row in registry.connections.values() {
            if let Some(k) = key(row).filter(|k| include(k.0)) {
                let entry = totals.entry(k).or_default();
                entry.add(bytes(row), true);
                if row.idle_http() { entry.active -= 1; }
            }
        }
        drop(registry);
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
        state.inner.lock().unwrap().usage = Some(Usage::default());
        let progress = std::sync::Arc::new(rfrp_native::codec::RelayProgress::default());
        let flow = state.record_with_activity(
            Kind::Connection(ProxyType::Tcp),
            json!({
                "port":53, "run_id":"a", "proxy":"dns", "metadatas":{"secret":"hidden"}
            }),
            "client".into(),
            None,
            Activity::Traffic(progress.clone(), Default::default()),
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
        assert_eq!(usage.totals[&(53, "tcp")].down, 47);
    }
}
