//! Secondary indexes contain live IDs only. All updates and page selection
//! run under the same registry mutex as the primary records.
use super::{Kind, Query, Record, Records, Registry};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    hash::Hash,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

const PAGE_SIZE: usize = 100;
type Ids = BTreeSet<u64>;
type Index<K> = HashMap<K, Ids>;

#[derive(Default)]
pub(super) struct Indexes {
    sessions_by_run: HashMap<String, u64>,
    sessions_by_client: Index<Arc<str>>,
    proxies_by_client: Index<Arc<str>>,
    proxies_by_session: Index<String>,
    proxies_by_port: Index<u16>,
    proxies_by_name: Index<String>,
    proxies_by_local: Index<String>,
    proxies_by_domain: Index<String>,
    connections_by_client: Index<Arc<str>>,
    connections_by_session: Index<String>,
    connections_by_proxy: Index<String>,
    connections_by_local: Index<String>,
    connections_by_mapping: Index<u64>,
    connections_by_port: Index<u16>,
    ports_used: HashMap<String, usize>,
}

fn update<K, Q>(index: &mut Index<K>, key: &Q, id: u64, opened: bool)
where
    K: Eq + Hash + std::borrow::Borrow<Q>,
    Q: Eq + Hash + ?Sized,
    for<'a> &'a Q: Into<K>,
{
    if let Some(ids) = index.get_mut(key) {
        if opened {
            ids.insert(id);
        } else {
            ids.remove(&id);
            if ids.is_empty() { index.remove(key); }
        }
    } else if opened {
        index.insert(key.into(), BTreeSet::from([id]));
    }
}

impl Indexes {
    pub(super) fn replace_domains(&mut self, id:u64, before:&Value, after:&Value) {
        for (list, opened) in [(before,false), (after,true)] {
            for host in list.as_array().into_iter().flatten().filter_map(Value::as_str) {
                update(&mut self.proxies_by_domain,host,id,opened);
            }
        }
    }

    pub(super) fn usage(&self, session: &Record) -> Usage {
        let run = session.value["run_id"].as_str().expect("session run id");
        Usage {
            ports: self.ports_used.get(run).copied().unwrap_or(0),
            proxies: self.proxies_by_session.get(run).map_or(0, Ids::len),
            connections: self.connections_by_session.get(run).map_or(0, Ids::len),
        }
    }

    pub(super) fn session(&self, run: &str) -> Option<u64> {
        self.sessions_by_run.get(run).copied()
    }

