//! Gateway-owned shared listeners. Only the authenticated device and named service
//! can attach to a configured route. One TCP listener per public port.
mod balance;
mod connect;
mod health;
mod http;
mod http_pool;
mod reload;
mod sites;
use crate::config::{Field, HttpsInput, ServerConfig, ServiceKind};
use anyhow::{ensure, Context, Result};
use rfrp_http::routing::{client_hello, domain, domain_pattern};
use serde::Deserialize;
pub use sites::SiteCertificates;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{atomic::AtomicUsize, Arc},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, DuplexStream},
    net::{TcpListener, TcpStream},
    sync::{mpsc, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

const HEAD: Duration = Duration::from_secs(10);
const QUEUE: usize = 32;
const MAX_MEMBERS: usize = 32;
const MAX_VISITORS: usize = 512;

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    #[serde(rename = "type")]
    kind: ServiceKind,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub(crate) port: u16,
    #[serde(default, deserialize_with = "crate::config::env::scalar")]
    host: String,
    connect_port: Option<u16>,
    #[serde(default = "root")]
    path: String,
    #[serde(default, deserialize_with = "crate::config::env::scalar")]
    client: String,
    user: Option<String>,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    service: String,
    #[serde(default)]
    replicas: Vec<Replica>,
    #[serde(default = "default_weight")]
    weight: u16,
    balance: Option<balance::Strategy>,
    health_path: Option<String>,
    health: Option<health::Policy>,
    basic_auth: Option<BasicAuth>,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Replica {
    #[serde(default = "default_weight")]
    weight: u16,
    #[serde(default)]
    client: String,
    user: Option<String>,
    service: String,
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct BasicAuth {
    user: String,
    password: String,
}

fn root() -> String {
    "/".into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Tcp,
    Plain,
    Passthrough,
    Terminate,
    Connect,
    SecureConnect,
}

fn default_weight() -> u16 {
    1
}

// ':' cannot occur in token instance IDs. Keep user-bound routes distinct
// even while that user is revoked or absent from the current account table.
pub(crate) fn user_selector(name: &str) -> String {
    format!("user:{name}")
}

impl Rule {
    pub(crate) fn users(&self) -> impl Iterator<Item = &str> {
        self.user.as_deref().into_iter().chain(self.replicas.iter().filter_map(|r| r.user.as_deref()))
    }

    fn weight(&self, i: usize) -> u16 {
        if i == 0 {
            self.weight
        } else {
            self.replicas[i - 1].weight
        }
    }
    fn strategy(&self) -> balance::Strategy {
        self.balance.unwrap_or(match self.mode() {
            Mode::Plain | Mode::Terminate => balance::Strategy::RoundRobin,
            _ => balance::Strategy::LeastConn,
        })
    }
    fn mode(&self) -> Mode {
        if self.kind == ServiceKind::Tcp {
            Mode::Tcp
        } else if self.kind == ServiceKind::Tcpmux {
            if self.cert_file.is_some() {
                Mode::SecureConnect
            } else {
                Mode::Connect
            }
        } else if self.kind == ServiceKind::Http {
            Mode::Plain
        } else if self.cert_file.is_some() {
            Mode::Terminate
        } else {
            Mode::Passthrough
        }
    }

    fn destinations(&self) -> impl Iterator<Item = Destination> + '_ {
        self.destination_refs()
            .map(|(client, service, kind, port)| Destination {
                port,
                kind,
                client: client.into(),
                service: service.into(),
            })
    }

    pub(crate) fn destination_refs(
        &self,
    ) -> impl Iterator<Item = (&str, &str, ServiceKind, u16)> + '_ {
        std::iter::once((&self.client, &self.service))
            .chain(self.replicas.iter().map(|r| (&r.client, &r.service)))
            .map(|(client, service)| (client.as_str(), service.as_str(), self.kind, self.port))
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Destination {
    port: u16,
    kind: ServiceKind,
    client: String,
    service: String,
}

fn literal_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 1024
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b))
        && !path.contains("//")
        && !path.split('/').any(|s| matches!(s, "." | ".."))
}

