//! The host owns the runtime and the shutdown policy.
use crate::{config::{Config, Routes}, status::Status, store::Sources, tls, VirtualConnector};
use anyhow::{ensure, Context, Result};
use rfrp_config::compat::{self, ConfigOptions, Role};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub use rfrp_client_state::DrainOutcome;
pub use rfrp_native::config::{AccessPath, Compression, ServiceKind, StoreEdit, StoreEntry};

/// Native tunnel worker. No signal handlers, config generation or IPC listeners.
pub struct NativeClient {
    worker: JoinSet<Result<()>>,
    transport_tasks: TaskTracker,
    status: rfrp_native::session::AgentStatus,
    reloader: Option<rfrp_native::session::TargetReloader>,
}

impl NativeClient {
    /// Load the native transport policy (TLS 1.3 by default). Registration is asynchronous.
    pub async fn start(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let ((status, reloader, task), transport_tasks) = tokio::task::spawn_blocking(move || {
            let config = rfrp_native::config::ClientConfig::load(&path)?;
            ensure!(!config.auth.as_ref().is_some_and(|a| a.uses_helper()),
                "embedded clients cannot run credential commands. Supply a token file or environment variable");
            rfrp_native::session::verify_client(&config)?;
            let tasks = config.transport_tasks.clone();
            rfrp_native::session::connect_managed(config, path).map(|session| (session, tasks))
        }).await??;
        let mut worker = JoinSet::new();
        worker.spawn(task);
        Ok(Self { worker, status, reloader, transport_tasks })
    }

    pub fn status(&self) -> Value { self.status.snapshot() }

    /// Read gateway routing health for this session without probing any backends.
    pub async fn health(&self) -> Value { self.status.health().await }

    /// Read the committed mappings and persistent revision of a native Store.
    pub fn store(&self) -> Result<Value> {
        self.reloader.as_ref().context("enable local_reload, dynamic_services and store_file")?.store()
    }

    /// Validate or apply one local mapping. A revision guard survives client restarts.
    pub async fn edit_store(&self, change: StoreEdit, expected_revision: Option<u64>, dry_run: bool) -> Result<Value> {
        self.reloader.as_ref().context("enable local_reload, dynamic_services and store_file")?
            .edit_store(change, expected_revision, dry_run).await
    }

    /// Reload the same trusted file with the permissions granted at startup.
    pub async fn reload(&self, dry_run: bool, preview_id: Option<String>) -> Result<Value> {
        self.reloader.as_ref().context("set local_reload = true before starting")?
            .reload(dry_run, preview_id).await
    }

    /// Stop reconnecting and join the worker. Dropping the handle also cancels it.
    pub async fn close(mut self) -> Result<()> {
        self.worker.abort_all();
        let result = match self.worker.join_next().await {
            Some(Ok(result)) => result,
            Some(Err(err)) if !err.is_cancelled() => Err(err.into()),
            _ => Ok(()),
        };
        crate::finish_transports(&self.transport_tasks).await;
        result
    }
}

pub(crate) fn withdraw(updates: &watch::Sender<Arc<Routes>>) -> Result<u64> {
    let previous = updates.borrow().clone();
    let revision = previous.revision.checked_add(1).context("route revision exhausted")?;
    updates.send(Arc::new(Routes { revision, draining: true, plugin_dns: previous.plugin_dns.clone(),
        dns_revision: previous.dns_revision, stun: previous.stun.clone(), ..Routes::default() }))
        .map_err(|_| anyhow::anyhow!("client stopped"))?;
    Ok(revision)
}

pub(crate) async fn wait_for_streams(
    mut applied: watch::Receiver<u64>, revision: u64, transfers: &TaskTracker, grace: Duration,
) -> DrainOutcome {
    let wait = async {
        let current = applied.wait_for(|&n| n == 0 || n >= revision).await.map(|n| *n).unwrap_or(0);
        if current == 0 { return DrainOutcome::Disconnected; }
        transfers.close();
        tokio::select! {
            biased;
            _ = applied.changed() => DrainOutcome::Disconnected,
            _ = transfers.wait() => DrainOutcome::Drained,
        }
    };
    tokio::time::timeout(grace, wait).await.unwrap_or(DrainOutcome::TimedOut)
}

