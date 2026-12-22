//! Native policy publication and connection admission share one short critical
//! section. Parsing files and waiting for old sessions happen outside it.
mod preview;
mod ports;
mod pool_limit;
mod settings;
mod users;
use crate::tls::auth::AccountId;
use settings::Scope;
pub(super) use pool_limit::{Change as LimitChange, Gate};
pub(super) use ports::Update;
mod rotation;
mod renewal;
use super::*;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::sync::watch;

type Grants = HashMap<String, Arc<Grant>>;

#[derive(Default)]
struct Policy {
    by_identity: Grants,
    deliveries: Grants,
    by_name: Grants,
}

impl Policy {
    // An offline issuer may have signed a stale grant. Only the current
    // device can transition to a new fingerprint, preserving its ports.
    fn check_deliveries(&self, old: &Self) -> Result<()> {
        for (previous, next) in &self.deliveries {
            let active = old.by_name.get(&next.name)
                .context("renewal requires an existing device grant")?;
            let continuing = active.previous_fingerprint.as_ref() == Some(previous)
                && active.fingerprint == next.fingerprint && active.renewal_der == next.renewal_der;
            ensure!(continuing || (active.fingerprint.as_ref() == Some(previous)
                       && active.previous_fingerprint.is_none() && active.ports == next.ports),
                    "renewal requires the current fingerprint and unchanged ports. Finish any previous delivery first");
        }
        Ok(())
    }

    fn new(grants: Vec<Grant>, old: Option<&Self>) -> Self {
        let mut next = Self::default();
        for g in grants {
            let identity = g.fingerprint.as_ref().unwrap_or(&g.name).clone();
            let previous = old.and_then(|p| p.by_identity.get(&identity));
            let grant = match previous {
                Some(v) if same_credentials(v, &g) && v.ports == g.ports
                        && v.previous_fingerprint == g.previous_fingerprint && v.renewal_der == g.renewal_der => v.clone(),
                _ => Arc::new(g),
            };
            next.by_name.insert(grant.name.clone(), grant.clone());
            if let Some(prev) = &grant.previous_fingerprint {
                next.deliveries.insert(prev.clone(), grant.clone());
            }
            next.by_identity.insert(identity, grant);
        }
        next
    }
}

fn same_credentials(a: &Grant, b: &Grant) -> bool {
    a.name == b.name && a.fingerprint == b.fingerprint && a.verifier == b.verifier
}

struct Endpoint {
    work_key: Option<Arc<work_auth::Material>>,
    default_mux: bool,
    owner: Arc<Owner>,
    mtls: bool,
    events: Option<std::sync::Weak<dyn Events>>,
    run: String,
    access: Arc<Semaphore>,
    access_stop: watch::Sender<()>,
    incoming: mpsc::Sender<Work>,
    ports: Vec<u16>,
    updates: Option<mpsc::Sender<Update>>,
    pool_limit: Option<mpsc::Sender<LimitChange>>,
    gate: Arc<Mutex<Gate>>,
    pool_allowed: bool,
    stats: Arc<PoolStats>,
    offers: Vec<Offer>,
    retire: watch::Sender<bool>,
}

struct Inner {
    channel: Arc<GatewayChannel>,
    pool_limit: usize,
    pool_revision: u64,
    last_pool_reload: Option<ReloadStatus>,
    tls_revision: u64,
    last_tls_reload: Option<ReloadStatus>,
    user_revision: u64,
    renewal: renewal::Status,
    revision: u64,
    last_reload: Option<ReloadStatus>,
    policy: Arc<Policy>,
    entries: HashMap<String, Endpoint>,
}

impl Inner {
    fn grant(&self, identity: &str, account: Option<&AccountId>) -> Option<&Arc<Grant>> {
        match (self.channel.as_ref(), account) {
            (GatewayChannel::Accounts(server), Some(id)) => server.grant(id),
            (GatewayChannel::Accounts(_), None) | (_, Some(_)) => None,
            (_, None) => self.policy.by_identity.get(identity),
        }
    }
}
// Only a writer that actually acquired the grant permit may publish status.
// Never retain candidate text, preview IDs, filenames or verifier diagnostics.
#[derive(Clone, serde::Serialize)]
struct ReloadStatus {
    phase: &'static str,
    revision: u64,
    guarded: bool,
    started_at_unix_ms: u64,
    finished_at_unix_ms: Option<u64>,
    retired_sessions: Option<usize>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_millis() as u64
}

struct Attempt<'a> {
    registry: &'a Registry,
    tls: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let mut inner = self.registry.0.lock().unwrap();
        let status = if self.tls { &mut inner.last_tls_reload } else { &mut inner.last_reload };
        let status = status.as_mut().expect("active reload attempt");
        status.phase = match status.phase {
            "validating" => "rejected",
            "retiring" => "cleanup_incomplete",
            phase => phase,
        };
        status.finished_at_unix_ms = Some(now_ms());
    }
}