    pub(super) fn update(&mut self, kind: Kind, id: u64, row: &Record, opened: bool) {
        let v = &row.value;
        let run = v["run_id"].as_str().expect("registry run id");
        let client = row.client_id.as_ref();
        match kind {
            Kind::Session => {
                update(&mut self.sessions_by_client, client, id, opened);
                if opened {
                    self.sessions_by_run.insert(run.to_owned(), id);
                } else if self.session(run) == Some(id) {
                    self.sessions_by_run.remove(run);
                }
            }
            Kind::Proxy(ty) => {
                update(&mut self.proxies_by_client, client, id, opened);
                update(&mut self.proxies_by_session, run, id, opened);
                update(&mut self.proxies_by_name, v["name"].as_str().unwrap(), id, opened);
                if let Some(name) = row.local_name() { update(&mut self.proxies_by_local, name, id, opened); }
                if let Some(port) = v["port"].as_u64() {
                    let port = port as u16;
                    if opened {
                        self.proxies_by_port.entry(port).or_default().insert(id);
                    } else if let Some(ids) = self.proxies_by_port.get_mut(&port) {
                        ids.remove(&id);
                        if ids.is_empty() { self.proxies_by_port.remove(&port); }
                    }
                }
                if let Some(domains) = v["domains"].as_array() {
                    for host in domains.iter().filter_map(Value::as_str) {
                        update(&mut self.proxies_by_domain, host, id, opened);
                    }
                }
                if crate::ports::uses_port_quota(ty.as_str()) {
                    if opened {
                        *self.ports_used.entry(run.to_owned()).or_default() += 1;
                    } else if let Some(count) = self.ports_used.get_mut(run) {
                        *count -= 1;
                        if *count == 0 { self.ports_used.remove(run); }
                    }
                }
            }
            Kind::Connection(_) => {
                update(&mut self.connections_by_client, client, id, opened);
                update(&mut self.connections_by_session, run, id, opened);
                update(&mut self.connections_by_proxy, v["proxy"].as_str().unwrap(), id, opened);
                if let Some(name) = row.local_name() { update(&mut self.connections_by_local, name, id, opened); }
                if let Some(port) = v["port"].as_u64() {
                    let port = port as u16;
                    if opened {
                        self.connections_by_port.entry(port).or_default().insert(id);
                    } else if let Some(ids) = self.connections_by_port.get_mut(&port) {
                        ids.remove(&id);
                        if ids.is_empty() { self.connections_by_port.remove(&port); }
                    }
                }
                if let Some(mapping) = v["mapping_id"].as_u64() {
                    if opened {
                        self.connections_by_mapping.entry(mapping).or_default().insert(id);
                    } else if let Some(ids) = self.connections_by_mapping.get_mut(&mapping) {
                        ids.remove(&id);
                        if ids.is_empty() { self.connections_by_mapping.remove(&mapping); }
                    }
                }
            }
        }
    }

    // Native names are unique within each session. Search at most that
    // session's 64 mappings, even if many devices share a common service name.
    pub(super) fn native_mapping(&self, records: &Records, run: &str, name: &str) -> Option<u64> {
        let session = self.proxies_by_session.get(run)?;
        let names = self.proxies_by_name.get(name)?;
        session.intersection(names).next().copied().filter(|id| records.contains_key(id))
    }

    // An absent bucket is a definitive miss. For combined filters, use
    // the smallest candidate set and verify every predicate on the record.
    fn candidates<'a>(&'a self, q: &Query) -> Option<Option<&'a Ids>> {
        let mut best: Option<&Ids> = None;
        let mut narrow = |ids: &'a Ids| {
            if best.is_none_or(|current| ids.len() < current.len()) { best = Some(ids); }
        };
        match q.command.as_str() {
            "clients" | "registrations" | "ssh-keys" | "client-certificates" | "heartbeats" | "keepalives" => {
                if let Some(client) = &q.client { narrow(self.sessions_by_client.get(client.as_str())?); }
            }
            "proxies" => {
                if let Some(port) = q.port { narrow(self.proxies_by_port.get(&port)?); }
                if let Some(name) = &q.name { narrow(self.proxies_by_name.get(name)?); }
                if let Some(name) = &q.local_name { narrow(self.proxies_by_local.get(name)?); }
                if let Some(domain) = &q.domain { narrow(self.proxies_by_domain.get(domain)?); }
                if let Some(run) = &q.session { narrow(self.proxies_by_session.get(run)?); }
                if let Some(client) = &q.client { narrow(self.proxies_by_client.get(client.as_str())?); }
            }
            "connections" => {
                if let Some(port) = q.port { narrow(self.connections_by_port.get(&port)?); }
                if let Some(id) = q.mapping_id { narrow(self.connections_by_mapping.get(&id)?); }
                if let Some(proxy) = &q.proxy { narrow(self.connections_by_proxy.get(proxy)?); }
                if let Some(name) = &q.local_name { narrow(self.connections_by_local.get(name)?); }
                if let Some(run) = &q.session { narrow(self.connections_by_session.get(run)?); }
                if let Some(client) = &q.client { narrow(self.connections_by_client.get(client.as_str())?); }
            }
            _ => unreachable!("validated list query"),
        }
        Some(best)
    }
}

#[derive(Default)]
pub(super) struct Usage {
    ports: usize,
    proxies: usize,
    connections: usize,
}

