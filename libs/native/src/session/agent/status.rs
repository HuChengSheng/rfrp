//! Local control-session observations. No request bodies, credentials or raw
//! peer errors enter this state. A new registration has its own counters.
mod health;
mod drain;
use crate::{
    codec::{Compression, RelayStats, RelayProgress, RelayFailure, ResetReason},
    config::{ClientConfig, Encryption, Service},
    tls::Certificate,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct AgentStatus(Arc<Instance>);

struct Instance {
    drain: drain::Drain,
    writer: Arc<tokio::sync::Semaphore>,
    health_query: tokio::sync::Mutex<()>,
    vnet: Option<crate::vnet::Settings>,
    logger: crate::diagnostics::Logger,
    started: Instant,
    gateway: String,
    encryption: Encryption,
    multiplex: bool,
    protocol: crate::config::Protocol,
    proxy_hops: usize,
    proxy_source: &'static str,
    proxy_from_env: bool,
    custom_dns: bool,
    source_ip: Option<std::net::IpAddr>,
    dial_timeout_ms: u64,
    auth_method: String,
    user: Option<String>,
    client_id: Option<String>,
    auto_renew_device: bool,
    local_reload: bool,
    dynamic_services: bool,
    dynamic_pool: bool,
    dynamic_pool_limit: bool,
    dynamic_plugins: bool,
    watchers: Mutex<std::collections::HashMap<String, (Arc<crate::visitor_tls::VisitorIdentity>, Watcher)>>,
    state: Mutex<State>,
}

struct Watcher(tokio::task::JoinHandle<()>);

impl Drop for Watcher {
    fn drop(&mut self) { self.0.abort(); }
}

#[derive(Clone)]
pub(super) struct Targets {
    pub(super) store: Option<Arc<crate::config::store::Snapshot>>,
    pub(super) revision: u64,
    pub(super) access: Arc<Vec<Arc<crate::private::Access>>>,
    pub(super) default_compression: Compression,
    pub(super) pool_count: usize,
    pub(super) auto_pool: bool,
    pub(super) routes: Arc<Vec<Arc<Service>>>,
}

#[derive(Clone)]
struct State {
    agent: std::sync::Weak<super::Agent>,
    // Gateway service revisions start at zero on each login. Local target
    // edits can advance targets.revision without any gateway registration.
    service_revision: u64,
    // Snapshot the mask and its grant revision under the same lock as the
    // service table. A suspend/resume can restore the mask while a read is in flight.
    active_ports: u64,
    ports_revision: u64,
    vnet: Option<Arc<crate::vnet::Stats>>,
    paths: Vec<PathStats>,
    targets: Targets,
    attempts: u64,
    identity_load_failures: u64,
    identity_changes: u64,
    renewals: u64,
    renewal_failures: u64,
    oidc_expires_at: u64,
    oidc_refreshes: u64,
    oidc_refresh_failures: u64,
    previous_identity: Option<[u8; 32]>,
    phase: &'static str,
    error: Option<&'static str>,
    last_failure: Option<super::Failure>,
    live: Option<Arc<Session>>,
}

#[derive(Clone, Copy, Default, Serialize)]
struct PathStats {
    direct: u64,
    lan: u64,
    fallback: u64,
    refused: u64,
    last_path: Option<&'static str>,
    last_failure: Option<crate::session::direct::Failure>,
}

pub(super) struct Session {
    multiplexed: bool,
    quic: Option<Arc<crate::session::quic::Counters>>,
    run: String,
    since: Instant,
    certificate: Option<Certificate>,
    device_certificate: Option<Certificate>,
    pub(super) pool_target: Option<usize>,
    pool_limit_revision: Option<u64>,
    ports: Vec<u16>,
    reports: bool,
    services: Vec<Arc<Mutex<Counts>>>,
    // Closed services no longer have a row, but their completed traffic
    // still belongs to this authenticated control session.
    traffic: Arc<Mutex<RelayStats>>,
    updates: Option<tokio::sync::mpsc::Sender<super::targets::Update>>,
}

#[derive(Default, Clone, Serialize)]
struct Counts {
    #[serde(skip)]
    tls2raw: Option<Arc<crate::tls::forward::Stats>>,
    pending: u64,
    active: u64,
    completed: u64,
    reset: u64,
    failed: u64,
    policy_closed: u64,
    backend_errors: u64,
    last_error: Option<&'static str>,
    sent_plain: u64,
    sent_framed: u64,
    received_plain: u64,
    received_framed: u64,
}

impl AgentStatus {
    pub(super) fn new(config: &ClientConfig) -> Self {
        Self(Arc::new(Instance {
            drain: drain::Drain::default(),
            writer: Arc::new(tokio::sync::Semaphore::new(1)),
            health_query: tokio::sync::Mutex::new(()),
            vnet:config.vnet,
            logger: config.logger.clone(),
            started: Instant::now(),
            gateway: config.server.clone(),
            encryption: config.transport.encryption,
            multiplex: config.transport.multiplex(),
            protocol: config.transport.protocol,
            proxy_hops: config.dial.hops(),
            proxy_source: config.dial.source(),
            proxy_from_env: config.transport.proxy_from_env.unwrap_or_default(),
            custom_dns: config.transport.dns_server.is_some(),
            source_ip: config.transport.source_ip,
            dial_timeout_ms: config.transport.timeout().as_millis() as u64,
            user: config.auth.as_ref().and_then(|a| a.name()).map(str::to_owned),
            client_id: config.client_id.clone(),
            auth_method: config.auth.as_ref().map(|a| a.method()).unwrap_or(
                if config.transport.encryption == Encryption::Required { "mutual_tls" } else { "scram-sha-256" }
            ).to_owned(),
            auto_renew_device: config.auto_renew_device,
            local_reload: config.local_reload,
            dynamic_services: config.dynamic_services,
            dynamic_pool: config.dynamic_pool,
            dynamic_pool_limit: config.dynamic_pool_limit,
            dynamic_plugins: config.dynamic_plugins,
            watchers: Mutex::default(),
            state: Mutex::new(State {
                agent: std::sync::Weak::new(),
                service_revision: 0,
                active_ports: 0,
                ports_revision: 0,
                vnet:None,
                paths: vec![PathStats::default();config.access.len()],
                targets: Targets {
                    store: config.store.clone(),
                    revision: 1,
                    access: Arc::new(config.access.iter().cloned().map(Arc::new).collect()),
                    default_compression: config.transport.compression.unwrap_or_default(),
                    pool_count: config.client_pool(),
                    auto_pool: config.auto_pool(),
                    routes: Arc::new(config.services.iter().cloned().map(Arc::new).collect()),
                },
                attempts: 0,
                identity_load_failures: 0,
                identity_changes: 0,
                renewals: 0,
                renewal_failures: 0,
                oidc_expires_at: 0,
                oidc_refreshes: 0,
                oidc_refresh_failures: 0,
                previous_identity: None,
                phase: "starting",
                error: None,
                last_failure: None,
                live: None,
            }),
        }))
    }

    pub(super) fn connecting(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.attempts = state.attempts.saturating_add(1);
        state.phase = "connecting";
    }

    pub(super) fn path(&self, run: &str, entry: &crate::private::Access, decision: super::access::Decision) {
        use super::access::Decision;
        let mut state = self.0.state.lock().unwrap();
        if !state.live.as_ref().is_some_and(|session| session.run == run) { return; }
        // An old dial may complete after removal, replacement or reordering.
        let Some(index) = state.targets.access.iter().position(|a| std::ptr::eq(a.as_ref(), entry)) else { return };
        let row = &mut state.paths[index];
        let (path, failure) = match decision {
            Decision::RelayOnly => ("relay", None),
            Decision::Direct { lan } => {
                row.direct += 1;
                row.lan += u64::from(lan);
                (if lan { "lan" } else { "direct" }, None)
            }
            Decision::Relay(reason) => { row.fallback += 1; ("relay", Some(reason)) }
            Decision::Refused(reason) => { row.refused += 1; ("refused", Some(reason)) }
        };
        row.last_path = Some(path);
        row.last_failure = failure;
    }

    pub(super) fn targets(&self) -> Targets {
        self.0.state.lock().unwrap().targets.clone()
    }

    pub(super) fn request_bridge(&self, route: &Arc<()>) -> Option<Arc<rfrp_http::Bridge>> {
        // Look up by registration/policy identity, not by position or name.
        // The snapshot is released before any network or body processing.
        let targets = self.targets();
        targets.routes.iter().find(|s| s.request_route.as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, route)))?.bridge.clone()
    }

    // Start watchers only for published services. A rejected preview or
    // an unacknowledged registration never owns a background task.
    pub(super) fn refresh_watchers(&self) {
        if !self.0.dynamic_plugins { return; }
        let mut watchers = self.0.watchers.lock().unwrap();
        let targets = self.targets();
        watchers.retain(|name,(id,_)| targets.routes.iter().any(|s| &s.name == name
            && s.visitor.as_ref().is_some_and(|v| Arc::ptr_eq(v,id))));
        for s in targets.routes.iter() {
            if let Some(identity) = &s.visitor {
                watchers.entry(s.name.clone()).or_insert_with(|| {
                    let task = tokio::spawn(identity.clone().watch(s.name.clone(), self.0.logger.clone()));
                    (identity.clone(), Watcher(task))
                });
            }
        }
    }

    fn switch(state: &mut State, targets: Targets) -> Targets {
        if !Arc::ptr_eq(&state.targets.access, &targets.access) {
            state.paths = targets.access.iter().map(|entry| {
                state.targets.access.iter().position(|old| Arc::ptr_eq(old, entry))
                    .map(|i| state.paths[i]).unwrap_or_default()
            }).collect();
        }
        for old in state.targets.routes.iter() {
            if let Some(stop) = &old.plugin_stop {
                if !targets.routes.iter().any(|s| old.shares_policy(s)) {
                    stop.send_replace(true);
                }
            }
        }
        std::mem::replace(&mut state.targets, targets)
    }

    pub(super) fn has_tunnel(&self) -> Option<bool> {
        self.0.state.lock().unwrap().live.as_ref().map(|s| s.multiplexed)
    }

    pub(super) fn updater(&self) -> Option<tokio::sync::mpsc::Sender<super::targets::Update>> {
        self.0.state.lock().unwrap().live.as_ref()?.updates.clone()
    }

    pub(super) fn replace_services(&self, targets: Targets, ports: Vec<u16>, active: u64,
                                   reports: bool, pool_target: Option<usize>) -> Arc<Session> {
        let mut state = self.0.state.lock().unwrap();
        let prior = state.live.as_ref().expect("online session");
        let services = targets.routes.iter().map(|service| {
            state.targets.routes.iter().position(|s| s.name == service.name && s.port == service.port)
                .map(|i| prior.services[i].clone()).unwrap_or_default()
        }).collect();
        let live = Arc::new(Session {
            multiplexed: prior.multiplexed,
            quic: prior.quic.clone(),
            run: prior.run.clone(), since: prior.since, certificate: prior.certificate,
            pool_target: pool_target.or(prior.pool_target),
            pool_limit_revision: prior.pool_limit_revision,
            device_certificate: prior.device_certificate, ports, services,
            traffic: prior.traffic.clone(),
            reports, updates: prior.updates.clone(),
        });
        state.live = Some(live.clone());
        state.active_ports = active;
        state.service_revision = targets.revision;
        let old = Self::switch(&mut state, targets);
        drop(state);
        drop(old);
        self.refresh_watchers();
        live
    }

    pub(super) fn replace_pool_limit(&self, target: usize, revision: Option<u64>) -> Arc<Session> {
        let mut state = self.0.state.lock().unwrap();
        let prior = state.live.as_ref().expect("online session");
        let next = Arc::new(Session {
            multiplexed: prior.multiplexed,
            quic: prior.quic.clone(),
            run: prior.run.clone(), since: prior.since, certificate: prior.certificate,
            device_certificate: prior.device_certificate,
            pool_target: Some(target), pool_limit_revision: revision.or(prior.pool_limit_revision),
            services: prior.services.clone(), ports: prior.ports.clone(), traffic: prior.traffic.clone(),
            reports: prior.reports, updates: prior.updates.clone(),
        });
        state.live = Some(next.clone());
        next
    }

    pub(super) fn publish(&self, next: Targets) {
        let old = {
            let mut state = self.0.state.lock().unwrap();
            Self::switch(&mut state, next)
        };
        drop(old);
        self.refresh_watchers();
    }

    pub(super) fn registering(&self) {
        self.0.state.lock().unwrap().phase = "registering";
    }

    #[expect(clippy::too_many_arguments, reason = "publish the negotiated session and its status handles together at login")]
    pub(super) fn online(
        &self,
        agent: &Arc<super::Agent>,
        run: &str,
        vnet:Option<Arc<crate::vnet::Stats>>,
        quic: Option<Arc<crate::session::quic::Counters>>,
        certificate: Option<Certificate>,
        device_certificate: Option<Certificate>,
        pool_target: Option<usize>,
        pool_limit_revision: Option<u64>,
        ports: Vec<u16>,
        active_ports: u64,
        reports: bool,
        updates: Option<tokio::sync::mpsc::Sender<super::targets::Update>>,
    ) -> Arc<Session> {
        let live = Arc::new(Session {
            multiplexed: agent.streams.is_some(),
            quic,
            run: run.to_owned(),
            since: Instant::now(),
            certificate,
            device_certificate,
            pool_target,
            pool_limit_revision,
            services: ports.iter().map(|_| Arc::default()).collect(),
            traffic: Arc::default(),
            ports,
            reports,
            updates,
        });
        let mut state = self.0.state.lock().unwrap();
        if let Some(cert) = device_certificate {
            let fingerprint = cert.fingerprint();
            if state.previous_identity.replace(fingerprint).is_some_and(|prior| prior != fingerprint) {
                state.identity_changes = state.identity_changes.saturating_add(1);
            }
        }
        state.live = Some(live.clone());
        state.agent = Arc::downgrade(agent);
        state.service_revision = 0;
        state.active_ports = active_ports;
        state.ports_revision = 0;
        state.phase = "online";
        state.vnet=vnet;
        state.paths.fill(PathStats::default());
        state.error = None;
        state.last_failure = None;
        live
    }

    pub(super) fn oidc_deadline(&self, expires: u64, renewed: Option<bool>) {
        let mut state = self.0.state.lock().unwrap();
        state.oidc_expires_at = expires;
        match renewed {
            Some(true) => state.oidc_refreshes = state.oidc_refreshes.saturating_add(1),
            Some(false) => state.oidc_refresh_failures = state.oidc_refresh_failures.saturating_add(1),
            None => {}
        }
    }

    pub(super) fn renewed(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.renewals = state.renewals.saturating_add(1);
    }

    pub(super) fn update_ports(&self, revision: u64, ports: u64) {
        let mut state = self.0.state.lock().unwrap();
        state.ports_revision = revision;
        state.active_ports = ports;
    }

    pub(super) fn disconnected(&self, stage: super::Stage, failure: super::Failure) {
        let mut state = self.0.state.lock().unwrap();
        state.live = None;
        state.vnet=None;
        state.last_failure = Some(failure);
        use super::Stage;
        state.error = Some(stage.category());
        state.phase = match stage {
            Stage::Credentials => {
                state.identity_load_failures = state.identity_load_failures.saturating_add(1);
                "reconnecting"
            }
            Stage::Renewal => {
                state.renewal_failures = state.renewal_failures.saturating_add(1);
                "rejected"
            }
            Stage::Rejected => "rejected",
            _ => "reconnecting",
        };
    }

    /// Counters are sampled once per service, outside the instance lock.
    pub fn snapshot(&self) -> Value {
        let state = self.0.state.lock().unwrap().clone();
        self.render(&state)
    }

    fn render(&self, state: &State) -> Value {
        let drain = self.drain_phase();
        let draining = drain.is_some();
        let phase = drain.unwrap_or(state.phase);
        let session = state.live.as_deref();
        let ports = state.active_ports;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let mut active = 0;
        let mut services = Vec::with_capacity(state.targets.routes.len());
        for (index, service) in state.targets.routes.iter().enumerate() {
            let compression = service.compression.unwrap_or(state.targets.default_compression);
            let counts = session
                .map(|s| s.services[index].lock().unwrap().clone())
                .unwrap_or_default();
            active += counts.active;
            let suspended = session.is_some() && ports & (1 << index) == 0;
            let port = session.map(|s| s.ports[index]).or(service.port).filter(|p| *p != 0);
            let remote = match port {
                Some(port) => format!(":{port}"),
                None if service.kind.private() => "private".to_owned(),
                None => "auto".to_owned(),
            };
            services.push(json!({
                "name": service.name, "type": service.kind.name(), "local_addr": service.target,
                "remote_addr": remote,
                "port": port, "plugin": service.plugin_name().unwrap_or(""),
                "status": if draining { phase } else if suspended { "suspended" } else if session.is_some() { "running" } else { state.phase },
                "err": if suspended { "port_not_granted" } else { state.error.or(counts.last_error).unwrap_or("") },
                "multiplex": service.multiplex.unwrap_or(self.0.multiplex),
                "multiplex_inherited": service.multiplex.is_none(),
                "compression": compression,
                "compression_enabled": session.map(|_| compression.enabled()),
                "compression_inherited":service.compression.is_none(),
                "report_backend": service.report_backend,
                "direct": service.direct,
                "proxy_protocol": service.proxy_protocol,
                "bandwidth_bytes_per_second": service.bandwidth_bytes(),
                "backend_http2": service.backend_http2(),
                "target_per_request": service.target_per_request(),
                "backend_reporting": service.report_backend && session.is_some_and(|s| s.reports) && !suspended,
                "work": counts,
            }));
            if service.visitor.is_some() && service.bridge.is_none() {
                let stats = counts.tls2raw.as_deref().map_or_else(
                    || crate::tls::forward::Stats::default().snapshot(),
                    crate::tls::forward::Stats::snapshot,
                );
                services.last_mut().unwrap()["tls2raw"] = stats;
            }
            if let Some(peer)=service.peer {
                let row=services.last_mut().unwrap();
                row["local_addr"]=json!(self.0.vnet.map(|v|v.address));
                row["remote_addr"]=json!(peer);
                if let Some(net)=state.vnet.as_ref().filter(|_| !draining) {
                    row["status"]=if net.connected(peer) {"connected"} else {"waiting"}.into();
                }
            }
            if service.plugin_name() == Some("http_proxy") {
                let trust = if service.forward_custom_ca() { "configured" } else { "system" };
                services.last_mut().unwrap()["forward_https_ca"] = trust.into();
            }
            if service.port == Some(0) {
                services.last_mut().unwrap()["requested_port"] = 0.into();
            }
            if matches!(service.kind, crate::config::ServiceKind::Udp | crate::config::ServiceKind::Pudp | crate::config::ServiceKind::Vnet) {
                if let Some(limit) = &service.limiter {
                    services.last_mut().unwrap()["rate_limited_packets"] = limit.dropped_packets().into();
                }
            }
        }
        let traffic = session.map(|s| *s.traffic.lock().unwrap()).unwrap_or_default();
        let savings = |plain: u64, framed: u64| {
            (plain > 0).then(|| 100.0 * (plain as f64 - framed as f64) / plain as f64)
        };
        let mut snapshot = json!({
            "schema_version": 1, "mode": "native", "gateway": self.0.gateway,
            "local_reload": self.0.local_reload, "target_revision": state.targets.revision,
            "default_compression": state.targets.default_compression,
            "dynamic_services": self.0.dynamic_services,
            "dynamic_pool": self.0.dynamic_pool,
            "dynamic_pool_limit": self.0.dynamic_pool_limit,
            "pool_limit_revision": session.and_then(|s| s.pool_limit_revision),
            "pool_requested": state.targets.pool_count,
            "pool_target": session.and_then(|s| s.pool_target).map(|n| if draining {0} else {n}),
            "pool_reload_ready": !draining && self.0.dynamic_pool && session.is_some_and(|s| s.updates.is_some()),
            "dynamic_plugins": self.0.dynamic_plugins,
            "service_reload_ready": !draining && self.0.dynamic_services && session.is_some_and(|s| s.updates.is_some()),
            "phase": phase, "last_error": state.error, "last_failure": state.last_failure, "attempts": state.attempts,
            "uptime_seconds": self.0.started.elapsed().as_secs(),
            "run_id": session.map(|s| &s.run), "online_seconds": session.map(|s| s.since.elapsed().as_secs()),
            "encryption": self.0.encryption,
            "multiplexed": session.map(|s| s.multiplexed),
            "auth_method": self.0.auth_method, "user": self.0.user, "client_id": self.0.client_id,
            "gateway_certificate": session.and_then(|s| s.certificate.as_ref()).map(|c| c.snapshot(now)),
            "device_certificate": session.and_then(|s| s.device_certificate.as_ref()).map(|c| c.snapshot(now)),
            "identity_load_failures": state.identity_load_failures, "identity_changes": state.identity_changes,
            "device_renewals": state.renewals, "device_renewal_failures": state.renewal_failures,
            "auto_renew_device": self.0.auto_renew_device,
            "active": active, "services": services,
            "traffic": { "sent_plain": traffic.sent_plain, "sent_framed": traffic.sent_framed,
                         "received_plain": traffic.received_plain, "received_framed": traffic.received_framed },
            "savings_percent": { "sent": savings(traffic.sent_plain, traffic.sent_framed),
                                 "received": savings(traffic.received_plain, traffic.received_framed) },
        });
        snapshot["default_multiplex"] = self.0.multiplex.into();
        snapshot["pool_mode"] = if state.targets.auto_pool { "auto" } else { "fixed" }.into();
        snapshot["pool_connecting"] = state.agent.upgrade().map(|a|
            a.standby_dials.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or_default().into();
        snapshot["work_mode"] = super::mode_summary(state.targets.routes.iter()
            .map(|s| s.multiplex.unwrap_or(self.0.multiplex))).into();
        snapshot["transport_protocol"] = json!(self.0.protocol);
        snapshot["codec_capacity"] = json!(crate::codec::active_capacity());
        if draining {
            snapshot["drain_failed"] = (phase == "drain_failed").into();
            snapshot["drain_streams"] = self.streams().len().into();
        }
        if let Some(store) = &state.targets.store {
            snapshot["store_revision"] = store.revision().into();
            snapshot["store_entries"] = store.entries().len().into();
            let start = state.targets.routes.len() - store.service_count();
            for (i, row) in snapshot["services"].as_array_mut().unwrap().iter_mut().enumerate() {
                row["source"] = if i < start { "file" } else { "store" }.into();
            }
        }
        snapshot["proxy_hops"] = self.0.proxy_hops.into();
        snapshot["proxy_source"] = self.0.proxy_source.into();
        snapshot["proxy_from_env"] = self.0.proxy_from_env.into();
        snapshot["custom_dns"] = self.0.custom_dns.into();
        snapshot["dial_timeout_ms"] = self.0.dial_timeout_ms.into();
        snapshot["source_ip"] = json!(self.0.source_ip);
        if self.0.auth_method == "oidc" {
            snapshot["oidc_expires_at"] = json!(session.map(|_| state.oidc_expires_at));
            snapshot["oidc_refreshes"] = state.oidc_refreshes.into();
            snapshot["oidc_refresh_failures"] = state.oidc_refresh_failures.into();
        }
        if let Some(stats) = session.and_then(|live| live.quic.as_ref()) {
            snapshot["quic_datagrams"] = stats.snapshot();
        }
        if let Some(network)=self.0.vnet {
            snapshot["vnet"] = state.vnet.as_ref().map_or_else(||json!({"address":network.address,"online_peers":[]}), |v| v.snapshot(network.address));
        }
        if !state.targets.access.is_empty() {
            snapshot["access"]=state.targets.access.iter().zip(&state.paths).map(|(a,stats)|json!({
                "type":a.protocol,"bind":a.bind,"peer":a.peer,"provider":a.provider,"service":a.service,
                "path":a.path(),"routing":stats,
                "status":if draining || session.is_none() {phase} else if let Some(peer)=a.peer {
                    if state.vnet.as_ref().is_some_and(|n|n.connected(peer)) {"connected"} else {"connecting"}
                } else {"listening"}
            })).collect();
            if let Some(store) = &state.targets.store {
                let start = state.targets.access.len() - store.access_count();
                let mut names = store.entries().iter().filter_map(|entry| match entry {
                    crate::config::StoreEntry::Access {name, ..} => Some(name),
                    _ => None,
                });
                for (i, row) in snapshot["access"].as_array_mut().unwrap().iter_mut().enumerate() {
                    row["source"] = if i < start { "file" } else { "store" }.into();
                    if i >= start { row["store_name"] = json!(names.next()); }
                }
            }
        }
        if self.0.logger.enabled() { snapshot["logging"] = self.0.logger.snapshot(); }
        snapshot
    }
}