#[derive(Clone)]
pub(super) struct Registry(Arc<Mutex<Inner>>, crate::ingress::Hub);

/// Read-only view of the identity used for new gateway handshakes.
/// Cloning this view never delegates config access or reload authority.
#[derive(Clone)]
pub struct GatewayCertificate(Registry);

impl GatewayCertificate {
    pub(super) fn new(registry: Registry) -> Self { Self(registry) }

    pub fn current(&self) -> Option<crate::tls::Certificate> {
        let registry = &self.0;
        let inner = registry.0.lock().unwrap();
        match inner.channel.as_ref() {
            GatewayChannel::Mtls(identity) => Some(identity.certificate),
            GatewayChannel::Accounts(server) => Some(server.current()),
            GatewayChannel::Scram => None,
        }
    }
}

// Bind the result to the credentials used for this handshake. A socket may
// sit idle before its Login or Work frame, even across a rotation and rollback.
pub(super) struct Admission {
    automatic: Option<watch::Receiver<(u64, [u8;32])>>,
    pub(super) grant: Arc<Grant>,
    tls_revision: u64,
    pub(super) account: Option<AccountId>,
    pub(super) method: &'static str,
    renewal: Option<([u8; 32], u64)>,
}

impl Admission {
    fn current_leaf(&self) -> bool {
        !self.automatic.as_ref().is_some_and(|rx| rx.has_changed().unwrap_or(true))
    }

    pub(super) fn delivery_only(&self, identity: &str) -> bool {
        self.renewal.is_some() || self.previous_fingerprint.as_deref() == Some(identity)
    }
}

// Route selectors, private ACLs and automatic-port hints have different
// scopes. An instance ID alone must never select a named user's resources.
pub(super) struct Owner {
    account: Option<AccountId>,
    pub(super) route: String,
    pub(super) allocation: String,
}

impl Owner {
    #[cfg(test)]
    pub(super) fn device(name: &str) -> Self {
        Self { account: None, route: name.into(), allocation: name.into() }
    }

    fn new(instance: &str, admission: &Admission) -> Self {
        let account = admission.account.clone();
        let (route, allocation) = match &account {
            Some(AccountId::User(name)) => {
                let route = crate::ingress::user_selector(name);
                let allocation = format!("{route}:{instance}");
                (route, allocation)
            }
            Some(_) => (instance.to_owned(), instance.to_owned()),
            None => (admission.name.clone(), admission.name.clone()),
        };
        Self { account, route, allocation }
    }

    pub(super) fn private(&self) -> Result<&str> {
        match &self.account {
            Some(id) => id.name().context("private access not granted"),
            None => Ok(&self.route),
        }
    }
}

// A child stream carries only the identity and run of its live parent.
// The server constructs this proof, never the peer's first frame.
#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Independent(&'a Admission),
    Multiplexed(&'a str),
}

impl Source<'_> {
    pub(super) fn mode(self) -> WorkMode {
        WorkMode::from_mux(matches!(self, Self::Multiplexed(_)))
    }
}

#[derive(Default)]
pub(super) struct SessionOptions {
    pub default_mux: bool,
    pub protocol: Protocol,
    pub quic: Option<Arc<quic::Counters>>,
    pub dynamic_ports: bool,
    pub dynamic_services: bool,
    pub dynamic_pool_limit: bool,
    pub pool_count: Option<usize>,
    pub multiplex: bool,
}

impl std::ops::Deref for Admission {
    type Target = Grant;
    fn deref(&self) -> &Grant { &self.grant }
}

pub(super) struct Lease {
    pub(super) owner: Arc<Owner>,
    registry: Registry,
    identity: String,
    run: String,
    pub(super) retired: watch::Receiver<bool>,
    pub(super) updates: mpsc::Receiver<Update>,
    pub(super) limits: mpsc::Receiver<LimitChange>,
    pub(super) gate: Arc<Mutex<Gate>>,
    pub(super) stats: Arc<PoolStats>,
}