impl Usage {
    pub(super) fn annotate(self, row: &mut Value) {
        row["ports_used"] = self.ports.into();
        row["proxies_used"] = self.proxies.into();
    }
}

#[derive(Default)]
pub(super) struct Selection {
    rows: Vec<(Arc<Record>, Usage)>,
    pub(super) next_after: Option<u64>,
    gateway_proxies: usize,
    native_sessions: usize,
}

impl Selection {
    pub(super) fn registrations(self) -> Value {
        let items: Vec<_> = self.rows.into_iter().filter_map(|(row, _)| {
            let super::Activity::CompatSession(stats) = &row.activity else { return None };
            Some(json!({
                "id":row.value["id"], "client_id":row.client_id.as_ref(),
                "user":row.value["user"], "run_id":row.value["run_id"],
                "transport_protocol":row.value["transport_protocol"], "wire_protocol":row.value["wire_protocol"],
                "registrations":stats.registrations.snapshot(),
            }))
        }).collect();
        json!({"items":items, "next_after":self.next_after})
    }

    // Fingerprints are only available through local IPC. Never forward the
    // key or its fingerprint in login messages or dashboard API responses.
    pub(super) fn ssh_keys(self, host: &serde_json::Map<String, Value>) -> Value {
        let items: Vec<_> = self.rows.into_iter().filter_map(|(row, _)| {
            let super::Activity::Ssh(key) = &row.activity else { return None };
            Some(json!({
                "id":row.value["id"], "client_id":row.client_id.as_ref(),
                "user":row.value["user"], "run_id":row.value["run_id"],
                "auth":if key.is_some() { "publickey" } else { "token" }, "key":key,
            }))
        }).collect();
        json!({"host_key":host, "items":items, "next_after":self.next_after})
    }

    pub(super) fn certificates(self, now: i64) -> Value {
        let items: Vec<_> = self.rows.into_iter().map(|(row, _)| json!({
            "id": row.value["id"], "client_id": row.client_id.as_ref(), "run_id": row.value["run_id"],
            "transport_protocol": row.value["transport_protocol"],
            "certificate": row.peer_certificate().map(|c| c.snapshot(now)),
        })).collect();
        json!({"items": items, "next_after": self.next_after})
    }

    // Keep the time-dependent fields out of the stable client and pool
    // projections. Do not copy potentially large metadata for this query.
    pub(super) fn keepalives(self) -> Value {
        let items: Vec<_> = self.rows.into_iter().filter_map(|(row, _)| {
            let probe = row.keepalive()?;
            Some(json!({
                "id": row.value["id"], "client_id": row.client_id.as_ref(), "run_id": row.value["run_id"],
                "transport_protocol": row.value["transport_protocol"], "wire_protocol": row.value["wire_protocol"],
                "keepalive": probe.snapshot(),
            }))
        }).collect();
        json!({"items": items, "next_after": self.next_after})
    }

    pub(super) fn heartbeats(self, native: bool) -> Value {
        let items: Vec<_> = self.rows.into_iter().map(|(row, _)| {
            let mut item = json!({
                "id": row.value["id"], "client_id": row.client_id.as_ref(), "run_id": row.value["run_id"],
                "transport_protocol": row.value["transport_protocol"], "wire_protocol": row.value["wire_protocol"],
                "heartbeat": row.heartbeat(),
            });
            if native && row.value.get("auth_method").is_some() {
                item["user"] = row.value["user"].clone();
                item["auth_method"] = row.value["auth_method"].clone();
            }
            item
        }).collect();
        let mut page = json!({"items": items, "next_after": self.next_after});
        if native { page["mode"] = "native".into(); }
        page
    }

    pub(super) fn render(self, clients: bool, info: &Value) -> Value {
        self.render_page(clients, info, false)
    }