impl Session {
    pub(super) fn work(self: &Arc<Self>, index: usize) -> Work {
        self.services[index].lock().unwrap().pending += 1;
        Work {
            session: self.clone(),
            index,
            active: false,
            progress: RelayProgress::default(),
            error: Some("work_handshake"),
        }
    }

    pub(super) fn busy(&self, index: usize) {
        let mut counts = self.services[index].lock().unwrap();
        counts.failed = counts.failed.saturating_add(1);
        counts.last_error = Some("capacity");
    }
}

pub(super) struct Work {
    session: Arc<Session>,
    index: usize,
    active: bool,
    pub(super) progress: RelayProgress,
    error: Option<&'static str>,
}

impl Work {
    pub(super) fn tls_forward(&self) -> Arc<crate::tls::forward::Stats> {
        let mut counts = self.session.services[self.index].lock().unwrap();
        counts.tls2raw.get_or_insert_with(Arc::default).clone()
    }

    pub(super) fn policy_closed(self) {
        self.finish(Some(RelayFailure::Local(ResetReason::Cancelled)));
    }

    pub(super) fn backend_failed(&mut self) {
        self.error = Some("backend_connect");
    }

    pub(super) fn begin(&mut self) {
        let mut counts = self.session.services[self.index].lock().unwrap();
        counts.pending -= 1;
        counts.active += 1;
        counts.last_error = None;
        self.active = true;
        self.error = Some("relay");
    }