fn service_ports(offers: &[Offer]) -> Vec<u16> {
    let mut ports: Vec<_> = offers.iter().map(Offer::effective_port).filter(|&p| p != 0).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

impl Lease {
    // Serialize withdrawal with policy publication. Finish any queued
    // acknowledgements first. A later revocation retires the session instead
    // of rebinding ports that this client has already given up.
    pub(super) fn begin_drain(&self, active_ports: &[u16]) -> Result<bool> {
        let mut inner = self.registry.0.lock().unwrap();
        let entry = inner.entries.get_mut(&self.identity)
            .filter(|e| e.run == self.run && !*e.retire.borrow()).context("inactive service lease")?;
        if !self.updates.is_empty() || !self.limits.is_empty() {
            return Ok(false);
        }
        entry.access.close();
        entry.updates = None;
        entry.ports.retain(|port| active_ports.contains(port));
        entry.stats.draining.store(true, Ordering::Relaxed);
        entry.stats.registered.store(0, Ordering::Relaxed);
        Ok(true)
    }

    // Installing the observer marks the end of admission. Before this point
    // there is no control loop to acknowledge incremental port changes.
    pub(super) fn activate(&self, admission: &Admission, events: &Arc<dyn Events>, key: Option<work_auth::Material>) -> Result<()> {
        let mut inner = self.registry.0.lock().unwrap();
        ensure!(admission.current_leaf() && inner.tls_revision == admission.tls_revision &&
                inner.grant(&self.identity, self.owner.account.as_ref()).is_some_and(|g| Arc::ptr_eq(g, &admission.grant)),
                "account changed during registration");
        let endpoint = inner.entries.get_mut(&self.identity)
            .filter(|e| e.run == self.run && !*e.retire.borrow()).context("inactive service lease")?;
        endpoint.work_key = key.map(Arc::new);
        endpoint.events = Some(Arc::downgrade(events));
        Ok(())
    }

    pub(super) fn grant_for_update(&self) -> Result<Arc<Grant>> {
        let inner = self.registry.0.lock().unwrap();
        ensure!(inner.entries.get(&self.identity).is_some_and(|e| e.run == self.run && !*e.retire.borrow()),
                "inactive service lease");
        inner.grant(&self.identity, self.owner.account.as_ref()).cloned().context("missing device grant")
    }

    pub(super) fn replace_ports(&self, grant: &Arc<Grant>, offers: &[Offer]) -> Result<()> {
        let ports = service_ports(offers);
        let mut inner = self.registry.0.lock().unwrap();
        ensure!(inner.grant(&self.identity, self.owner.account.as_ref()).is_some_and(|g| Arc::ptr_eq(g, grant)),
                "grant changed during service update");
        let endpoint = inner.entries.get_mut(&self.identity)
            .filter(|e| e.run == self.run && !*e.retire.borrow()).context("inactive service lease")?;
        endpoint.ports = ports;
        endpoint.stats.registered.store(offers.len(), Ordering::Relaxed);
        endpoint.stats.set_modes(offers);
        endpoint.offers = offers.to_vec();
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut inner = self.registry.0.lock().unwrap();
        if inner.entries.get(&self.identity).is_some_and(|e| e.run == self.run) {
            inner.entries.remove(&self.identity);
        }
    }
}

pub(super) struct AccessLease {
    pub owner: String,
    named_instance: bool,
    // Queued requests do not hold a retirement acknowledgement. A session
    // cannot wait for a slow provider dial before it releases its identity.
    session: watch::Receiver<()>,
    registry: std::sync::Weak<Mutex<Inner>>,
    identity: String,
    run: String,
    _permit: OwnedSemaphorePermit,
}

impl AccessLease {
    pub(super) fn instance(&self) -> &str {
        if self.named_instance { &self.identity } else { &self.owner }
    }
    pub fn closed(&self) -> bool { self.session.has_changed().unwrap_or(true) }
    pub async fn disconnected(&mut self) { let _ = self.session.changed().await; }
    pub fn activate(&self) -> Result<watch::Receiver<bool>> {
        let registry = self.registry.upgrade().context("gateway stopped")?;
        let inner = registry.lock().unwrap();
        let entry = inner.entries.get(&self.identity)
            .filter(|e| e.run == self.run && !*e.retire.borrow())
            .context("private access session expired")?;
        Ok(entry.retire.subscribe())
    }
}

impl Registry {
    pub(super) async fn watch_token(&self) {
        loop {
            let delay = match self.channel().as_ref() {
                GatewayChannel::Accounts(server) => server.renewal_delay(),
                _ => return,
            };
            tokio::time::sleep(delay).await;
        }
    }

    #[cfg(test)]
    pub(super) fn new(grants: Vec<Grant>) -> Self {
        Self::with_channel(grants, GatewayChannel::Scram, 4, Default::default())
    }

    pub(super) fn ingress(&self) -> &crate::ingress::Hub { &self.1 }

    pub(super) fn with_channel(grants: Vec<Grant>, channel: GatewayChannel,
                               pool_limit: usize, ingress: crate::ingress::Hub) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            channel: Arc::new(channel),
            pool_limit, pool_revision: 1, last_pool_reload: None,
            tls_revision: 1,
            user_revision: 1,
            last_tls_reload: None,
            renewal: renewal::Status::default(),
            revision: 1,
            last_reload: None,
            policy: Arc::new(Policy::new(grants, None)),
            entries: HashMap::new(),
        })), ingress)
    }

    pub(super) fn channel(&self) -> Arc<GatewayChannel> {
        self.0.lock().unwrap().channel.clone()
    }

    pub(super) async fn authenticate(
        &self, socket: Incoming, transport: &crate::config::Transport,
    ) -> Result<(Wire, String, Admission, Option<crate::oidc::Session>, Option<Message>)> {
        let (channel, tls_revision, user_revision, policy) = {
            let inner = self.0.lock().unwrap();
            (inner.channel.clone(), inner.tls_revision, inner.user_revision, inner.policy.clone())
        };
        let automatic = match channel.as_ref() {
            GatewayChannel::Accounts(server) => server.changes(),
            _ => None,
        };
        let (mut wire, identity) = match socket {
            Incoming::Tcp(socket) => channel.accept(socket, transport, &policy.by_identity).await?,
            Incoming::Quic(incoming) => quic::accept(incoming, &channel).await?,
        };
        use crate::tls::auth::Identity;
        let mut first = None;
        let (identity, account, oidc, renewal) = match identity {
            Identity::Work(header) => {
                ensure!(wire.quic().is_none(), "work authorization requires a separate TLS connection");
                let (key, run, owner) = {
                    let inner = self.0.lock().unwrap();
                    let entry = inner.entries.get(&header.instance)
                        .filter(|e| !*e.retire.borrow()).context("inactive work session")?;
                    let key = entry.work_key.clone().context("work authorization unavailable")?;
                    (key, entry.run.clone(), entry.owner.account.clone())
                };
                first = Some(header.verify(&mut wire, &key, &run).await?);
                (header.instance, owner, None, None)
            }
            Identity::Device(id) => (id, None, None, None),
            Identity::Account { account, instance, oidc } => (instance, Some(account), oidc, None),
            Identity::Renewal { account, instance, previous } =>
                (instance, Some(account), None, Some((previous, user_revision))),
        };
        let (grant, method) = match (channel.as_ref(), account.as_ref()) {
            (GatewayChannel::Accounts(server), Some(id)) => (server.grant(id), server.user_method(id)),
            (GatewayChannel::Mtls(_), None) => (policy.by_identity.get(&identity)
                .or_else(|| policy.deliveries.get(&identity)), "mtls"),
            (GatewayChannel::Scram, None) => (policy.by_identity.get(&identity), "scram"),
            _ => bail!("authentication method mismatch"),
        };
        let grant = grant.context("identity has no gateway grant")?.clone();
        ensure!(!automatic.as_ref().is_some_and(|rx| rx.has_changed().unwrap_or(true)), "gateway certificate rotated during authentication");
        ensure!(first.is_none() || method == "token", "work authorization requires Token");
        Ok((wire, identity, Admission { automatic, grant, tls_revision, account, method, renewal }, oidc, first))
    }

    pub(super) fn delivery(&self, identity: &str, admission: &Admission) -> Result<String> {
        let inner = self.0.lock().unwrap();
        if let Some(account) = &admission.account {
            let GatewayChannel::Accounts(server) = inner.channel.as_ref() else {
                bail!("account authentication withdrawn")
            };
            let (previous, certificate) = server.delivery(account).context("account delivery withdrawn")?;
            ensure!(inner.tls_revision == admission.tls_revision
                && admission.renewal == Some((previous, inner.user_revision))
                && server.grant(account).is_some_and(|g| Arc::ptr_eq(g, &admission.grant)),
                "account delivery changed during authentication");
            return Ok(certificate.to_owned());
        }
        ensure!(inner.tls_revision == admission.tls_revision &&
            inner.policy.deliveries.get(identity).is_some_and(|g| Arc::ptr_eq(g, &admission.grant)),
            "device delivery withdrawn during authentication");
        admission.renewal_der.clone().context("missing device renewal")
    }

    #[cfg(test)]
    pub(super) fn claim(
        &self, identity: &str, authenticated: &Admission, run: &str,
        offers: &[Offer], incoming: mpsc::Sender<Work>,
    ) -> Result<Lease> {
        self.claim_with_policy(identity, authenticated, run, offers, incoming, SessionOptions::default())
            .map(|(lease, _)| lease)
    }

    pub(super) fn claim_with_policy(
        &self, identity: &str, authenticated: &Admission, run: &str,
        offers: &[Offer], incoming: mpsc::Sender<Work>, options: SessionOptions,
    ) -> Result<(Lease, pool::Pool)> {
        let SessionOptions { dynamic_ports, dynamic_services, dynamic_pool_limit,
            pool_count: requested, multiplex, default_mux, quic, protocol } = options;
        let mut inner = self.0.lock().unwrap();
        // A socket that finished authenticating before a credential change must
        // not claim a new session, even if the old grant has since been restored.
        ensure!(!authenticated.delivery_only(identity), "old certificate is for renewal only");
        ensure!(authenticated.current_leaf() && inner.tls_revision == authenticated.tls_revision, "TLS identity changed during authentication");
        ensure!(inner.grant(identity, authenticated.account.as_ref()).is_some_and(|g| Arc::ptr_eq(g, &authenticated.grant)),
                "device grant changed during authentication");
        ensure!(!inner.entries.contains_key(identity), "device already connected");
        ensure!(inner.entries.len() < PoolStats::SESSION_LIMIT, "gateway session limit reached");
        ensure!(offers.len() <= MAX_SERVICES, "too many services");
        let (retire, retired) = watch::channel(false);
        let (sender, updates) = mpsc::channel(1);
        let (limit_tx, limits) = mpsc::channel(1);
        let gate = Arc::new(Mutex::new(Gate::default()));
        let stats = Arc::new(PoolStats {
            protocol,
            quic,
            tls: !matches!(inner.channel.as_ref(), GatewayChannel::Scram),
            multiplexed: multiplex,
            default_mux,
            registered: AtomicUsize::new(offers.len()),
            ..Default::default()
        });
        stats.set_modes(offers);
        let pool_allowed = !offers.is_empty() || dynamic_services;
        let mut pool = pool::Pool::new(if pool_allowed { inner.pool_limit } else { 0 }, stats.clone());
        if dynamic_pool_limit {
            ensure!(requested.is_some(), "missing pool count");
            pool.limit_revision = Some(inner.pool_revision);
        }
        if let Some(count) = requested { pool.resize(0, count); }
        let ports = service_ports(offers);
        let owner = Arc::new(Owner::new(identity, authenticated));
        inner.entries.insert(identity.to_owned(), Endpoint {
            work_key: None,
            default_mux,
            owner: owner.clone(), events: None, mtls: authenticated.method == "mtls",
            access: Arc::new(Semaphore::new(MAX_FLOWS)),
            access_stop: watch::channel(()).0,
            run: run.to_owned(), incoming, retire,
            ports, updates: dynamic_ports.then_some(sender),
            pool_limit: dynamic_pool_limit.then_some(limit_tx), gate: gate.clone(), pool_allowed,
            offers: offers.to_vec(), stats:stats.clone(),
        });
        Ok((Lease { owner, registry: self.clone(), identity: identity.to_owned(), run: run.to_owned(), retired, updates,
                   stats, gate, limits }, pool))
    }

    pub(super) fn access(&self, identity:&str, source:Source<'_>, run:&str) -> Result<AccessLease> {
        let inner=self.0.lock().unwrap();
        let entry=Self::active(&inner,identity,source,run)?;
        ensure!(source.mode().multiplexed() == entry.default_mux, "access connection does not match client default");
        let owner = entry.owner.private()?;
        Ok(AccessLease {owner:owner.to_owned(), named_instance: entry.owner.account.is_some(), session:entry.access_stop.subscribe(),
            registry:Arc::downgrade(&self.0),identity:identity.to_owned(),run:run.to_owned(),
            _permit:entry.access.clone().try_acquire_owned().context("private access limit reached")?})
    }

    fn active<'a>(inner:&'a Inner,identity:&str,source:Source<'_>,run:&str) -> Result<&'a Endpoint> {
        let entry = inner.entries.get(identity)
            .filter(|e| e.run == run && !*e.retire.borrow())
            .context("work connection does not match active device session")?;
        match source {
            Source::Independent(authenticated) => {
                ensure!(!authenticated.delivery_only(identity), "old certificate is for renewal only");
                ensure!(authenticated.current_leaf() && inner.tls_revision == authenticated.tls_revision, "TLS identity changed during authentication");
                ensure!(entry.owner.account == authenticated.account, "work account does not match control session");
                ensure!(inner.grant(identity, authenticated.account.as_ref()).is_some_and(|g| Arc::ptr_eq(g, &authenticated.grant)),
                        "work credentials changed during authentication");
                if authenticated.method == "token" {
                    entry.stats.work_authorized.fetch_add(1, Ordering::Relaxed);
                }
            }
            Source::Multiplexed(parent) => {
                ensure!(entry.stats.multiplexed && parent == run, "stream does not belong to this session");
            }
        }
        Ok(entry)
    }

    pub(super) fn dispatch(
        &self, identity: &str, source: Source<'_>, run: &str, work: Work,
    ) -> Result<()> {
        let inner = self.0.lock().unwrap();
        let entry=Self::active(&inner,identity,source,run)?;
        let mode = source.mode();
        let allowed = match &work {
            // A reply can race a policy update. Validate against the original
            // assignment before removing its ticket, not a newer service snapshot.
            Work::OnDemand { .. } if !entry.offers.is_empty() =>
                entry.stats.multiplexed || mode == WorkMode::Independent,
            Work::Standby { .. } if !entry.offers.is_empty() =>
                Offer::standby_mode(&entry.offers, entry.default_mux) == mode,
            _ => entry.stats.multiplexed == mode.multiplexed(),
        };
        ensure!(allowed, "work source does not match the selected transport");
        entry.incoming.try_send(work).map_err(|_| anyhow::anyhow!("work queue unavailable"))
    }

    #[cfg(test)]
    pub(super) fn grant(&self, id: &str) -> Admission {
        let inner = self.0.lock().unwrap();
        Admission { grant: inner.grant(id, None).unwrap().clone(), tls_revision: inner.tls_revision,
            automatic: None, account: None, method: "mtls", renewal: None }
    }
}