pub(crate) fn validate(config: &mut ServerConfig, file: &Path) -> Result<()> {
    let reserved = config.listener_ports();
    let mut modes = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut memberships = 0;
    let mut certs = HashMap::new();
    let accounts: HashMap<_, _> = config.auth.iter().flat_map(|auth| auth.accounts())
        .filter(|(_, a)| a.enabled()).map(|(name, a)| (name.map(str::to_owned), a.ports())).collect();
    ensure!(
        config.routes.len() <= 1024,
        "at most 1024 virtual host rules are allowed"
    );
    for (index, rule) in config.routes.iter_mut().enumerate() {
        let field = |name: &str| Field(format!("routes[{index}].{name}"));
        let invalid = |name: &str, message: &'static str| crate::config::invalid(field(name).0, message);
        let members = std::iter::once((&mut rule.client, &rule.user))
            .chain(rule.replicas.iter_mut().map(|r| (&mut r.client, &r.user)));
        for (i, (client, user)) in members.enumerate() {
            if let Some(user) = user {
                let key = if i == 0 { "user".into() } else { format!("replicas[{}].user", i - 1) };
                if !client.is_empty() || !crate::scram::valid_name(user)
                    || config.auth.is_none() {
                    return Err(invalid(&key, "set user to an account name under [auth.users] and remove client"));
                }
                *client = user_selector(user);
            } else if config.auth.is_some() && client.starts_with("user:") {
                let key = if i == 0 { "client".into() } else { format!("replicas[{}].client", i - 1) };
                return Err(invalid(&key, "use user for a named account, without a prefix"));
            }
        }
        if !rule.kind.routed() && !rule.kind.is_tcp() {
            return Err(invalid(
                "type",
                "use 'tcp', 'http', 'https' or 'tcpmux' for a shared port",
            ));
        }
        if rule.kind.is_tcp() {
            let misplaced = [
                (!rule.host.is_empty(), "host"), (rule.path != "/", "path"),
                (rule.cert_file.is_some(), "cert_file"), (rule.key_file.is_some(), "key_file"),
                (rule.health_path.is_some(), "health_path"),
            ];
            if let Some((_, field)) = misplaced.into_iter().find(|(present, _)| *present) {
                return Err(invalid(
                    field,
                    "a TCP pool selects members by port. Remove HTTP fields and certificates",
                ));
            }
        } else {
            rule.host = domain_pattern(&rule.host).with_context(|| field("host"))?;
        }
        if let Some(policy) = &rule.health {
            policy.validate(rule, index)?;
        } else if rule.health_path.is_some() {
            rule.health = Some(health::Policy::http());
        }
        if rule.kind == ServiceKind::Tcpmux {
            if rule.connect_port.unwrap_or_default() == 0 {
                return Err(invalid(
                    "connect_port",
                    "set connect_port to the requested CONNECT destination port, e.g. 22",
                ));
            }
            if rule.path != "/" || rule.health_path.is_some() {
                return Err(invalid(if rule.path != "/" { "path" } else { "health_path" },
                    "tcpmux routes use a host and connect_port. Remove HTTP path and health_path settings"));
            }
        } else if rule.connect_port.is_some() {
            return Err(invalid(
                "connect_port",
                "connect_port only applies to type = 'tcpmux'",
            ));
        }
        if rule.port == 0 || reserved.contains(&rule.port) {
            return Err(invalid(
                "port",
                "choose a nonzero port separate from the control, dashboard and metrics ports",
            ));
        }
        memberships += 1 + rule.replicas.len();
        if rule.replicas.len() >= MAX_MEMBERS || memberships > 2048 {
            return Err(invalid(
                "replicas",
                "at most 32 members per route and 2048 memberships per gateway",
            ));
        }
        let mut members = std::collections::HashSet::new();
        for (i, dest) in rule.destinations().enumerate() {
            let key = |name: &str| {
                if i == 0 {
                    name.to_owned()
                } else {
                    format!("replicas[{}].{name}", i - 1)
                }
            };
            if !(1..=1000).contains(&rule.weight(i)) {
                return Err(invalid(
                    &key("weight"),
                    "choose a load balancing weight from 1 to 1000",
                ));
            }
            if dest.client.starts_with("ssh:") {
                if config.ssh.is_none() {
                    return Err(invalid(
                        &key("client"),
                        "configure [ssh] and a matching SSH user before using ssh: identities",
                    ));
                }
            } else if let Some(auth) = &mut config.auth {
                let user = dest.client.strip_prefix("user:");
                if user.is_none() && !crate::scram::valid_name(&dest.client) {
                    return Err(invalid(&key("client"), "set client to the instance ID for global access or user to a named account"));
                }
                let account = user.map(str::to_owned);
                if auth.warnings.len() < 32 && !accounts.get(&account)
                    .is_some_and(|ports| ports.binary_search(&rule.port).is_ok()) {
                    let owner = user.unwrap_or("global access");
                    auth.warnings.push((field(&key(if user.is_some() { "user" } else { "client" })).0,
                        format!("route remains inactive for {owner}. Check account status and allow_ports for port {}", rule.port)));
                }
            } else if dest.client.is_empty()
                || dest.client.len() > 128
                || dest.client.chars().any(char::is_control)
            {
                return Err(invalid(
                    &key("client"),
                    "set client to the device grant name",
                ));
            }
            if dest.service.is_empty()
                || dest.service.len() > 128
                || dest.service.chars().any(char::is_control)
            {
                return Err(invalid(
                    &key("service"),
                    "use a service name of 1–128 bytes without control characters",
                ));
            }
            if !members.insert(dest) {
                return Err(invalid(
                    "replicas",
                    "each client and service pair must appear only once per route",
                ));
            }
        }
        if rule.cert_file.is_some() != rule.key_file.is_some() {
            return Err(invalid(
                if rule.cert_file.is_some() {
                    "cert_file"
                } else {
                    "key_file"
                },
                "provide cert_file and key_file together or remove both",
            ));
        }
        if rule.kind == ServiceKind::Http && rule.cert_file.is_some() {
            return Err(invalid(
                "cert_file",
                "use type = 'https' for a visitor certificate",
            ));
        }
        if rule
            .health_path
            .as_ref()
            .is_some_and(|path| !literal_path(path) || rule.mode() == Mode::Passthrough)
        {
            return Err(invalid(
                "health_path",
                "use an HTTP path such as /ready. TLS passthrough cannot inspect responses",
            ));
        }
        if rule.host.starts_with('*')
            && (!rule.host.starts_with("*.")
                || !rule.host[2..].contains('.')
                || rule.mode() == Mode::Terminate)
        {
            return Err(invalid("host", "use a single-label wildcard like *.example.com. HTTPS termination requires an exact name"));
        }
        if let Some(auth) = &rule.basic_auth {
            if !matches!(rule.mode(), Mode::Terminate | Mode::SecureConnect)
                || auth.user.trim().is_empty()
                || auth.user.contains(':')
                || auth.password.trim().is_empty()
            {
                return Err(invalid(
                    "basic_auth",
                    "provide gateway cert_file and key_file, a nonempty user without ':' and a password",
                ));
            }
        }
        if !literal_path(&rule.path) {
            return Err(invalid(
                "path",
                "expected a literal /path prefix without query or dot segments",
            ));
        }
        if rule.path != "/" && rule.path.ends_with('/') {
            rule.path.pop();
        }
        if rule.mode() == Mode::Passthrough && rule.path != "/" {
            return Err(invalid("path","SNI passthrough cannot inspect paths. Set cert_file and key_file on the gateway for HTTPS path routing"));
        }
        if modes
            .insert(rule.port, rule.mode())
            .is_some_and(|m| m != rule.mode())
        {
            return Err(invalid(
                "port",
                "choose a single protocol and TLS mode per shared port",
            ));
        }
        if !seen.insert((
            rule.port,
            rule.host.clone(),
            rule.path.clone(),
            rule.connect_port,
        )) {
            return Err(invalid(
                if rule.kind.is_tcp() { "port" } else { "host" },
                "duplicate route. Use replicas for multiple backends on the same route or TCP port",
            ));
        }
        let cert_host = if rule.kind == ServiceKind::Tcpmux {
            String::new()
        } else {
            rule.host.clone()
        };
        if let (Some(cert), Some(key)) = (&mut rule.cert_file, &mut rule.key_file) {
            if cert.as_os_str().is_empty() || key.as_os_str().is_empty() {
                return Err(invalid(if cert.as_os_str().is_empty() { "cert_file" } else { "key_file" },
                    "set a nonempty path to the visitor TLS certificate and key, or remove both fields"));
            }
            let dir = file.parent().unwrap_or(Path::new("."));
            *cert = dir.join(&*cert);
            *key = dir.join(&*key);
            let pair = (cert.clone(), key.clone());
            if certs
                .insert((rule.port, cert_host), pair.clone())
                .is_some_and(|p| p != pair)
            {
                return Err(invalid(
                    "cert_file",
                    "use one certificate per CONNECT listener or per HTTPS hostname and port",
                ));
            }
        }
    }
    ensure!(modes.len() <= 64, "at most 64 shared ports are allowed");
    Ok(())
}