    pub(super) fn render_page(self, clients: bool, info: &Value, monitor: bool) -> Value {
        let quotas = clients && info["mode"] == "frp";
        let native = clients && info["mode"] == "native";
        let mut result = json!({"next_after":self.next_after});
        if native {
            result["native_sessions_used"] = self.native_sessions.into();
            result["native_session_limit"] = super::PoolStats::SESSION_LIMIT.into();
            result["service_limit"] = super::PoolStats::SERVICE_LIMIT.into();
        }
        if quotas {
            result["port_limit"] = json!(info["maxPortsPerClient"].as_i64().filter(|&n| n > 0));
            result["proxy_limit"] = info["rfrpMaxProxiesPerClient"].clone();
            result["gateway_proxy_limit"] = info["rfrpMaxProxies"].clone();
            result["udp_source_limit"] = info["rfrpMaxUdpSourcesPerClient"].clone();
            result["gateway_proxies_used"] = self.gateway_proxies.into();
        }
        result["items"] = Value::Array(self.rows.into_iter().map(|(record, used)| {
            let mut row = record.render();
            if native {
                if let super::Activity::Pool(pool, _) = &record.activity {
                    let registered = pool.registered_services();
                    row["registered_services"] = registered.into();
                    row["service_limit"] = super::PoolStats::SERVICE_LIMIT.into();
                    row["active_services"] = used.proxies.into();
                    row["suspended_services"] = registered.saturating_sub(used.proxies).into();
                    row["active_connections"] = used.connections.into();
                    if monitor { row["heartbeat"] = pool.heartbeat(); }
                }
            }
            if monitor {
                if let super::Activity::CompatSession(stats) = &record.activity {
                    row["heartbeat"] = stats.heartbeat.snapshot();
                    row["registration_rejections"] = stats.registrations.snapshot()["rejected"].clone();
                }
                if let Some(cert) = record.peer_certificate() {
                    row["expires_unix"] = cert.validity_period().map(|(_,end)| end).into();
                }
            }
            if quotas {
                used.annotate(&mut row);
                if let Some(udp) = row.get_mut("udp") {
                    udp["session_limit"] = info["rfrpMaxUdpSourcesPerClient"].clone();
                }
            }
            row
        }).collect());
        result
    }
}

impl Registry {
    pub(super) fn select(&self, q: &Query) -> Selection {
        self.select_until(q, None)
    }

    pub(super) fn select_at(&self, q: &Query, now: i64) -> Selection {
        let deadline = q.expires_in.map(|days| now.saturating_add(i64::from(days) * 86400));
        self.select_until(q, deadline)
    }

    fn select_until(&self, q: &Query, deadline: Option<i64>) -> Selection {
        let records = match q.command.as_str() {
            "clients" | "registrations" | "ssh-keys" | "client-certificates" | "heartbeats" | "keepalives" => &self.sessions,
            "proxies" => &self.proxies,
            "connections" => &self.connections,
            _ => unreachable!("validated list query"),
        };
        let bounds = (Excluded(q.after), Unbounded);
        let mut page = match self.index.candidates(q) {
            None => Selection::default(),
            Some(None) => self.collect_page(q, deadline, records.range(bounds).map(|(_, row)| row)),
            Some(Some(ids)) => self.collect_page(q, deadline, ids.range(bounds).map(|id| &records[id])),
        };
        page.gateway_proxies = self.proxies.len();
        page.native_sessions = self.native_sessions;
        page
    }