#[derive(Clone)]
pub struct GrantReloader {
    config: Arc<ServerConfig>,
    private: Arc<private::Directory>,
    path: Arc<PathBuf>,
    registry: Registry,
    writer: Arc<Semaphore>,
    preview_key: [u8; 32],
}

impl GrantReloader {
    pub(super) fn new(config: Arc<ServerConfig>, path: PathBuf, registry: Registry, writer: Arc<Semaphore>,
                      private: Arc<private::Directory>) -> Self {
        Self { config, private, path: Arc::new(path), registry, writer, preview_key: rand::random() }
    }

    pub fn summary(&self) -> (u64, usize) {
        let inner = self.registry.0.lock().unwrap();
        (inner.revision, inner.policy.by_name.len())
    }

    /// The current policy and most recent admitted write, captured together.
    pub fn reload_status(&self) -> (u64, usize, Value) {
        let (revision, count, last) = {
            let inner = self.registry.0.lock().unwrap();
            (inner.revision, inner.policy.by_name.len(), inner.last_reload.clone())
        };
        (revision, count, json!(last))
    }

    pub async fn reload(&self) -> Result<Value> {
        self.evaluate(false, None).await
    }

    pub async fn preview(&self) -> Result<Value> {
        self.evaluate(true, None).await
    }

