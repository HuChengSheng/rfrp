use super::{Kind, ProxyType};
#[cfg(any(feature = "standalone", test))]
use std::fmt::Write;
use serde_json::Value;
use std::{collections::{BTreeMap, VecDeque}, sync::Arc};

#[derive(Default, Clone)]
struct Sample {
    mapping_id: u64,
    online: bool,
    connections: Option<u64>,
    traffic: [Option<u64>; 2],
}
type Series = BTreeMap<&'static str, BTreeMap<Arc<str>, Sample>>;

#[derive(Default)]
pub(super) struct Collector {
    series: Series,
    retired: VecDeque<(&'static str, Arc<str>, u64)>,
}

impl Collector {
    pub(super) fn event(&mut self, kind: Kind, id: u64, value: &Value, opened: bool) {
        let (ty, name) = match kind {
            Kind::Proxy(ty) => (ty, value["name"].as_str()),
            Kind::Connection(ty) if ty != ProxyType::Udp => (ty, value["proxy"].as_str()),
            _ => return,
        };
        let Some(name) = name else { return };
        let ty = ty.as_str();
        let rows = self.series.entry(ty).or_default();
        if matches!(kind, Kind::Proxy(_)) && opened && !rows.contains_key(name) {
            rows.insert(Arc::from(name), Sample::default());
        }
        let Some(sample) = rows.get_mut(name) else { return };
        match kind {
            Kind::Proxy(_) if opened => {
                sample.mapping_id = id;
                sample.online = true;
            }
            Kind::Proxy(_) if sample.mapping_id == id => sample.online = false,
            Kind::Connection(_) => {
                let count = sample.connections.get_or_insert(0);
                *count = if opened { count.saturating_add(1) } else { count.saturating_sub(1) };
            }
            _ => return,
        }
        if !sample.online && sample.connections.unwrap_or(0) == 0 {
            self.retired.push_back((ty, Arc::from(name), sample.mapping_id));
            if self.retired.len() > 4096 {
                let (ty, name, id) = self.retired.pop_front().unwrap();
                let rows = self.series.get_mut(ty).unwrap();
                if rows.get(&name).is_some_and(|s| s.mapping_id == id && !s.online && s.connections.unwrap_or(0) == 0) {
                    rows.remove(&name);
                }
            }
        }
    }

    pub(super) fn traffic(&mut self, ty: ProxyType, name: &str, bytes: [Option<u64>; 2]) {
        if let Some(sample) = self.series.get_mut(ty.as_str()).and_then(|s| s.get_mut(name)) {
            for (total, extra) in sample.traffic.iter_mut().zip(bytes) {
                if let Some(delta) = extra { *total = Some(total.unwrap_or(0).saturating_add(delta)); }
            }
        }
    }
}

#[cfg(any(feature = "standalone", test))]
fn family(out: &mut String, name: &str, typ: &str, help: &str) {
    writeln!(out, "# HELP frp_server_{name} {help}\n# TYPE frp_server_{name} {typ}").unwrap();
}
#[cfg(any(feature = "standalone", test))]
fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

#[cfg(any(feature = "standalone", test))]
impl super::State {
    pub(crate) fn enable_prometheus(&self) {
        self.inner.lock().unwrap().prometheus = Some(Collector::default());
    }

    fn process_and_tls(&self, earliest: Option<i64>) -> String {
        let mut out = rfrp_native::metrics::process_metrics("rfrps", env!("CARGO_PKG_VERSION"));
        self.inner.append(&mut out);
        if let Some(expiry) = earliest {
            let name = "rfrp_client_tls_certificate_earliest_not_after_seconds";
            writeln!(out, "# HELP {name} Earliest known TLS client leaf expiry among live control sessions, in Unix seconds.\n# TYPE {name} gauge\n{name} {expiry}").unwrap();
        }
        // Keep metric labels stable across rotations. Fingerprints and sources
        // belong only in the authenticated local management response.
        let identities = self.active_certificates();
        for (field, help) in [
            ("not_before", "Start of validity of the active TLS leaf certificate in Unix seconds."),
            ("not_after", "End of validity of the active TLS leaf certificate in Unix seconds."),
        ] {
            let name = format!("rfrp_tls_certificate_{field}_seconds");
            let mut started = false;
            for (listener, cert) in identities {
                if let Some((start, end)) = cert.as_ref().and_then(|c| c.validity_period()) {
                    if !started {
                        writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge").unwrap();
                        started = true;
                    }
                    let value = if field == "not_before" { start } else { end };
                    writeln!(out, "{name}{{listener=\"{listener}\"}} {value}").unwrap();
                }
            }
        }
        out
    }

