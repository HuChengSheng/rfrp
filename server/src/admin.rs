//! Same-user local management. Only local IPC can reload grants or TLS identities.
pub(crate) mod dashboard;
pub(crate) mod backends;
mod events;
mod heartbeat;
mod index;
pub(crate) mod live;
mod prometheus;
pub(crate) mod registrations;
#[cfg(any(feature = "standalone", test))]
pub(crate) mod web;
use std::collections::BTreeMap;
use index::Indexes;
use std::net::SocketAddr;
#[cfg(feature = "standalone")]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use portable_atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "standalone")]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(feature = "standalone")]
use anyhow::bail;
use anyhow::{ensure, Context, Result};
use rfrp_native::codec::{Compression, RelayProgress};
use rfrp_native::session::PoolStats;
use rfrp_native::tls::Certificate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone)]
pub struct State {
    instance: Arc<str>,
    native_log: rfrp_native::diagnostics::Logger,
    pub(crate) plugins: crate::plugins::Plugins,
    pub(crate) closed_work: Arc<crate::work::traffic::Totals>,
    pub(crate) udp_sources: Arc<crate::udp::Counters>,
    inner: Arc<rfrp_native::metrics::RegistryLock<Registry>>,
    started: Instant,
    certificates: Arc<Certificates>,
    native_certificate: Option<rfrp_native::session::GatewayCertificate>,
    sites: Option<crate::SiteCertificates>,
    tls_rotation: Option<Arc<crate::tls_rotation::Rotation>>,
    port_usage: Option<crate::ports::PortUsage>,
}

#[derive(Default)]
struct Certificates {
    transport: Option<Certificate>,
    web: Option<Certificate>,
    metrics: Option<Certificate>,
    vhost: Option<Arc<crate::vhost::termination::Listener>>,
}

#[derive(Default)]
struct Registry {
    #[cfg(any(feature = "standalone", test))]
    usage: Option<web::Usage>,
    revisions: live::Revisions,
    events: events::History,
    prometheus: Option<prometheus::Collector>,
    dashboard: Option<dashboard::History>,
    finished: rfrp_native::codec::RelayStats,
    ssh_bytes: [u64;2],
    native_sessions: usize,
    next_id: u64,
    sessions: Records,
    proxies: Records,
    connections: Records,
    index: Indexes,
    by_type: [LiveCounts; ProxyType::ALL.len()],
}

type Records = BTreeMap<u64, Arc<Record>>;

// Keep counters with the original resource so a reconnect cannot change
// the owner of an in-flight query. Sample only after releasing the registry.
#[derive(Clone)]
enum Activity {
    None,
    Pool(Arc<PoolStats>, Option<Arc<Certificate>>),
    CompatSession(Arc<SessionStats>),
    Ssh(Option<Value>),
    Mapping(Arc<crate::work::traffic::Totals>, Option<Arc<backends::Mapping>>, Option<Arc<crate::udp::Mapping>>),
    NativeBackend(Arc<rfrp_native::session::BackendMapping>),
    NativeUdp(Arc<rfrp_native::codec::DatagramStats>, Option<Arc<rfrp_native::session::BackendMapping>>),
    NativeWeb(rfrp_native::session::RouteStatus, Option<Arc<rfrp_native::session::BackendMapping>>),
    Traffic(Arc<RelayProgress>, crate::work::Observation),
}

// One control session owns the queue. Updating its counters should not
// serialize unrelated client logins and management queries.
#[derive(Default)]
pub(crate) struct SessionStats {
    pub(crate) udp_sources: Arc<crate::udp::Counters>,
    certificate: Option<Certificate>,
    keepalive: Option<frp_wire::mux_keepalive::Observer>,
    pub(crate) heartbeat: heartbeat::Heartbeat,
    pub(crate) registrations: registrations::Registrations,
    idle: AtomicUsize,
    hits: AtomicU64,
    demand: AtomicU64,
    waiting: AtomicUsize,
    fulfilled: AtomicU64,
    timed_out: AtomicU64,
    cancelled: AtomicU64,
    rejected: AtomicU64,
    stale: AtomicU64,
}

impl SessionStats {
    pub(crate) fn idle(&self, count: usize) {
        self.idle.store(count, Ordering::Release);
    }
    pub(crate) fn hit(&self, remaining: usize) {
        self.hits.fetch_add(1, Ordering::Relaxed);
        self.idle(remaining);
    }
    pub(crate) fn miss(&self) {
        self.demand.fetch_add(1, Ordering::Relaxed);
        self.waiting.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn wait_fulfilled(&self) {
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        self.fulfilled.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn wait_abandoned(&self, expired: bool) {
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        let count = if expired { &self.timed_out } else { &self.cancelled };
        count.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn work_waits(&self) -> [u64; 4] {
        [self.waiting.load(Ordering::Relaxed) as u64, self.fulfilled.load(Ordering::Relaxed),
         self.timed_out.load(Ordering::Relaxed), self.cancelled.load(Ordering::Relaxed)]
    }
    pub(crate) fn rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }
    pub(crate) fn stale(&self, count: usize, remaining: usize) {
        self.stale.fetch_add(count as u64, Ordering::Relaxed);
        self.idle(remaining);
    }
}

#[derive(Clone)]
struct Record {
    value: Value,
    client_id: Arc<str>,
    // The numeric session record is unique within this instance. A protocol
    // run_id may be reused by a replacement login.
    login_id: Option<u64>,
    user: Option<Arc<str>>,
    series: Option<u64>,
    xtcp: Option<crate::xtcp::Feedback>,
    activity: Activity,
}

// Match frp's StripUserPrefix. Only the owner captured at registration can
// identify the prefix. Both the login user and the configured name may contain dots.
fn local_name<'a>(user: &str, registered: &'a str) -> &'a str {
    if user.is_empty() { return registered; }
    registered.strip_prefix(user).and_then(|rest| rest.strip_prefix('.')).unwrap_or(registered)
}

impl Record {
    fn idle_http(&self) -> bool {
        matches!(&self.activity, Activity::Traffic(p, _) if p.shared_http() && p.http_peer().is_none())
    }

    fn local_name(&self) -> Option<&str> {
        if self.value.get("auth_method").is_some() { return None; }
        let user = self.user.as_deref()?;
        let registered = self.value["name"].as_str().or_else(|| self.value["proxy"].as_str())?;
        Some(local_name(user, registered))
    }

    fn keepalive(&self) -> Option<&frp_wire::mux_keepalive::Observer> {
        match &self.activity {
            Activity::CompatSession(stats) => stats.keepalive.as_ref(),
            _ => None,
        }
    }

    fn peer_certificate(&self) -> Option<&Certificate> {
        match &self.activity {
            Activity::Pool(_, cert) => cert.as_deref(),
            Activity::CompatSession(stats) => stats.certificate.as_ref(),
            _ => None,
        }
    }

    fn heartbeat(&self) -> Value {
        match &self.activity {
            Activity::Pool(pool, _) => pool.heartbeat(),
            Activity::CompatSession(stats) => stats.heartbeat.snapshot(),
            _ => Value::Null,
        }
    }

    fn client_detail(&self) -> Value {
        let mut row = self.render();
        // HTML receives only the dates. Keep the fingerprint local to the certificate query.
        if let Some(cert) = self.peer_certificate() {
            row["certificate_expires_unix"] = cert.validity_period().map(|(_, end)| end).into();
        }
        if let Activity::CompatSession(session) = &self.activity {
            row["heartbeat"] = self.heartbeat();
            row["registrations"] = session.registrations.snapshot();
        }
        if let Activity::Ssh(identity) = &self.activity {
            row["ssh_auth"] = if identity.is_some() { "publickey" } else { "token" }.into();
            if let Some(key) = identity {
                row["ssh_signature"] = key["signature"].clone();
            }
        }
        if let Some(probe) = self.keepalive() {
            row["keepalive"] = probe.snapshot();
        }
        row
    }

    // The route may already have changed. Use only the policies captured by
    // this connection and the path committed by its private access handshake.
    fn project_compression(&self, row: &mut Value) {
        let Activity::Traffic(progress, _) = &self.activity else { return };
        if let Some(mux) = progress.multiplex() { row["multiplex"] = mux.into(); }
        if let Some(provider) = self.value.get("provider_compression") {
            let access = &self.value["access_compression"];
            let direct = progress.private_direct();
            row["private_path"] = match direct {
                Some(true) => "direct",
                Some(false) => "relay",
                None => "pending",
            }.into();
            if let Some(direct) = direct {
                let policy = if direct { access } else { provider };
                row["compression"] = policy.clone();
                row["compression_enabled"] = (policy != "off").into();
            }
        } else if let Some(policy) = progress.compression() {
            row["compression"] = json!(policy);
        }
    }