    pub async fn apply_preview(&self, id: &str) -> Result<Value> {
        self.evaluate(false, Some(id)).await
    }

    async fn evaluate(&self, dry_run: bool, expected: Option<&str>) -> Result<Value> {
        if self.config.auth.is_some() {
            return Err(crate::config::reload::rejected("auth",
                "This gateway uses accounts. The grants command manages standalone device grants",
                "Preview changes with 'rfrps reload users --dry-run'."));
        }
        let permit = Arc::new(self.writer.clone().try_acquire_owned().context("another grant reload is in progress")?);
        let old = {
            let mut inner = self.registry.0.lock().unwrap();
            if !dry_run {
                inner.last_reload = Some(ReloadStatus {
                    phase: "validating", revision: inner.revision, guarded: expected.is_some(),
                    started_at_unix_ms: now_ms(), finished_at_unix_ms: None, retired_sessions: None,
                });
            }
            inner.policy.clone()
        };
        // Drop the attempt before releasing the writer, including on errors.
        let _attempt = (!dry_run).then(|| Attempt { registry: &self.registry, tls: false });
        let reloader = self.clone();
        let key = self.preview_key;
        // Retain the permit in the reader if a filesystem stalls. A timed-out
        // reader can never publish and cannot accumulate background work.
        let read_permit = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _read_permit = read_permit;
            let candidate = reloader.candidate(Scope::Grants)?;
            let next = Policy::new(candidate.grants, Some(&old));
            next.check_deliveries(&old)?;
            let plan = preview::Plan::new(&old, &next, &key, dry_run);
            Ok::<_, anyhow::Error>((old, next, plan))
        });
        let (old, next, mut plan) = timeout(Duration::from_secs(5), read)
            .await.context("grant validation timed out, policy unchanged")?
            .context("grant validation task failed")??;
        let count = next.by_name.len();
        let (added, removed, changed, truncated) = (plan.added, plan.removed, plan.changed, plan.truncated);
        let updates = ports::changes(&self.registry.0.lock().unwrap(), &next);
        let listeners = ports::prepare(self, &updates, dry_run).await?;
        plan.ports(&updates);
        let mut applying = Vec::new();
        let (revision, affected, retiring, preview_id, changes) = {
            let mut inner = self.registry.0.lock().unwrap();
            ensure!(updates == ports::changes(&inner, &next),
                    "sessions changed during grant reload, run again");
            let mut retiring = Vec::new();
            let mut sessions = Vec::new();
            for (id, endpoint) in &inner.entries {
                let allowed = next.by_identity.get(id).is_some_and(|g| {
                    old.by_identity.get(id).is_some_and(|prev| same_credentials(prev, g))
                        && (endpoint.updates.is_some()
                            || endpoint.ports.iter().all(|port| g.ports.binary_search(port).is_ok()))
                });
                if !allowed || *endpoint.retire.borrow() {
                    let name = old.by_identity.get(id).map_or("", |grant| grant.name.as_str());
                    sessions.push((name, endpoint.run.as_str()));
                    if !dry_run {
                        retiring.push(endpoint.retire.clone());
                    }
                }
            }
            let affected = sessions.len();
            let (preview_id, changes) = plan.finish(inner.revision, &mut sessions, expected)?;
            if !dry_run {
                if added + removed + changed != 0 {
                    inner.revision = inner.revision.checked_add(1).context("grant revision overflow")?;
                    inner.policy = Arc::new(next);
                }
                for signal in &retiring {
                    signal.send_replace(true);
                }
                let revision = inner.revision;
                applying = ports::publish_all(&inner, revision, &updates, listeners);
                let status = inner.last_reload.as_mut().expect("active grant attempt");
                status.phase = "retiring";
                status.revision = revision;
                status.retired_sessions = Some(affected);
            }
            (inner.revision, affected, retiring, preview_id, changes)
        };
        let mut result = json!({
            "revision":revision, "authorizedAgents":count, "added":added, "removed":removed,
            "changed":changed, "retiredSessions":affected,
        });
        if !updates.is_empty() {
            result["suspendedMappings"] = updates.iter().map(|u| u.suspended_count).sum::<usize>().into();
            result["resumedMappings"] = updates.iter().map(|u| u.bindings.len()).sum::<usize>().into();
        }
        if dry_run {
            result["dryRun"] = true.into();
            result["previewId"] = preview_id.into();
            result["changes"] = json!(changes);
            result["changesTruncated"] = truncated.into();
            return Ok(result);
        }
        if expected.is_some() {
            result["appliedPreviewId"] = preview_id.into();
        }
        timeout(Duration::from_secs(5), async {
            let (updated, ()) = tokio::join!(ports::finish_all(&mut applying), async {
                for signal in retiring {
                    signal.closed().await;
                }
            });
            updated
        }).await.with_context(|| format!("grants revision {revision} applied, session cleanup timed out"))?
            .with_context(|| format!("grants revision {revision} applied, port update interrupted"))?;
        self.registry.0.lock().unwrap().last_reload.as_mut().expect("active grant attempt").phase =
            if added + removed + changed == 0 { "unchanged" } else { "applied" };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_access_cannot_attach_to_a_replacement_session() {
        let grant = serde_json::from_value(json!({"name":"laptop","ports":[]})).unwrap();
        let registry = Registry::new(vec![grant]);
        let auth = registry.grant("laptop");
        let (tx, _rx) = mpsc::channel(1);
        let lease = registry.claim("laptop",&auth,"old",&[],tx.clone()).unwrap();
        let source = Source::Independent(&auth);
        assert!(registry.access("laptop",source,"wrong").is_err());
        let queued = registry.access("laptop",source,"old").unwrap();
        let active = queued.activate().unwrap();
        drop(lease);
        let _replacement = registry.claim("laptop",&auth,"new",&[],tx).unwrap();
        assert!(queued.closed());
        assert!(queued.activate().is_err());
        assert!(active.has_changed().is_err());
        assert!(registry.access("laptop",source,"new").is_ok());
    }

    #[test]
    fn delivery_only_identity_cannot_claim_work_or_outlive_policy() {
        let make = |prev: &str, port| serde_json::from_value(json!({
            "name":"nas", "fingerprint":"new", "previous_fingerprint":prev,
            "renewal_der":"opaque", "ports":[port]
        })).unwrap();
        let old = Policy::new(vec![serde_json::from_value(json!({
            "name":"nas","fingerprint":"old","ports":[6000]
        })).unwrap()], None);
        let candidate = |prev, port| Policy::new(vec![make(prev,port)], Some(&old));
        assert!(candidate("stale",6000).check_deliveries(&old).is_err());
        assert!(candidate("old",6001).check_deliveries(&old).is_err());
        candidate("old",6000).check_deliveries(&old).unwrap();
        let registry = Registry::new(vec![make("old",6000)]);
        let auth = Admission {
            grant: registry.0.lock().unwrap().policy.deliveries["old"].clone(), tls_revision:1,
            automatic: None, account: None, method: "mtls", renewal: None,
        };
        assert_eq!(registry.delivery("old", &auth).unwrap(), "opaque");
        let (sender, mut queue) = mpsc::channel(1);
        assert!(registry.claim("old", &auth, "run", &[], sender.clone()).is_err());
        let _lease = registry.claim("new", &registry.grant("new"), "run", &[], sender).unwrap();
        let work = Work::Standby { mode: WorkMode::Independent, requested:1, revision:None, limit_revision:None, wire:Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("old", Source::Independent(&auth), "run", work).is_err());
        assert!(queue.try_recv().is_err());
        registry.0.lock().unwrap().policy = Arc::new(candidate("old",6000));
        assert!(registry.delivery("old", &auth).is_err());
    }

    #[test]
    fn withdrawn_and_restored_identity_rejects_old_handshakes_even_with_new_run_id() {
        let make = || serde_json::from_value(json!({"name":"device", "ports":[6000]})).unwrap();
        let registry = Registry::new(vec![make()]);
        let before = registry.grant("device");
        {
            let mut inner = registry.0.lock().unwrap();
            inner.policy = Arc::new(Policy::default());
            inner.policy = Arc::new(Policy::new(vec![make()], Some(&inner.policy)));
        }
        let current = registry.grant("device");
        let (sender, mut queue) = mpsc::channel(2);
        assert!(registry.claim("device", &before, "stale", &[], sender.clone()).is_err());
        let _active = registry.claim("device", &current, "fresh", &[], sender).unwrap();
        let standby = || Work::Standby { mode: WorkMode::Independent, requested: 1, revision: None, limit_revision:None, wire: Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("device", Source::Independent(&before), "fresh", standby()).is_err());
        assert!(queue.try_recv().is_err());
        registry.dispatch("device", Source::Independent(&current), "fresh", standby()).unwrap();
        assert!(queue.try_recv().is_ok());
    }

    #[tokio::test]
    async fn interrupted_cleanup_preserves_published_revision_and_hides_secrets() {
        let root = std::env::temp_dir().join(format!("rfrp-grants-{}", new_id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("gateway.toml");
        let header = "[tls]\ncert_file='c'\nkey_file='k'\nca_file='a'\n";
        let id = "c".repeat(64);
        let initial = format!("{header}[[grants]]\nname='private-device'\nfingerprint='{id}'\nports=[6000]\n");
        std::fs::write(&path, initial).unwrap();
        let mut config = ServerConfig::load(&path).unwrap();
        let registry = Registry::new(std::mem::take(&mut config.grants));
        let reload = GrantReloader::new(Arc::new(config), path.clone(), registry.clone(), Arc::new(Semaphore::new(1)),
                                        Arc::new(private::Directory::new(&[], None)));
        let (sender, _queue) = mpsc::channel(1);
        let mut lease = registry.claim(&id, &registry.grant(&id), "live", &[], sender).unwrap();
        std::fs::write(&path, format!("grants=[]\n{header}")).unwrap();
        let task = tokio::spawn({
            let reload = reload.clone();
            async move { reload.reload().await }
        });
        timeout(Duration::from_secs(2), lease.retired.changed()).await.unwrap().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let (revision, count, status) = reload.reload_status();
        assert_eq!((revision, count), (2, 0));
        assert_eq!(status["phase"], "cleanup_incomplete");
        assert_eq!(status["retired_sessions"], 1);
        assert!(status["finished_at_unix_ms"].is_u64());
        assert!(!status.to_string().contains(&id) && !status.to_string().contains("private-device"));
        drop(lease);
        assert_eq!(reload.reload().await.unwrap()["revision"], 2);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn competing_writes_are_rejected_and_success_waits_for_lease_cleanup() {
        let root = std::env::temp_dir().join(format!("rfrp-grants-{}", new_id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("gateway.toml");
        let header = "[tls]\ncert_file='c'\nkey_file='k'\nca_file='a'\n";
        let id = "a".repeat(64);
        let initial = format!("{header}[[grants]]\nname='nas'\nfingerprint='{id}'\nports=[6000]\n");
        std::fs::write(&path, initial).unwrap();
        let mut config = ServerConfig::load(&path).unwrap();
        let registry = Registry::new(std::mem::take(&mut config.grants));
        let reload = GrantReloader::new(Arc::new(config), path.clone(), registry.clone(),
                                        Arc::new(Semaphore::new(1)), Arc::new(private::Directory::new(&[], None)));
        let old = registry.grant(&id);
        let (sender, _queue) = mpsc::channel(2);
        let mut lease = registry.claim(&id, &old, "live", &[], sender).unwrap();
        std::fs::write(&path, format!("grants=[]\n{header}")).unwrap();
        let mut preview = reload.preview().await.unwrap();
        let preview_id = preview.as_object_mut().unwrap().remove("previewId").unwrap();
        assert_eq!(preview_id.as_str().unwrap().len(), 64);
        assert_eq!(preview, json!({
            "revision":1, "authorizedAgents":0, "added":0, "removed":1, "changed":0,
            "retiredSessions":1, "dryRun":true, "changesTruncated":false,
            "changes":[{"name":"nas","action":"removed","addedPorts":[],"removedPorts":[6000],
                        "credentialsChanged":false,"retireSession":true}],
        }));
        assert_eq!(reload.summary(), (1, 1));
        assert!(reload.reload_status().2.is_null());
        assert!(!lease.retired.has_changed().unwrap());
        assert!(Arc::ptr_eq(&old.grant, &registry.grant(&id).grant));
        let first = tokio::spawn({
            let reload = reload.clone();
            async move { reload.apply_preview(preview_id.as_str().unwrap()).await }
        });
        timeout(Duration::from_secs(2), lease.retired.changed()).await.unwrap().unwrap();
        assert_eq!(reload.summary(), (2, 0));
        let pending = reload.reload_status().2;
        assert_eq!(pending["phase"], "retiring");
        assert_eq!(pending["revision"], 2);
        assert!(pending["finished_at_unix_ms"].is_null());
        assert!(!first.is_finished());
        assert!(reload.reload().await.unwrap_err().to_string().contains("in progress"));
        assert!(reload.preview().await.unwrap_err().to_string().contains("in progress"));
        assert_eq!(reload.reload_status().2, pending);
        drop(lease);
        let summary = first.await.unwrap().unwrap();
        assert_eq!(summary["retiredSessions"], 1);
        assert_eq!(reload.reload_status().2["phase"], "applied");
        assert_eq!(reload.reload().await.unwrap()["revision"], 2);
        assert_eq!(reload.reload_status().2["phase"], "unchanged");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