pub(crate) type HttpPeer = Arc<std::sync::Mutex<Option<SocketAddr>>>;

pub(crate) enum Stream {
    Tcp(TcpStream),
    TcpProbe {
        reply: tokio::sync::oneshot::Sender<bool>,
        timeout_ms: u64,
    },
    Http {
        socket: DuplexStream,
        cancel: tokio_util::sync::CancellationToken,
        probe: bool,
        current_peer: Option<HttpPeer>,
    },
    Tls(TcpStream, Vec<u8>),
    Connect(connect::Pending),
}

impl Stream {
    pub(crate) fn http(socket: DuplexStream, probe: bool) -> (Self, tokio_util::sync::DropGuard) {
        let cancel = tokio_util::sync::CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        (Self::Http { socket, cancel, probe, current_peer: None }, guard)
    }
}

type Job = (Stream, SocketAddr, Option<Load>);
type Sender = mpsc::Sender<Job>;
pub(crate) use balance::Load;
#[derive(Default)]
struct Entry {
    reserved: bool,
    active: Option<Sender>,
    http_pool: Option<Arc<http_pool::Pool>>,
    inflight: Arc<AtomicUsize>,
}
type Slot = Arc<std::sync::Mutex<Entry>>;

fn current(slot: &Slot) -> Option<Sender> {
    slot.lock().unwrap().active.clone()
}

