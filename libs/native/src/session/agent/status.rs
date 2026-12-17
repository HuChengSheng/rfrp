//! Local control-session observations. No request bodies, credentials or raw
//! peer errors enter this state. A new registration has its own counters.
use crate::{
    codec::{Compression, RelayStats},
    config::{ClientConfig, Encryption, Service},
    tls::Certificate,
};
use serde::Serialize;
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::{
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct AgentStatus(Arc<Instance>);

struct Instance {
    logger: crate::diagnostics::Logger,
    started: Instant,
    gateway: String,
    encryption: Encryption,
    token: bool,
    auto_renew_device: bool,
    local_reload: bool,
    dynamic_services: bool,
    dynamic_pool: bool,
    dynamic_pool_limit: bool,
    dynamic_compression: bool,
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
    pub(super) revision: u64,
    pub(super) default_compression: Compression,
    pub(super) pool_count: usize,
    pub(super) routes: Arc<Vec<Arc<Service>>>,
}

#[derive(Clone)]
struct State {
    targets: Targets,
    attempts: u64,
    identity_load_failures: u64,
    identity_changes: u64,
    renewals: u64,
    renewal_failures: u64,
    previous_identity: Option<[u8; 32]>,
    phase: &'static str,
    error: Option<&'static str>,
    live: Option<Arc<Session>>,
}

pub(super) struct Session {
    run: String,
    since: Instant,
    certificate: Option<Certificate>,
    device_certificate: Option<Certificate>,
    gateway_compression: Compression,
    pool_target: Option<usize>,
    pool_limit_revision: Option<u64>,
    compression: Vec<bool>,
    active_ports: AtomicU64,
    reports: bool,
    services: Vec<Arc<Mutex<Counts>>>,
    // Closed services no longer have a row, but their completed traffic
    // still belongs to this authenticated control session.
    traffic: Arc<Mutex<RelayStats>>,
    updates: Option<tokio::sync::mpsc::Sender<super::targets::Update>>,
}

#[derive(Default, Clone, Serialize)]
struct Counts {
    pending: u64,
    active: u64,
    completed: u64,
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
            logger: config.logger.clone(),
            started: Instant::now(),
            gateway: config.server.clone(),
            encryption: config.transport.encryption,
            token: config.auth.is_some(),
            auto_renew_device: config.auto_renew_device,
            local_reload: config.local_reload,
            dynamic_services: config.dynamic_services,
            dynamic_pool: config.dynamic_pool,
            dynamic_pool_limit: config.dynamic_pool_limit,
            dynamic_compression: config.dynamic_compression,
            dynamic_plugins: config.dynamic_plugins,
            watchers: Mutex::default(),
            state: Mutex::new(State {
                targets: Targets {
                    revision: 1,
                    default_compression: config.transport.compression,
                    pool_count: config.transport.pool_count.unwrap_or(1),
                    routes: Arc::new(config.services.iter().cloned().map(Arc::new).collect()),
                },
                attempts: 0,
                identity_load_failures: 0,
                identity_changes: 0,
                renewals: 0,
                renewal_failures: 0,
                previous_identity: None,
                phase: "starting",
                error: None,
                live: None,
            }),
        }))
    }

    pub(super) fn connecting(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.attempts = state.attempts.saturating_add(1);
        state.phase = "connecting";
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
        for old in state.targets.routes.iter() {
            if let Some(stop) = &old.plugin_stop {
                if !targets.routes.iter().any(|s| old.shares_policy(s)) {
                    stop.send_replace(true);
                }
            }
        }
        std::mem::replace(&mut state.targets, targets)
    }

    pub(super) fn updater(&self) -> Option<tokio::sync::mpsc::Sender<super::targets::Update>> {
        self.0.state.lock().unwrap().live.as_ref()?.updates.clone()
    }

    pub(super) fn replace_services(&self, targets: Targets, compression: Vec<bool>, active: u64,
                                   reports: bool, pool_target: Option<usize>) -> Arc<Session> {
        let mut state = self.0.state.lock().unwrap();
        let prior = state.live.as_ref().expect("online session");
        let services = targets.routes.iter().map(|service| {
            state.targets.routes.iter().position(|s| s.name == service.name && s.port == service.port)
                .map(|i| prior.services[i].clone()).unwrap_or_default()
        }).collect();
        let live = Arc::new(Session {
            run: prior.run.clone(), since: prior.since, certificate: prior.certificate,
            gateway_compression: prior.gateway_compression,
            pool_target: pool_target.or(prior.pool_target),
            pool_limit_revision: prior.pool_limit_revision,
            device_certificate: prior.device_certificate, compression, services,
            traffic: prior.traffic.clone(),
            active_ports: AtomicU64::new(active), reports, updates: prior.updates.clone(),
        });
        state.live = Some(live.clone());
        let old = Self::switch(&mut state, targets);
        drop(state);
        drop(old);
        self.refresh_watchers();
        live
    }

    // Keep the current Targets under the same lock as the new session view.
    // A local target-only publish can race a gateway policy change.
    pub(super) fn replace_compression(&self, policy: Compression, compression: Vec<bool>) -> Arc<Session> {
        self.replace_policy(Some((policy, compression)), None)
    }

    pub(super) fn replace_pool_limit(&self, target: usize, revision: u64) -> Arc<Session> {
        self.replace_policy(None, Some((target, revision)))
    }

    fn replace_policy(&self, codec: Option<(Compression, Vec<bool>)>, pool: Option<(usize, u64)>) -> Arc<Session> {
        let mut state = self.0.state.lock().unwrap();
        let prior = state.live.as_ref().expect("online session");
        let (policy, compression) = codec.unwrap_or_else(|| (prior.gateway_compression, prior.compression.clone()));
        let next = Arc::new(Session {
            run: prior.run.clone(), since: prior.since, certificate: prior.certificate,
            device_certificate: prior.device_certificate, gateway_compression: policy, compression,
            pool_target: pool.map(|p| p.0).or(prior.pool_target),
            pool_limit_revision: pool.map(|p| p.1).or(prior.pool_limit_revision),
            services: prior.services.clone(), traffic: prior.traffic.clone(),
            active_ports: AtomicU64::new(prior.active_ports.load(Ordering::Acquire)),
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

    pub(super) fn identity_unavailable(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.phase = "reconnecting";
        state.error = Some("device_identity_unavailable");
        state.identity_load_failures = state.identity_load_failures.saturating_add(1);
    }

    pub(super) fn rejected(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.phase = "rejected";
        state.error = Some("registration_rejected");
    }

    pub(super) fn online(
        &self,
        run: &str,
        certificate: Option<Certificate>,
        device_certificate: Option<Certificate>,
        gateway_compression: Compression,
        pool_target: Option<usize>,
        pool_limit_revision: Option<u64>,
        compression: Vec<bool>,
        active_ports: u64,
        reports: bool,
        updates: Option<tokio::sync::mpsc::Sender<super::targets::Update>>,
    ) -> Arc<Session> {
        let live = Arc::new(Session {
            run: run.to_owned(),
            since: Instant::now(),
            certificate,
            device_certificate,
            gateway_compression,
            pool_target,
            pool_limit_revision,
            services: compression.iter().map(|_| Arc::default()).collect(),
            traffic: Arc::default(),
            compression,
            active_ports: AtomicU64::new(active_ports),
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
        state.phase = "online";
        state.error = None;
        live
    }

    pub(super) fn renewal(&self, installed: bool) {
        let mut state = self.0.state.lock().unwrap();
        if installed {
            state.renewals = state.renewals.saturating_add(1);
        } else {
            state.renewal_failures = state.renewal_failures.saturating_add(1);
            state.phase = "rejected";
            state.error = Some("device_renewal_rejected");
        }
    }

    pub(super) fn disconnected(&self) {
        let mut state = self.0.state.lock().unwrap();
        state.live = None;
        state.error = Some(match state.phase {
            "rejected" => return,
            "connecting" => "gateway_connect",
            "registering" => "registration_failed",
            _ => "control_closed",
        });
        state.phase = "reconnecting";
    }

    /// Counters are sampled once per service, outside the instance lock.
    pub fn snapshot(&self) -> Value {
        let state = self.0.state.lock().unwrap().clone();
        let session = state.live.as_deref();
        let ports = session.map_or(u64::MAX, |s| s.active_ports.load(Ordering::Acquire));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let mut active = 0;
        let mut services = Vec::with_capacity(state.targets.routes.len());
        for (index, service) in state.targets.routes.iter().enumerate() {
            let counts = session
                .map(|s| s.services[index].lock().unwrap().clone())
                .unwrap_or_default();
            active += counts.active;
            let suspended = session.is_some() && ports & (1 << index) == 0;
            services.push(json!({
                "name": service.name, "type": "tcp", "local_addr": service.target,
                "remote_addr": format!(":{}", service.port), "port": service.port, "plugin": service.plugin_name().unwrap_or(""),
                "status": if suspended { "suspended" } else if session.is_some() { "running" } else { state.phase },
                "err": if suspended { "port_not_granted" } else { state.error.or(counts.last_error).unwrap_or("") },
                "compression": service.compression.unwrap_or(state.targets.default_compression),
                "compression_enabled": session.map(|s| s.compression[index]),
                "compressible":service.compressible, "compression_inherited":service.compression.is_none(),
                "report_backend": service.report_backend,
                "backend_http2": service.backend_http2(),
                "target_per_request": service.target_per_request(),
                "backend_reporting": service.report_backend && session.is_some_and(|s| s.reports) && !suspended,
                "work": counts,
            }));
            if service.plugin_name() == Some("http_proxy") {
                let trust = if service.forward_custom_ca() { "configured" } else { "system" };
                services.last_mut().unwrap()["forward_https_ca"] = trust.into();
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
            "gateway_compression": session.map(|s| s.gateway_compression),
            "dynamic_compression":self.0.dynamic_compression,
            "compression_reload_ready":self.0.dynamic_compression && session.is_some(),
            "dynamic_services": self.0.dynamic_services,
            "dynamic_pool": self.0.dynamic_pool,
            "dynamic_pool_limit": self.0.dynamic_pool_limit,
            "pool_limit_revision": session.and_then(|s| s.pool_limit_revision),
            "pool_requested": state.targets.pool_count,
            "pool_target": session.and_then(|s| s.pool_target),
            "pool_reload_ready": self.0.dynamic_pool && session.is_some_and(|s| s.updates.is_some()),
            "dynamic_plugins": self.0.dynamic_plugins,
            "service_reload_ready": self.0.dynamic_services && session.is_some_and(|s| s.updates.is_some()),
            "phase": state.phase, "last_error": state.error, "attempts": state.attempts,
            "uptime_seconds": self.0.started.elapsed().as_secs(),
            "run_id": session.map(|s| &s.run), "online_seconds": session.map(|s| s.since.elapsed().as_secs()),
            "encryption": self.0.encryption,
            "auth_method": if self.0.token { "token" } else if self.0.encryption == Encryption::Required { "mutual_tls" } else { "scram-sha-256" },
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
        if self.0.logger.enabled() { snapshot["logging"] = self.0.logger.snapshot(); }
        snapshot
    }
}

impl Session {
    pub(super) fn update_ports(&self, ports: u64) {
        self.active_ports.store(ports, Ordering::Release);
    }

    pub(super) fn work(self: &Arc<Self>, index: usize) -> Work {
        self.services[index].lock().unwrap().pending += 1;
        Work {
            session: self.clone(),
            index,
            active: false,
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
    error: Option<&'static str>,
}

impl Work {
    pub(super) fn policy_closed(mut self) {
        let mut counts = self.session.services[self.index].lock().unwrap();
        if self.active { counts.active -= 1; } else { counts.pending -= 1; }
        counts.policy_closed = counts.policy_closed.saturating_add(1);
        self.error = None;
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

    pub(super) fn complete(mut self, stats: RelayStats) {
        let mut counts = self.session.services[self.index].lock().unwrap();
        counts.active -= 1;
        counts.completed = counts.completed.saturating_add(1);
        counts.sent_plain = counts.sent_plain.saturating_add(stats.sent_plain);
        counts.sent_framed = counts.sent_framed.saturating_add(stats.sent_framed);
        counts.received_plain = counts.received_plain.saturating_add(stats.received_plain);
        counts.received_framed = counts.received_framed.saturating_add(stats.received_framed);
        let mut traffic = self.session.traffic.lock().unwrap();
        traffic.sent_plain = traffic.sent_plain.saturating_add(stats.sent_plain);
        traffic.sent_framed = traffic.sent_framed.saturating_add(stats.sent_framed);
        traffic.received_plain = traffic.received_plain.saturating_add(stats.received_plain);
        traffic.received_framed = traffic.received_framed.saturating_add(stats.received_framed);
        self.error = None;
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let Some(error) = self.error else { return };
        let mut counts = self.session.services[self.index].lock().unwrap();
        if self.active {
            counts.active -= 1;
        } else {
            counts.pending -= 1;
        }
        counts.failed = counts.failed.saturating_add(1);
        if error == "backend_connect" {
            counts.backend_errors = counts.backend_errors.saturating_add(1);
        }
        counts.last_error = Some(error);
    }
}