    pub(super) fn finish(mut self, failure: Option<RelayFailure>) {
        let stats = self.progress.snapshot();
        self.settle(stats, failure);
    }

    pub(super) fn complete(mut self, stats: RelayStats) {
        self.error = None;
        self.settle(stats, None);
    }

    fn settle(&mut self, stats: RelayStats, failure: Option<RelayFailure>) {
        let error = self.error.take();
        let mut counts = self.session.services[self.index].lock().unwrap();
        if self.active { counts.active -= 1; } else { counts.pending -= 1; }
        match failure.and_then(RelayFailure::reason) {
            Some(ResetReason::PeerReset) => counts.reset = counts.reset.saturating_add(1),
            Some(ResetReason::Cancelled) => counts.policy_closed = counts.policy_closed.saturating_add(1),
            _ if error.is_none() && failure.is_none() => counts.completed = counts.completed.saturating_add(1),
            _ => {
                counts.failed = counts.failed.saturating_add(1);
                if error == Some("backend_connect") {
                    counts.backend_errors = counts.backend_errors.saturating_add(1);
                }
                counts.last_error = failure.map(|f| f.code(false)).or(error);
            }
        }
        counts.sent_plain = counts.sent_plain.saturating_add(stats.sent_plain);
        counts.sent_framed = counts.sent_framed.saturating_add(stats.sent_framed);
        counts.received_plain = counts.received_plain.saturating_add(stats.received_plain);
        counts.received_framed = counts.received_framed.saturating_add(stats.received_framed);
        let mut traffic = self.session.traffic.lock().unwrap();
        traffic.sent_plain = traffic.sent_plain.saturating_add(stats.sent_plain);
        traffic.sent_framed = traffic.sent_framed.saturating_add(stats.sent_framed);
        traffic.received_plain = traffic.received_plain.saturating_add(stats.received_plain);
        traffic.received_framed = traffic.received_framed.saturating_add(stats.received_framed);
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        if self.error.is_some() {
            self.settle(self.progress.snapshot(), None);
        }
    }
}