pub(crate) struct Subscription {
    pub port: u16,
    pub kind: ServiceKind,
    pub hosts: Vec<String>,
    pub status: RouteStatus,
    pub incoming: mpsc::Receiver<Job>,
    pending: Option<Sender>,
    slot: Slot,
}

impl Subscription {
    pub(crate) fn reset_pool(&self, enabled: bool) {
        let next = enabled.then(|| Arc::new(http_pool::Pool::default()));
        let prior = std::mem::replace(&mut self.slot.lock().unwrap().http_pool, next);
        drop(prior);
    }

    pub(crate) fn evict_idle(&self) -> bool {
        let pool = self.slot.lock().unwrap().http_pool.clone();
        pool.is_some_and(|pool| pool.evict())
    }

    pub(crate) fn expire_idle(&self) {
        let pool = self.slot.lock().unwrap().http_pool.clone();
        if let Some(pool) = pool { pool.expire(); }
    }

    pub fn publish(&mut self) {
        self.slot.lock().unwrap().active = self.pending.take();
        if let Some(route) = self.status.route() {
            for check in route.paths.iter().filter_map(|b| b.check.as_ref()) {
                check.changed.notify_one();
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let old = std::mem::take(&mut *self.slot.lock().unwrap());
        drop(old);
    }
}

#[derive(Clone)]
pub(crate) struct Hub {
    current: Arc<std::sync::RwLock<Arc<Generation>>>,
    changed: Arc<tokio::sync::watch::Sender<u64>>,
    // All shared listeners together may retain at most half a session's
    // work capacity. A full idle budget never blocks a fresh request.
    idle_http: Arc<Semaphore>,
    pub(crate) sites: Option<SiteCertificates>,
}

struct Generation {
    revision: u64,
    rules: Vec<Rule>,
    routes: HashMap<Destination, Arc<Route>>,
    // Registrations may remain connected while their last route is absent.
    detached: HashMap<Destination, std::sync::Weak<std::sync::Mutex<Entry>>>,
    ports: HashMap<u16, Arc<Table>>,
}

#[cfg(test)]
impl Default for Hub {
    fn default() -> Self {
        Self::new(&[]).unwrap()
    }
}
struct Route {
    passthrough: bool,
    hosts: Vec<String>,
    paths: Vec<Binding>,
    slot: Slot,
}

type Check = Arc<health::Check>;

#[derive(Clone)]
struct Binding {
    host: String,
    path: String,
    connect_port: Option<u16>,
    balance: balance::Strategy,
    weight: u16,
    check: Option<Check>,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum RouteState {
    Unchecked,
    Pending,
    Healthy,
    Unhealthy,
}

impl Binding {
    // The dashboard and the client must report the same threshold decision.
    fn state(&self, owner: Option<&Sender>) -> RouteState {
        let Some(check) = &self.check else { return RouteState::Unchecked };
        match owner.and_then(|tx| check.status(tx)) {
            None => RouteState::Pending,
            Some(true) => RouteState::Healthy,
            Some(false) => RouteState::Unhealthy,
        }
    }
}

/// Per-registration totals only. Hosts, paths and other members stay on the gateway.
#[derive(Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HealthCounts {
    pub healthy: u16,
    pub unhealthy: u16,
    pub pending: u16,
    pub unchecked: u16,
}

pub(crate) struct HealthView(Arc<Generation>);

impl Hub {
    pub(crate) fn health_view(&self) -> HealthView {
        HealthView(self.generation())
    }
}

impl HealthView {
    pub(crate) fn revision(&self) -> u64 { self.0.revision }

    pub(crate) fn counts(&self, status: &RouteStatus) -> HealthCounts {
        let mut counts = HealthCounts::default();
        let owner = status.owner.upgrade();
        if let Some(route) = self.0.routes.get(&status.destination) {
            for binding in &route.paths {
                match binding.state(owner.as_ref()) {
                    RouteState::Unchecked => counts.unchecked += 1,
                    RouteState::Pending => counts.pending += 1,
                    RouteState::Healthy => counts.healthy += 1,
                    RouteState::Unhealthy => counts.unhealthy += 1,
                }
            }
        }
        counts
    }
}

#[derive(Clone)]
pub struct RouteStatus {
    hub: Hub,
    destination: Destination,
    owner: mpsc::WeakSender<Job>,
}

impl RouteStatus {
    fn route(&self) -> Option<Arc<Route>> {
        self.hub
            .current
            .read()
            .unwrap()
            .routes
            .get(&self.destination)
            .cloned()
    }

    pub fn hosts(&self) -> Vec<String> {
        self.route().map(|r| r.hosts.clone()).unwrap_or_default()
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let owner = self.owner.upgrade();
        let Some(route) = self.route() else {
            return serde_json::json!([]);
        };
        route
            .paths
            .iter()
            .map(
                |binding| {
                    let Binding {host, path, connect_port, balance, weight, ..} = binding;
                    let state = binding.state(owner.as_ref());
                    let mut row =
                        serde_json::json!({"state":state,"balance":balance,"weight":weight});
                    if !host.is_empty() {
                        row["host"] = host.clone().into();
                        if let Some(port) = connect_port {
                            row["connect_port"] = (*port).into();
                        } else {
                            row["path"] = path.clone().into();
                        }
                    }
                    row
                },
            )
            .collect()
    }
}

impl Generation {
    fn prior_check(&self, rule: &Rule, slot: &Slot) -> Option<Check> {
        let paths = self.ports.get(&rule.port)?.hosts.get(&rule.host)?;
        let (_, group) = paths.iter().find(|(path, group)| {
            path == &rule.path
                && group.connect_port == rule.connect_port
                && group.health == rule.health
                && group.health_path == rule.health_path
        })?;
        group
            .members
            .iter()
            .find(|m| Arc::ptr_eq(&m.slot, slot))?
            .healthy
            .clone()
    }

    fn build(rules: Vec<Rule>, previous: Option<&Self>, revision: u64) -> Self {
        let mut routes = HashMap::new();
        let mut detached = HashMap::new();
        if let Some(old) = previous {
            detached.extend(
                old.detached
                    .iter()
                    .filter(|(_, slot)| slot.strong_count() > 0)
                    .map(|(key, slot)| (key.clone(), slot.clone())),
            );
            detached.extend(
                old.routes
                    .iter()
                    .map(|(key, r)| (key.clone(), Arc::downgrade(&r.slot))),
            );
        }
        let mut tables = HashMap::new();
        for (rule_id, r) in rules.iter().enumerate() {
            let table = tables.entry(r.port).or_insert_with(|| Table {
                hosts: HashMap::new(),
                mode: r.mode(),
            });
            let mut members = Vec::with_capacity(1 + r.replicas.len());
            for (index, dest) in r.destinations().enumerate() {
                let identity = balance::identity(&dest.client, &dest.service);
                let route = routes.entry(dest).or_insert_with_key(|key| Route {
                    passthrough: r.mode() == Mode::Passthrough,
                    hosts: vec![],
                    paths: vec![],
                    slot: detached
                        .remove(key)
                        .and_then(|s| s.upgrade())
                        .unwrap_or_default(),
                });
                if !r.host.is_empty() && !route.hosts.contains(&r.host) {
                    route.hosts.push(r.host.clone());
                }
                let healthy = r.health.as_ref().map(|_| {
                    previous
                        .and_then(|old| old.prior_check(r, &route.slot))
                        .unwrap_or_default()
                });
                let weight = r.weight(index);
                members.push(Member {
                    slot: route.slot.clone(),
                    weight,
                    identity,
                    healthy: healthy.clone(),
                });
                route.paths.push(Binding {
                    host: r.host.clone(),
                    path: r.path.clone(),
                    connect_port: r.connect_port,
                    balance: r.strategy(),
                    weight,
                    check: healthy,
                });
            }
            let auth = r.basic_auth.as_ref().and_then(|login| {
                rfrp_proxy::Credentials::configured(&login.user, &login.password)
            });
            table.hosts.entry(r.host.clone()).or_default().push((
                r.path.clone(),
                Group {
                    rule_id,
                    members,
                    connect_port: r.connect_port,
                    scheduler: balance::Scheduler::new(r.strategy()),
                    health_path: r.health_path.clone(),
                    health: r.health.clone(),
                    auth,
                },
            ));
        }
        let ports = tables
            .into_iter()
            .map(|(port, mut table)| {
                if let Some(old) = previous.filter(|g| {
                    g.rules
                        .iter()
                        .filter(|r| r.port == port)
                        .eq(rules.iter().filter(|r| r.port == port))
                }) {
                    return (port, old.ports[&port].clone());
                }
                for paths in table.hosts.values_mut() {
                    paths.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
                }
                (port, Arc::new(table))
            })
            .collect();
        Self {
            revision,
            rules,
            ports,
            detached,
            routes: routes.into_iter().map(|(k, r)| (k, Arc::new(r))).collect(),
        }
    }
}

impl Hub {
    pub fn new(rules: &[Rule]) -> Result<Self> {
        let sites = SiteCertificates::new(rules)?;
        let (changed, _) = tokio::sync::watch::channel(1);
        Ok(Self {
            current: Arc::new(std::sync::RwLock::new(Arc::new(Generation::build(
                rules.to_vec(),
                None,
                1,
            )))),
            changed: Arc::new(changed),
            idle_http: Arc::new(Semaphore::new(crate::session::MAX_FLOWS / 2)),
            sites,
        })
    }

    fn generation(&self) -> Arc<Generation> {
        self.current.read().unwrap().clone()
    }

    pub fn shared_tcp(&self, port: u16) -> bool {
        self.current
            .read()
            .unwrap()
            .ports
            .get(&port)
            .is_some_and(|t| t.mode == Mode::Tcp)
    }

    pub fn authorize(
        &self,
        client: &str,
        service: &str,
        port: u16,
        kind: ServiceKind,
        input: Option<HttpsInput>,
    ) -> Result<()> {
        let dest = Destination {
            port,
            kind,
            client: client.to_owned(),
            service: service.to_owned(),
        };
        let generation = self.generation();
        let route = generation
            .routes
            .get(&dest)
            .context("no matching gateway route")?;
        ensure!(
            input != Some(HttpsInput::Tls) || route.passthrough,
            "visitor TLS already terminated on gateway"
        );
        ensure!(
            input != Some(HttpsInput::Http) || !route.passthrough,
            "visitor TLS requires termination"
        );
        Ok(())
    }
    pub fn subscribe(
        &self,
        client: &str,
        service: &str,
        port: u16,
        kind: ServiceKind,
    ) -> Result<Subscription> {
        let destination = Destination {
            port,
            kind,
            client: client.to_owned(),
            service: service.to_owned(),
        };
        let guard = self.current.read().unwrap();
        let route = guard
            .routes
            .get(&destination)
            .context("no matching gateway route")?;
        let (tx, incoming) = mpsc::channel(QUEUE);
        let mut slot = route.slot.lock().unwrap();
        ensure!(!slot.reserved, "route already active");
        slot.reserved = true;
        let status = RouteStatus {
            hub: self.clone(),
            destination,
            owner: tx.downgrade(),
        };
        Ok(Subscription {
            incoming,
            pending: Some(tx),
            port,
            kind,
            slot: route.slot.clone(),
            hosts: route.hosts.clone(),
            status,
        })
    }
}

struct Member {
    slot: Slot,
    weight: u16,
    identity: [u8; 32],
    // A probe result may only enable the exact registration it checked.
    healthy: Option<Check>,
}

struct Group {
    rule_id: usize,
    members: Vec<Member>,
    connect_port: Option<u16>,
    scheduler: balance::Scheduler,
    health_path: Option<String>,
    health: Option<health::Policy>,
    auth: Option<rfrp_proxy::Credentials>,
}

struct Table {
    hosts: HashMap<String, Vec<(String, Group)>>,
    mode: Mode,
}

struct Router {
    hub: Hub,
    port: u16,
    mode: Mode,
    tls: Option<sites::Listener>,
}

impl Table {
    fn routes(&self, host: &str) -> Option<&[(String, Group)]> {
        self.hosts
            .get(host)
            .or_else(|| {
                let (_, suffix) = host.split_once('.')?;
                self.hosts.get(&format!("*.{suffix}"))
            })
            .map(Vec::as_slice)
    }

    fn lookup(&self, host: &str, path: &str) -> Option<&Group> {
        self.routes(host)?
            .iter()
            .find(|(prefix, _)| {
                prefix == "/"
                    || path == prefix
                    || path
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('/'))
            })
            .map(|(_, slot)| slot)
    }
}

impl Router {
    fn table(&self) -> Arc<Table> {
        self.hub.current.read().unwrap().ports[&self.port].clone()
    }

