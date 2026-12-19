//! Projection of the active control session for the compatibility management listener.
pub(crate) mod paths;
pub(crate) mod datagrams;
pub(crate) mod provider;
pub(crate) use rfrp_native::tls::forward as tls2raw;
mod session;
use crate::{config::Proxy, plugin::Plugin, store::{Kind, RouteDefinitions}};
use serde_json::{json, Value};
use tokio::time::Instant;
use std::{collections::BTreeMap, sync::{Arc, RwLock}};

#[derive(Clone)]
struct Row {
    tls2raw: Option<Arc<tls2raw::Stats>>,
    health: Option<Arc<crate::health::Observation>>,
    xtcp_provider: Option<Arc<provider::Provider>>,
    stun: crate::nathole::Policy,
    peer_timeout: Option<u32>,
    datagrams: Option<Arc<crate::udp::Budget>>,
    generation: u64,
    name: String,
    kind: String,
    local: String,
    remote: String,
    phase: &'static str,
    attempts: u64,
    retry_at: Option<Instant>,
    error: String,
    plugin: &'static str,
    backend_verified: bool,
    forward_custom_ca: bool,
    backend_http2: bool,
    from_store: bool,
    peer_pinned: bool,
    peer_port_learning: bool,
    peer_challenge: bool,
    multi_listen: bool,
    certificate: Option<(String, Option<String>)>,
}

#[derive(Default)]
struct State {
    control: Option<Control>,
    stun: crate::nathole::Policy,
    lifecycle: session::Lifecycle,
    revision: u64,
    dns_revision: u64,
    custom_dns: bool,
    rows: BTreeMap<String, Row>,
    // The control channel uses user-prefixed keys, while status is queried
    // by the original local name. Never infer the user by splitting on dots.
    local_names: BTreeMap<String, String>,
    paths: BTreeMap<String, Arc<paths::VisitorPath>>,
    datagrams: BTreeMap<String, Arc<datagrams::VisitorStats>>,
    active: Arc<RouteDefinitions>,
}

struct Control {
    work_auth: Option<Arc<crate::session::work_auth::WorkAuth>>,
    protocol: String,
    wire: String,
    keepalive: Option<frp_wire::mux_keepalive::Observer>,
    heartbeat: Arc<crate::session::heartbeat::Heartbeat>,
}

#[derive(Clone, Default)]
pub struct Status(Option<Arc<RwLock<State>>>, Option<tokio::sync::watch::Sender<u64>>);

impl Status {
    pub(crate) fn control(&self, protocol: &str, wire: &str, keepalive: Option<frp_wire::mux_keepalive::Observer>,
                          heartbeat: Arc<crate::session::heartbeat::Heartbeat>,
                          work_auth: Option<Arc<crate::session::work_auth::WorkAuth>>) {
        if let Some(state) = &self.0 {
            let mut state = state.write().unwrap();
            state.lifecycle.connected();
            state.control = Some(Control {
                protocol: protocol.to_owned(), wire: wire.to_owned(), keepalive, heartbeat, work_auth,
            });
        }
    }

    pub(crate) fn heartbeat(&self) -> Value {
        if let Some(state) = &self.0 {
            if let Some(control) = state.read().unwrap().control.as_ref() {
                return json!({"connected":true, "transport_protocol":control.protocol, "wire_protocol":control.wire,
                              "heartbeat":control.heartbeat.snapshot()});
            }
        }
        json!({"connected":false, "transport_protocol":null, "wire_protocol":null, "heartbeat":null})
    }

    pub(crate) fn keepalive(&self) -> Value {
        if let Some(state) = &self.0 {
            if let Some(control) = state.read().unwrap().control.as_ref() {
                return json!({"connected":true, "transport_protocol":control.protocol, "wire_protocol":control.wire,
                              "keepalive":control.keepalive.as_ref().map(|probe| probe.snapshot())});
            }
        }
        json!({"connected":false, "transport_protocol":null, "wire_protocol":null, "keepalive":null})
    }