    // Render after releasing the registry lock. CLI and web share one view.
    fn render(&self) -> Value {
        let mut row = self.value.clone();
        row["client_id"] = self.client_id.as_ref().into();
        if let Some(user) = &self.user {
            if !user.is_empty() { row["user"] = user.as_ref().into(); }
        }
        if let Some(name) = self.local_name() {
            row["local_name"] = name.into();
        }
        if let Activity::Mapping(totals, backend, udp) = &self.activity {
            if let Some(udp) = udp { row["udp"] = udp.snapshot(); }
            row["closed_work_traffic"] = totals.snapshot();
            if let Some(mapping) = backend {
                row["backend"] = backends::View::Mapping(mapping.clone()).snapshot();
            }
        }
        if let Activity::NativeBackend(mapping) = &self.activity {
            row["backend"] = mapping.snapshot();
        }
        if let Activity::NativeUdp(stats, backend) = &self.activity {
            row["udp"] = stats.snapshot();
            if let Some(mapping) = backend { row["backend"] = mapping.snapshot(); }
        }
        if let Activity::NativeWeb(status,backend) = &self.activity {
            row["routes"] = status.snapshot();
            if let Some(mapping)=backend {row["backend"]=mapping.snapshot();}
        }
        if let Some(feedback) = &self.xtcp {
            row["xtcp_feedback"] = feedback.snapshot();
        }
        if let Activity::Pool(pool, _) = &self.activity {
            if let Value::Object(stats) = pool.snapshot() {
                row.as_object_mut().expect("session record").extend(stats);
            }
        }
        if let Activity::CompatSession(stats) = &self.activity {
            row["udp"] = stats.udp_sources.snapshot();
            row["idle_work_connections"] = stats.idle.load(Ordering::Acquire).into();
            row["prewarmed_connections"] = stats.hits.load(Ordering::Relaxed).into();
            row["on_demand_connections"] = stats.demand.load(Ordering::Relaxed).into();
            let [waiting, fulfilled, timed_out, cancelled] = stats.work_waits();
            row["pending_work_requests"] = waiting.into();
            row["fulfilled_work_requests"] = fulfilled.into();
            row["timed_out_work_requests"] = timed_out.into();
            row["cancelled_work_requests"] = cancelled.into();
            row["rejected_work_connections"] = stats.rejected.load(Ordering::Relaxed).into();
            row["stale_work_connections"] = stats.stale.load(Ordering::Relaxed).into();
        }
        if let Activity::Traffic(progress, observation) = &self.activity {
            self.project_compression(&mut row);
            if let Some(attempt) = &observation.attempt {
                row["backend"] = backends::View::Connection(attempt.clone()).snapshot();
            }
            if let Some(live) = &observation.live {
                row["work_traffic"] = live.snapshot();
            }
            if progress.shared_http() {
                row["shared_http"] = true.into();
                row["peer"] = json!(progress.http_peer());
                return row;
            }
            let stats = progress.snapshot();
            if row["type"] == "sudp" {
                // SUDP exchanges complete datagram frames on a shared stream.
                row["traffic"] = json!({
                    "sent_framed": stats.sent_plain, "received_framed": stats.received_plain,
                });
                return row;
            }
            row["traffic"] = json!({
                "sent_plain": stats.sent_plain, "received_plain": stats.received_plain,
            });
            if row.get("compression_enabled").is_some() {
                row["traffic"]["sent_framed"] = stats.sent_framed.into();
                row["traffic"]["received_framed"] = stats.received_framed.into();
            }
        }
        row
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct LiveCounts {
    proxies: usize,
    connections: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProxyType {
    Tcp,
    Udp,
    Http,
    Https,
    Stcp,
    Sudp,
    Tcpmux,
    Xtcp,
    Ptcp,
    Pudp,
    Vnet,
}

impl From<rfrp_native::config::ServiceKind> for ProxyType {
    fn from(kind: rfrp_native::config::ServiceKind) -> Self {
        use rfrp_native::config::ServiceKind;
        match kind {
            ServiceKind::Tcp => Self::Tcp,
            ServiceKind::Udp => Self::Udp,
            ServiceKind::Http => Self::Http,
            ServiceKind::Https => Self::Https,
            ServiceKind::Tcpmux => Self::Tcpmux,
            ServiceKind::Ptcp => Self::Ptcp,
            ServiceKind::Pudp => Self::Pudp,
            ServiceKind::Vnet => Self::Vnet,
        }
    }
}

impl ProxyType {
    const ALL: [Self; 11] = [Self::Tcp, Self::Udp, Self::Http, Self::Https, Self::Stcp, Self::Sudp, Self::Tcpmux, Self::Xtcp, Self::Ptcp, Self::Pudp, Self::Vnet];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Http => "http",
            Self::Https => "https",
            Self::Stcp => "stcp",
            Self::Sudp => "sudp",
            Self::Ptcp => "ptcp",
            Self::Pudp => "pudp",
            Self::Vnet => "vnet",
            Self::Tcpmux => "tcpmux",
            Self::Xtcp => "xtcp",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Self::parse_filter(value).ok().filter(|ty| !matches!(ty, Self::Ptcp | Self::Pudp | Self::Vnet))
            .context("unsupported frp proxy type (expected tcp, udp, http, https, stcp, sudp, tcpmux or xtcp)")
    }

    pub(crate) fn parse_filter(value: &str) -> Result<Self> {
        Self::ALL.into_iter().find(|ty| ty.as_str() == value)
            .context("unsupported proxy type (expected tcp, udp, http, https, ptcp, pudp, vnet, stcp, sudp, tcpmux or xtcp)")
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Session,
    Proxy(ProxyType),
    Connection(ProxyType),
}

impl Registry {
    fn records(&mut self, kind: Kind) -> &mut Records {
        match kind {
            Kind::Session => &mut self.sessions,
            Kind::Proxy(_) => &mut self.proxies,
            Kind::Connection(_) => &mut self.connections,
        }
    }

    fn counter(&mut self, kind: Kind) -> Option<&mut usize> {
        match kind {
            Kind::Session => None,
            Kind::Proxy(ty) => Some(&mut self.by_type[ty as usize].proxies),
            Kind::Connection(ty) => Some(&mut self.by_type[ty as usize].connections),
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            instance: format!("{:032x}", rand::random::<u128>()).into(),
            native_log: Default::default(),
            inner: Arc::default(),
            started: Instant::now(),
            closed_work: Arc::default(),
            udp_sources: Arc::default(),
            plugins: Default::default(),
            certificates: Arc::default(),
            native_certificate: None,
            sites: None,
            tls_rotation: None,
            port_usage: None,
        }
    }
}

pub struct Guard {
    state: State,
    kind: Kind,
    id: u64,
    disconnect_reason: Option<events::DisconnectReason>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut registry = self.state.inner.lock().unwrap();
        let row = registry.records(self.kind).remove(&self.id);
        let Some(row) = row else { return };
        if matches!(row.activity, Activity::Pool(..)) {
            registry.native_sessions -= 1;
        }
        if row.value["transport_protocol"] == "ssh" {
            if let Activity::Traffic(progress, _) = &row.activity {
                let bytes = progress.snapshot();
                registry.ssh_bytes[0] = registry.ssh_bytes[0].saturating_add(bytes.sent_plain);
                registry.ssh_bytes[1] = registry.ssh_bytes[1].saturating_add(bytes.received_plain);
            }
        }
        #[cfg(any(feature = "standalone", test))]
        if let (Kind::Connection(kind), Some(usage)) = (self.kind, registry.usage.as_mut()) {
            usage.close(kind, &row);
        }
        registry.revisions.changed(self.kind);
        registry.index.update(self.kind, self.id, &row, false);
        let reason = self.disconnect_reason.or_else(|| {
            use frp_wire::mux_keepalive::ProbeTimeout;
            row.keepalive()?.timeout().map(|cause| match cause {
                ProbeTimeout::Ack => events::DisconnectReason::YamuxAckTimeout,
                ProbeTimeout::Write => events::DisconnectReason::YamuxWriteTimeout,
            })
        });
        registry.events.record(self.kind, self.id, &row, false, reason);
        if let Some(exporter) = &mut registry.prometheus { exporter.event(self.kind,self.id,&row.value,false); }
        if let Some(history) = &mut registry.dashboard {
            if matches!(self.kind, Kind::Connection(ty) if ty != ProxyType::Udp) {
                history.connection(row.value["proxy"].as_str().unwrap_or(""), row.series, false);
            }
            history.closed(self.kind, self.id, &row.value);
        }
        if let Some(count) = registry.counter(self.kind) {
            *count -= 1;
        }
        drop(registry);
        self.state.log_resource(self.kind, self.id, &row, false);
    }
}

impl Guard {
    pub(crate) fn observe_work(&self, totals: Arc<crate::work::traffic::Totals>, mapping: Option<Arc<backends::Mapping>>,
                               udp: Option<Arc<crate::udp::Mapping>>) {
        if let Some(record) = self.state.inner.lock().unwrap().proxies.get_mut(&self.id) {
            Arc::make_mut(record).activity = Activity::Mapping(totals, mapping, udp);
        }
    }

    pub fn id(&self) -> u64 { self.id }

    pub(crate) fn heartbeat_timeout(&mut self) {
        self.disconnect_reason = Some(events::DisconnectReason::HeartbeatTimeout);
    }

    pub(crate) fn session_replaced(&mut self) {
        self.disconnect_reason = Some(events::DisconnectReason::SessionReplaced);
    }

    pub fn mark_draining(&self) {
        let mut registry = self.state.inner.lock().unwrap();
        if let Some(row) = registry.proxies.get_mut(&self.id) {
            Arc::make_mut(row).value["draining"] = true.into();
            registry.revisions.changed(self.kind);
        }
    }

    pub(crate) fn mark_http_upgrade(&self) {
        let mut registry = self.state.inner.lock().unwrap();
        if let Some(row) = registry.connections.get_mut(&self.id) {
            let kind = if row.value["http_version"] == "HTTP/2" { "websocket" } else { "upgrade" };
            Arc::make_mut(row).value["http_kind"] = kind.into();
        }
    }

    pub fn xtcp_feedback(&self) -> Option<crate::xtcp::Feedback> {
        self.state.inner.lock().unwrap().proxies.get(&self.id)?.xtcp.clone()
    }

}

impl State {
    pub(crate) fn with_native_log(mut self, log: rfrp_native::diagnostics::Logger) -> Self {
        if let Some(id) = log.instance() { self.instance = Arc::from(id); }
        self.native_log = log;
        self
    }

    pub(crate) fn native_log(&self) -> &rfrp_native::diagnostics::Logger {
        &self.native_log
    }

    fn log_resource(&self, kind: Kind, id: u64, row: &Record, added: bool) {
        use rfrp_native::diagnostics::{Fields, Level};
        if !self.native_log.enabled() { return; }
        let (level, event) = match (kind, added) {
            (Kind::Session, true) => (Level::Info, "connected"),
            (Kind::Session, false) => (Level::Info, "disconnected"),
            (Kind::Proxy(_), true) => (Level::Info, "registered"),
            (Kind::Proxy(_), false) => (Level::Info, "withdrawn"),
            (Kind::Connection(_), true) => (Level::Debug, "connection_opened"),
            (Kind::Connection(_), false) => (Level::Debug, "connection_closed"),
        };
        let value = &row.value;
        self.native_log.event(level, event, Fields {
            resource_id: Some(id), client_id: Some(&row.client_id),
            run_id: value["run_id"].as_str(),
            proxy: value["name"].as_str().or_else(|| value["proxy"].as_str()),
            mapping_id: value["mapping_id"].as_u64(),
            flow_id: value["flow_id"].as_str(),
            port: value["port"].as_u64().and_then(|p| p.try_into().ok()),
            ..Fields::default()
        });
    }

    pub(crate) fn with_port_usage(mut self, usage: crate::ports::PortUsage) -> Self {
        self.port_usage = Some(usage);
        self
    }

    fn add_port_usage(&self, status: &mut Value) {
        if let Some(usage) = &self.port_usage {
            status["port_usage"] = usage.snapshot();
        }
    }

    pub(crate) fn with_plugins(mut self, plugins: &crate::plugins::Plugins) -> Self {
        self.plugins = plugins.clone();
        self
    }

    pub(crate) fn with_tls_rotation(mut self, rotation: Option<Arc<crate::tls_rotation::Rotation>>) -> Self {
        self.tls_rotation = rotation;
        self
    }

    pub(crate) fn with_native_certificate(mut self, reader: rfrp_native::session::GatewayCertificate) -> Self {
        self.native_certificate = Some(reader);
        self
    }

    pub(crate) fn with_sites(mut self, sites: Option<crate::SiteCertificates>) -> Self {
        self.sites = sites;
        self
    }

    // Resolve the currently serving leaf once per listener, outside the
    // session registry lock. Never open certificate files during a query.
    fn active_certificates(&self) -> [(&'static str, Option<Certificate>); 4] {
        let certs = &self.certificates;
        let transport = if let Some(reader) = &self.native_certificate {
            reader.current()
        } else {
            self.tls_rotation.as_ref().map(|r| r.certificate()).or(certs.transport)
        };
        [("transport", transport), ("web", certs.web), ("metrics", certs.metrics),
         ("vhost", certs.vhost.as_ref().map(|listener| listener.certificate())
            .or_else(|| self.sites.as_ref()?.earliest()))]
    }

    fn certificate_snapshot(&self) -> Value {
        let now = jiff::Timestamp::now().as_second();
        let mut snapshot = json!({});
        for (role, cert) in self.active_certificates() {
            if role == "vhost" && (cert.is_none() || self.sites.is_some()) { continue; }
            snapshot[role] = cert.map_or(Value::Null, |c| c.snapshot(now));
        }
        snapshot
    }

    pub(crate) fn certificate_periods(&self) -> Vec<Value> {
        // Never serialize the IPC snapshot into an HTTP response. The
        // console is allowed to see the role and dates only.
        self.active_certificates().into_iter().filter_map(|(role, cert)| {
            let period = cert?.validity_period();
            Some(json!({"listener":role, "not_before_unix":period.map(|p| p.0),
                        "not_after_unix":period.map(|p| p.1)}))
        }).collect()
    }

    #[cfg(feature = "standalone")]
    pub(crate) fn with_certificates(
        transport: Option<Certificate>,
        web: Option<&crate::dashboard::Listener>,
        metrics: Option<&rfrp_native::metrics::Listener>,
        vhost: Option<Arc<crate::vhost::termination::Listener>>,
    ) -> Self {
        let state = Self {
            certificates: Arc::new(Certificates {
                transport,
                vhost,
                web: web.and_then(|w| w.certificate),
                metrics: metrics.and_then(|m| m.certificate().cloned()),
            }),
            ..Self::default()
        };
        if web.is_some() {
            state.inner.lock().unwrap().usage = Some(web::Usage::default());
        }
        state
    }

    fn record(&self, kind: Kind, value: Value, client_id: Arc<str>, series: Option<u64>) -> Guard {
        self.record_with_activity(kind, value, client_id, series, Activity::None)
    }

    // Keep domain filters and live cursors in step with the published rules.
    pub(crate) fn refresh_routes(&self) {
        let mut registry = self.inner.lock().unwrap();
        let registry = &mut *registry;
        let mut touched = false;
        for (&id, row) in &mut registry.proxies {
            let Activity::NativeWeb(status,_) = &row.activity else {continue};
            let hosts = json!(status.hosts());
            if hosts != row.value["domains"] {
                registry.index.replace_domains(id, &row.value["domains"], &hosts);
                Arc::make_mut(row).value["domains"] = hosts;
            }
            touched = true;
        }
        if touched { registry.revisions.routes_changed(); }
    }

    fn record_with_activity(&self, kind: Kind, mut value: Value, client_id: Arc<str>,
                            series: Option<u64>, activity: Activity) -> Guard {
        value["since_unix"] = json!(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs());
        if let Kind::Proxy(ty) | Kind::Connection(ty) = kind {
            value["type"] = json!(ty.as_str());
        }
        let mut r = self.inner.lock().unwrap();
        if let Activity::NativeWeb(status,_) = &activity {
            value["domains"] = json!(status.hosts());
        }
        r.revisions.changed(kind);
        r.next_id += 1;
        let id = r.next_id;
        value["id"] = json!(id);
        // Pin native ownership before publishing the connection, under the
        // same lock as registration. Compatibility dialers supply their own ID.
        if matches!(kind, Kind::Connection(_)) && value.get("mapping_id").is_none() {
            if let Some(mapping) = r.index.native_mapping(&r.proxies,
                value["run_id"].as_str().unwrap_or_default(), value["proxy"].as_str().unwrap_or_default()) {
                value["mapping_id"] = mapping.into();
                if let Some(port) = r.proxies[&mapping].value["port"].as_u64() {
                    value["port"] = port.into();
                }
            }
        }
        if matches!(kind, Kind::Connection(ty) if ty != ProxyType::Udp) {
            if let Some(h) = &mut r.dashboard {
                h.connection(value["proxy"].as_str().unwrap_or(""), series, true);
            }
        }
        if let Some(exporter) = &mut r.prometheus { exporter.event(kind,id,&value,true); }
        let xtcp = matches!(kind, Kind::Proxy(ProxyType::Xtcp)).then(Default::default);
        // Capture the login owner while this registration is live. Do not
        // derive it from a dotted proxy name or resolve it again at teardown.
        let (login_id, user) = match kind {
            Kind::Session => {
                let user = value["user"].as_str().or_else(|| value.get("auth_method").map(|_| ""));
                (Some(id), user.map(Arc::<str>::from))
            }
            _ => {
                let session = value["run_id"].as_str().and_then(|run| r.index.session(run))
                    .and_then(|login| r.sessions.get(&login))
                    .filter(|session| session.client_id == client_id);
                if let Some(session) = session.filter(|s| s.value.get("auth_method").is_some()) {
                    value["auth_method"] = session.value["auth_method"].clone();
                    value["user"] = session.value["user"].clone();
                }
                session.map(|s| (s.login_id, s.user.clone())).unwrap_or_default()
            }
        };
        let row = Arc::new(Record { value, client_id, login_id, user, series, xtcp, activity });
        if matches!(row.activity, Activity::Pool(..)) {
            r.native_sessions += 1;
        }
        r.index.update(kind, id, &row, true);
        r.events.record(kind, id, &row, true, None);
        r.records(kind).insert(id, row.clone());
        if let Some(count) = r.counter(kind) {
            *count += 1;
        }
        drop(r);
        self.log_resource(kind, id, &row, true);
        Guard {
            state: self.clone(),
            kind,
            id,
            disconnect_reason: None,
        }
    }
    pub fn session(&self, run_id: &str, client_id: &str) -> Guard {
        self.record(
            Kind::Session,
            json!({"run_id":run_id}),
            Arc::from(client_id), None,
        )
    }
    fn record_frp(&self, kind: Kind, mut entry: Value, metas: &Value, client_id: &Arc<str>) -> Guard {
        if metas.as_object().is_some_and(|m| !m.is_empty()) {
            entry["metadatas"] = metas.clone();
        }
        self.record(kind, entry, client_id.clone(), None)
    }
    #[expect(clippy::too_many_arguments, reason = "session accounting records negotiated pool and transport values separately from the login request")]
    pub fn frp_session(&self, run_id: &str, client_id: &Arc<str>, pool_count: usize, pool_limit: i64, login: &Value,
                       format: frp_wire::session::Format, control_aead: Option<&str>, peer: SocketAddr,
                       ingress: crate::transport::Ingress) -> (Guard, Arc<SessionStats>) {
        let user = login["user"].as_str().unwrap_or("");
        let key = if user.is_empty() { client_id.to_string() } else { format!("{user}.{client_id}") };
        let mut entry = json!({
            "client_key":key, "user":user,
            "run_id": run_id,
            "pool_count": pool_count,
            "pool_policy": {
                "requested":login["pool_count"].as_u64().unwrap_or(0), "limit":pool_limit,
                "dynamic":false, "revision":null, "pending":false,
            },
            "wire_protocol":format.version(),"control_aead":control_aead,
            "udp_packet_codec":if format == frp_wire::session::Format::V2Binary { "binary-v1" } else { "json" },
        });
        ingress.annotate(&mut entry);
        let stats = Arc::new(SessionStats {
            certificate: ingress.certificate, keepalive: ingress.keepalive, ..Default::default()
        });
        if login["metas"].as_object().is_some_and(|m| !m.is_empty()) {
            entry["metadatas"] = login["metas"].clone();
        }
        let guard = self.record_with_activity(Kind::Session, entry, client_id.clone(), None,
                                              Activity::CompatSession(stats.clone()));
        if let Some(history) = &mut self.inner.lock().unwrap().dashboard {
            history.login(guard.id, key, client_id, run_id, login, format.version(), peer);
        }
        (guard, stats)
    }
    pub(crate) fn ssh_session(&self, run: &str, client: &Arc<str>, login: &Value, peer: SocketAddr,
                              identity: Option<Value>) -> Guard {
        use crate::transport::{Ingress, Protocol, Security};
        let user = login["user"].as_str().unwrap_or("");
        let key = if user.is_empty() { client.to_string() } else { format!("{user}.{client}") };
        let mut entry = json!({"client_key":key, "user":user, "run_id":run,
            "wire_protocol":null, "pool_count":0, "idle_work_connections":0});
        Ingress::stream(Protocol::Ssh, Security::Plain, true).annotate(&mut entry);
        if login["metas"].as_object().is_some_and(|m| !m.is_empty()) {
            entry["metadatas"] = login["metas"].clone();
        }
        let guard = self.record_with_activity(Kind::Session, entry, client.clone(), None, Activity::Ssh(identity));
        if let Some(history) = &mut self.inner.lock().unwrap().dashboard {
            history.login(guard.id, key, client, run, login, "", peer);
        }
        guard
    }

    pub(crate) fn ssh_mapping(&self,run:&str,client:&Arc<str>,binding:&rfrp_native::session::SshBinding,selector:u16) -> Guard {
        let mut row=json!({"run_id":run,"name":binding.name(),"port":binding.port(),"ssh_port":selector,"transport_protocol":"ssh"});
        if let Some(ip)=binding.bind_ip() { row["bind"]=ip.to_string().into(); }
        let activity=if let Some((hosts,status))=binding.web() {
            row["domains"]=json!(hosts);
            Activity::NativeWeb(status,None)
        } else { Activity::None };
        self.record_with_activity(Kind::Proxy(binding.kind().into()),row,client.clone(),None,activity)
    }

    pub(crate) fn ssh_flow(&self,run:&str,client:&Arc<str>,binding:&rfrp_native::session::SshBinding,
        request:&rfrp_native::session::SshRequest,progress:Arc<RelayProgress>) -> Guard {
        let mut row=json!({"run_id":run,"proxy":binding.name(),"peer":request.peer(),"transport_protocol":"ssh"});
        if let Some(visitor)=request.visitor(){row["visitor_client_id"]=visitor.into();}
        if let Some(mode) = request.access_compression() {
            row["private_path"] = "relay".into();
            row["access_compression"] = json!(mode);
            row["compression"] = json!(mode);
            row["compression_enabled"] = mode.enabled().into();
        }
        self.record_with_activity(Kind::Connection(binding.kind().into()),row,client.clone(),None,Activity::Traffic(progress,Default::default()))
    }

    #[expect(clippy::too_many_arguments, reason = "registration records both the requested mapping and the effective listener, owner and traffic meter")]
    pub fn mapping(&self, run_id:&str, client_id: &Arc<str>, name:&str, port:Option<u16>, kind:ProxyType, domains:&[String], locations:&[String], http_policy:Option<Value>, group:&str, metas:&Value, annotations:Option<BTreeMap<String, String>>, transport:Value, request:&Value, user:&str, meter:Option<&dashboard::TrafficMeter>)->Guard{
        let mut entry=json!({"run_id":run_id,"name":name,"port":port,"domains":domains,"locations":locations,"transport":transport});
        if kind == ProxyType::Tcpmux { entry["multiplexer"]=json!("httpconnect"); }
        if let Some(policy)=http_policy { entry["http_policy"]=policy; }
        if !group.is_empty() { entry["group"]=json!(group); }
        if let Some(annotations) = annotations.filter(|a| !a.is_empty()) {
            entry["annotations"] = json!(annotations);
        }
        let guard = self.record_frp(Kind::Proxy(kind), entry, metas, client_id);
        let mut registry = self.inner.lock().unwrap();
        if let Some(history) = &mut registry.dashboard {
            let series = history.mapping(guard.id, user, client_id, name, port, kind, request);
            if let Some(meter) = meter { meter.publish(series); }
        }
        guard
    }

    #[cfg(test)]
    pub fn typed_connection(&self, run_id:&str,client_id:&Arc<str>,proxy:&str,peer:SocketAddr,kind:ProxyType,series:Option<u64>)->Guard{
        self.record(Kind::Connection(kind),json!({"run_id":run_id,"proxy":proxy,"peer":peer}), client_id.clone(), series)
    }

    pub(crate) fn track_flow(&self, dial: &crate::work::Dialer, peer: SocketAddr, registration: crate::work::Registration,
                             progress: Arc<RelayProgress>, http: Option<crate::work::HttpFlow>,
                             observation: crate::work::Observation) -> Guard {
        let mut row = json!({"run_id":dial.pool.run,"proxy":dial.name,"peer":peer,"mapping_id":registration.id});
        if let Some(port) = registration.port { row["port"] = port.into(); }
        if let Some(http) = http { http.annotate(&mut row); }
        self.record_with_activity(Kind::Connection(dial.kind), row,
            dial.pool.client_id.clone(), dial.meter.as_ref().and_then(|m| m.series()), Activity::Traffic(progress, observation))
    }

    fn native_client(&self, run: &str) -> Arc<str> {
        // Native callbacks run while the session guard is held. Capture ownership
        // once so queries never need to resolve an older row against a new session.
        let r = self.inner.lock().unwrap();
        r.index.session(run).and_then(|id| r.sessions.get(&id))
            .map(|row| row.client_id.clone()).expect("active native session")
    }

    pub(crate) fn embedded_snapshot(&self, command: &str, after: u64, info: &Value) -> Result<Value> {
        let query = Query { command: command.into(), after, ..Default::default() };
        self.snapshot(&query, info)
    }

    pub(crate) fn embedded_live(&self, resource: &str, cursor: Option<&str>, info: &Value) -> Result<Value> {
        let query = Query { command: resource.into(), snapshot: true,
            cursor: cursor.map(str::to_owned), ..Default::default() };
        query.validate()?;
        let registry = self.inner.lock().unwrap();
        let (page, sample) = self.select_live(&registry, &query, "embedded")?;
        drop(registry);
        let mut data = page.render(resource == "clients", info);
        sample.annotate(&mut data);
        Ok(data)
    }

    fn snapshot(&self, q: &Query, info: &Value) -> Result<Value> {
        q.validate()?;
        ensure!(!q.native_compression || info["mode"] == "native", "--comp requires native mode");
        ensure!(q.local_name.is_none() || info["mode"] == "frp", "--local-name requires frp mode");
        if q.command == "certificates" {
            let mut snapshot = self.certificate_snapshot();
            if let Some(sites) = &self.sites {
                snapshot["sites"] = sites.snapshot()["sites"].take();
            }
            return Ok(snapshot);
        }
        if q.command == "plugins" {
            ensure!(info["mode"] == "frp", "plugins requires frp mode");
            return Ok(self.plugins.snapshot(q.name.as_deref(), q.operation.as_deref(), q.after));
        }
        if q.command == "client-certificates" {
            let now = jiff::Timestamp::now().as_second();
            let page = self.inner.lock().unwrap().select_at(q, now);
            return Ok(page.certificates(now));
        }
        let r = self.inner.lock().unwrap();
        if q.snapshot || q.cursor.is_some() {
            let (page, sample) = self.select_live(&r, q, "ipc")?;
            drop(r);
            let mut data = page.render(q.command == "clients", info);
            sample.annotate(&mut data);
            return Ok(data);
        }
        if q.command == "registrations" {
            ensure!(info["mode"] == "frp", "registrations requires frp mode");
            let page = r.select(q);
            drop(r);
            return Ok(page.registrations());
        }
        if q.command == "ssh-keys" {
            let host = info["sshHostKey"].as_object().context("SSH gateway is disabled")?;
            let page = r.select(q);
            drop(r);
            return Ok(page.ssh_keys(host));
        }
        if q.command == "keepalives" {
            ensure!(info["mode"] == "frp", "keepalives requires frp mode");
            let page = r.select(q);
            drop(r);
            return Ok(page.keepalives());
        }
        if q.command == "heartbeats" {
            let page = r.select(q);
            drop(r);
            return Ok(page.heartbeats(info["mode"] == "native"));
        }
        if q.command == "events" {
            let page = r.events.page(q);
            drop(r);
            return Ok(page.render());
        }
        if matches!(q.command.as_str(), "status" | "info") {
            let mut counts = self.status_locked(info, &r);
            drop(r);
            self.add_port_usage(&mut counts);
            return Ok(if q.command == "status" { counts } else {
                let mut data = json!({"config":info,"status":counts,"certificates":self.certificate_snapshot()});
                if self.native_log.enabled() { data["logging"] = self.native_log.snapshot(); }
                if let Some(rotation) = &self.tls_rotation { rotation.add_info(&mut data); }
                if let Some(listener) = &self.certificates.vhost { listener.add_info(&mut data); }
                if let Some(sites) = &self.sites {
                    let mut current = sites.snapshot();
                    data["config"]["vhostTlsRevision"] = current["revision"].take();
                    data["last_vhost_reload"] = current["lastReload"].take();
                    data["certificates"]["sites"] = current["sites"].take();
                }
                data
            });
        }
        let page = r.select(q);
        drop(r);
        Ok(page.render(q.command == "clients", info))
    }

    fn status_locked(&self, info: &Value, r: &Registry) -> Value {
        let mut active = r.by_type;
        let mut total = r.connections.len();
        if info["mode"] == "native" {
            for row in r.connections.values().filter(|r| r.idle_http()) {
                if let Some(ty) = row.value["type"].as_str().and_then(|s| ProxyType::parse(s).ok()) {
                    active[ty as usize].connections -= 1;
                    total -= 1;
                }
            }
        }
        let by_type: BTreeMap<_, _> = ProxyType::ALL.into_iter()
            .filter(|ty| if info["mode"] == "native" {
                !matches!(ty,ProxyType::Stcp|ProxyType::Sudp|ProxyType::Xtcp)
            } else { !matches!(ty, ProxyType::Ptcp | ProxyType::Pudp | ProxyType::Vnet) })
            .map(|ty| (ty.as_str(), active[ty as usize])).collect();
        let mut counts = json!({"uptime_seconds": self.started.elapsed().as_secs(), "mode":info["mode"],
            "instance_id":self.instance.as_ref(), "sampled_at_unix_ms":live::now_ms(), "revisions":r.revisions,
            "clients":r.sessions.len(), "proxies":r.proxies.len(), "connections":total,
            "by_type":by_type});
        if info["mode"] == "frp" {
            counts["gateway_proxy_limit"] = info["rfrpMaxProxies"].clone();
            counts["udp"] = self.udp_sources.snapshot();
            counts["closed_work_traffic"] = self.closed_work.snapshot();
        }
        if info["mode"] == "native" {
            counts["native_sessions_used"] = r.native_sessions.into();
            counts["native_session_limit"] = PoolStats::SESSION_LIMIT.into();
            if info.get("ssh").is_some() {
                counts["ssh_traffic"]=json!({"sent_plain":r.ssh_bytes[0],"received_plain":r.ssh_bytes[1]});
            }
            counts["native_traffic"] = json!({
                "sent_plain": r.finished.sent_plain, "sent_framed": r.finished.sent_framed,
                "received_plain": r.finished.received_plain, "received_framed": r.finished.received_framed
            });
            // Keep the existing four counters stable for clients consuming deltas.
            let savings = |plain: u64, framed: u64| {
                if plain == 0 { Value::Null }
                else { json!(100.0 * (plain as f64 - framed as f64) / plain as f64) }
            };
            counts["native_savings_percent"] = json!({
                "sent": savings(r.finished.sent_plain, r.finished.sent_framed),
                "received": savings(r.finished.received_plain, r.finished.received_framed),
            });
        }
        counts
    }
}

impl Query {
    fn matches(&self, record: &Record) -> bool {
        if record.idle_http() { return false; }
        if self.command == "ssh-keys" && !matches!(&record.activity, Activity::Ssh(_)) {
            return false;
        }
        if self.command == "keepalives" && record.keepalive().is_none() {
            return false;
        }
        if self.command == "heartbeats" && !matches!(&record.activity,
            Activity::Pool(..) | Activity::CompatSession(_)) {
            return false;
        }
        if self.command == "registrations" && !matches!(&record.activity, Activity::CompatSession(_)) {
            return false;
        }
        let value = &record.value;
        !(self.proxy_type.as_deref().is_some_and(|ty| value["type"].as_str() != Some(ty))
            || self.transport.as_deref().is_some_and(|t| value["transport_protocol"].as_str() != Some(t))
            || self.mapping_id.is_some_and(|id| value["mapping_id"].as_u64() != Some(id))
            || self.client.as_deref().is_some_and(|client| record.client_id.as_ref() != client)
            || self.user.as_deref().is_some_and(|user| record.user.as_deref() != Some(user))
            || self.name.as_deref().is_some_and(|name| value["name"].as_str() != Some(name))
            || self.local_name.as_deref().is_some_and(|name| record.local_name() != Some(name))
            || self.session.as_deref().is_some_and(|run| value["run_id"].as_str() != Some(run))
            || self.meta.iter().any(|(k, v)| value["metadatas"].get(k).and_then(Value::as_str) != Some(v.as_str()))
            || self.annotation.iter().any(|(k, v)| value["annotations"].get(k).and_then(Value::as_str) != Some(v.as_str()))
            || self.port
            .is_some_and(|p| value["port"].as_u64() != Some(p.into()))
            || self.group.as_ref().is_some_and(|g| value["group"].as_str() != Some(g.as_str()))
            || self.domain.as_ref().is_some_and(|domain| !value["domains"].as_array()
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(domain.as_str()))))
            || self.proxy
                .as_ref()
                .is_some_and(|p| value["proxy"].as_str() != Some(p)))
    }
}

// A sparse ACL can contain thousands of ranges. Keep session snapshots bounded.
fn display_ports(row: &mut Value, ranges: &[String]) {
    let end = ranges.len().min(64);
    row["allow_ports"] = json!(&ranges[..end]);
    row["allow_ports_truncated"] = (ranges.len() > end).into();
}

impl rfrp_native::session::Events for State {
    fn session(&self, run: &str, agent: &str) -> Box<dyn Send> {
        Box::new(State::session(self, run, agent))
    }