    fn acceptor(&self) -> TlsAcceptor {
        self.tls
            .as_ref()
            .expect("TLS listener prepared at startup")
            .acceptor()
    }

    async fn serve(self: Arc<Self>, mut socket: TcpStream, peer: SocketAddr) -> Result<()> {
        socket.set_nodelay(true)?;
        match self.mode {
            Mode::Tcp => {
                let tx = self
                    .table()
                    .lookup("", "/")
                    .and_then(|group| group.choose(peer.ip()))
                    .context("TCP service unavailable")?;
                tx.try_send((Stream::Tcp(socket), peer))
                    .map_err(|_| anyhow::anyhow!("TCP service busy"))
            }
            Mode::Connect => {
                let local = socket.local_addr()?;
                connect::serve(socket, self, peer, local).await
            }
            Mode::SecureConnect => {
                let local = socket.local_addr()?;
                let stream = timeout(HEAD, self.acceptor().accept(socket)).await??;
                connect::serve(stream, self, peer, local).await
            }
            Mode::Plain => http::serve(socket, self, peer, None, false).await.map(drop),
            Mode::Terminate => {
                let stream = timeout(HEAD, self.acceptor().accept(socket)).await??;
                let host = domain(stream.get_ref().1.server_name().context("missing SNI")?)?;
                let http1 = stream.get_ref().1.alpn_protocol() != Some(b"h2");
                if let Some(visitor) = http::serve(stream, self, peer, Some(host), http1).await? {
                    crate::tls::finish_https(visitor, false).await?;
                }
                Ok(())
            }
            Mode::Passthrough => {
                let (host, prefix) = timeout(HEAD, client_hello(&mut socket)).await??;
                let table = self.table();
                let slot = host
                    .and_then(|s| domain(&s).ok())
                    .and_then(|s| table.lookup(&s, "/"));
                let Some(tx) = slot.and_then(|group| group.choose(peer.ip())) else {
                    timeout(HEAD, socket.write_all(&[21, 3, 3, 0, 2, 2, 112])).await??;
                    return Ok(());
                };
                tx.try_send((Stream::Tls(socket, prefix), peer))
                    .map_err(|_| anyhow::anyhow!("HTTPS service unavailable"))
            }
        }
    }
}

impl Hub {
    pub async fn bind(&self, ip: std::net::IpAddr) -> Result<Listeners> {
        let mut listeners = vec![];
        for (&port, table) in &self.generation().ports {
            let router = Arc::new(Router {
                hub: self.clone(),
                port,
                mode: table.mode,
                tls: self.sites.as_ref().and_then(|set| set.listener(port)),
            });
            let address = SocketAddr::new(ip, port);
            let listener = TcpListener::bind(address).await.with_context(|| {
                format!("cannot bind [[routes]] listener at {address}. Check proxy_bind and port availability")
            })?;
            listeners.push((listener, router));
        }
        Ok(Listeners(listeners))
    }
}

pub(crate) struct Listeners(Vec<(TcpListener, Arc<Router>)>);
impl Listeners {
    pub async fn run(self) -> Result<()> {
        if self.0.is_empty() {
            return std::future::pending().await;
        }
        let slots = Arc::new(Semaphore::new(MAX_VISITORS));
        let mut tasks = JoinSet::new();
        let probes = Arc::new(Semaphore::new(16));
        for (listener, router) in self.0 {
            let mut changes = router.hub.changed.subscribe();
            let probes = probes.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                let mut visitors=JoinSet::new();
                let mut checks=JoinSet::new();
                let mut table = router.table();
                health::spawn(&table,&mut checks,&probes);
                loop {
                    tokio::select! {
                        result=changes.changed()=>{
                            result?;
                            let next = router.table();
                            if Arc::ptr_eq(&table,&next) {continue;}
                            checks.shutdown().await;
                            table = next;
                            health::spawn(&table,&mut checks,&probes);
                        }
                        Some(result)=checks.join_next(), if !checks.is_empty()=>{result??;}
                        Some(_) = visitors.join_next(), if !visitors.is_empty()=>{},
                        result=listener.accept()=>{
                            let (socket,peer)=match result {
                                Ok(pair)=>pair,
                                Err(error) if error.kind()==std::io::ErrorKind::ConnectionAborted=>continue,
                                Err(error)=>break Err(anyhow::Error::from(error)),
                            };
                            if let Ok(permit)=slots.clone().try_acquire_owned(){
                                let router=router.clone();
                                visitors.spawn(async move{
                                    let _permit=permit;
                                    router.serve(socket,peer).await
                                });
                            }
                        }
                    }
                }
            });
        }
        tasks.join_next().await.context("no listeners")??
    }
}