/// Owns one control session and its reconnect worker. Drop cancels it;
/// use close() to wait until the session worker has exited.
pub struct Client {
    worker: JoinSet<Result<()>>,
    stop: CancellationToken,
    stream_transfers: TaskTracker,
    kcp_shutdown: TaskTracker,
    status: Status,
    updates: watch::Sender<Arc<Routes>>,
    applied: watch::Receiver<u64>,
    startup: [u8; 32],
    user: String,
    format: frp_wire::session::Format,
}

fn load(path: &Path, expected: Option<[u8; 32]>) -> Result<(Config, [u8; 32])> {
    let options = ConfigOptions { strict: true, exec: Default::default() };
    let mut input: Value = compat::read_root(path, Role::Client, true)?;
    let fields = input.as_object_mut().context("expected a client config object")?;
    let mut routes = Vec::new();
    for key in ["proxies", "visitors", "includes", "start"] {
        if let Some(value) = fields.remove(key) {
            routes.push((key.to_owned(), value));
        }
    }
    // One parse for both validation and application. Never retain a copy of
    // credentials just to compare the immutable part of a later update.
    let startup: [u8; 32] = Sha256::digest(serde_json::to_vec(fields)?).into();
    ensure!(expected.is_none_or(|old| old == startup), "non-route changes require a new embedded client");
    fields.extend(routes);
    let config = serde_json::from_value::<Config>(input)
        .map_err(|_| anyhow::anyhow!("invalid embedded client configuration"))?
        .complete(path, options)?;
    ensure!(config.rfrp_local_status != Some(true), "embedded clients use host-managed status, remove rfrpLocalStatus");
    ensure!(!config.web_server.enabled() && config.metrics_server.port == 0
        && config.virtual_net.address.is_none() && config.sources.is_none(),
        "embedded clients do not support webServer, metricsServer, VirtualNet or Store");
    ensure!(config.tunnel_tls() && (config.transport.tls.trusted_ca_file.is_some() || config.transport.tls.use_system_ca),
        "embedded clients require TLS and a trusted gateway CA");
    ensure!(config.auth.method() == "oidc" || !config.auth.token.is_empty(),
        "embedded clients require non-empty credentials");
    Ok((config, startup))
}

impl Client {
    /// Start from an explicit frpc configuration without an admin port or signal handler.
    pub async fn start_frp(path: impl Into<PathBuf>) -> Result<Self> {
        Self::start(path.into(), None).await
    }

    /// Use a private in-memory peer instead of dialing a network gateway.
    pub async fn start_virtual(path: impl Into<PathBuf>, link: VirtualConnector) -> Result<Self> {
        Self::start(path.into(), Some(link)).await
    }