    fn session_with_pool(&self, run: &str, agent: &str, pool: Arc<PoolStats>) -> Box<dyn Send> {
        self.session_with_certificate(run, agent, pool, None)
    }

    fn session_with_certificate(&self, run: &str, agent: &str, pool: Arc<PoolStats>,
                                cert: Option<Certificate>) -> Box<dyn Send> {
        let entry = json!({"run_id":run, "transport_protocol":pool.protocol(), "transport_tls":pool.transport_tls(),
                           "multiplexed":pool.multiplexed(), "wire_protocol":"native-v1"});
        Box::new(self.record_with_activity(Kind::Session, entry,
            Arc::from(agent), None, Activity::Pool(pool, cert.map(Arc::new))))
    }

    fn session_with_account(&self, run: &str, agent: &str, pool: Arc<PoolStats>,
                            cert: Option<Certificate>, user: Option<&str>, method: &str,
                            allow_ports: &[String]) -> Box<dyn Send> {
        let mut entry = json!({"run_id":run,"user":user,"auth_method":method,
            "transport_protocol":pool.protocol(),"transport_tls":pool.transport_tls(),
            "multiplexed":pool.multiplexed(),"wire_protocol":"native-v1"});
        display_ports(&mut entry, allow_ports);
        Box::new(self.record_with_activity(Kind::Session, entry,
            Arc::from(agent), None, Activity::Pool(pool, cert.map(Arc::new))))
    }

    fn session_ports_changed(&self, run: &str, allow_ports: &[String]) {
        let mut registry = self.inner.lock().unwrap();
        if let Some(id) = registry.index.session(run) {
            if let Some(session) = registry.sessions.get_mut(&id) {
                display_ports(&mut Arc::make_mut(session).value, allow_ports);
                registry.revisions.changed(Kind::Session);
            }
        }
    }

    fn proxy(&self, run: &str, name: &str, port: u16, compressed: bool) -> Box<dyn Send> {
        Box::new(self.record(Kind::Proxy(ProxyType::Tcp), json!({"run_id":run,"name":name,"port":port,
            "compression_enabled":compressed}), self.native_client(run), None))
    }

    fn private_proxy(&self, run: &str, name: &str, kind: rfrp_native::config::ServiceKind, compressed: bool) -> Box<dyn Send> {
        Box::new(self.record(Kind::Proxy(kind.into()), json!({"run_id":run,"name":name,
            "compression_enabled":compressed}), self.native_client(run),None))
    }

    fn private_connection_policy(&self, run:&str, name:&str, kind:rfrp_native::config::ServiceKind,
        visitor:&str, peer:SocketAddr, provider:Compression, access:Compression,
        progress:Arc<RelayProgress>, flow:Option<&str>) -> Box<dyn Send> {
        let mut row=json!({"run_id":run,"proxy":name,"peer":peer,"visitor_client_id":visitor,
            "provider_compression":provider, "access_compression":access,
            "compression_enabled":provider.enabled()});
        if let Some(id)=flow {row["flow_id"]=id.into();}
        Box::new(self.record_with_activity(Kind::Connection(kind.into()),row,self.native_client(run),None,
            Activity::Traffic(progress,Default::default())))
    }

    fn web_proxy(&self, run: &str, name: &str, port: u16, compressed: bool,
                 kind:rfrp_native::config::ServiceKind, hosts:&[String], status:rfrp_native::session::RouteStatus,
                 backend:Option<Arc<rfrp_native::session::BackendMapping>>) -> Box<dyn Send> {
        Box::new(self.record_with_activity(Kind::Proxy(kind.into()), json!({
            "run_id":run,"name":name,"port":port,"domains":hosts,
            "compression_enabled":compressed
        }), self.native_client(run),None,Activity::NativeWeb(status,backend)))
    }

    fn web_connection(&self, run:&str, name:&str, peer:SocketAddr, compressed:bool,
                      progress:Arc<RelayProgress>, kind:rfrp_native::config::ServiceKind, flow:Option<&str>) -> Box<dyn Send> {
        let mut row = json!({"run_id":run,"proxy":name,"compression_enabled":compressed});
        if !progress.shared_http() { row["peer"] = json!(peer); }
        if let Some(id) = flow { row["flow_id"]=id.into(); }
        Box::new(self.record_with_activity(Kind::Connection(kind.into()),row,self.native_client(run),None,
            Activity::Traffic(progress, Default::default())))
    }

    fn udp_proxy(&self, run: &str, name: &str, port: u16, compressed: bool,
                 stats: Arc<rfrp_native::codec::DatagramStats>,
                 backend: Option<Arc<rfrp_native::session::BackendMapping>>) -> Box<dyn Send> {
        Box::new(self.record_with_activity(Kind::Proxy(ProxyType::Udp), json!({"run_id":run,"name":name,"port":port,
            "compression_enabled":compressed}), self.native_client(run), None, Activity::NativeUdp(stats,backend)))
    }

    fn udp_source(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                  progress: Arc<RelayProgress>, flow: Option<&str>,
                  backend: Option<rfrp_native::session::BackendObservation>) -> Box<dyn Send> {
        let mut row = json!({"run_id":run,"proxy":name,"peer":peer,"compression_enabled":compressed});
        if let Some(backend) = backend { row["backend"] = backend.snapshot("source"); }
        if let Some(flow) = flow { row["flow_id"] = flow.into(); }
        Box::new(self.record_with_activity(Kind::Connection(ProxyType::Udp), row,
            self.native_client(run), None, Activity::Traffic(progress, Default::default())))
    }

    fn proxy_multiplex(&self, run: &str, name: &str, multiplexed: bool) {
        let mut registry = self.inner.lock().unwrap();
        if let Some(id) = registry.index.native_mapping(&registry.proxies, run, name) {
            if let Some(row) = registry.proxies.get_mut(&id) {
                Arc::make_mut(row).value["multiplex"] = multiplexed.into();
                registry.revisions.routes_changed();
            }
        }
    }

    fn proxy_compression_policy(&self, run: &str, name: &str, policy: Compression) {
        let mut registry = self.inner.lock().unwrap();
        if let Some(id) = registry.index.native_mapping(&registry.proxies, run, name) {
            if let Some(row) = registry.proxies.get_mut(&id) {
                let row = &mut Arc::make_mut(row).value;
                row["compression"] = json!(policy);
                row["compression_enabled"] = policy.enabled().into();
                registry.revisions.routes_changed();
            }
        }
    }

    fn proxy_with_backend(&self, run: &str, name: &str, port: u16, compressed: bool,
                          backend: Arc<rfrp_native::session::BackendMapping>) -> Box<dyn Send> {
        Box::new(self.record_with_activity(Kind::Proxy(ProxyType::Tcp), json!({
            "run_id":run,"name":name,"port":port,"compression_enabled":compressed
        }), self.native_client(run), None, Activity::NativeBackend(backend)))
    }

    fn connection(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool) -> Box<dyn Send> {
        self.connection_with_progress(run, name, peer, compressed, Arc::default())
    }

    fn connection_with_progress(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                                progress: Arc<RelayProgress>) -> Box<dyn Send> {
        Box::new(self.record_with_activity(Kind::Connection(ProxyType::Tcp),
            json!({"run_id":run,"proxy":name,"peer":peer,"compression_enabled":compressed}),
            self.native_client(run), None, Activity::Traffic(progress, Default::default())))
    }

    fn connection_with_backend(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                               progress: Arc<RelayProgress>, backend: rfrp_native::session::BackendObservation) -> Box<dyn Send> {
        Box::new(self.record_with_activity(Kind::Connection(ProxyType::Tcp), json!({
            "run_id":run,"proxy":name,"peer":peer,"compression_enabled":compressed,
            "backend":backend.snapshot("connection"),
        }), self.native_client(run), None, Activity::Traffic(progress, Default::default())))
    }

    fn connection_with_flow(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                            progress: Arc<RelayProgress>, backend: Option<rfrp_native::session::BackendObservation>,
                            flow: &str) -> Box<dyn Send> {
        let mut row = json!({"run_id":run, "proxy":name, "peer":peer, "compression_enabled":compressed,
                             "flow_id":flow});
        if let Some(obs) = backend { row["backend"] = obs.snapshot("connection"); }
        Box::new(self.record_with_activity(Kind::Connection(ProxyType::Tcp), row,
            self.native_client(run), None, Activity::Traffic(progress, Default::default())))
    }

    fn completed(&self, stats: &rfrp_native::codec::RelayStats) {
        self.accumulate_native(stats);
    }