    fn collect_page<'a>(&self, q: &Query, deadline: Option<i64>, records: impl Iterator<Item=&'a Arc<Record>>) -> Selection {
        let mut page = Selection::default();
        for record in records.filter(|record| q.matches(record)) {
            if q.withdrawn {
                // Filter before pagination, under the same registry lock as
                // the connection snapshot. Never infer ownership by name.
                let Some(mapping) = record.value["mapping_id"].as_u64() else { continue };
                if self.proxies.contains_key(&mapping) { continue; }
            }
            if let Some(until) = deadline {
                let Some((_, expiry)) = record.peer_certificate().and_then(|c| c.validity_period()) else { continue };
                if expiry > until { continue; }
            }
            if page.rows.len() == PAGE_SIZE {
                page.next_after = page.rows.last().and_then(|(row, _)| row.value["id"].as_u64());
                break;
            }
            let mut usage = if q.command == "clients" { self.index.usage(record) } else { Usage::default() };
            if usage.connections > 0 && matches!(record.activity, super::Activity::Pool(..)) {
                let run = record.value["run_id"].as_str().unwrap_or_default();
                if let Some(ids) = self.index.connections_by_session.get(run) {
                    usage.connections -= ids.iter().filter(|id| self.connections[*id].idle_http()).count();
                }
            }
            page.rows.push((record.clone(), usage));
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::{web::View, ProxyType, State};

    fn list(command: &str) -> Query {
        Query { command: command.into(), ..Default::default() }
    }

    #[test]
    fn local_names_strip_one_exact_owner_and_survive_late_withdrawal() {
        use crate::admin::local_name;
        assert_eq!(local_name("a.b", "a.b.a.b.p"), "a.b.p");
        assert_eq!(local_name("a.b", "a.bc.p"), "a.bc.p");
        assert_eq!(local_name("a.b", "A.b.p"), "A.b.p");
        assert_eq!(local_name("", ".a.b"), ".a.b");
        let state = State::default();
        let info = json!({"mode":"frp"});
        let client: Arc<str> = Arc::from("edge");
        let session = |user: &str| state.record(Kind::Session, json!({"run_id":"shared", "user":user}), client.clone(), None);
        let proxy = || state.record(Kind::Proxy(ProxyType::Tcp),
            json!({"run_id":"shared","name":"a.b.a.b.p"}), client.clone(), None);
        let old_session = session("a.b");
        let old = proxy();
        let old_id = old.id();
        let flow = state.typed_connection("shared", &client, "a.b.a.b.p",
            "127.0.0.1:1234".parse().unwrap(), ProxyType::Tcp, None);
        let current_session = session("a");
        let current = proxy();
        drop(old_session);
        drop(old);
        let filtered = |command| state.snapshot(&Query {
            local_name: Some("a.b.p".into()), ..list(command)
        }, &info).unwrap();
        assert_eq!(filtered("proxies")["items"], json!([]));
        let events = filtered("events");
        assert_eq!(events["items"].as_array().unwrap().len(), 2);
        assert!(events["items"].as_array().unwrap().iter().all(|e| e["resource_id"] == old_id
            && e["local_name"] == "a.b.p" && e["user"] == "a.b"));
        let flows = filtered("connections");
        assert_eq!(flows["items"][0]["mapping_id"], old_id);
        assert_eq!(flows["items"][0]["local_name"], "a.b.p");
        assert_eq!(state.snapshot(&list("proxies"), &info).unwrap()["items"][0]["local_name"], "b.a.b.p");
        drop((flow, current, current_session));
        let registry = state.inner.lock().unwrap();
        assert!(registry.index.proxies_by_local.is_empty() && registry.index.connections_by_local.is_empty());
    }

    #[test]
    fn local_name_selection_precedes_pagination_and_rejects_native_queries() {
        let state = State::default();
        let client: Arc<str> = Arc::from("edge");
        let mut kept = Vec::new();
        for i in 0..=PAGE_SIZE {
            let user = format!("u.{i}");
            kept.push(state.record(Kind::Session, json!({"run_id":user,"user":user}), client.clone(), None));
            for p in ["skip", "42"] {
                kept.push(state.record(Kind::Proxy(ProxyType::Tcp),
                    json!({"run_id":user,"name":format!("{user}.{p}")}), client.clone(), None));
            }
        }
        for command in ["proxies", "events"] {
            let mut q = Query { local_name: Some("42".into()), ..list(command) };
            assert!(state.snapshot(&q, &json!({"mode":"native"})).is_err());
            let info = json!({"mode":"frp"});
            let first = state.snapshot(&q, &info).unwrap();
            assert_eq!(first["items"].as_array().unwrap().len(), PAGE_SIZE);
            q.after = first["next_after"].as_u64().unwrap();
            let last = state.snapshot(&q, &info).unwrap();
            assert_eq!(last["items"].as_array().unwrap().len(), 1);
            assert_eq!(last["items"][0]["local_name"], "42");
            assert!(last["next_after"].is_null());
        }
    }

    #[test]
    fn certificate_filter_precedes_pagination_and_preserves_original_session() {
        use rfrp_native::{session::{Events, PoolStats}, tls::Certificate};
        let state = State::default();
        let pair = rcgen::generate_simple_self_signed(vec!["example.test".into()]).unwrap();
        let cert = Certificate::from_peer(std::slice::from_ref(pair.cert.der())).unwrap();
        let expiry = cert.validity_period().unwrap().1;
        let mut live = Vec::new();
        for n in 0..=PAGE_SIZE {
            for identity in [None, Some(cert)] {
                let run = format!("run-{n}-{}", identity.is_some());
                live.push(state.session_with_certificate(&run, "nas", Arc::new(PoolStats::default()), identity));
            }
        }
        let mut q = Query { client: Some("nas".into()), expires_in: Some(1), ..list("client-certificates") };
        let select = |q: &Query, now| state.inner.lock().unwrap().select_at(q, now);
        assert!(select(&q, expiry - 86401).rows.is_empty());
        let page = select(&q, expiry - 86400);
        assert_eq!(page.rows.len(), PAGE_SIZE);
        q.after = page.next_after.unwrap();
        let tail = select(&q, expiry + 1);
        assert_eq!(tail.rows.len(), 1);
        assert!(tail.next_after.is_none());
        drop(live);
        assert!(select(&q, expiry + 1).rows.is_empty());
        let last = tail.certificates(expiry + 1);
        let item = &last["items"][0];
        assert_eq!(item["run_id"], format!("run-{PAGE_SIZE}-true"));
        assert_eq!(item["certificate"]["validity"], "expired");
        assert_eq!(item["certificate"]["remainingSeconds"], -1);
    }

    #[test]
    fn indexes_match_ordered_scan_for_shared_ports_filters_and_cursors() {
        let state = State::default();
        let mut live = Vec::new();
        for i in 0..311 {
            let run = format!("run-{}", i % 7);
            let client: Arc<str> = format!("client-{}", i % 5).into();
            let domains = vec![format!("{}.example.org", i % 3), "shared.example.org".into()];
            let port = if i % 4 == 0 { 8443 } else { 8080 };
            live.push(state.mapping(&run, &client, &format!("proxy-{i}"), Some(port),
                ProxyType::Http, &domains, &[], None, "group", &json!({"rack": (i%2).to_string()}),
                None, Value::Null, &Value::Null, "", None));
        }
        let all = Query { port: Some(8080), ..list("proxies") };
        let first = state.snapshot(&all, &Value::Null).unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), PAGE_SIZE);
        let cursor = first["next_after"].as_u64().unwrap();
        let expected = |state: &State| {
            let r = state.inner.lock().unwrap();
            for after in [0, cursor, 299, u64::MAX] {
                for port in [None, Some(8080), Some(8443), Some(1)] {
                    for domain in [None, Some("shared.example.org"), Some("0.example.org"), Some("absent")] {
                        for client in [None, Some("client-2"), Some("other")] {
                            for session in [None, Some("run-2")] {
                                let mut q = Query { port, after, client:client.map(Into::into),
                                    domain:domain.map(Into::into), session:session.map(Into::into),
                                    ..list("proxies") };
                                for filtered in [false, true] {
                                    if filtered { q.meta.insert("rack".into(), "0".into()); }
                                    let selected = r.select(&q);
                                    let scan = r.collect_page(&q, None, r.proxies.range((Excluded(after), Unbounded))
                                        .map(|(_, row)| row));
                                    assert_eq!(selected.next_after, scan.next_after);
                                    assert_eq!(selected.rows.len(), scan.rows.len());
                                    assert!(selected.rows.iter().zip(scan.rows.iter())
                                        .all(|(a,b)| Arc::ptr_eq(&a.0, &b.0)));
                                }
                            }
                        }
                    }
                }
            }
        };
        expected(&state);
        live.retain(|g| g.id() % 3 != 0 && g.id() != cursor);
        expected(&state);
        drop(live);
        let r = state.inner.lock().unwrap();
        assert!(r.index.proxies_by_port.is_empty() && r.index.proxies_by_name.is_empty());
        assert!(r.index.proxies_by_client.is_empty() && r.index.proxies_by_session.is_empty());
        assert!(r.index.proxies_by_domain.is_empty() && r.index.ports_used.is_empty());
    }

    #[test]
    fn connection_port_survives_withdrawal_and_is_filtered_before_pagination() {
        let state = State::default();
        let client: Arc<str> = "nas".into();
        let register = |name, port| state.mapping("run", &client, name, port, ProxyType::Tcp, &[], &[],
            None, "", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let open = |name| state.typed_connection("run", &client, name, "127.0.0.1:6001".parse().unwrap(),
                                                ProxyType::Tcp, None);
        let first = register("demo",Some(6000));
        let original_id = first.id();
        let sibling = register("sibling",Some(6001));
        let mut flows = Vec::new();
        for _ in 0..=PAGE_SIZE {
            flows.push(open("sibling"));
            flows.push(open("demo"));
        }
        drop(first);
        let current = register("demo", Some(6002));
        let live = open("demo");
        let reused = register("another", Some(6000));
        let other = open("another");
        let query = |q:&Query| state.snapshot(q, &Value::Null).unwrap();
        let mut q = Query {port:Some(6000), withdrawn:true, ..list("connections")};
        let page = query(&q);
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), PAGE_SIZE);
        assert!(items.iter().all(|r| r["port"] == 6000 && r["mapping_id"] == original_id));
        q.after = page["next_after"].as_u64().unwrap();
        let last = query(&q);
        assert_eq!(last["items"].as_array().unwrap().len(),1);
        assert_eq!(last["items"][0]["id"],flows.last().unwrap().id());
        q.withdrawn = false;
        assert_eq!(query(&q)["items"][1]["id"],other.id());
        q.proxy = Some("demo".into());
        q.port = Some(6002);
        assert_eq!(query(&q)["items"][0]["id"],live.id());
        q.mapping_id = Some(original_id);
        assert_eq!(query(&q)["items"],json!([]));
        drop((flows,other,live,reused,current,sibling));
        assert!(state.inner.lock().unwrap().index.connections_by_port.is_empty());
    }

    #[test]
    fn withdrawn_connections_use_exact_ids_before_pagination() {
        let state = State::default();
        let client: Arc<str> = "nas".into();
        let mapping = |name| state.mapping("run", &client, name, Some(6000), ProxyType::Tcp, &[], &[],
            None, "", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let flow = |name| state.typed_connection("run", &client, name, "127.0.0.1:9000".parse().unwrap(),
                                                  ProxyType::Tcp, None);
        let unknown = flow("missing");
        let live = mapping("live");
        let old = mapping("demo");
        let mid = old.id();
        let mut keep = Vec::new();
        for _ in 0..=PAGE_SIZE {
            keep.push(flow("live"));
            keep.push(flow("demo"));
        }
        let mut q = Query { withdrawn: true, ..list("connections") };
        let query = |q: &Query| state.snapshot(q, &Value::Null).unwrap();
        old.mark_draining();
        assert_eq!(query(&q)["items"], json!([]));
        drop(old);
        let replacement = mapping("demo");
        let new_flow = flow("demo");
        let page = query(&q);
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), PAGE_SIZE);
        assert!(items.iter().all(|row| row["mapping_id"] == mid));
        q.after = page["next_after"].as_u64().unwrap();
        assert_eq!(q.after, keep[PAGE_SIZE * 2 - 1].id());
        let last = query(&q);
        assert_eq!(last["items"].as_array().unwrap().len(), 1);
        assert_eq!(last["items"][0]["id"], keep.last().unwrap().id());
        assert!(last["next_after"].is_null());
        q.mapping_id = Some(replacement.id());
        assert_eq!(query(&q)["items"], json!([]));
        drop((live, replacement, new_flow, keep, unknown));
        assert_eq!(query(&q)["items"], json!([]));
        assert!(Query { withdrawn: true, ..list("proxies") }.validate().is_err());
    }

    #[test]
    fn quota_and_ownership_are_pinned_across_withdrawal_and_name_reuse() {
        let state = State::default();
        let info = json!({"mode":"frp","maxPortsPerClient":4,"rfrpMaxProxies":9,"rfrpMaxProxiesPerClient":5});
        let client: Arc<str> = "shared".into();
        let a = state.session("a", &client);
        let b = state.session("b", &client);
        let mapping = |run, kind| state.mapping(run, &client, "demo", Some(6000), kind, &[], &[],
            None, "group", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let old = mapping("a", ProxyType::Tcp);
        let other = mapping("b", ProxyType::Tcp);
        let udp = mapping("b", ProxyType::Udp);
        let flow = state.typed_connection("a", &client, "demo", "127.0.0.1:9000".parse().unwrap(),
                                          ProxyType::Tcp, None);
        let sessions = Query { client: Some(client.to_string()), ..list("clients") };
        let by_name = Query { name: Some("demo".into()), session: Some("a".into()), ..list("proxies") };
        let (owners, mappings) = {
            let r = state.inner.lock().unwrap();
            (r.select(&sessions), r.select(&by_name))
        };
        let view = || state.web_page(View::Connection(flow.id()), &Default::default(), &info);
        assert_eq!(view().mapping.unwrap()["id"], old.id());
        old.mark_draining();
        assert_eq!(state.snapshot(&by_name,&info).unwrap()["items"][0]["draining"], true);
        drop((old, udp));
        let replacement = mapping("a", ProxyType::Tcp);
        assert!(view().mapping.is_none());
        assert_eq!(state.snapshot(&by_name,&info).unwrap()["items"][0]["id"], replacement.id());
        let before = owners.render(true, &info);
        assert_eq!(before["items"][0]["ports_used"], 1);
        assert_eq!(before["items"][1]["ports_used"], 2);
        assert_eq!(before["items"][1]["proxies_used"], 2);
        assert_eq!(before["gateway_proxies_used"], 3);
        assert_eq!(before["gateway_proxy_limit"], 9);
        assert_eq!(before["proxy_limit"], 5);
        let empty = Query { client: Some("missing".into()), ..list("clients") };
        assert_eq!(state.snapshot(&empty,&info).unwrap()["gateway_proxies_used"], 2);
        assert_eq!(view().client.unwrap()["proxies_used"], 1);
        assert_eq!(state.snapshot(&sessions,&info).unwrap()["items"][1]["ports_used"], 1);
        assert!(mappings.render(false, &info)["items"][0].get("draining").is_none());
        drop((replacement, other, a, b, flow));
        let r = state.inner.lock().unwrap();
        let index = &r.index;
        assert!(index.sessions_by_run.is_empty() && index.sessions_by_client.is_empty());
        assert!(index.ports_used.is_empty() && index.proxies_by_port.is_empty());
        assert!(index.connections_by_mapping.is_empty());
        assert!(index.connections_by_proxy.is_empty() && index.connections_by_client.is_empty()
                && index.connections_by_session.is_empty());
    }
}