    async fn start(path: PathBuf, link: Option<VirtualConnector>) -> Result<Self> {
        let (mut config, connector, startup) = tokio::task::spawn_blocking(move || -> Result<_> {
            let (mut config, startup) = load(&path, None)?;
            if let Some(link) = link {
                let identity = link.identity();
                ensure!(config.user == &*identity.user && config.client_id == &*identity.client_id,
                    "virtual client identity mismatch");
                ensure!(config.protocol() == "tcp" && config.transport.gateway_proxy.is_none()
                    && config.transport.connect_server_local_ip.is_empty(),
                    "virtual clients require TCP framing without a proxy or source IP");
                config.virtual_link = Some(link);
            }
            config.log.start()?;
            let connector = tls::for_gateway(&config)?;
            Ok((config, connector, startup))
        }).await??;
        config.auth.load_startup_token().await?;
        let (status, applied) = Status::observed();
        config.status = status.clone();
        let stream_transfers = TaskTracker::new();
        let kcp_shutdown = config.kcp_shutdown.clone();
        config.stream_transfers = Some(stream_transfers.clone());
        let user = config.user.clone();
        let format = config.wire_format();
        let (updates, desired) = watch::channel(Arc::new(config.take_routes()));
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let mut worker = JoinSet::new();
        worker.spawn(async move {
            let link = config.virtual_link.clone();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(()),
                _ = async { link.as_ref().unwrap().closed().await }, if link.is_some() => Ok(()),
                result = crate::reconnect(Arc::new(config), connector, desired, "embedded") => result,
            }
        });
        Ok(Self { worker, stop, stream_transfers, kcp_shutdown, status, updates, applied, startup, user, format })
    }

    /// Submit a validated snapshot. Registration is asynchronous, as for frpc.
    /// Only proxies, visitors, includes and the start filter may change.
    pub async fn update(&mut self, path: impl Into<PathBuf>) -> Result<u64> {
        let path = path.into();
        let startup = self.startup;
        let routes = tokio::task::spawn_blocking(move || {
            load(&path, Some(startup)).map(|(mut config, _)| config.take_routes())
        }).await??;
        self.publish(routes)
    }

    /// Replace the complete route set without a temporary config file. Each value
    /// is a flat frpc proxy or visitor definition, supplied by a trusted host.
    /// This does not write back to disk or reuse a file's start/include filters.
    pub async fn replace_routes(&mut self, proxies: Vec<Value>, visitors: Vec<Value>) -> Result<u64> {
        let user = self.user.clone();
        let format = self.format;
        let (plugin_dns, stun) = {
            let current = self.updates.borrow();
            (current.plugin_dns.clone(), current.stun.clone())
        };
        let routes = tokio::task::spawn_blocking(move || -> Result<Routes> {
            let mut document = serde_json::json!({"proxies":proxies, "visitors":visitors});
            compat::normalize_client_config(&mut document)?;
            let path = Path::new("<embedded>");
            let mut source = Sources::open(&Default::default(), path, None, &user, &Default::default(), format, None)?;
            source.plugin_dns = plugin_dns;
            source.add_file(path, serde_json::from_value(document["proxies"].take())?,
                serde_json::from_value(document["visitors"].take())?)?;
            let prepared = source.prepare(None)?;
            Ok(Routes {
                plugin_dns: source.plugin_dns,
                dns_revision: 1,
                stun,
                proxies: prepared.proxies.into_iter().map(|(name, p)| (name, Arc::new(p))).collect(),
                visitors: prepared.visitors,
                ..Routes::default()
            })
        }).await??;
        self.publish(routes)
    }

    fn publish(&self, mut routes: Routes) -> Result<u64> {
        let revision = self.updates.borrow().revision.checked_add(1).context("route revision exhausted")?;
        routes.revision = revision;
        self.updates.send(Arc::new(routes)).map_err(|_| anyhow::anyhow!("embedded client stopped"))?;
        Ok(revision)
    }

    /// Wait for local application, not remote registration. Revision 1 is initial.
    /// Later snapshots may supersede intermediate updates while offline.
    pub async fn wait_applied(&mut self, revision: u64) -> Result<u64> {
        ensure!(revision > 0 && revision <= self.updates.borrow().revision, "unknown route revision");
        tokio::select! {
            biased;
            ended = self.worker.join_next() => {
                let result = ended.context("embedded client stopped")?;
                result??;
                anyhow::bail!("embedded client stopped")
            }
            result = self.applied.wait_for(|&value| value >= revision) => {
                Ok(*result.context("embedded client stopped")?)
            }
        }
    }

    /// Currently applied local revision, or zero while disconnected.
    pub fn revision(&self) -> u64 { self.status.revision() }

    /// The same grouped proxy rows and remote rejections as GET /api/status.
    pub fn status(&self) -> Value { self.status.snapshot() }

    /// Login and reconnect counters for this client, including offline retries.
    pub fn control_session(&self) -> Value { self.status.session() }

    /// Application heartbeat for this control session, including disabled settings.
    pub fn heartbeat(&self) -> Value { self.status.heartbeat() }

    pub fn paths(&self, after: Option<&str>) -> Value { self.status.paths(None, after) }

    /// Live SUDP visitor counters, without source addresses or credentials.
    pub fn datagrams(&self, after: Option<&str>) -> Value { self.status.datagrams(None, after) }

    /// Withdraw routes and wait for assigned streams within one time budget.
    /// UDP associations, VirtualNet links and idle tunnels do not hold the drain.
    /// A completed drain reports local task completion, not remote delivery.
    pub async fn drain(self, grace: Duration) -> Result<DrainOutcome> {
        let result = match withdraw(&self.updates) {
            Ok(revision) => wait_for_streams(self.applied.clone(), revision, &self.stream_transfers, grace).await,
            Err(_) => DrainOutcome::Disconnected,
        };
        self.close().await?;
        Ok(result)
    }

    pub async fn close(mut self) -> Result<()> {
        self.stop.cancel();
        if let Some(result) = self.worker.join_next().await { result??; }
        self.stream_transfers.close();
        self.stream_transfers.wait().await;
        crate::finish_transports(&self.kcp_shutdown).await;
        Ok(())
    }
}
