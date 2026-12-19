//! Bounded, process-local history. Only capture the public identity fields.
//! Holding a live Record here would also retain its metadata and traffic handles.
use super::{local_name, Kind, Query, Record};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EVENTS: usize = 1024;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const PAGE_SIZE: usize = 100;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DisconnectReason {
    HeartbeatTimeout,
    SessionReplaced,
    YamuxAckTimeout,
    YamuxWriteTimeout,
}

#[derive(Serialize)]
struct Event {
    id: u64,
    occurred_unix: u64,
    event: &'static str,
    resource: &'static str,
    resource_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    login_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disconnect_reason: Option<DisconnectReason>,
    client_id: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_method: Option<Box<str>>,
    run_id: Box<str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<Box<str>>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport_protocol: Option<Box<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport_tls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multiplexed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wire_protocol: Option<Box<str>>,
}

impl Event {
    fn local_name(&self) -> Option<&str> {
        if self.auth_method.is_some() { return None; }
        Some(local_name(self.user.as_deref()?, self.name.as_deref()?))
    }

    fn text_bytes(&self) -> usize {
        self.client_id.len() + self.run_id.len() + self.name.as_deref().map_or(0, str::len)
            + self.user.as_deref().map_or(0, str::len)
            + self.auth_method.as_deref().map_or(0, str::len)
            + self.transport_protocol.as_deref().map_or(0, str::len)
            + self.wire_protocol.as_deref().map_or(0, str::len)
    }
}

#[derive(Default)]
pub(super) struct History {
    entries: VecDeque<Arc<Event>>,
    text_bytes: usize,
    sequence: u64,
    discarded: u64,
}

impl History {
    pub(super) fn record(&mut self, kind: Kind, id: u64, row: &Record, added: bool,
                         reason: Option<DisconnectReason>) {
        let (event, resource, ty) = match kind {
            Kind::Session => (
                if added { "connected" } else { "disconnected" }, "client", None,
            ),
            Kind::Proxy(ty) => (
                if added { "registered" } else { "withdrawn" }, "proxy", Some(ty.as_str()),
            ),
            // Short-lived visitor traffic must not evict session history.
            Kind::Connection(_) => return,
        };
        let value = &row.value;
        let run = value["run_id"].as_str().unwrap_or_default();
        let name = value["name"].as_str();
        let transport = value["transport_protocol"].as_str();
        let wire = value["wire_protocol"].as_str();
        let bytes = row.client_id.len() + run.len() + name.map_or(0, str::len)
            + row.user.as_deref().map_or(0, str::len)
            + value["auth_method"].as_str().map_or(0, str::len)
            + transport.map_or(0, str::len) + wire.map_or(0, str::len);
        if bytes > MAX_TEXT_BYTES {
            self.discarded += 1;
            return;
        }
        while self.entries.len() >= MAX_EVENTS || self.text_bytes + bytes > MAX_TEXT_BYTES {
            let oldest = self.entries.pop_front().expect("history exceeded its budget");
            self.text_bytes -= oldest.text_bytes();
            self.discarded += 1;
        }
        self.text_bytes += bytes;
        self.sequence += 1;
        self.entries.push_back(Arc::new(Event {
            id: self.sequence,
            occurred_unix: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            event,
            resource,
            resource_id: id,
            login_id: row.login_id,
            disconnect_reason: reason.filter(|_| matches!(kind, Kind::Session) && !added),
            client_id: row.client_id.as_ref().into(),
            user: row.user.as_deref().map(Into::into),
            auth_method: value["auth_method"].as_str().map(Into::into),
            run_id: run.into(),
            name: name.map(Into::into),
            kind: ty,
            port: value["port"].as_u64().and_then(|p| p.try_into().ok()),
            transport_protocol: transport.map(Into::into),
            transport_tls: value["transport_tls"].as_bool(),
            multiplexed: value["multiplexed"].as_bool(),
            wire_protocol: wire.map(Into::into),
        }));
    }

    pub(super) fn page(&self, query: &Query) -> Page {
        let mut rows = self.entries.iter().rev().filter(|e| {
            (query.after == 0 || e.id < query.after)
                && query.login_id.is_none_or(|id| e.login_id == Some(id))
                && query.client.as_deref().is_none_or(|id| id == e.client_id.as_ref())
                && query.user.as_deref().is_none_or(|name| e.user.as_deref() == Some(name))
                && query.local_name.as_deref().is_none_or(|name| e.local_name() == Some(name))
                && query.proxy_type.as_deref().is_none_or(|ty| e.kind == Some(ty))
                && query.mapping_id.is_none_or(|id| e.resource == "proxy" && e.resource_id == id)
                && query.transport.as_deref().is_none_or(|p| e.transport_protocol.as_deref() == Some(p))
        });
        let items: Vec<_> = rows.by_ref().take(PAGE_SIZE).cloned().collect();
        let next_after = rows.next().and_then(|_| items.last()).map(|e| e.id);
        Page { items, next_after, discarded: self.discarded }
    }
}

pub(super) struct Page {
    items: Vec<Arc<Event>>,
    next_after: Option<u64>,
    discarded: u64,
}