    #[cfg(test)]
    pub fn new(enabled: bool) -> Self {
        Self(enabled.then(|| Arc::new(RwLock::default())), None)
    }

    pub(crate) fn observed() -> (Self, tokio::sync::watch::Receiver<u64>) {
        let (tx, rx) = tokio::sync::watch::channel(0);
        (Self(Some(Arc::default()), Some(tx)), rx)
    }

    pub(crate) fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.1.as_ref().map(|tx| tx.subscribe())
    }

    pub(crate) fn apply<'a>(&self, entries: impl Iterator<Item=(&'a String, &'a Proxy, u64, Option<Arc<crate::udp::Budget>>, Option<Arc<tls2raw::Stats>>)>,
                            stun: crate::nathole::Policy) {
        let Some(rows) = &self.0 else { return };
        let mut state = rows.write().unwrap();
        state.stun = stun;
        let rows = &mut state.rows;
        let mut previous = std::mem::take(rows);
        let mut local_names = BTreeMap::new();
        for (key, proxy, generation, datagrams, tls2raw) in entries {
            let old = previous.remove(key).filter(|r| r.generation == generation);
            let health = proxy.probe.as_ref().map(|probe|
                old.as_ref().and_then(|r| r.health.clone()).unwrap_or_else(|| probe.observation()));
            let xtcp_provider = (proxy.kind == "xtcp").then(|| old.as_ref()
                .and_then(|row| row.xtcp_provider.clone()).unwrap_or_default());
            let (phase, error, remote, attempts, retry_at) = old.map_or_else(
                || ("new", String::new(), String::new(), 0, None),
                |r| (r.phase, r.error, r.remote, r.attempts, r.retry_at));
            let certificate = proxy.plugin.as_ref().and_then(Plugin::visitor_identity)
                .map(|identity| (identity.fingerprint.clone(), identity.reload_error.clone()));
            let plugin = match &proxy.plugin {
                Some(Plugin::VirtualNet) => "virtual_net",
                Some(Plugin::Socks5(_)) => "socks5",
                Some(Plugin::HttpProxy(..)) => "http_proxy",
                Some(Plugin::StaticFile(_)) => "static_file",
                Some(Plugin::Http2Http(_)) => "http2http",
                Some(Plugin::Http2Https(_, _)) => "http2https",
                Some(Plugin::Https(front)) => front.name(),
                Some(Plugin::Tls2Raw { .. }) => "tls2raw",
                #[cfg(unix)]
                Some(Plugin::UnixDomainSocket(_)) => "unix_domain_socket",
                None => "",
            };
            let host = proxy.local_ip.as_deref().unwrap_or("127.0.0.1");
            let local = if proxy.local_port == 0 { String::new() }
                else if host.contains(':') { format!("[{host}]:{}", proxy.local_port) }
                else { format!("{host}:{}", proxy.local_port) };
            local_names.insert(proxy.name.clone(), key.clone());
            rows.insert(key.clone(), Row { health, generation, datagrams, tls2raw, xtcp_provider, stun, peer_timeout: proxy.rfrp_peer_timeout,
                name:proxy.name.clone(), kind:proxy.kind.clone(),
                local, remote, phase, attempts, retry_at, error, plugin, from_store:proxy.from_store, certificate,
                backend_verified: proxy.plugin.as_ref().is_some_and(|p| p.unverified_backend().is_none()),
                forward_custom_ca: matches!(proxy.plugin, Some(Plugin::HttpProxy(_, true))),
                backend_http2: proxy.plugin.as_ref().is_some_and(Plugin::backend_http2),
                peer_pinned: proxy.nat_traversal.as_ref().is_some_and(|nat| nat.rfrp_peer_endpoint.is_some()),
                multi_listen: proxy.nat_traversal.as_ref().is_some_and(|nat| nat.rfrp_multi_listen),
                peer_challenge: proxy.nat_traversal.as_ref().is_some_and(|nat| nat.rfrp_peer_challenge),
                peer_port_learning: proxy.nat_traversal.as_ref().is_some_and(|nat| nat.rfrp_learn_peer_port) });
        }
        state.local_names = local_names;
    }

    pub fn update(&self, name: &str, phase: &'static str, error: &str, remote: &str, server: &str,
                  retry_at: Option<Instant>) {
        if let Some(rows) = &self.0 {
            if let Some(row) = rows.write().unwrap().rows.get_mut(name) {
                row.phase = phase;
                if phase == "wait start" {
                    row.attempts = row.attempts.saturating_add(1);
                }
                row.retry_at = retry_at;
                row.error = error.into();
                row.remote = if matches!(row.kind.as_str(), "tcp" | "udp") && remote.starts_with(':') {
                    format!("{server}{remote}")
                } else { remote.into() };
            }
        }
    }

    pub(crate) fn health(&self, name: &str, generation: u64) -> Option<Arc<crate::health::Observation>> {
        let state = self.0.as_ref()?.read().unwrap();
        state.rows.get(name).filter(|row| row.generation == generation)?.health.clone()
    }

    pub(crate) fn retry_deadline(&self, name: &str, deadline: Option<Instant>) {
        if let Some(state) = &self.0 {
            if let Some(row) = state.write().unwrap().rows.get_mut(name) {
                row.retry_at = deadline;
            }
        }
    }

    pub(crate) fn xtcp_provider(&self, name: &str, generation: u64) -> Option<Arc<provider::Provider>> {
        let state = self.0.as_ref()?.read().unwrap();
        state.rows.get(name).filter(|row| row.generation == generation)?.xtcp_provider.clone()
    }

    pub fn clear(&self) {
        if let Some(state) = &self.0 {
            let mut state = state.write().unwrap();
            let mut lifecycle = std::mem::take(&mut state.lifecycle);
            lifecycle.disconnected();
            *state = State { lifecycle, ..State::default() };
        }
        if let Some(tx) = &self.1 { tx.send_replace(0); }
    }

    pub(crate) fn applied(&self, routes: &crate::config::Routes) {
        if let Some(state) = &self.0 {
            let mut state = state.write().unwrap();
            state.active = routes.definitions.clone();
            state.revision = routes.revision;
            state.dns_revision = routes.dns_revision;
            state.custom_dns = routes.plugin_dns.custom();
            if let Some(tx) = &self.1 { tx.send_replace(routes.revision); }
        }
    }

    pub fn revision(&self) -> u64 {
        self.0.as_ref().map_or(0, |s| s.read().unwrap().revision)
    }

    pub fn definition(&self, kind: Kind, name: &str) -> Option<Arc<Value>> {
        self.applied_definition(kind, name).1.map(|entry| entry.raw)
    }

    pub(crate) fn applied_definition(&self, kind: Kind, name: &str) -> (u64, Option<crate::store::RouteDefinition>) {
        let Some(state) = &self.0 else { return (0, None) };
        let state = state.read().unwrap();
        (state.revision, state.active.get(&(kind, name.to_owned())).cloned())
    }

    /// Return only the selected page, without exposing stored definitions or
    /// copying the full registry under a read lock for a browser request.
    #[cfg(feature = "standalone")]
    pub(crate) fn proxy_page(&self, name: Option<&str>, kind: Option<&str>, after: Option<&str>) -> Value {
        let mut rows = Vec::new();
        let (mut total, mut running, mut warnings) = (0usize, 0usize, 0usize);
        if let Some(state) = &self.0 {
            let state = state.read().unwrap();
            for row in state.rows.values() {
                total += 1;
                running += usize::from(row.phase == "running");
                warnings += usize::from(row.has_issue());
                if rows.len() >= 101 || name.is_some_and(|s| s != row.name)
                    || kind.is_some_and(|s| s != row.kind)
                    || after.is_some_and(|s| row.name.as_str() <= s) {
                    continue;
                }
                rows.push(row.clone());
            }
        }
        let next = (rows.len() > 100).then(|| rows[99].name.clone());
        let items = rows.iter().take(100).map(Row::snapshot).collect();
        json!({"items":Value::Array(items),"next_after":next,
               "total":total,"running":running,"warnings":warnings})
    }

    pub fn snapshot(&self) -> Value {
        self.filtered_snapshot(None, None)
    }

    pub(crate) fn filtered_snapshot(&self, name: Option<&str>, kind: Option<&str>) -> Value {
        let mut groups: BTreeMap<&str,Vec<Value>> = BTreeMap::new();
        let Some(rows) = &self.0 else { return json!({}) };
        let rows = rows.read().unwrap();
        if let Some(name) = name {
            if let Some(row) = rows.local_names.get(name).and_then(|key| rows.rows.get(key))
                .filter(|row| kind.is_none_or(|ty| row.kind == ty)) {
                groups.insert(&row.kind, vec![row.snapshot()]);
            }
        } else {
            for row in rows.rows.values().filter(|row| kind.is_none_or(|ty| row.kind == ty)) {
                groups.entry(&row.kind).or_default().push(row.snapshot());
            }
        }
        json!(groups)
    }
}