    fn interrupted(&self, stats: &rfrp_native::codec::RelayStats) {
        self.accumulate_native(stats);
    }
}

impl State {
    fn accumulate_native(&self, stats: &rfrp_native::codec::RelayStats) {
        let totals = &mut self.inner.lock().unwrap().finished;
        totals.sent_plain = totals.sent_plain.saturating_add(stats.sent_plain);
        totals.sent_framed = totals.sent_framed.saturating_add(stats.sent_framed);
        totals.received_plain = totals.received_plain.saturating_add(stats.received_plain);
        totals.received_framed = totals.received_framed.saturating_add(stats.received_framed);
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Query {
    command: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_compression: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    snapshot: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapping_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    login_id: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    withdrawn: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_name: Option<String>,
    port: Option<u16>,
    domain: Option<String>,
    group: Option<String>,
    proxy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    meta: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    annotation: BTreeMap<String, String>,
    #[serde(default)]
    after: u64,
}

impl Query {
    fn validate(&self) -> Result<()> {
        ensure!(!self.native_compression || matches!(self.command.as_str(), "proxies" | "connections"),
                "--comp requires a mapping or connection query");
        if self.snapshot || self.cursor.is_some() {
            ensure!(matches!(self.command.as_str(), "clients" | "proxies" | "connections"),
                    "--snapshot and --cursor require clients, proxies or connections");
            ensure!(self.after == 0, "--after cannot be combined with --snapshot or --cursor");
        }
        ensure!(!self.withdrawn || self.command == "connections", "--withdrawn applies to connections");
        ensure!(self.expires_in.is_none() || self.command == "client-certificates",
                "--expires-in applies to client certificates");
        if let Some(protocol) = self.transport.as_deref() {
            ensure!(matches!(self.command.as_str(), "clients" | "registrations" | "client-certificates" | "heartbeats" | "keepalives" | "events"),
                    "--transport applies to clients, client certificates, pools, registrations, transports, heartbeats, keepalives and events");
            ensure!(self.mapping_id.is_none(), "--transport selects client events and cannot be combined with --mapping");
            ensure!(!protocol.is_empty(), "--transport requires a protocol");
            ensure!(crate::transport::valid_protocol(protocol),
                    "unsupported transport (expected tcp, websocket, wss, kcp, quic, ssh or virtual)");
        }
        if let Some(id) = self.login_id {
            ensure!(self.command == "events", "--login applies to events");
            ensure!(id > 0, "--login requires a positive integer ID");
        }
        if let Some(id) = self.mapping_id {
            ensure!(matches!(self.command.as_str(), "connections" | "events"), "--mapping applies to connections and events");
            ensure!(id > 0, "--mapping requires a positive integer ID");
        }
        if let Some(ty) = &self.proxy_type {
            ensure!(matches!(self.command.as_str(), "proxies" | "connections" | "events"),
                "--type applies to proxies, connections and events");
            ensure!(self.transport.is_none(), "--type selects mapping events and cannot be combined with --transport");
            ProxyType::parse_filter(ty)?;
        }
        if self.user.is_some() {
            ensure!(matches!(self.command.as_str(), "users" | "clients" | "registrations" | "ssh-keys" | "client-certificates" | "heartbeats" | "keepalives" | "proxies" | "connections" | "events"),
                "--user requires an account, client, mapping, connection or event query");
        }
        if let Some(client) = &self.client {
            ensure!(matches!(self.command.as_str(), "clients" | "registrations" | "ssh-keys" | "client-certificates" | "heartbeats" | "keepalives" | "proxies" | "connections" | "events"),
                "--client applies to clients, client certificates, heartbeats, keepalives, proxies, connections and events");
            ensure!(!client.is_empty(), "--client requires a nonempty client ID");
        }
        if let Some(name) = &self.name {
            ensure!(matches!(self.command.as_str(), "proxies" | "plugins"), "--name applies to proxies and plugins");
            ensure!(!name.is_empty(), "--name requires a nonempty name");
        }
        if let Some(op) = &self.operation {
            ensure!(self.command == "plugins", "--op applies to plugins");
            ensure!(crate::plugins::OPERATIONS.contains(&op.as_str()), "unknown plugin operation");
        }
        if let Some(name) = &self.local_name {
            ensure!(matches!(self.command.as_str(), "proxies" | "connections" | "events"),
                    "--local-name applies to proxies, connections and events");
            ensure!(!name.is_empty() && name.len() <= 512, "--local-name requires 1 to 512 UTF-8 bytes");
            ensure!(self.transport.is_none(), "--local-name selects proxies and cannot be combined with --transport");
        }
        if !self.annotation.is_empty() {
            ensure!(self.command == "proxies", "--annotation applies to proxies");
            ensure!(!self.annotation.contains_key(""), "--annotation requires a nonempty key");
        }
        if !self.meta.is_empty() {
            ensure!(matches!(self.command.as_str(), "clients" | "proxies"), "--meta applies to clients and proxies");
            ensure!(!self.meta.contains_key(""), "--meta requires a nonempty key");
        }
        if let Some(session) = &self.session {
            ensure!(matches!(self.command.as_str(), "proxies" | "connections"),
                "--session applies to proxies and connections");
            ensure!(!session.is_empty(), "--session requires a session ID");
        }
        ensure!(self.domain.is_none() || self.command == "proxies", "--domain applies to proxies");
        ensure!(self.group.is_none() || self.command == "proxies", "--group applies to proxies");
        ensure!(
            matches!(
                self.command.as_str(),
                "status" | "info" | "users" | "plugins" | "certificates" | "client-certificates" | "clients" | "registrations" | "ssh-keys" | "heartbeats" | "keepalives" | "proxies" | "connections" | "events"
            ),
            "unknown query"
        );
        ensure!(
            self.port.is_none() || matches!(self.command.as_str(), "proxies" | "connections"),
            "--port applies to proxies and connections"
        );
        ensure!(self.command != "connections" || self.port != Some(0),
                "--port requires the assigned public port (1-65535)");
        ensure!(
            self.proxy.is_none() || self.command == "connections",
            "--proxy applies to connections"
        );
        ensure!(
            self.after == 0 || !matches!(self.command.as_str(), "users" | "status" | "info" | "certificates"),
            "--after requires a list"
        );
        Ok(())
    }
}

#[cfg(test)]
mod account_tests {
    use super::*;
    use rfrp_native::session::Events;

    #[test]
    fn account_history_is_pinned_without_rewriting_native_service_names() {
        let state = State::default();
        let items = |command: &str, user: &str| state.snapshot(&Query {
            command: command.to_owned(), user: Some(user.to_owned()), ..Default::default()
        }, &json!({"mode":"native"})).unwrap()["items"].take();
        let admin = state.session_with_account("admin-run","admin-host",Arc::default(),None,None,"token",&[]);
        assert!(items("clients","")[0]["user"].is_null());
        let office = state.session_with_account("run","laptop",Arc::default(),None,Some("office"),"mtls",&[]);
        let mapping = Events::proxy(&state,"run","office.web",6000,false);
        let ranges = (1..=65).map(|i| (2*i).to_string()).collect::<Vec<_>>();
        state.session_ports_changed("run",&ranges);
        let row = &items("clients","office")[0];
        assert_eq!(row["allow_ports"].as_array().unwrap().len(),64);
        assert_eq!(row["allow_ports_truncated"],true);
        assert_eq!(items("proxies","office")[0]["auth_method"],"mtls");
        drop(office);
        drop(mapping);
        drop(admin);
        let events = items("events","office");
        assert_eq!(events.as_array().unwrap().len(),4);
        assert!(events.as_array().unwrap().iter().all(|e| e["auth_method"]=="mtls" && e["user"]=="office"
            && e["client_id"]=="laptop" && e.get("local_name").is_none()));
        assert_eq!(items("events","").as_array().unwrap().len(),2);
    }
}

#[cfg(test)]
mod compression_tests {
    use super::*;
    use rfrp_native::{config::ServiceKind, session::Events};

    fn items(state: &State, command: &str) -> Value {
        let q = Query { command: command.into(), native_compression: true, ..Default::default() };
        assert!(state.snapshot(&q, &json!({"mode":"frp"})).is_err());
        state.snapshot(&q, &json!({"mode":"native"})).unwrap()["items"].take()
    }

    #[test]
    fn policies_are_isolated_by_session_and_pinned_per_connection() {
        let state = State::default();
        let _clients = [state.session("alpha", "a"), state.session("beta", "b")];
        let _a = Events::proxy(&state, "alpha", "db", 6000, true);
        let _b = Events::proxy(&state, "beta", "db", 6001, false);
        state.proxy_compression_policy("alpha", "db", Compression::Auto);
        state.proxy_compression_policy("beta", "db", Compression::Off);
        let _flow = state.connection_with_progress("alpha", "db", "127.0.0.1:5000".parse().unwrap(),
            true, Arc::new(RelayProgress::with_compression(Compression::Auto)));
        state.proxy_compression_policy("alpha", "db", Compression::On);
        let mappings = items(&state, "proxies");
        assert_eq!(mappings[0]["compression"], "on");
        assert_eq!(mappings[1]["compression"], "off");
        assert_eq!(items(&state, "connections")[0]["compression"], "auto");
    }

    #[test]
    fn private_policy_follows_committed_path() {
        for direct in [false, true] {
            let state = State::default();
            let _client = state.session("provider", "a");
            let _mapping = state.private_proxy("provider", "db", ServiceKind::Ptcp, true);
            let progress = Arc::new(RelayProgress::default());
            let _flow = state.private_connection_policy("provider", "db", ServiceKind::Ptcp,
                "visitor", "127.0.0.1:5000".parse().unwrap(), Compression::On, Compression::Off,
                progress.clone(), None);
            assert_eq!(items(&state, "connections")[0]["private_path"], "pending");
            progress.set_private_direct(direct);
            let row = &items(&state, "connections")[0];
            assert_eq!(row["private_path"], if direct { "direct" } else { "relay" });
            assert_eq!(row["compression"], if direct { "off" } else { "on" });
            assert_eq!(row["compression_enabled"], !direct);
            assert_eq!(row["access_compression"], "off");
            assert_eq!(row["provider_compression"], "on");
        }
    }
}

#[cfg(test)]
mod xtcp_tests {
    use super::*;

    #[test]
    fn only_live_xtcp_mappings_have_isolated_feedback() {
        let state = State::default();
        let mapping = |kind, name| state.mapping("provider", &Arc::from("owner"), name, None, kind,
            &[], &[], None, "", &Value::Null, None, json!({}), &json!({}), "", None);
        let current = mapping(ProxyType::Xtcp, "app");
        let relay = mapping(ProxyType::Stcp, "relay");
        let snapshot = || state.snapshot(&Query { command: "proxies".into(), ..Default::default() },
                                        &json!({"mode":"frp"})).unwrap()["items"].clone();
        let idle = json!({"source":"provider","attempts":0,"successes":0,"failures":0,"last_report":null});
        let rows = snapshot();
        assert_eq!(rows[0]["xtcp_feedback"], idle);
        assert!(rows[1].get("xtcp_feedback").is_none());
        assert!(relay.xtcp_feedback().is_none());
        let stale = current.xtcp_feedback().unwrap();
        drop(current);
        assert_eq!(snapshot().as_array().unwrap().len(), 1);
        let replacement = mapping(ProxyType::Xtcp, "app");
        assert_eq!(snapshot()[1]["xtcp_feedback"], idle);
        assert_eq!(replacement.xtcp_feedback().unwrap().snapshot(), stale.snapshot());
    }
}

#[cfg(all(feature = "standalone", any(unix, windows)))]
mod ipc {
    use super::*;
    use rfrp_native::local::{self, receive, send};
    #[cfg(windows)]
    use tokio::io::AsyncReadExt;

    #[cfg(windows)]
    pub fn default_path() -> PathBuf {
        PathBuf::from(r"\\.\pipe\rfrps")
    }

    #[cfg(unix)]
    pub fn default_path() -> PathBuf {
        local::runtime_dir().join("rfrps.sock")
    }

    // Grant mutations always read the gateway's own configuration. A guarded
    // write uses a distinct operation that an older server cannot downgrade.
    #[derive(Deserialize)]
    struct Intent {
        command: String,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
    enum GrantRequest {
        ReloadGrants {},
        PreviewGrants {},
        ReloadUsers {},
        PreviewUsers {},
        ApplyUsersPreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ReloadRoutes {},
        PreviewRoutes {},
        ApplyRoutesPreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ReloadPrivate {},
        PreviewPrivate {},
        ApplyPrivatePreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ReloadPool {},
        PreviewPool {},
        ApplyPoolPreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ReloadVhost {},
        PreviewVhost {},
        ApplyVhostPreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ReloadTls { reconnect: bool },
        PreviewTls { reconnect: bool },
        ApplyTlsPreview {
            reconnect: bool,
            #[serde(rename = "previewId")]
            preview_id: String,
        },
        ApplyGrantsPreview {
            #[serde(rename = "previewId")]
            preview_id: String,
        },
    }

    const RELOAD_TIMEOUT: Duration = Duration::from_secs(12);
    const UNKNOWN_RESULT: &str =
        "grant reload result unknown. Check grantsRevision and authorizedAgents with 'rfrps info -j' before retrying";
    const NO_PREVIEW: &str = "grant preview unavailable. No changes were requested";
    const UNKNOWN_TLS: &str = "TLS reload result unknown. Check tlsRevision and last_tls_reload with 'rfrps info -j'";
    const NO_TLS_PREVIEW: &str = "TLS preview unavailable. No changes were requested";
    const UNKNOWN_VHOST: &str = "vhost reload result unknown. Check vhostTlsRevision and last_vhost_reload with 'rfrps info -j'";
    const NO_VHOST_PREVIEW: &str = "vhost preview unavailable. No changes were requested";
    const UNKNOWN_POOL: &str = "pool result unknown. Check poolRevision and last_pool_reload with 'rfrps info -j'";
    const NO_POOL_PREVIEW: &str = "pool preview unavailable. No changes were requested";

    const UNKNOWN_ROUTES: &str = "route result unknown. Check routesRevision with 'rfrps info -j'";
    const UNKNOWN_USERS: &str = "user reload result unknown. Check usersRevision with 'rfrps info -j'";
    const NO_USERS_PREVIEW: &str = "user preview unavailable. No changes were requested";
    const NO_ROUTES_PREVIEW: &str = "route preview unavailable. No changes were requested";
    const UNKNOWN_PRIVATE: &str = "private rule update result unknown. Check privateRevision with 'rfrps info -j'";
    const NO_PRIVATE_PREVIEW: &str = "private rule preview unavailable. No changes were requested";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Policy { Pool, Private, Routes, Users }

    impl Policy {
        fn name(self) -> &'static str {
            match self {
                Self::Pool => "pool",
                Self::Routes => "routes",
                Self::Users => "users",
                Self::Private => "private",
            }
        }
    }

    const IPC_RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

    fn account_ports(item: &Value) -> String {
        let mut ports = item["allow_ports"].as_array().filter(|rows| !rows.is_empty())
            .map_or_else(|| "-".to_owned(), |rows| rows.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","));
        if item["allow_ports_truncated"] == true { ports.push_str(",… (truncated)"); }
        ports
    }

    // Reject malformed IPC fields before displaying an authorization change.
    fn valid_account_ports(item: &Value) -> bool {
        let Some(ports) = item["allow_ports"].as_array() else { return false };
        let Some(truncated) = item["allow_ports_truncated"].as_bool() else { return false };
        ports.len() <= 64 && (!truncated || ports.len() == 64) && ports.iter().all(|value| {
            let Some(range) = value.as_str() else { return false };
            if range.len() > 11 || !range.bytes().all(|c| c.is_ascii_digit() || c == b'-') { return false; }
            let (start, end) = range.split_once('-').unwrap_or((range, range));
            matches!((start.parse::<u16>(), end.parse::<u16>()), (Ok(a), Ok(b)) if a != 0 && a <= b)
        })
    }

    fn validate_policy_reply(response: &Value, preview: bool, expected: Option<&str>, scope: Policy) -> Result<()> {
        let d = &response["data"];
        let marker = if preview {
            d["dryRun"] == true && d["previewId"].as_str().is_some_and(crate::cli::valid_preview_id)
                && d.get("appliedPreviewId").is_none()
        } else {
            d.get("dryRun").is_none() && d.get("previewId").is_none() && (matches!(scope, Policy::Private | Policy::Routes | Policy::Users) || d["retiredSessions"] == 0)
                && match expected {
                    Some(id) => d["appliedPreviewId"].as_str() == Some(id),
                    None => d.get("appliedPreviewId").is_none(),
                }
        };
        if scope == Policy::Users {
            ensure!(marker && response["schema_version"] == 1 && d["scope"] == "users"
                && d["revision"].is_u64() && d["changed"].is_boolean()
                && ["enabled","disabled","retiredSessions"].iter().all(|key|d[*key].is_u64())
                && d["changes"].as_array().is_some_and(|rows| rows.iter().all(|r|
                    matches!(r["action"].as_str(), Some("add" | "remove" | "rotate" | "disable" | "enable" | "update"
                        | "renewal" | "clear_renewal"))
                    && r.get("user").is_some_and(|u| u.is_null() || u.as_str().is_some_and(rfrp_native::scram::valid_name))
                    && matches!(r["method"].as_str(), Some("token" | "mtls" | "oidc" | "disabled"))
                    && valid_account_ports(r)
                    && r.get("warning").is_none_or(|w| w.as_str().is_some_and(|s| !s.chars().any(char::is_control)))
                    && r["retiredSessions"].is_u64())),
                "{}", if preview { NO_USERS_PREVIEW } else { UNKNOWN_USERS });
            return Ok(());
        }
        if scope == Policy::Routes {
            ensure!(marker && response["schema_version"] == 1 && d["scope"] == "routes"
                && d["revision"].is_u64() && d["changed"].is_boolean() && d["changesTruncated"].is_boolean()
                && ["previous","rules","added","removed","modified"].iter().all(|key|d[*key].is_u64())
                && d["changes"].as_array().is_some_and(|rows| rows.len()<=64 && rows.iter().all(|r|
                    matches!(r["action"].as_str(),Some("add"|"remove"|"modify"))
                    && r["port"].is_u64() && r["host"].is_string() && r["members"].is_array())),
                "{}", if preview { NO_ROUTES_PREVIEW } else { UNKNOWN_ROUTES });
            return Ok(());
        }
        if scope == Policy::Private {
            ensure!(marker && response["schema_version"] == 1 && d["scope"] == "private"
                && d["revision"].is_u64() && d["changed"].is_boolean() && d["changesTruncated"].is_boolean()
                && ["previous","rules","added","removed","modified","affectedConnections"].iter().all(|key|d[*key].is_u64())
                && d["changes"].as_array().is_some_and(|rows|rows.len()<=64 && rows.iter().all(|row|
                    matches!(row["action"].as_str(),Some("add"|"remove"|"modify"))
                    && matches!(row["type"].as_str(),Some("ptcp"|"pudp"|"vnet"))
                    && row["provider"].is_string() && row["service"].is_string()
                    && row["revoke"].is_array() && row["allow"].is_array())),
                "{}",if preview { NO_PRIVATE_PREVIEW } else { UNKNOWN_PRIVATE });
            return Ok(());
        }
        let valid = |v: &Value| v.as_u64().is_some_and(|n| n <= 16);
        ensure!(marker && response["schema_version"] == 1 && d["scope"] == "pool"
            && d["revision"].is_u64() && d["sessions"].is_u64() && d["affectedSessions"].is_u64()
            && d["previousTarget"].is_u64() && d["target"].is_u64()
            && valid(&d["previous"]) && valid(&d["limit"]) && d["changed"] == (d["previous"] != d["limit"]),
            "{}", if preview { NO_POOL_PREVIEW } else { UNKNOWN_POOL });
        Ok(())
    }

    fn validate_vhost_reply(response: &Value, preview: bool, expected: Option<&str>) -> Result<()> {
        let d = &response["data"];
        let digest = |v: &Value| v.as_str().is_some_and(crate::cli::valid_preview_id);
        let marker = if preview {
            d["dryRun"] == true && digest(&d["previewId"]) && d.get("appliedPreviewId").is_none()
        } else {
            d.get("dryRun").is_none() && d.get("previewId").is_none() && match expected {
                Some(id) => d["appliedPreviewId"].as_str() == Some(id),
                None => d.get("appliedPreviewId").is_none(),
            }
        };
        let valid = match d["scope"].as_str() {
            Some("vhost") => digest(&d["certificate"]["sha256"]) && digest(&d["previousSha256"]),
            Some("sites") => d["sites"].as_u64().is_some_and(|n| (1..=1024).contains(&n)
                && d["changes"].as_array().is_some_and(|rows| rows.len() <= n as usize
                    && d["changed"] == !rows.is_empty() && rows.iter().all(|row|
                        row["port"].as_u64().is_some_and(|p| (1..=65535).contains(&p))
                        && ((row["type"]=="https" && row["host"].is_string()) ||
                            (row["type"]=="tcpmux" && row["host"].is_null()))
                        && ["sha256","previousSha256","chainSha256","previousChainSha256"]
                            .iter().all(|key| digest(&row[*key]))))),
            _ => false,
        };
        ensure!(marker && response["schema_version"] == 1 && valid
                && d["revision"].is_u64() && d["changed"].is_boolean(),
                "{}", if preview { NO_VHOST_PREVIEW } else { UNKNOWN_VHOST });
        Ok(())
    }

    fn validate_tls_reply(response: &Value, preview: bool, reconnect: bool, expected: Option<&str>) -> Result<()> {
        let d = &response["data"];
        let digest = |v: &Value| v.as_str().is_some_and(crate::cli::valid_preview_id);
        let marker = if preview {
            d["dryRun"] == true && digest(&d["previewId"]) && d.get("appliedPreviewId").is_none()
        } else {
            d.get("dryRun").is_none() && d.get("previewId").is_none() && match expected {
                Some(id) => d["appliedPreviewId"].as_str() == Some(id),
                None => d.get("appliedPreviewId").is_none(),
            }
        };
        ensure!(marker && response["schema_version"] == 1 && d["revision"].is_u64() && d["reconnect"] == reconnect
            && d["changed"].is_boolean() && d["chainChanged"].is_boolean()
            && d["clientCaCount"].is_u64() && d["retiredSessions"].is_u64()
            && digest(&d["certificate"]["sha256"]) && digest(&d["previousSha256"])
            && ["addedClientCAs", "removedClientCAs"].iter().all(|k|
                d[*k].as_array().is_some_and(|ids| ids.iter().all(digest))),
            "{}", if preview { NO_TLS_PREVIEW } else { UNKNOWN_TLS });
        ensure!(["addedGatewayCAs", "removedGatewayCAs"].iter().all(|k|
            d.get(*k).is_none_or(|v| v.as_array().is_some_and(|ids| ids.iter().all(digest)))),
            "{}", if preview { NO_TLS_PREVIEW } else { UNKNOWN_TLS });
        Ok(())
    }

    fn validate_grant_reply(response: &Value, preview: bool, expected: Option<&str>) -> Result<()> {
        let data = &response["data"];
        let marker_ok = if preview {
            data.get("dryRun").and_then(Value::as_bool) == Some(true)
                && data.get("appliedPreviewId").is_none()
        } else {
            data.get("dryRun").is_none() && data.get("previewId").is_none()
                && match expected {
                    Some(id) => data["appliedPreviewId"].as_str() == Some(id),
                    None => data.get("appliedPreviewId").is_none(),
                }
        };
        ensure!(marker_ok && response["schema_version"] == 1 &&
            ["revision", "authorizedAgents", "added", "removed", "changed", "retiredSessions"]
                .iter().all(|field| data[*field].is_u64()),
            "{}", if preview { NO_PREVIEW } else { UNKNOWN_RESULT });
        if data.get("suspendedMappings").is_some() || data.get("resumedMappings").is_some() {
            ensure!(data["suspendedMappings"].is_u64() && data["resumedMappings"].is_u64(),
                    "{}", if preview { NO_PREVIEW } else { UNKNOWN_RESULT });
        }
        if preview && ["previewId", "changes", "changesTruncated"].iter().any(|k| data.get(*k).is_some()) {
            ensure!(data["previewId"].as_str().is_some_and(crate::cli::valid_preview_id)
                && data["changesTruncated"].is_boolean(), NO_PREVIEW);
            let rows = data["changes"].as_array().context(NO_PREVIEW)?;
            let mut lengths = [0u64; 3];
            for row in rows {
                let index = match row["action"].as_str() {
                    Some("added") => 0,
                    Some("removed") => 1,
                    Some("changed") => 2,
                    _ => bail!(NO_PREVIEW),
                };
                lengths[index] += 1;
                ensure!(row.get("deviceRenewal").is_none_or(Value::is_boolean), NO_PREVIEW);
                ensure!(row["name"].as_str().is_some_and(|name| !name.is_empty())
                    && row["credentialsChanged"].is_boolean() && row["retireSession"].is_boolean(),
                    NO_PREVIEW);
                for field in ["addedPorts", "removedPorts", "suspendedPorts", "resumedPorts"] {
                    if matches!(field, "suspendedPorts" | "resumedPorts") && row.get(field).is_none() {
                        continue;
                    }
                    ensure!(row[field].as_array().is_some_and(|ports| ports.iter().all(|p|
                        p.as_u64().is_some_and(|n| (1..=65535).contains(&n)))), NO_PREVIEW);
                }
            }
            for (key, seen) in ["added", "removed", "changed"].iter().zip(lengths) {
                let total = data[*key].as_u64().context(NO_PREVIEW)?;
                ensure!(seen <= total && (seen == total || data["changesTruncated"] == true), NO_PREVIEW);
            }
        }
        Ok(())
    }

    fn preview_text(data: &Value, custom_socket: bool) -> String {
        use std::fmt::Write;
        let mut out = format!(
            "Dry run only. No grants were applied or sessions disconnected.\n\
             Current revision  {}\nProjected agents  {}\nWould add         {}\nWould remove      {}\nWould change      {}\nWould disconnect  {} sessions\n",
            data["revision"], data["authorizedAgents"], data["added"], data["removed"],
            data["changed"], data["retiredSessions"],
        );
        if data["suspendedMappings"].is_u64() {
            writeln!(out, "Would suspend     {} mappings\nWould resume      {} mappings",
                     data["suspendedMappings"], data["resumedMappings"]).unwrap();
        }
        let Some(id) = data["previewId"].as_str() else {
            out.push_str("This gateway does not provide preview IDs. Protected apply is unavailable.\n");
            return out;
        };
        if let Some(rows) = data["changes"].as_array().filter(|rows| !rows.is_empty()) {
            out.push_str("\nACTION\tDEVICE\tADDED PORTS\tREMOVED PORTS\tCREDENTIALS\tDISCONNECT\n");
            for row in rows {
                // Debug-quoted names keep terminal escapes, tabs and embedded
                // quotes out of the table. All other fields are validated above.
                writeln!(out, "{}\t{:?}\t{}\t{}\t{}\t{}",
                    row["action"].as_str().unwrap_or("-"), row["name"].as_str().unwrap_or(""),
                    row["addedPorts"], row["removedPorts"],
                    if row["credentialsChanged"] == true { "changed" } else { "-" },
                    if row["retireSession"] == true { "yes" } else { "no" },
                ).unwrap();
                if let Some(ports) = row.get("suspendedPorts") {
                    writeln!(out, "  Suspend {ports}").unwrap();
                }
                if let Some(ports) = row.get("resumedPorts") {
                    writeln!(out, "  Resume {ports}").unwrap();
                }
                if let Some(deliver) = row.get("deviceRenewal") {
                    writeln!(out, "  Device renewal delivery {}", if deliver == true { "enabled" } else { "disabled" }).unwrap();
                }
            }
        }
        if data["changesTruncated"] == true {
            out.push_str("\nPreview details truncated. The ID covers all changes, including omitted devices. Review the full configuration before applying.\n");
        }
        let socket = if custom_socket {
            out.push_str("\nUse the same --admin-socket path as the preview.\n");
            " --admin-socket <PATH>"
        } else { "" };
        writeln!(out, "\nrfrps reload grants --if-preview {id}{socket}").unwrap();
        out
    }

    async fn manage(
        request: &[u8],
        state: &State,
        info: &Value,
        reloader: Option<crate::GrantReloader>,
        deadline: &mut tokio::time::Instant,
    ) -> Result<Value> {
        let intent: Intent = serde_json::from_slice(request).context("invalid management request")?;
        if matches!(intent.command.as_str(), "reload_pool" | "preview_pool" | "apply_pool_preview"
            | "reload_users" | "preview_users" | "apply_users_preview"
            | "reload_routes" | "preview_routes" | "apply_routes_preview"
            | "reload_private" | "preview_private" | "apply_private_preview") {
            let action = serde_json::from_slice::<GrantRequest>(request)
                .map_err(|_| anyhow::anyhow!("policy reload takes no filters or payload"))?;
            let (scope, preview, expected) = match action {
                GrantRequest::ApplyUsersPreview { preview_id } => (Policy::Users, false, Some(preview_id)),
                GrantRequest::PreviewUsers {} => (Policy::Users, true, None),
                GrantRequest::ReloadUsers {} => (Policy::Users, false, None),
                GrantRequest::ApplyPoolPreview { preview_id } => (Policy::Pool, false, Some(preview_id)),
                GrantRequest::PreviewPool {} => (Policy::Pool, true, None),
                GrantRequest::ReloadPool {} => (Policy::Pool, false, None),
                GrantRequest::ApplyRoutesPreview { preview_id } => (Policy::Routes, false, Some(preview_id)),
                GrantRequest::ApplyPrivatePreview { preview_id } => (Policy::Private, false, Some(preview_id)),
                GrantRequest::PreviewRoutes {} => (Policy::Routes, true, None),
                GrantRequest::PreviewPrivate {} => (Policy::Private, true, None),
                GrantRequest::ReloadRoutes {} => (Policy::Routes, false, None),
                GrantRequest::ReloadPrivate {} => (Policy::Private, false, None),
                _ => bail!("invalid policy reload request"),
            };
            let name = scope.name();
            ensure!(expected.as_deref().is_none_or(crate::cli::valid_preview_id), "invalid {name} preview ID");
            let native = reloader.filter(|_| info["mode"] == "native")
                .with_context(||format!("reload {name} requires native mode"))?;
            *deadline += RELOAD_TIMEOUT;
            let (event, unknown) = match scope {
                Policy::Users => ("users_reload", if preview { NO_USERS_PREVIEW } else { UNKNOWN_USERS }),
                Policy::Pool => ("pool_reload", if preview { NO_POOL_PREVIEW } else { UNKNOWN_POOL }),
                Policy::Routes => ("routes_reload", if preview { NO_ROUTES_PREVIEW } else { UNKNOWN_ROUTES }),
                Policy::Private => ("private_reload", if preview { NO_PRIVATE_PREVIEW } else { UNKNOWN_PRIVATE }),
            };
            let state = state.clone();
            let task = tokio::spawn(async move {
                let expected = expected.as_deref();
                let result = match scope {
                    Policy::Users => native.grants.reload_users(preview, expected).await,
                    Policy::Pool => native.grants.reload_pool(preview, expected).await,
                    Policy::Routes => native.grants.reload_routes(preview, expected).await,
                    Policy::Private => native.grants.reload_private(preview, expected).await,
                };
                if !preview {
                    if scope == Policy::Routes && result.as_ref().is_ok_and(|d| d["changed"]==true) {
                        state.refresh_routes();
                    }
                    native.reload_event(event, &result);
                    match &result {
                        Ok(d) if scope==Policy::Users => native.log.info(format_args!("native users revision={} enabled={} disabled={} retired={}",
                            d["revision"],d["enabled"],d["disabled"],d["retiredSessions"])),
                        Ok(d) if scope==Policy::Pool => native.log.info(format_args!("native pool revision={} limit={} sessions={}",
                            d["revision"],d["limit"],d["sessions"])),
                        Ok(d) if scope==Policy::Routes => native.log.info(format_args!("native routes revision={} rules={} changed={}",
                            d["revision"],d["rules"],d["changed"])),
                        Ok(d) => native.log.info(format_args!("native private revision={} rules={} affected={}",
                            d["revision"],d["rules"],d["affectedConnections"])),
                        Err(_) => native.log.warn(format_args!("native {name} reload rejected or incomplete")),
                    }
                }
                result
            });
            return tokio::time::timeout(RELOAD_TIMEOUT, task).await.context(unknown)?.context(unknown)?;
        }
        if matches!(intent.command.as_str(), "reload_vhost" | "preview_vhost" | "apply_vhost_preview") {
            let action = serde_json::from_slice::<GrantRequest>(request)
                .map_err(|_| anyhow::anyhow!("reload vhost takes no filters or payload"))?;
            let (preview, expected) = match action {
                GrantRequest::ApplyVhostPreview { preview_id } => {
                    ensure!(crate::cli::valid_preview_id(&preview_id), "invalid vhost preview ID");
                    (false, Some(preview_id))
                }
                GrantRequest::PreviewVhost {} => (true, None),
                GrantRequest::ReloadVhost {} => (false, None),
                _ => bail!("invalid vhost request"),
            };
            *deadline += RELOAD_TIMEOUT;
            let task = if info["mode"] == "native" {
                let sites = state.sites.clone().context(
                    "reload vhost requires a native HTTPS or TCPMUX route with cert_file and key_file at startup")?;
                tokio::spawn(async move {
                    let result = if preview { sites.preview().await }
                        else if let Some(id) = expected { sites.apply(&id).await }
                        else { sites.reload().await };
                    if !preview {
                        if let Some(handler) = reloader { handler.reload_event("vhost_reload", &result); }
                    }
                    result
                })
            } else {
                let listener = state.certificates.vhost.clone()
                    .context("reload vhost requires rfrpVhostTLS at frp gateway startup")?;
                tokio::spawn(listener.rotate(preview, expected))
            };
            let unknown = if preview { NO_VHOST_PREVIEW } else { UNKNOWN_VHOST };
            return tokio::time::timeout(RELOAD_TIMEOUT, task).await.context(unknown)?.context(unknown)?;
        }
        let tls = matches!(intent.command.as_str(), "reload_tls" | "preview_tls" | "apply_tls_preview");
        if tls || matches!(intent.command.as_str(), "reload_grants" | "preview_grants" | "apply_grants_preview") {
            let action = serde_json::from_slice::<GrantRequest>(request)
                .map_err(|_| anyhow::anyhow!("reload {} takes no filters or payload", if tls { "tls" } else { "grants" }))?;
            let reconnect = match &action {
                GrantRequest::ReloadTls { reconnect } | GrantRequest::PreviewTls { reconnect }
                | GrantRequest::ApplyTlsPreview { reconnect, .. } => *reconnect,
                _ => false,
            };
            let expected = match &action {
                GrantRequest::ApplyGrantsPreview { preview_id } | GrantRequest::ApplyTlsPreview { preview_id, .. } => {
                    ensure!(crate::cli::valid_preview_id(preview_id), "invalid {} preview ID", if tls { "TLS" } else { "grant" });
                    Some(preview_id.clone())
                }
                _ => None,
            };
            if tls && info["mode"] == "frp" {
                let rotation = state.tls_rotation.clone().context(
                    "reload tls requires native mode or rfrpGatewayCAFile at frp gateway startup")?;
                ensure!(!reconnect, "--reconnect is only available on native gateways");
                *deadline += RELOAD_TIMEOUT;
                let preview = matches!(action, GrantRequest::PreviewTls { .. });
                let task = tokio::spawn(rotation.rotate(preview, expected));
                let unknown = if preview { NO_TLS_PREVIEW } else { UNKNOWN_TLS };
                return tokio::time::timeout(RELOAD_TIMEOUT, task).await.context(unknown)?.context(unknown)?;
            }
            let reloader = reloader.filter(|_| info["mode"] == "native")
                .context(if tls { "reload tls requires native mode" } else { "reload grants requires native mode" })?;
            *deadline += RELOAD_TIMEOUT;
            if matches!(action, GrantRequest::PreviewTls { .. }) {
                return tokio::time::timeout(RELOAD_TIMEOUT, reloader.grants.preview_tls(reconnect))
                    .await.context(NO_TLS_PREVIEW)?;
            }
            if matches!(action, GrantRequest::PreviewGrants {}) {
                return tokio::time::timeout(RELOAD_TIMEOUT, reloader.preview())
                    .await.context(NO_PREVIEW)?;
            }
            // The update owns its validation and retirement deadlines. Losing
            // the IPC connection cannot cancel a commit or interrupt cleanup.
            let task = tokio::spawn(async move {
                if tls { return reloader.reload_tls(reconnect, expected.as_deref()).await; }
                match expected {
                    Some(id) => reloader.apply_preview(&id).await,
                    None => reloader.reload().await,
                }
            });
            let unknown = if tls { UNKNOWN_TLS } else { UNKNOWN_RESULT };
            return tokio::time::timeout(RELOAD_TIMEOUT, task).await.context(unknown)?.context(unknown)?;
        }

        let q: Query = serde_json::from_slice(request)?;
        if q.command == "users" {
            q.validate()?;
            let mut data = reloader.filter(|_| info["mode"] == "native")
                .and_then(|r| r.grants.users()).context("users requires native account authentication")?;
            if let Some(name) = &q.user {
                data["items"].as_array_mut().context("missing account list")?
                    .retain(|row| row["user"].as_str().unwrap_or_default() == name);
            }
            return Ok(data);
        }
        let mut data = state.snapshot(&q, info)?;
        if let Some(reloader) = reloader {
            if q.command == "info" {
                let (revision, count, last) = reloader.grants.reload_status();
                data["config"]["grantsRevision"] = revision.into();
                let (routes_revision, shared) = reloader.grants.route_summary();
                data["config"]["routesRevision"] = routes_revision.into();
                data["config"]["sharedRoutes"] = shared.into();
                if let Some((revision, enabled, blocked)) = reloader.grants.user_summary() {
                    data["config"]["usersRevision"] = revision.into();
                    data["config"]["usersEnabled"] = enabled.into();
                    data["config"]["usersDisabled"] = blocked.into();
                }
                let (policy, rules) = reloader.grants.private_summary();
                data["config"]["privateRevision"] = policy.into();
                data["config"]["privateRules"] = rules.into();
                data["config"]["authorizedAgents"] = count.into();
                data["last_grants_reload"] = last;
                let pool = reloader.grants.pool_status();
                data["config"]["poolCount"] = pool["limit"].clone();
                data["config"]["poolRevision"] = pool["revision"].clone();
                data["pool_reload"] = json!({"eligibleSessions":pool["eligibleSessions"], "sessions":pool["sessions"]});
                data["last_pool_reload"] = pool["lastReload"].clone();
                if let Some(tls) = reloader.grants.tls_status() {
                    // Revision and leaf must come from the same generation.
                    data["config"]["tlsRevision"] = tls["revision"].clone();
                    data["config"]["clientCaCount"] = tls["clientCaCount"].clone();
                    data["certificates"]["transport"] = tls["certificate"].clone();
                    data["last_tls_reload"] = tls["lastReload"].clone();
                    data["tls_renewal"] = tls["renewal"].clone();
                }
            }
        }
        // Only sample on the gateway IPC task. An embedded observer
        // may run on a completely different executor.
        if matches!(q.command.as_str(), "status" | "info") {
            let status = if q.command == "status" { &mut data } else { &mut data["status"] };
            if let Some(runtime) = rfrp_native::metrics::RuntimeSnapshot::current() {
                status["tokio"] = json!(runtime);
            }
            status["registry_lock"] = state.inner.snapshot();
        }
        Ok(data)
    }

    pub async fn serve(
        path: &Path,
        state: State,
        info: Value,
        reloader: Option<crate::GrantReloader>,
    ) -> Result<()> {
        serve_bound(local::Listener::bind(path).await?, state, info, reloader).await
    }

    pub async fn serve_bound(mut listener: local::Listener, state: State, info: Value,
        reloader: Option<crate::GrantReloader>) -> Result<()> {
        let state_info = Arc::new(info);
        let slots = Arc::new(tokio::sync::Semaphore::new(16));
        loop {
            let permit = slots.clone().acquire_owned().await?;
            let mut stream = listener.accept().await?;
            let state = state.clone();
            let info = state_info.clone();
            let reloader = reloader.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let mut deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                // A metadata filter can include a value from a 10 KiB frp v1 frame.
                let Ok(Ok(request)) = tokio::time::timeout_at(deadline, receive(&mut stream, 16 * 1024)).await
                    else { return };
                let result = manage(&request, &state, &info, reloader, &mut deadline).await;
                let _ = tokio::time::timeout_at(deadline, async {
                    let response = match result {
                        Ok(data) => json!({"schema_version":1,"data":data}),
                        Err(e) => json!({"error":e.to_string()}),
                    };
                    send(&mut stream, &serde_json::to_vec(&response)?).await?;
                    // Keep a Windows pipe instance open until the client consumes
                    // the reply and closes its end, within the same deadline.
                    #[cfg(windows)]
                    let _ = stream.read(&mut [0]).await;
                    Ok::<_, anyhow::Error>(())
                })
                .await;
            });
        }
    }