    // Native scrapes use the same counters as status, without allocating
    // frp's per-mapping collector or copying any client-controlled labels.
    pub(crate) fn native_prometheus_text(&self) -> String {
        let (sessions, by_type, traffic, earliest, pending) = {
            let r = self.inner.lock().unwrap();
            let pending: u64 = r.sessions.values().map(|session| match &session.activity {
                super::Activity::Pool(pool, _) => pool.work_waits()[0],
                _ => 0,
            }).sum();
            (r.sessions.len(), r.by_type, r.finished, earliest_expiry(&r), pending)
        };
        let mut out = self.process_and_tls(earliest);
        for (key, help, value) in [
            ("uptime_seconds", "Seconds since gateway startup.", self.started.elapsed().as_secs()),
            ("sessions", "Active gateway client sessions.", sessions as u64),
            ("pending_work_requests", "On-demand work requests awaiting a connection.", pending),
        ] {
            let name = format!("rfrp_native_{key}");
            writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}").unwrap();
        }
        for (key, help) in [
            ("mappings", "Active gateway mappings by service type."),
            ("connections", "Active gateway connections and associations by service type."),
        ] {
            let name = format!("rfrp_native_{key}");
            writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge").unwrap();
            for ty in ProxyType::ALL {
                if matches!(ty, ProxyType::Stcp | ProxyType::Sudp | ProxyType::Xtcp) { continue; }
                let counts = by_type[ty as usize];
                let value = if key == "mappings" { counts.proxies } else { counts.connections };
                writeln!(out, "{name}{{type=\"{}\"}} {value}", ty.as_str()).unwrap();
            }
        }
        for (key, help, sent, received) in [
            ("payload", "Application bytes on completed native transfers.", traffic.sent_plain, traffic.received_plain),
            ("framed", "Bytes including frame headers on completed native transfers.", traffic.sent_framed, traffic.received_framed),
        ] {
            let name = format!("rfrp_native_{key}_bytes_total");
            writeln!(out, "# HELP {name} {help}\n# TYPE {name} counter").unwrap();
            writeln!(out, "{name}{{direction=\"to_client\"}} {sent}").unwrap();
            writeln!(out, "{name}{{direction=\"from_client\"}} {received}").unwrap();
        }
        out
    }

    pub(crate) fn prometheus_text(&self) -> String {
        let (clients, series, earliest) = {
            let r = self.inner.lock().unwrap();
            (r.sessions.len(), r.prometheus.as_ref().expect("enabled Prometheus collector").series.clone(), earliest_expiry(&r))
        };
        let mut out = self.process_and_tls(earliest);
        self.plugins.metrics(&mut out);
        self.udp_sources.metrics(&mut out);
        family(&mut out, "client_counts","gauge","The current client counts of frps");
        writeln!(out,"frp_server_client_counts {clients}").unwrap();
        if !series.is_empty() {
            family(&mut out, "proxy_counts","gauge","The current proxy counts");
            for (ty, rows) in &series {
                let count = rows.values().filter(|s| s.online).count();
                writeln!(out,"frp_server_proxy_counts{{type=\"{ty}\"}} {count}").unwrap();
            }
        }
        for (name, typ, help) in [
            ("proxy_counts_detailed","gauge","The current number of proxies grouped by type and name"),
            ("connection_counts","gauge","The current connection counts"),
            ("traffic_in","counter","The total in traffic"),
            ("traffic_out","counter","The total out traffic"),
        ] {
            let mut started = false;
            for (kind, rows) in &series {
                for (proxy, sample) in rows {
                    let value = match name {
                        "proxy_counts_detailed" => Some(u64::from(sample.online)),
                        "connection_counts" => sample.connections,
                        "traffic_in" => sample.traffic[0],
                        _ => sample.traffic[1],
                    };
                    if let Some(value) = value {
                        if !started { family(&mut out,name,typ,help); started = true; }
                        writeln!(out,"frp_server_{name}{{name=\"{}\",type=\"{kind}\"}} {value}",escape(proxy)).unwrap();
                    }
                }
            }
        }
        out
    }
}

#[cfg(any(feature = "standalone", test))]
fn earliest_expiry(r: &super::Registry) -> Option<i64> {
    r.sessions.values().filter_map(|s| s.peer_certificate()?.validity_period())
        .map(|(_, end)| end).min()
}