impl Page {
    // Only this page's references are cloned under the registry lock.
    pub(super) fn render(self) -> Value {
        let items: Vec<_> = self.items.iter().map(|e| {
            let mut row = json!(e.as_ref());
            if e.auth_method.is_some() && e.user.as_deref() == Some("") {
                row["user"] = Value::Null;
            }
            if let Some(name) = e.local_name() { row["local_name"] = name.into(); }
            row
        }).collect();
        json!({"items": Value::Array(items), "next_after":self.next_after, "discarded":self.discarded})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{ProxyType, Query, State};

    #[test]
    fn history_is_bounded_and_older_pages_remain_stable_during_new_logins() {
        let state = State::default();
        for i in 0..(MAX_EVENTS / 2 + 3) {
            drop(state.session(&format!("run-{i}"), if i % 2 == 0 { "a" } else { "b" }));
        }
        let query = |after| state.snapshot(&Query {
            command: "events".into(), client: Some("a".into()), after, ..Default::default()
        }, &Value::Null).unwrap();
        let first = query(0);
        assert_eq!(first["discarded"], 6);
        let cursor = first["next_after"].as_u64().unwrap();
        assert_eq!(first["items"][PAGE_SIZE - 1]["id"], cursor);
        let second = query(cursor);
        drop(state.session("next", "a"));
        let again = query(cursor);
        assert_eq!(again["items"], second["items"]);
        assert_eq!(again["discarded"], 8);
        assert!(again["items"].as_array().unwrap().iter().all(|e| {
            e["client_id"] == "a" && e["id"].as_u64().unwrap() < cursor
        }));
        let r = state.inner.lock().unwrap();
        assert_eq!(r.events.entries.len(), MAX_EVENTS);
        assert_eq!(r.events.text_bytes, r.events.entries.iter().map(|e| e.text_bytes()).sum::<usize>());
    }

    #[test]
    fn login_history_survives_reused_run_id_and_late_mapping_drop() {
        let state = State::default();
        let client = Arc::from("nas");
        let register = || state.mapping("same", &client, "app", Some(6000), ProxyType::Tcp,
            &[], &[], None, "", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let original = state.session("same", "nas");
        let old_id = original.id();
        let previous = register();
        let old_mapping = previous.id();
        drop(original);
        let replacement = state.session("same", "nas");
        let current = register();
        drop(previous);
        let select = |id, after| state.snapshot(&Query {
            command: "events".into(), login_id: Some(id), after, ..Default::default()
        }, &Value::Null).unwrap()["items"].take();
        let old = select(old_id, 0);
        assert_eq!(old.as_array().unwrap().len(), 4);
        assert_eq!(old[0]["event"], "withdrawn");
        assert_eq!(old[0]["resource_id"], old_mapping);
        assert!(old.as_array().unwrap().iter().all(|row| row["login_id"] == old_id));
        assert_eq!(select(old_id, old[1]["id"].as_u64().unwrap()), json!([old[2],old[3]]));
        assert_eq!(select(old_mapping, 0), json!([]));
        let fresh = select(replacement.id(), 0);
        assert_eq!(fresh.as_array().unwrap().len(), 2);
        assert_eq!(fresh[0]["resource_id"], current.id());
        assert_eq!(fresh[1]["resource_id"], replacement.id());
    }

    #[test]
    fn history_only_retains_public_fields_and_does_not_keep_live_rows() {
        let state = State::default();
        let client = Arc::from("alpha");
        let session = state.session("r1", "alpha");
        let mapping = state.mapping("r1", &client, "docs", None, ProxyType::Stcp, &[], &[],
            None, "", &json!({"hidden":"private"}), None, json!({"ignored":"private"}),
            &json!({}), "", None);
        let mapping_id = mapping.id();
        let weak = Arc::downgrade(&state.inner.lock().unwrap().proxies[&mapping_id]);
        drop(state.typed_connection("r1", &client, "docs", "127.0.0.1:7001".parse().unwrap(),
            ProxyType::Stcp, None));
        drop(mapping);
        drop(session);
        assert!(weak.upgrade().is_none());
        let page = state.inner.lock().unwrap().events.page(&Query::default()).render();
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[1]["resource_id"], mapping_id);
        assert_eq!(items[2]["resource_id"], mapping_id);
        assert_eq!(items[1]["event"], "withdrawn");
        assert_eq!(items[2]["event"], "registered");
        assert!(items[1].get("port").is_none());
        assert!(!page.to_string().contains("private"));
        assert!(!page.to_string().contains("127.0.0.1"));
        assert!(page["next_after"].is_null());
        let selected = |id, after| state.inner.lock().unwrap().events.page(&Query {
            after, client: Some("alpha".into()), mapping_id: Some(id), ..Default::default()
        }).render();
        assert_eq!(selected(mapping_id, 0)["items"], json!([items[1], items[2]]));
        assert_eq!(selected(mapping_id, items[1]["id"].as_u64().unwrap())["items"], json!([items[2]]));
        assert_eq!(selected(items[0]["resource_id"].as_u64().unwrap(), 0)["items"], json!([]));
        let by_type = |kind: &str| state.inner.lock().unwrap().events.page(&Query {
            proxy_type: Some(kind.into()), ..Default::default()
        }).render();
        assert_eq!(by_type("stcp")["items"], selected(mapping_id, 0)["items"]);
        assert_eq!(by_type("tcp")["items"], json!([]));
    }

    #[test]
    fn oversized_history_text_cannot_bypass_the_memory_budget() {
        let state = State::default();
        let name = "x".repeat(4096);
        for _ in 0..150 {
            drop(state.session("r1", &name));
        }
        let r = state.inner.lock().unwrap();
        assert_eq!(r.events.entries.len(), MAX_TEXT_BYTES / (4096 + 2));
        assert_eq!(r.events.discarded, 300 - r.events.entries.len() as u64);
        assert!(r.events.text_bytes <= MAX_TEXT_BYTES);
    }
}