    pub async fn query(args: &[String]) -> Result<()> {
        let mut args = args.iter();
        let command = args.next().context("missing query")?.as_str();
        // Each table projects the same session records and shares their cursor.
        let show_pool = command == "pools";
        let mut pool_details = false;
        let client_list = command == "clients";
        let mut show_waits = false;
        let mut show_backend = false;
        let mut show_encoded = false;
        let show_transport = command == "transports";
        let show_quota = command == "quotas";
        let show_udp = command == "datagrams";
        let command = if show_pool || show_transport || show_quota { "clients" }
            else if show_udp { "proxies" } else { command };
        let mut q = Query {
            command: command.to_owned(),
            proxy_type: show_udp.then(|| "udp".to_owned()),
            ..Default::default()
        };
        let mut path = default_path();
        let mut json_output = false;
        let mut proxy_operand_seen = false;
        let mut cursor_seen = false;
        let mut all_clients = false;
        let tls = matches!(command, "preview_tls" | "apply_tls_preview" | "reload_tls");
        let vhost = matches!(command, "reload_vhost" | "preview_vhost" | "apply_vhost_preview");
        let pool = matches!(command, "preview_pool" | "apply_pool_preview" | "reload_pool");
        let routes = matches!(command, "preview_routes" | "apply_routes_preview" | "reload_routes");
        let users = matches!(command, "preview_users" | "apply_users_preview" | "reload_users");
        let private = matches!(command, "preview_private" | "apply_private_preview" | "reload_private");
        let preview = matches!(command, "preview_grants" | "preview_users" | "preview_tls" | "preview_vhost" | "preview_routes" | "preview_private" | "preview_pool");
        let expected = if matches!(command, "apply_grants_preview" | "apply_users_preview" | "apply_tls_preview" | "apply_vhost_preview" | "apply_routes_preview" | "apply_private_preview" | "apply_pool_preview") {
            Some(args.next().map(String::as_str).filter(|s| crate::cli::valid_preview_id(s))
                .context(if users { "invalid user preview ID" } else if routes { "invalid route preview ID" } else if private { "invalid private preview ID" } else if pool { "invalid pool preview ID" } else if vhost { "invalid vhost preview ID" }
                         else if tls { "invalid TLS preview ID" } else { "invalid grant preview ID" })?)
        } else { None };
        let reload = users || routes || private || pool || vhost || tls || command == "reload_grants" || preview || expected.is_some();
        let failure = match (tls, preview) {
            (_, true) if users => NO_USERS_PREVIEW,
            (_, false) if users => UNKNOWN_USERS,
            (_, true) if routes => NO_ROUTES_PREVIEW,
            (_, true) if private => NO_PRIVATE_PREVIEW,
            (_, false) if routes => UNKNOWN_ROUTES,
            (_, false) if private => UNKNOWN_PRIVATE,
            (_, true) if pool => NO_POOL_PREVIEW,
            (_, false) if pool => UNKNOWN_POOL,
            (_, true) if vhost => NO_VHOST_PREVIEW,
            (_, false) if vhost => UNKNOWN_VHOST,
            (true, true) => NO_TLS_PREVIEW,
            (true, false) => UNKNOWN_TLS,
            (false, true) => NO_PREVIEW,
            (false, false) => UNKNOWN_RESULT,
        };
        let mut socket_seen = false;
        let mut reconnect = false;
        while let Some(arg) = args.next() {
            if reload {
                match arg.as_str() {
                    "--reconnect" if tls => {
                        ensure!(!reconnect, "duplicate --reconnect");
                        reconnect = true;
                        continue;
                    }
                    "--json" | "-j" | "--output" | "-o" => ensure!(!json_output, "duplicate output format"),
                    "--admin-socket" => ensure!(!socket_seen, "duplicate --admin-socket"),
                    _ if tls => bail!("unexpected reload tls option. Try 'rfrps help reload tls'"),
                    _ if vhost => bail!("unexpected reload vhost option. Try 'rfrps help reload vhost'"),
                    _ if users => bail!("unexpected user reload option. Try 'rfrps help reload users'"),
                    _ if routes => bail!("unexpected routes reload option. Try 'rfrps help reload routes'"),
                    _ if private => bail!("unexpected private reload option. Try 'rfrps help reload private'"),
                    _ if pool => bail!("unexpected reload pool option. Try 'rfrps help reload pool'"),
                    _ => bail!("unexpected reload grants option. Try 'rfrps help reload grants'"),
                }
            }
            match arg.as_str() {
                "--json" | "-j" => json_output = true,
                "-e" | "--encoded" if matches!(command, "proxies" | "connections") => {
                    ensure!(!show_encoded, "duplicate --encoded");
                    show_encoded = true;
                }
                "-b" | "--backend" if matches!(command, "proxies" | "connections") => {
                    ensure!(!show_backend, "duplicate --backend");
                    show_backend = true;
                }
                "--comp" | "--compression" if client_list || (!show_udp && matches!(command, "proxies" | "connections")) => {
                    ensure!(!q.native_compression, "duplicate --comp");
                    q.native_compression = true;
                }
                "-w" | "--wait" if show_pool => {
                    ensure!(!pool_details, "choose either --details or --wait");
                    ensure!(!show_waits, "duplicate --wait");
                    show_waits = true;
                }
                "-d" | "--details" if show_pool => {
                    ensure!(!show_waits, "choose either --details or --wait");
                    ensure!(!pool_details, "duplicate --details");
                    pool_details = true;
                }
                "-w" | "--withdrawn" => {
                    ensure!(!q.withdrawn, "duplicate --withdrawn");
                    q.withdrawn = true;
                }
                "--clients" if command == "certificates" => {
                    ensure!(!all_clients, "duplicate --clients");
                    all_clients = true;
                }
                value if command == "certificates" && (value == "--expires-in" || value.starts_with("--expires-in=")) => {
                    ensure!(q.expires_in.is_none(), "duplicate --expires-in");
                    let days = value.strip_prefix("--expires-in=").or_else(|| args.next().map(String::as_str));
                    q.expires_in = Some(days.filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|v| v.parse().ok()).context("--expires-in requires a nonnegative number of days")?);
                }
                "--output" | "-o" => {
                    ensure!(args.next().context("missing output format (json)")? == "json",
                        "unsupported output format (expected json)");
                    json_output = true;
                }
                "--admin-socket" => {
                    socket_seen = true;
                    path = args.next().filter(|s| !reload || (!s.is_empty() && !s.starts_with('-')))
                        .context("missing socket path")?.into();
                }
                value if matches!(value, "-T" | "--transport") || value.starts_with("--transport=") => {
                    ensure!(q.transport.is_none(), "duplicate --transport");
                    let protocol = value.strip_prefix("--transport=")
                        .or_else(|| args.next().filter(|s| !s.starts_with('-')).map(String::as_str))
                        .context("--transport requires a protocol")?;
                    q.transport = Some(protocol.to_owned());
                }
                value if matches!(value, "-t" | "--type") || value.starts_with("--type=") => {
                    ensure!(q.proxy_type.is_none(), "duplicate --type");
                    let ty = match value.strip_prefix("--type=") {
                        Some(ty) => ty,
                        None => args.next().filter(|s| !s.starts_with('-')).context("--type requires a proxy type")?,
                    };
                    q.proxy_type = Some(ty.to_owned());
                }
                value if matches!(value, "-u" | "--user") || value.starts_with("--user=") => {
                    ensure!(q.user.is_none(), "duplicate --user");
                    let user = value.strip_prefix("--user=").or_else(|| args.next()
                        .filter(|s| !s.starts_with('-')).map(String::as_str))
                        .context("--user requires a user name")?;
                    q.user = Some(user.to_owned());
                }
                value if value == "--client" || value.starts_with("--client=") => {
                    ensure!(q.client.is_none(), "duplicate client ID");
                    let id = match value.strip_prefix("--client=") {
                        Some(id) => id,
                        None => args.next().filter(|s| !s.starts_with('-'))
                            .context("--client requires a client ID")?.as_str(),
                    };
                    q.client = Some(id.to_owned());
                }
                value if matches!(value, "--name" | "-n") || value.starts_with("--name=") => {
                    ensure!(q.name.is_none(), "duplicate name");
                    let name = match value.strip_prefix("--name=") {
                        Some(name) => name,
                        None => args.next().filter(|s| !s.starts_with('-'))
                            .context("--name requires a proxy name")?.as_str(),
                    };
                    q.name = Some(name.to_owned());
                }
                value if command == "plugins" && (value == "--op" || value.starts_with("--op=")) => {
                    ensure!(q.operation.is_none(), "duplicate --op");
                    let value = value.strip_prefix("--op=").or_else(|| args.next().map(String::as_str))
                        .context("missing plugin operation")?;
                    let op = crate::plugins::OPERATIONS.iter().find(|op| op.eq_ignore_ascii_case(value))
                        .context("unknown plugin operation. Try 'rfrps help plugins'")?;
                    q.operation = Some((*op).into());
                }
                value if command == "plugins" && !value.starts_with('-') => {
                    ensure!(q.name.is_none(), "duplicate plugin name");
                    q.name = Some(value.into());
                }
                value if matches!(value, "--local-name" | "-l") || value.starts_with("--local-name=") => {
                    ensure!(q.local_name.is_none(), "duplicate --local-name");
                    let name = value.strip_prefix("--local-name=").or_else(|| args.next()
                        .filter(|s| !s.starts_with('-')).map(String::as_str))
                        .context("--local-name requires a name")?;
                    q.local_name = Some(name.to_owned());
                }
                value if matches!(value, "--port" | "-p") || value.starts_with("--port=") => {
                    ensure!(q.port.is_none(), "duplicate proxy port");
                    let raw = value.strip_prefix("--port=").or_else(|| args.next().map(String::as_str))
                        .context("missing port")?;
                    q.port = Some(raw.parse().context("port outside 0-65535")?);
                }
                "--proxy" if q.proxy.is_none() => {
                    q.proxy = Some(args.next().context("missing proxy")?.clone())
                }
                value if matches!(value, "-L" | "--login") || value.starts_with("--login=") => {
                    ensure!(q.login_id.is_none(), "duplicate --login");
                    let raw = value.strip_prefix("--login=").or_else(|| args.next().map(String::as_str));
                    q.login_id = Some(raw.filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|v| v.parse::<u64>().ok()).context("--login requires a positive integer ID")?);
                }
                value if matches!(value, "-M" | "--mapping") || value.starts_with("--mapping=") => {
                    ensure!(q.mapping_id.is_none(), "duplicate --mapping");
                    let raw = value.strip_prefix("--mapping=").or_else(|| args.next().map(String::as_str));
                    q.mapping_id = Some(raw.filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|v| v.parse::<u64>().ok()).context("--mapping requires a positive integer ID")?);
                }
                value if matches!(value, "--session" | "-s") || value.starts_with("--session=") => {
                    ensure!(q.session.is_none(), "duplicate --session");
                    let id = match value.strip_prefix("--session=") {
                        Some(id) => id,
                        None => args.next().filter(|s| !s.starts_with('-'))
                            .context("--session requires a session ID")?.as_str(),
                    };
                    q.session = Some(id.to_owned());
                }
                "--snapshot" => {
                    ensure!(!q.snapshot, "duplicate --snapshot");
                    q.snapshot = true;
                }
                value if value == "--cursor" || value.starts_with("--cursor=") => {
                    ensure!(q.cursor.is_none(), "duplicate --cursor");
                    let cursor = value.strip_prefix("--cursor=").or_else(|| args.next().map(String::as_str))
                        .context("missing cursor")?;
                    ensure!(super::live::valid_cursor(cursor), "invalid cursor");
                    q.cursor = Some(cursor.into());
                }
                "--after" => {
                    ensure!(!cursor_seen, "duplicate --after");
                    cursor_seen = true;
                    q.after = args.next().context("missing cursor")?.parse()?;
                }
                value if matches!(value.split('=').next(), Some("--meta" | "-m" | "--annotation" | "-a")) => {
                    let (option, filters) = if value.starts_with("--meta") || value.starts_with("-m") {
                        ("--meta", &mut q.meta)
                    } else {
                        ("--annotation", &mut q.annotation)
                    };
                    let selector = match value.split_once('=').map(|(_, selector)| selector) {
                        Some(selector) => selector,
                        None => args.next().filter(|s| !s.starts_with('-')).with_context(|| format!("{option} requires KEY=VALUE"))?,
                    };
                    let (key, value) = selector.split_once('=').with_context(|| format!("{option} requires KEY=VALUE"))?;
                    ensure!(filters.insert(key.to_owned(), value.to_owned()).is_none(), "duplicate {option} key");
                }
                "--domain" if q.domain.is_none() => {
                    q.domain = Some(crate::vhost::domain_pattern(args.next().context("missing domain")?)?);
                }
                "--group" if q.group.is_none() => {
                    q.group = Some(args.next().context("missing group name")?.clone());
                }
                value if command == "users" && !value.starts_with('-') => {
                    ensure!(q.user.is_none(), "duplicate account");
                    q.user = Some(value.to_owned());
                }
                value if !value.starts_with('-') && matches!(command, "clients" | "registrations" | "ssh-keys" | "certificates" | "heartbeats" | "keepalives" | "events") => {
                    ensure!(q.client.is_none(), "duplicate client ID");
                    q.client = Some(value.to_owned());
                }
                value if !value.starts_with('-') && command == "proxies" => {
                    ensure!(!proxy_operand_seen, "expected one positional proxy name or port");
                    proxy_operand_seen = true;
                    let digits = value.strip_prefix('+').unwrap_or(value);
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        ensure!(q.port.is_none(), "duplicate proxy port");
                        q.port = Some(value.parse().context("port outside 0-65535; use --name for a numeric proxy name")?);
                    } else {
                        ensure!(q.name.is_none(), "duplicate proxy name");
                        q.name = Some(value.to_owned());
                    }
                }
                value
                    if !value.starts_with('-') && command == "connections" && q.proxy.is_none() =>
                {
                    q.proxy = Some(value.to_owned());
                }
                _ => bail!("unknown query option {arg}"),
            }
        }
        // client NAME --comp is a filtered mapping list, including mapping cursors.
        let command = if client_list && q.native_compression {
            ensure!(q.transport.is_none(), "--comp lists mappings and cannot filter by client transport");
            q.command = "proxies".to_owned();
            "proxies"
        } else { command };
        ensure!(!(cursor_seen && (q.snapshot || q.cursor.is_some())),
                "--after cannot be combined with --snapshot or --cursor");
        if command == "certificates" {
            ensure!(!(all_clients && q.client.is_some()), "--clients cannot be combined with a client ID");
            if all_clients || q.client.is_some() || q.expires_in.is_some() || q.transport.is_some() || q.user.is_some() {
                q.command = "client-certificates".to_owned();
            } else {
                ensure!(!cursor_seen, "--after requires a list");
            }
        }
        let request = if reload {
            let action = match expected {
                Some(id) if users => GrantRequest::ApplyUsersPreview { preview_id: id.to_owned() },
                None if users && preview => GrantRequest::PreviewUsers {},
                None if users => GrantRequest::ReloadUsers {},
                Some(id) if routes => GrantRequest::ApplyRoutesPreview { preview_id: id.to_owned() },
                Some(id) if private => GrantRequest::ApplyPrivatePreview { preview_id: id.to_owned() },
                None if routes && preview => GrantRequest::PreviewRoutes {},
                None if private && preview => GrantRequest::PreviewPrivate {},
                None if routes => GrantRequest::ReloadRoutes {},
                None if private => GrantRequest::ReloadPrivate {},
                Some(id) if pool => GrantRequest::ApplyPoolPreview { preview_id: id.to_owned() },
                None if pool && preview => GrantRequest::PreviewPool {},
                None if pool => GrantRequest::ReloadPool {},
                Some(id) if vhost => GrantRequest::ApplyVhostPreview { preview_id: id.to_owned() },
                None if vhost && preview => GrantRequest::PreviewVhost {},
                None if vhost => GrantRequest::ReloadVhost {},
                Some(id) if tls => GrantRequest::ApplyTlsPreview { preview_id: id.to_owned(), reconnect },
                None if tls && preview => GrantRequest::PreviewTls { reconnect },
                None if tls => GrantRequest::ReloadTls { reconnect },
                Some(id) => GrantRequest::ApplyGrantsPreview { preview_id: id.to_owned() },
                None if preview => GrantRequest::PreviewGrants {},
                None => GrantRequest::ReloadGrants {},
            };
            serde_json::to_vec(&action)?
        } else {
            q.validate()?;
            serde_json::to_vec(&q)?
        };
        let deadline = Duration::from_secs(if reload { 15 } else { 4 });
        let response = tokio::time::timeout(deadline, async {
            let mut stream = local::connect(&path).await?;
            let result: Result<Value> = async {
                send(&mut stream, &request).await?;
                Ok(serde_json::from_slice(&receive(&mut stream, IPC_RESPONSE_LIMIT).await?)?)
            }.await;
            if reload { result.context(failure) } else { result }
        }).await;
        let response = if reload { response.context(failure)?? } else { response?? };
        if let Some(error) = response["error"].as_str() {
            bail!("{error}");
        }
        if let ("connections", Some(port)) = (command, q.port) {
            ensure!(response["data"]["items"].as_array().is_some_and(|rows|
                rows.iter().all(|row| row["port"].as_u64() == Some(port.into()))),
                "gateway did not apply the connection port filter");
        }
        if q.snapshot || q.cursor.is_some() {
            let page = &response["data"];
            ensure!(page["instance_id"].is_string() && page["revision"].is_u64()
                    && page["sampled_at_unix_ms"].is_u64()
                    && page.get("next_cursor").is_some_and(|v| v.is_null()
                        || v.as_str().is_some_and(super::live::valid_cursor)),
                    "gateway does not support guarded pagination");
        }
        if show_udp {
            ensure!(response["data"]["items"].as_array().is_some_and(|rows| rows.iter().all(|row|
                row["type"] == "udp" && row["udp"]["dropped_packets"].is_u64())),
                "gateway does not report UDP source usage");
        }
        if pool_details {
            ensure!(response["data"]["items"].as_array().is_some_and(|rows| rows.iter().all(|row|
                row["transport_protocol"] == "ssh" || row["pool_policy"]["limit"].is_u64())),
                "gateway does not report pool policy");
        }
        if show_waits {
            let page = &response["data"];
            ensure!(page.get("port_limit").is_some() || page["native_session_limit"].is_u64(),
                "gateway does not report work wait counters");
            ensure!(page["items"].as_array().is_some_and(|rows| rows.iter().all(|row|
                row["transport_protocol"] == "ssh" || row["pending_work_requests"].is_u64())),
                "gateway does not report work wait counters");
        }
        if show_quota {
            let page = &response["data"];
            if page["native_session_limit"].is_u64() {
                ensure!(page["native_sessions_used"].is_u64() && page["service_limit"].is_u64()
                    && page["items"].as_array().is_some_and(|rows| rows.iter().all(|r|
                        r["transport_protocol"] == "ssh" || r["registered_services"].is_u64())),
                    "gateway does not report native session usage");
            } else {
                ensure!(page["proxy_limit"].is_u64() && page["gateway_proxy_limit"].is_u64()
                    && page["gateway_proxies_used"].is_u64()
                    && page["items"].as_array().is_some_and(|rows| rows.iter().all(|r| r["proxies_used"].is_u64())),
                    "gateway does not report proxy quotas");
            }
        }
        if show_transport {
            ensure!(response["data"]["items"].as_array().is_some_and(|rows|
                rows.iter().all(|row| row["transport_protocol"].is_string())),
                "gateway does not report control transports");
        }
        if pool || private || routes || users {
            let scope = if users { Policy::Users } else if routes { Policy::Routes } else if private { Policy::Private } else { Policy::Pool };
            validate_policy_reply(&response, preview, expected, scope)?;
        } else if vhost {
            validate_vhost_reply(&response, preview, expected)?;
        } else if tls {
            validate_tls_reply(&response, preview, reconnect, expected)?;
        } else if reload {
            validate_grant_reply(&response, preview, expected)?;
            if preview && json_output && response["data"].get("previewId").is_none() {
                eprintln!("This gateway does not provide preview IDs. Protected apply is unavailable.");
            }
        }
        if json_output {
            println!("{}", response);
        } else if users {
            let d=&response["data"];
            if preview { println!("Preview only. Accounts and sessions are unchanged."); }
            println!("Revision            {}\nEnabled / disabled  {} / {}\nSessions to close   {}",
                d["revision"],d["enabled"],d["disabled"],d["retiredSessions"]);
            println!("Suspend / resume    {} / {} mappings", d["suspendedMappings"], d["resumedMappings"]);
            if d["globalPortsChanged"] == true { println!("Global port permissions changed."); }
            for row in d["changes"].as_array().unwrap() {
                println!("{}  {}  method={}  ports={}  disconnect={}",row["action"].as_str().unwrap(),
                    row["user"].as_str().unwrap_or("global access"),row["method"].as_str().unwrap(),
                    account_ports(row),row["retiredSessions"]);
                if let Some(warning) = row["warning"].as_str() { println!("  Warning: {warning}"); }
            }
            if preview {
                let socket=if socket_seen {" --admin-socket <PATH>"} else {""};
                println!("rfrps reload users --if-preview {}{socket}",d["previewId"].as_str().unwrap());
            }
        } else if routes {
            let d = &response["data"];
            if preview { println!("Preview only. Shared routes are unchanged."); }
            println!("Revision              {}\nRoutes                {} -> {}\nAdd / remove / modify {} / {} / {}",
                d["revision"],d["previous"],d["rules"],d["added"],d["removed"],d["modified"]);
            for row in d["changes"].as_array().unwrap() {
                let selector = if row["connectPort"].is_null() { &row["path"] } else { &row["connectPort"] };
                println!("{} {} port={} host={} match={}",
                    row["action"].as_str().unwrap(),row["type"],row["port"],row["host"],selector,
                );
                let details = |label:&str, v:&Value| println!("  {label} balance={} members={} health={} probe={} auth={}",
                    v["balance"],v["members"],v["health"],v["healthPath"],v["authentication"]);
                if let Some(old)=row.get("previous") { details("Before",old); }
                details(if row["action"]=="remove" { "Remove" } else { "After" },row);
                if row["authenticationChanged"]==true { println!("  Authentication changed"); }
            }
            if d["changesTruncated"]==true { println!("Only the first 64 changes are shown. Review the full file before applying."); }
            if preview {
                let socket = if socket_seen { " --admin-socket <PATH>" } else { "" };
                println!("rfrps reload routes --if-preview {}{socket}",d["previewId"].as_str().unwrap());
            }
        } else if private {
            let d = &response["data"];
            if preview { println!("Preview only. Private access is unchanged."); }
            println!("Revision              {}\nRules                 {} -> {}\nAdd / remove / modify {} / {} / {}\nAffected connections  {}",
                d["revision"], d["previous"], d["rules"], d["added"], d["removed"], d["modified"], d["affectedConnections"]);
            for row in d["changes"].as_array().unwrap() {
                println!("{} {} {} / {}  allow={} revoke={} direct={} -> {}",
                    row["action"].as_str().unwrap(),row["type"].as_str().unwrap(),row["provider"],row["service"],
                    row["allow"],row["revoke"],row["previousDirect"],row["direct"]);
            }
            if d["changesTruncated"] == true { println!("Only the first 64 changes are shown. Review the full file before applying."); }
            if preview {
                let socket = if socket_seen { " --admin-socket <PATH>" } else { "" };
                println!("rfrps reload private --if-preview {}{socket}", d["previewId"].as_str().unwrap());
            }
        } else if pool {
            let d = &response["data"];
            if preview { println!("Preview only. Gateway pool limit is unchanged."); }
            println!("Pool limit        {} -> {}\nTotal target      {} -> {}\nRevision          {}\nAffected sessions {} of {}",
                     d["previous"], d["limit"], d["previousTarget"], d["target"], d["revision"], d["affectedSessions"], d["sessions"]);
            if preview {
                let socket = if socket_seen { " --admin-socket <PATH>" } else { "" };
                println!("rfrps reload pool --if-preview {}{socket}", d["previewId"].as_str().unwrap());
            }
        } else if vhost {
            let d = &response["data"];
            if preview { println!("Preview only. Visitor TLS credentials are unchanged."); }
            println!("Vhost revision    {}\nChanged           {}", d["revision"], d["changed"]);
            if d["scope"] == "sites" {
                println!("Configured sites  {}", d["sites"]);
                for row in d["changes"].as_array().unwrap() {
                    println!("{}:{}\n  Previous SHA-256  {}\n  Visitor SHA-256   {}",
                        row["host"].as_str().unwrap_or("TCPMUX").escape_debug(), row["port"],
                        row["previousSha256"].as_str().unwrap(),row["sha256"].as_str().unwrap());
                    if row["sha256"] == row["previousSha256"] {
                        println!("  Certificate chain changed. Chain SHA-256 {}",row["chainSha256"].as_str().unwrap());
                    }
                }
            } else {
                println!("Previous SHA-256  {}\nVisitor SHA-256   {}", d["previousSha256"].as_str().unwrap(),
                         d["certificate"]["sha256"].as_str().unwrap());
            }
            if preview {
                let socket = if socket_seen { " --admin-socket <PATH>" } else { "" };
                println!("rfrps reload vhost --if-preview {}{socket}", d["previewId"].as_str().unwrap());
            }
        } else if tls {
            let d = &response["data"];
            if preview { println!("Preview only. TLS credentials are unchanged."); }
            println!("TLS revision      {}\nChanged           {}\nGateway SHA-256   {}\nClient CAs        {}\nSessions affected {}",
                d["revision"], d["changed"], d["certificate"]["sha256"].as_str().unwrap(),
                d["clientCaCount"], d["retiredSessions"]);
            for (label, key) in [("Added client CA", "addedClientCAs"), ("Removed client CA", "removedClientCAs"),
                                 ("Added gateway CA", "addedGatewayCAs"), ("Removed gateway CA", "removedGatewayCAs")] {
                if let Some(ids) = d[key].as_array() {
                    for id in ids { println!("{label}  {}", id.as_str().unwrap()); }
                }
            }
            if preview {
                let socket = if socket_seen { " --admin-socket <PATH>" } else { "" };
                let option = if reconnect { " --reconnect" } else { "" };
                println!("rfrps reload tls{option} --if-preview {}{socket}", d["previewId"].as_str().unwrap());
            }
        } else if preview {
            print!("{}", preview_text(&response["data"], socket_seen));
        } else if reload {
            let d = &response["data"];
            println!("Grants revision   {}\nAuthorized agents {}\nAdded             {}\nRemoved           {}\nChanged           {}\nRetired sessions  {}",
                d["revision"], d["authorizedAgents"], d["added"], d["removed"], d["changed"], d["retiredSessions"]);
            if d["suspendedMappings"].is_u64() {
                println!("Suspended mappings {}\nResumed mappings   {}", d["suspendedMappings"], d["resumedMappings"]);
            }
        } else if q.command == "certificates" {
            let time = |value: &Value| value.as_i64()
                .and_then(|t| jiff::Timestamp::from_second(t).ok())
                .map_or_else(|| "-".into(), |t| t.strftime("%Y-%m-%d %H:%M:%S").to_string());
            for role in ["transport", "web", "metrics", "vhost"] {
                if role == "vhost" && response["data"].get(role).is_none() { continue; }
                let cert = &response["data"][role];
                if cert.is_null() {
                    println!("{role}    No TLS certificate loaded");
                    continue;
                }
                println!("{role}    {}  ({}, chain length {})",
                         cert["validity"].as_str().unwrap_or("unknown"),
                         cert["source"].as_str().unwrap_or("-"), cert["chainLength"]);
                println!("  Valid from UTC  {}", time(&cert["notBeforeUnix"]));
                println!("  Expires UTC     {}", time(&cert["notAfterUnix"]));
                println!("  SHA-256         {}", cert["sha256"].as_str().unwrap_or("-"));
            }
            if let Some(rows) = response["data"]["sites"].as_array() {
                for row in rows {
                    println!("{}:{}    {}  (chain length {})\n  Expires UTC     {}\n  SHA-256         {}",
                        row["host"].as_str().unwrap_or("TCPMUX").escape_debug(),row["port"],
                        row["validity"].as_str().unwrap_or("unknown"),row["chainLength"],
                        time(&row["notAfterUnix"]),row["sha256"].as_str().unwrap_or("-"));
                }
            }
        } else if q.command == "status" {
            let d = &response["data"];
            println!(
                "Online clients  {}\nProxies          {}\nConnections      {}\nUptime (s)       {}",
                d["clients"], d["proxies"], d["connections"], d["uptime_seconds"]
            );
            if let Some(limit) = d["gateway_proxy_limit"].as_u64() {
                println!("Proxy limit      {limit}");
            }
            if let Some(limit) = d["native_session_limit"].as_u64() {
                println!("Native sessions  {} / {limit}", d["native_sessions_used"]);
            }
            if let Some(udp) = d.get("udp") {
                println!("UDP sources      {} active, {} expired, {} packets dropped",
                         udp["active_sources"], udp["expired_sources"], udp["dropped_packets"]);
            }
            if let Some(ports) = d.get("port_usage") {
                for (key, label) in [("tcp", "TCP"), ("udp", "UDP")] {
                    let remaining = ports[key]["unleased"].as_u64()
                        .map_or_else(|| "no allowPorts limit".to_owned(), |n| format!("{n} unleased in allowPorts"));
                    println!("{label} ports        {} leased, {remaining}", ports[key]["leased"]);
                }
            }
            if let Some(runtime) = d.get("tokio") {
                println!("Tokio            {} workers, {} live tasks, {} globally queued",
                         runtime["workers"], runtime["alive_tasks"], runtime["global_queue_depth"]);
            }
            if let Some(lock) = d.get("registry_lock") {
                println!("Registry lock    {} waiting, {} contended, longest wait {} ns",
                         lock["waiting"], lock["contended"], lock["max_wait_ns"]);
            }
            if let Some(work) = d.get("closed_work_traffic") {
                println!("Closed work      {} streams, encoded up {} B, down {} B",
                         work["streams"], work["sent_encoded"], work["received_encoded"]);
            }
            if let Some(savings) = d.get("native_savings_percent") {
                let pct = |v: &Value| v.as_f64().map_or_else(|| "-".into(), |p| format!("{p:.2}%"));
                println!("Frame savings    up {}, down {} (completed TCP flows)",
                         pct(&savings["sent"]), pct(&savings["received"]));
            }
            if let Some(ssh) = d.get("ssh_traffic") {
                println!("SSH completed    up {} B, down {} B", ssh["sent_plain"], ssh["received_plain"]);
            }
            if let Some(counts) = d["by_type"].as_object() {
                println!("\nTYPE\tPROXIES\tCONNECTIONS");
                for ty in ProxyType::ALL {
                    let name = ty.as_str();
                    if let Some(row) = counts.get(name) {
                        println!("{name}\t{}\t{}", row["proxies"], row["connections"]);
                    }
                }
            }
        } else if let Some(items) = response["data"]["items"].as_array() {
            if q.snapshot || q.cursor.is_some() {
                let page = &response["data"];
                eprintln!("Instance {}   revision {}   sampled at {} ms (Unix)",
                    page["instance_id"].as_str().unwrap_or_default(), page["revision"], page["sampled_at_unix_ms"]);
            }
            if command == "ssh-keys" {
                let host = &response["data"]["host_key"];
                println!("SSH host key  {}  {}", host["algorithm"].as_str().unwrap_or("-"),
                         host["fingerprint"].as_str().unwrap_or("-"));
            }
            let port_limit = response["data"].get("port_limit");
            let native = response["data"]["native_session_limit"].is_u64();
            let columns: &[(&str, &str)] = match command {
                "users" => &[("ACCOUNT","account_name"), ("METHOD","/method"), ("ENABLED","enabled"),
                    ("SESSIONS","sessions"), ("ALLOWED PORTS","account_ports")],
                "plugins" => &[("#", "index"), ("PLUGIN", "name"), ("OP", "op"), ("ACTIVE", "active"),
                    ("OK", "ok"), ("CHANGED", "modified"), ("REJECT", "rejected"), ("FAIL", "failed"),
                    ("TIMEOUT", "timed_out"), ("BUSY", "busy"), ("CANCEL", "cancelled"),
                    ("LAST(ms)", "/last_ms"), ("PROBLEM", "/last_problem"), ("HTTP", "/last_http_status")],
                "registrations" => &[("CLIENT", "client_id"), ("USER", "user"), ("SESSION", "run_id"),
                    ("ACCEPTED", "/registrations/accepted"), ("REJECTED", "/registrations/rejected"),
                    ("WITHDRAWN", "/registrations/withdrawn"), ("LAST PROXY", "/registrations/last_rejection/name"),
                    ("LAST REASON", "/registrations/last_rejection/reason")],
                "ssh-keys" => &[("CLIENT", "client_id"), ("USER", "user"), ("SESSION", "run_id"),
                    ("AUTH", "auth"), ("SIGNATURE", "/key/signature"), ("FINGERPRINT", "/key/fingerprint")],
                "certificates" => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("VALIDITY", "/certificate/validity"), ("EXPIRES (UTC)", "/certificate/notAfterUnix"),
                    ("SHA-256", "/certificate/sha256")],
                "keepalives" => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("TRANSPORT", "transport_protocol"), ("EVERY(s)", "/keepalive/interval_seconds"),
                    ("SENT", "/keepalive/sent"), ("ACK", "/keepalive/acknowledged"),
                    ("AGE(ms)", "/keepalive/last_ack_ms_ago"), ("PENDING(ms)", "/keepalive/pending_ms")],
                "heartbeats" if response["data"]["mode"] == "native" => &[
                    ("CLIENT", "client_id"), ("SESSION", "run_id"), ("TRANSPORT", "transport_protocol"),
                    ("EVERY(s)", "/heartbeat/interval_seconds"), ("SENT", "/heartbeat/sent"),
                    ("PONG", "/heartbeat/pongs"), ("PONG AGE(ms)", "/heartbeat/last_pong_ms_ago"),
                    ("CTRL AGE(ms)", "/heartbeat/last_control_ms_ago"),
                    ("LIMIT(s)", "/heartbeat/timeout_seconds"), ("LEFT(ms)", "/heartbeat/remaining_ms")],
                "heartbeats" => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("TRANSPORT", "transport_protocol"), ("ACCEPTED", "/heartbeat/accepted"),
                    ("REJECTED", "/heartbeat/rejected"), ("AGE(ms)", "/heartbeat/last_accepted_ms_ago"),
                    ("LIMIT(s)", "/heartbeat/timeout_seconds"), ("LEFT(ms)", "/heartbeat/remaining_ms")],
                "proxies" if q.native_compression => &[("CLIENT", "client_id"), ("SERVICE", "name"),
                    ("TYPE", "type"), ("PORT", "/port"), ("POLICY", "/compression"), ("SESSION", "run_id")],
                "connections" if q.native_compression => &[("ID", "id"), ("CLIENT", "client_id"),
                    ("SERVICE", "proxy"), ("TYPE", "type"), ("POLICY", "/compression"),
                    ("PATH", "/private_path"), ("ACCESS", "/access_compression"), ("PROVIDER", "/provider_compression")],
                "clients" if pool_details && port_limit.is_some() => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("REQUEST", "/pool_policy/requested"), ("LIMIT", "/pool_policy/limit"),
                    ("TARGET", "pool_detail_target"), ("IDLE", "pool_detail_idle"),
                    ("DYNAMIC", "pool_dynamic"), ("REVISION", "/pool_policy/revision"),
                    ("PENDING", "pool_pending")],
                "clients" if pool_details => &[("CLIENT", "client_id"), ("SESSION", "run_id"), ("MODE", "/pool_mode"),
                    ("REQUEST", "/pool_policy/requested"), ("LIMIT", "/pool_policy/limit"),
                    ("TARGET", "pool_detail_target"), ("IDLE", "pool_detail_idle"),
                    ("DYNAMIC", "pool_dynamic"), ("REVISION", "/pool_policy/revision"),
                    ("PENDING", "pool_pending"), ("LIMIT-REV", "/pool_policy/limit_revision")],
                "clients" if show_waits && native => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("WAITING", "/pending_work_requests"), ("SERVED", "/fulfilled_work_requests"),
                    ("BACKEND FAILED", "/backend_failed_work_requests"), ("TIMEOUT", "/timed_out_work_requests"),
                    ("CANCELLED", "/cancelled_work_requests")],
                "clients" if show_waits => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("WAITING", "/pending_work_requests"), ("SERVED", "/fulfilled_work_requests"),
                    ("TIMEOUT", "/timed_out_work_requests"), ("CANCELLED", "/cancelled_work_requests")],
                "clients" if show_quota && native => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("REGISTERED", "/registered_services"), ("LIMIT", "/service_limit"),
                    ("ACTIVE", "/active_services"), ("SUSPENDED", "/suspended_services"),
                    ("CONNECTIONS", "/active_connections")],
                "clients" if show_quota => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("PROXIES", "proxies_used"), ("PROXY LIMIT", "proxy_limit"),
                    ("PORTS USED", "ports_used"), ("PORT LIMIT", "port_limit")],
                "clients" if show_transport => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("TRANSPORT", "transport_protocol"), ("TLS", "transport_tls"),
                    ("MUX", "multiplexed"), ("WIRE", "wire_protocol"), ("WORK", "/work_mode"), ("DEFAULT MUX", "/default_multiplex")],
                "clients" if port_limit.is_some() && !show_pool => &[("CLIENT", "client_id"), ("SESSION", "run_id"),
                    ("PORTS USED", "ports_used"), ("PORT LIMIT", "port_limit")],
                "clients" if show_pool || items.is_empty() || items[0].get("prewarmed_connections").is_some() => &[
                    ("CLIENT", "client_id"), ("SESSION", "run_id"), ("TARGET", "pool_count"),
                    ("IDLE", "idle_work_connections"), ("HITS", "/prewarmed_connections"),
                    ("ON DEMAND", "/on_demand_connections")],
                "clients" => &[("CLIENT", "client_id"), ("SESSION", "run_id")],
                "proxies" if show_udp => &[
                    ("ID", "id"), ("NAME", "name"), ("PORT", "port"), ("SOURCES", "/udp/active_sources"),
                    ("LIMIT", "/udp/source_limit"), ("SESSION LIMIT", "/udp/session_limit"),
                    ("PACKET(B)", "/udp/packet_limit"), ("DROPPED", "/udp/dropped_packets"),
                    ("EXPIRED", "/udp/expired_sources"), ("SESSION", "run_id")],
                "proxies" if q.proxy_type.as_deref() == Some("xtcp") => &[
                    ("ID", "id"), ("NAME", "name"), ("TYPE", "type"), ("ATTEMPTS", "/xtcp_feedback/attempts"),
                    ("OK", "/xtcp_feedback/successes"), ("FAILED", "/xtcp_feedback/failures"),
                    ("LAST", "/xtcp_feedback/last_report/success"), ("PROTO", "/xtcp_feedback/last_report/protocol"),
                    ("MS", "/xtcp_feedback/last_report/elapsed_ms"), ("SESSION", "run_id"),
                    ("MODE", "/xtcp_feedback/last_report/mode"), ("INDEX", "/xtcp_feedback/last_report/index")],
                "proxies" => &[("ID", "id"), ("NAME", "name"), ("TYPE", "type"), ("PORT", "port"), ("GROUP", "group"), ("DOMAINS", "domains"), ("SESSION", "run_id")],
                "connections" if matches!(q.proxy_type.as_deref(), Some("ptcp" | "pudp" | "vnet")) => &[
                    ("ID", "id"), ("PROVIDER", "client_id"), ("SERVICE", "proxy"), ("VISITOR", "visitor_client_id"),
                    ("TYPE", "type"), ("UP(B)", "/traffic/sent_plain"), ("DOWN(B)", "/traffic/received_plain"), ("SESSION", "run_id")],
                "connections" if q.proxy_type.as_deref() == Some("http") => &[
                    ("ID", "id"), ("MAPPING", "/mapping_id"), ("PROXY", "proxy"), ("PORT", "/port"), ("PEER", "peer"), ("SESSION", "run_id"),
                    ("TYPE", "type"), ("UP(B)", "/traffic/sent_plain"), ("DOWN(B)", "/traffic/received_plain"),
                    ("HTTP", "/http_version"), ("KIND", "/http_kind")],
                "connections" => &[("ID", "id"), ("MAPPING", "/mapping_id"), ("PROXY", "proxy"), ("PORT", "/port"), ("PEER", "peer"), ("SESSION", "run_id"),
                    ("TYPE", "type"), ("UP(B)", "/traffic/sent_plain"), ("DOWN(B)", "/traffic/received_plain")],
                "events" if items.iter().any(|row| row.get("transport_protocol").is_some()) =>
                    &[("ID", "id"), ("TIME (UTC)", "occurred_unix"), ("EVENT", "event"),
                    ("CLIENT", "client_id"), ("LOGIN", "/login_id"), ("RESOURCE", "resource_id"), ("PROXY", "/name"),
                    ("TYPE", "/type"), ("PORT", "/port"), ("SESSION", "run_id"), ("TRANSPORT", "/transport_protocol"),
                    ("REASON", "/disconnect_reason")],
                "events" => &[("ID", "id"), ("TIME (UTC)", "occurred_unix"), ("EVENT", "event"),
                    ("CLIENT", "client_id"), ("LOGIN", "/login_id"), ("RESOURCE", "resource_id"), ("PROXY", "/name"),
                    ("TYPE", "/type"), ("PORT", "/port"), ("SESSION", "run_id")],
                _ => bail!("unexpected list response"),
            };
            let extra = if q.local_name.is_some() {
                &[("USER", "/user"), ("LOCAL", "/local_name")][..]
            } else { &[] };
            let backend = if show_backend {
                &[("BACKEND", "/backend/address"), ("DIAL", "/backend/status"), ("ERROR", "/backend/error"),
                  ("SOURCE", "/backend/source"), ("REPORTED", "/backend/received_unix"), ("SCOPE", "/backend/scope")][..]
            } else { &[] };
            let encoded = match (show_encoded, command) {
                (true, "connections") => &[("WORK", "/work_traffic/work_id"), ("WORK SCOPE", "/work_traffic/scope"),
                    ("ENCODED UP", "/work_traffic/sent_encoded"), ("ENCODED DOWN", "/work_traffic/received_encoded")][..],
                (true, "proxies") => &[("CLOSED", "/closed_work_traffic/streams"),
                    ("DECODED UP", "/closed_work_traffic/sent_decoded"), ("DECODED DOWN", "/closed_work_traffic/received_decoded"),
                    ("ENCODED UP", "/closed_work_traffic/sent_encoded"), ("ENCODED DOWN", "/closed_work_traffic/received_encoded")][..],
                _ => &[],
            };
            let sources = if show_quota && response["data"]["udp_source_limit"].is_u64() {
                &[("UDP SOURCES", "/udp/active_sources"), ("UDP LIMIT", "udp_source_limit")][..]
            } else { &[] };
            let account = if items.iter().any(|item| item.get("auth_method").is_some()) {
                &[("ACCOUNT", "account_name"), ("METHOD", "/auth_method")][..]
            } else { &[] };
            let mux = if matches!(command, "connections" | "proxies") && items.iter().any(|r| r.get("multiplex").is_some()) {
                &[("MUX", "/multiplex")][..]
            } else { &[] };
            let fields = || columns.iter().chain(extra).chain(backend).chain(encoded).chain(sources).chain(account).chain(mux);
            println!("{}", fields().map(|(title, _)| *title).collect::<Vec<_>>().join("\t"));
            for item in items {
                let cells: Vec<_> = fields().map(|(_, field)| {
                    if *field == "account_name" {
                        return item["user"].as_str().unwrap_or(if command == "users" || item["auth_method"].is_string() {
                            "global access"
                        } else { "-" }).to_owned();
                    }
                    if *field == "account_ports" { return account_ports(item); }
                    if pool_details {
                        let policy = &item["pool_policy"];
                        match *field {
                            "pool_detail_target" | "pool_detail_idle" => {
                                if !policy.is_object() { return "-".into(); }
                                let key = if *field == "pool_detail_target" { "pool_count" } else { "idle_work_connections" };
                                return item[key].as_u64().map_or_else(|| "-".into(), |n| n.to_string());
                            }
                            "pool_dynamic" | "pool_pending" => {
                                let key = if *field == "pool_dynamic" { "dynamic" } else { "pending" };
                                return policy[key].as_bool().map_or_else(|| "-".into(), |v| v.to_string());
                            }
                            _ => {}
                        }
                    }
                    if *field == "wire_protocol" && item[*field].is_null() { return "-".into(); }
                    if field.starts_with("/keepalive/") || field.starts_with("/heartbeat/") {
                        let value = item.pointer(field).unwrap_or(&Value::Null);
                        if *field == "/heartbeat/timeout_seconds" && value.is_null() {
                            return if item["heartbeat"]["started"] == true { "off" } else { "starting" }.to_owned();
                        }
                        return value.as_u64().map_or_else(|| "-".into(), |n| n.to_string());
                    }
                    if matches!(*field, "occurred_unix" | "/certificate/notAfterUnix") {
                        let timestamp = if field.starts_with('/') { item.pointer(field) } else { item.get(*field) };
                        return timestamp.and_then(Value::as_i64)
                            .and_then(|t| jiff::Timestamp::from_second(t).ok())
                            .map_or_else(|| "-".into(), |t| t.strftime("%Y-%m-%d %H:%M:%S").to_string());
                    }
                    if *field == "proxy_limit" {
                        return response["data"]["proxy_limit"].to_string();
                    }
                    if *field == "udp_source_limit" {
                        return response["data"]["udp_source_limit"].to_string();
                    }
                    if *field == "port_limit" {
                        return port_limit.and_then(Value::as_i64)
                            .map_or_else(|| "off".to_owned(), |limit| limit.to_string());
                    }
                    if item["type"] == "sudp" {
                        let framed = match *field {
                            "/traffic/sent_plain" => Some("sent_framed"),
                            "/traffic/received_plain" => Some("received_framed"),
                            _ => None,
                        };
                        if let Some(key) = framed {
                            return item["traffic"][key].as_u64().map_or_else(|| "-".into(), |n| n.to_string());
                        }
                    }
                    let value = if field.starts_with('/') {
                        match item.pointer(field) {
                            None | Some(Value::Null) => return "-".to_owned(),
                            Some(Value::Bool(value)) if matches!(*field, "/multiplex" | "/default_multiplex") => return value.to_string(),
                            Some(Value::Bool(success)) => return (if *success { "ok" } else { "failed" }).to_owned(),
                            Some(value) => value,
                        }
                    } else { &item[*field] };
                    match value.as_str() {
                        Some(s) => s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect(),
                        None => value.to_string(),
                    }
                }).collect();
                println!("{}", cells.join("\t"));
            }
            if command == "plugins" {
                let page = &response["data"];
                println!("CloseProxy pending {} / {}   dropped {}", page["pending_close"],
                         page["max_pending_close"], page["dropped_close"]);
            }
            if show_quota && native {
                println!("Native sessions  {} / {}", response["data"]["native_sessions_used"],
                         response["data"]["native_session_limit"]);
            } else if show_quota {
                println!("Gateway proxies: {} / {}", response["data"]["gateway_proxies_used"],
                         response["data"]["gateway_proxy_limit"]);
            }
            if let Some(count) = response["data"]["discarded"].as_u64().filter(|n| *n > 0) {
                eprintln!("Events discarded since gateway start (all clients): {count}");
            }
            if let Some(cursor) = response["data"]["next_cursor"].as_str() {
                eprintln!("Next page: --cursor {cursor}");
            } else if let Some(cursor) = response["data"]["next_after"].as_u64() {
                eprintln!("Next page: --after {cursor}");
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&response["data"])?);
        }
        Ok(())
    }

    #[cfg(test)]
    mod grants_tests {
        use super::*;

        #[test]
        fn users_accept_certificate_delivery_and_guarded_cleanup() {
            let id = "ab".repeat(32);
            for action in ["add", "remove", "rotate", "disable", "enable", "update", "renewal", "clear_renewal"] {
                let mut reply = json!({"schema_version":1,"data":{"scope":"users","revision":7,
                    "enabled":1,"disabled":0,"changed":true,"retiredSessions":0,"dryRun":true,
                    "previewId":id,"changes":[{"user":"office","action":action,"retiredSessions":0,
                        "method":"mtls","allow_ports":["1","6000-65535"],"allow_ports_truncated":false}]}});
                validate_policy_reply(&reply,true,None,Policy::Users).unwrap();
                let body = reply["data"].as_object_mut().unwrap();
                body.remove("dryRun");
                body.remove("previewId");
                body.insert("appliedPreviewId".into(), json!(id));
                validate_policy_reply(&reply,false,Some(&id),Policy::Users).unwrap();
                reply["data"]["changes"][0]["action"] = "unexpected".into();
                assert!(validate_policy_reply(&reply,false,Some(&id),Policy::Users).is_err());
            }
        }

        #[test]
        fn users_reject_invalid_preview_fields() {
            let reply = json!({"schema_version":1,"data":{"scope":"users","revision":7,
                "enabled":0,"disabled":0,"changed":true,"retiredSessions":0,"dryRun":true,
                "previewId":"ab".repeat(32),"changes":[{"user":null,"action":"remove","retiredSessions":0,
                    "method":"disabled","allow_ports":[],"allow_ports_truncated":false}]}});
            validate_policy_reply(&reply,true,None,Policy::Users).unwrap();
            for (key, value) in [
                ("method",json!("unexpected")), ("warning",json!("status\nchanged")),
                ("allow_ports",json!(["0"])), ("allow_ports",json!(["65536"])),
                ("allow_ports",json!(["20-10"])), ("allow_ports",json!(["6000\nother"])),
                ("allow_ports_truncated",json!(true)),
            ] {
                let mut malformed = reply.clone();
                malformed["data"]["changes"][0][key] = value;
                assert!(validate_policy_reply(&malformed,true,None,Policy::Users).is_err());
            }
        }

        #[test]
        fn users_sparse_port_preview_fits_ipc_limit() {
            let mut row = json!({"user":"z".repeat(64),"method":"token","action":"clear_renewal",
                "enabled":true,"inherited":false,"warning":"x".repeat(128),"sessions":64,"retiredSessions":64});
            display_ports(&mut row, &vec!["12345-12346".into();1024]);
            assert_eq!(row["allow_ports"].as_array().unwrap().len(),64);
            assert!(valid_account_ports(&row));
            assert!(account_ports(&row).ends_with("(truncated)"));
            // A complete replacement can remove 1024 old names and add 1024 new ones.
            let row_bytes = serde_json::to_vec(&row).unwrap().len() + 1;
            assert!(4096 + (2 * 1024 + 1) * row_bytes < IPC_RESPONSE_LIMIT);
        }

        #[tokio::test]
        async fn reload_requires_a_native_ipc_handler_and_no_payload() {
            let state = State::default();
            let info = json!({"mode":"frp"});
            let initial = tokio::time::Instant::now() + Duration::from_secs(3);
            let mut deadline = initial;
            for command in ["reload_grants", "preview_grants", "reload_tls", "preview_tls",
                            "reload_users", "preview_users", "reload_routes", "preview_routes",
                            "reload_private", "preview_private", "reload_pool", "preview_pool"] {
                let mut base = json!({"command":command});
                if command.ends_with("_tls") { base["reconnect"] = false.into(); }
                let raw = serde_json::to_vec(&base).unwrap();
                let err = manage(&raw, &state, &info, None, &mut deadline).await.unwrap_err();
                assert!(err.to_string().contains("requires native mode"));
                for mut msg in [
                    json!({"client":"nas"}), json!({"client":null}), json!({"after":0}),
                    json!({"port":6000}), json!({"meta":{}}), json!({"annotation":{}}),
                ] {
                    msg.as_object_mut().unwrap().extend(base.as_object().unwrap().clone());
                    let err = manage(&serde_json::to_vec(&msg).unwrap(), &state, &info, None, &mut deadline)
                        .await.unwrap_err();
                    assert!(err.to_string().contains("takes no filters or payload"));
                }
                assert!(state.embedded_snapshot(command, 0, &Value::Null).is_err());
            }
            for malformed in [
                r#"{"command":"reload_devices"}"#,
                r#"{"command":"reload_compression"}"#,
                r#"{"command":"preview_compression"}"#,
                r#"{"command":"apply_compression_preview"}"#,
                r#"{"command":"reload_grants","path":"other.toml"}"#,
                r#"{"command":"reload_grants","dryRun":true}"#,
                r#"{"command":"preview_grants","dryRun":false}"#,
                r#"{"command":"status","command":"reload_grants"}"#,
            ] {
                assert!(manage(malformed.as_bytes(), &state, &info, None, &mut deadline).await.is_err());
            }
            let current = manage(br#"{"command":"info"}"#, &state, &info, None, &mut deadline).await.unwrap();
            assert!(current["config"].get("grantsRevision").is_none());
            assert_eq!(deadline, initial);
        }

        #[test]
        fn preview_and_apply_responses_cannot_be_confused() {
            let mut reply = json!({"schema_version":1, "data":{
                "revision":1, "authorizedAgents":1, "added":1,
                "removed":0, "changed":0, "retiredSessions":0,
            }});
            validate_grant_reply(&reply, false, None).unwrap();
            assert_eq!(validate_grant_reply(&reply, true, None).unwrap_err().to_string(), NO_PREVIEW);
            reply["data"]["dryRun"] = true.into();
            validate_grant_reply(&reply, true, None).unwrap();
            assert!(preview_text(&reply["data"], false).contains("Protected apply is unavailable"));
            assert_eq!(validate_grant_reply(&reply, false, None).unwrap_err().to_string(), UNKNOWN_RESULT);
            for wrong in [json!(false), json!("true"), Value::Null] {
                reply["data"]["dryRun"] = wrong;
                assert!(validate_grant_reply(&reply, true, None).is_err());
                assert!(validate_grant_reply(&reply, false, None).is_err());
            }
        }

        #[tokio::test]
        async fn guarded_apply_requires_an_exact_command_and_id() {
            let id = "ab".repeat(32);
            let request = GrantRequest::ApplyGrantsPreview { preview_id: id.clone() };
            let valid = serde_json::to_value(request).unwrap();
            assert_eq!(valid, json!({"command":"apply_grants_preview", "previewId":id}));
            let state = State::default();
            let info = json!({"mode":"frp"});
            let mut deadline = tokio::time::Instant::now();
            let raw = serde_json::to_vec(&valid).unwrap();
            let err = manage(&raw, &state, &info, None, &mut deadline).await.unwrap_err();
            assert!(err.to_string().contains("requires native mode"));
            let mut extra = valid.clone();
            extra["client"] = Value::Null;
            for raw in [
                extra.to_string(),
                json!({"command":"reload_grants","previewId":id}).to_string(),
                json!({"command":"preview_grants","previewId":id}).to_string(),
                json!({"command":"apply_grants_preview"}).to_string(),
                json!({"command":"apply_grants_preview","previewId":null}).to_string(),
                json!({"command":"apply_grants_preview","previewId":id.to_uppercase()}).to_string(),
                format!(r#"{{"command":"apply_grants_preview","previewId":"{id}","previewId":"{id}"}}"#),
                format!(r#"{{"command":"reload_grants","command":"apply_grants_preview","previewId":"{id}"}}"#),
            ] {
                let error = manage(raw.as_bytes(), &state, &info, None, &mut deadline)
                    .await.unwrap_err().to_string();
                assert!(!error.contains("requires native mode") && !error.contains(&id));
            }
            assert!(state.embedded_snapshot("apply_grants_preview", 0, &Value::Null).is_err());
            assert!(query(&["apply_grants_preview".into()]).await.is_err());
        }

        #[test]
        fn guarded_apply_response_confirms_only_the_requested_preview() {
            let id = "ab".repeat(32);
            let mut response = json!({"schema_version":1, "data":{
                "revision":2, "authorizedAgents":1, "added":1, "removed":0, "changed":0, "retiredSessions":0,
            }});
            assert!(validate_grant_reply(&response, false, Some(&id)).is_err());
            response["data"]["appliedPreviewId"] = json!(id);
            validate_grant_reply(&response, false, Some(&id)).unwrap();
            assert!(validate_grant_reply(&response, false, None).is_err());
            assert!(validate_grant_reply(&response, false, Some(&"cd".repeat(32))).is_err());
            response["data"]["dryRun"] = true.into();
            assert!(validate_grant_reply(&response, true, None).is_err());
            assert!(validate_grant_reply(&response, false, Some(&id)).is_err());
        }

        #[test]
        fn preview_output_is_escaped_and_marks_an_incomplete_list() {
            let id = "a1".repeat(32);
            let mut reply = json!({"schema_version":1, "data":{
                "dryRun":true, "revision":1, "authorizedAgents":2, "added":0,
                "removed":0, "changed":2, "retiredSessions":1,
                "previewId":id, "changesTruncated":true, "changes":[{
                    "name":"nas\u{1b}\t\n", "action":"changed", "addedPorts":[6000], "removedPorts":[6001],
                    "credentialsChanged":false, "retireSession":true,
                }],
            }});
            validate_grant_reply(&reply, true, None).unwrap();
            let text = preview_text(&reply["data"], true);
            assert!(!text.contains('\u{1b}') && !text.contains("nas\t"));
            assert!(text.contains("Preview details truncated") && text.contains("[6000]"));
            assert!(text.contains(&format!("--if-preview {id} --admin-socket <PATH>")));
            reply["data"]["changesTruncated"] = false.into();
            assert!(validate_grant_reply(&reply, true, None).is_err());
            reply["data"]["changed"] = 1.into();
            reply["data"]["changes"][0]["addedPorts"] = json!([0, 65536]);
            assert!(validate_grant_reply(&reply, true, None).is_err());
        }

        #[tokio::test]
        async fn reload_rejects_options_before_contacting_any_gateway() {
            for (tail, reason) in [
                (vec!["--after", "0"], "unexpected reload grants option"),
                (vec!["--client", "nas"], "unexpected reload grants option"),
                (vec!["-c", "device.toml"], "unexpected reload grants option"),
                (vec!["--output", "yaml"], "unsupported output format"),
                (vec!["-o", "json", "-j"], "duplicate output format"),
                (vec!["--admin-socket", "one", "--admin-socket", "two"], "duplicate --admin-socket"),
                (vec!["--admin-socket", "-j"], "missing socket path"),
            ] {
                let args: Vec<String> = std::iter::once("reload_grants")
                    .chain(tail).map(str::to_owned).collect();
                assert!(query(&args).await.unwrap_err().to_string().contains(reason));
            }
        }
    }
}

#[cfg(all(feature = "standalone", any(unix, windows)))]
pub use ipc::{default_path, query, serve, serve_bound};

#[cfg(all(feature = "standalone", not(any(unix, windows))))]
pub fn default_path() -> PathBuf {
    PathBuf::new()
}
#[cfg(all(feature = "standalone", not(any(unix, windows))))]
pub async fn serve(_: &Path, _: State, _: Value, _: Option<crate::GrantReloader>) -> Result<()> {
    bail!("local management requires Unix or Windows")
}
#[cfg(all(feature = "standalone", not(any(unix, windows))))]
pub async fn query(_: &[String]) -> Result<()> {
    bail!("local management requires Unix or Windows")
}