impl Row {
    #[cfg(feature = "standalone")]
    fn has_issue(&self) -> bool {
        !self.error.is_empty() || matches!(self.phase, "start error" | "check failed")
            || self.health.as_ref().is_some_and(|health| health.failed())
            || matches!(&self.certificate, Some((_, Some(_))))
    }

    fn snapshot(&self) -> Value {
        let remaining = self.retry_at.map(|at| at.saturating_duration_since(Instant::now()).as_millis() as u64);
        let mut item = json!({"name":self.name,"type":self.kind,"status":self.phase,"err":self.error,
            "registration":{"attempts":self.attempts,"retry_in_ms":remaining},
            "local_addr":self.local,"remote_addr":self.remote,"plugin":self.plugin});
        if self.from_store { item["source"] = "store".into(); }
        if let Some(health) = &self.health { item["health"] = health.snapshot(); }
        if let Some(stats) = &self.tls2raw { item["tls2raw"] = stats.snapshot(); }
        if let Some(budget) = &self.datagrams { item["datagrams"] = budget.snapshot(); }
        if self.kind == "xtcp" {
            if let Some(provider) = &self.xtcp_provider {
                let mut snapshot = provider.snapshot();
                snapshot["stun_policy"] = json!(self.stun);
                snapshot["peer_timeout_seconds"] = self.peer_timeout.into();
                item["xtcp_provider"] = snapshot;
            }
            item["peer_pinned"] = self.peer_pinned.into();
            item["peer_port_learning"] = self.peer_port_learning.into();
            item["peer_challenge"] = self.peer_challenge.into();
            item["multi_listen"] = self.multi_listen.into();
        }
        if self.plugin == "http_proxy" {
            item["forward_https_ca"] = if self.forward_custom_ca { "configured" } else { "system" }.into();
        }
        if matches!(self.plugin, "https2https" | "http2https") {
            item["backend_tls"] = json!({"identity_verified":self.backend_verified});
            if self.backend_http2 { item["backend_tls"]["required_alpn"] = "h2".into(); }
        }
        if self.backend_http2 {
            item["backend_protocol"] = if matches!(self.plugin, "http2http" | "https2http") {
                "h2c"
            } else { "h2" }.into();
        }
        if let Some((fingerprint, error)) = &self.certificate {
            item["visitor_tls"] = json!({"sha256":fingerprint, "reload_error":error});
            if self.error.is_empty() {
                if let Some(error) = error { item["err"] = format!("reload plugin {}: {error}", self.plugin).into(); }
            }
        }
        item
    }
}
