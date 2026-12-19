mod pool;
pub use pool::{virtual_pool, DrainOutcome, VirtualIncoming, VirtualLease, VirtualPool};
pub(crate) use pool::Lifecycle;

use crate::{accept_loop, admin, handle_stream, session, Config};
use anyhow::{ensure, Result};
use frp_wire::virtual_link::VirtualListener;
use rfrp_config::compat::ConfigOptions;
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::{net::TcpListener, sync::{oneshot, Semaphore}, task::JoinSet, time::Instant};
use tokio_rustls::TlsAcceptor;

/// Native gateway with a host-owned serving future and no management listener.
pub struct NativeGateway {
    server: rfrp_native::session::PreparedServer,
    reloader: rfrp_native::session::GrantReloader,
    ssh: Option<session::ssh::native::Gateway>,
    state: admin::State,
}

/// Host-only authority to reload private rules from the original gateway file.
/// Keep it separate from the read-only observer.
#[derive(Clone)]
pub struct PrivatePolicy(rfrp_native::session::GrantReloader);

/// Host-only access to native account reloads. No credentials are returned.
#[derive(Clone)]
pub struct Users(rfrp_native::session::GrantReloader);

impl Users {
    /// Active revision, enabled accounts and disabled accounts.
    pub fn summary(&self) -> (u64, usize, usize) {
        self.0.user_summary().expect("account gateway handle")
    }

    /// Public account metadata and effective port permissions.
    pub fn list(&self) -> Value {
        self.0.users().expect("account gateway handle")
    }

    /// Read the original configuration and preview which sessions would end.
    pub async fn preview(&self) -> Result<Value> {
        self.0.reload_users(true, None).await
    }

    /// Apply only the reviewed accounts and affected control sessions.
    pub async fn apply(&self, preview_id: &str) -> Result<Value> {
        self.0.reload_users(false, Some(preview_id)).await
    }
}

/// Reload shared routing rules without exposing IPC or the host's credentials.
#[derive(Clone)]
pub struct SharedRoutes {
    gateway: rfrp_native::session::GrantReloader,
    state: admin::State,
}

impl SharedRoutes {
    /// The active revision and number of rules.
    pub fn summary(&self) -> (u64, usize) {
        self.gateway.route_summary()
    }

    /// Review changes to the original gateway file and its fragments.
    pub async fn preview(&self) -> Result<Value> {
        self.gateway.reload_routes(true, None).await
    }

    /// Publish only the reviewed batch on the existing listeners.
    pub async fn apply(&self, preview_id: &str) -> Result<Value> {
        let result = self.gateway.reload_routes(false, Some(preview_id)).await?;
        if result["changed"] == true { self.state.refresh_routes(); }
        Ok(result)
    }
}

impl PrivatePolicy {
    /// Return the current revision and the number of configured rules.
    pub fn summary(&self) -> (u64, usize) {
        self.0.private_summary()
    }

    /// Validate and preview the current file without publishing any changes.
    pub async fn preview(&self) -> Result<Value> {
        self.0.reload_private(true, None).await
    }

    /// Publish the reviewed rules and wait for affected transfers to stop.
    pub async fn apply(&self, preview_id: &str) -> Result<Value> {
        self.0.reload_private(false, Some(preview_id)).await
    }
}

impl NativeGateway {
    pub async fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        tokio::task::spawn_blocking(move || {
            let config = rfrp_native::config::ServerConfig::load(&path)?;
            ensure!(!config.auth.as_ref().is_some_and(|a| a.uses_helper()),
                "embedded gateways cannot run credential commands. Supply a token file or environment variable");
            ensure!(config.web.is_none(), "remove [web] or set web.enabled = false for embedded gateways");
            ensure!(config.metrics.is_none(), "remove [metrics] or set metrics.enabled = false for embedded gateways");
            let ssh=session::ssh::native::Gateway::load(&config,&path)?;
            let server = rfrp_native::session::PreparedServer::new(config)?;
            let state = admin::State::default().with_native_certificate(server.live_certificate())
                .with_sites(server.site_certificates())
                .with_native_log(server.logger());
            let reloader = server.grant_reloader(path);
            Ok(Self { server, reloader, state, ssh })
        }).await?
    }

    /// Obtain a scoped reload handle before moving the gateway into serve_network.
    pub fn private_policy(&self) -> PrivatePolicy {
        PrivatePolicy(self.reloader.clone())
    }

    /// Returns an account manager for native gateways using the auth table.
    pub fn users(&self) -> Option<Users> {
        self.reloader.user_summary().map(|_| Users(self.reloader.clone()))
    }

    /// Obtain a scoped route handle before moving the gateway into serve_network.
    pub fn shared_routes(&self) -> SharedRoutes {
        SharedRoutes { gateway: self.reloader.clone(), state: self.state.clone() }
    }

    /// Obtain a handle to rotate gateway-terminated site identities before serving.
    /// Returns None for gateways with only plaintext or passthrough routes.
    pub fn site_certificates(&self) -> Option<crate::SiteCertificates> {
        self.server.site_certificates()
    }

    pub fn observer(&self) -> Observer {
        let mut quotas=serde_json::json!({"mode":"native"});
        if let Some(ssh)=&self.ssh {ssh.describe(&mut quotas);}
        Observer { state: self.state.clone(), quotas }
    }

    /// Listen on the configured address. Drop the future to release the listener.
    pub async fn serve_network(self) -> Result<()> {
        let listener = self.server.bind().await?;
        let ssh=match self.ssh {Some(gateway)=>Some(gateway.bind().await?),None=>None};
        tokio::select! {
            result=session::ssh::native::serve(ssh,self.state.clone(),self.server.ssh_routes()) => result,
            result=self.server.serve(listener,Arc::new(self.state)) => result,
        }
    }
}

/// One frp-mode gateway, driven by the embedding application's runtime.
pub struct Gateway {
    config: Arc<Config>,
    state: admin::State,
}

#[derive(Clone)]
pub struct Observer {
    state: admin::State,
    quotas: Value,
}

impl Observer {
    /// Request the first page with None, then pass next_cursor unchanged.
    /// A changed list returns an error so callers can restart the enumeration.
    pub fn live(&self, resource: &str, cursor: Option<&str>) -> Result<Value> {
        self.state.embedded_live(resource, cursor, &self.quotas)
    }

    /// Read current state with the CLI's resource names and numeric cursor.
    pub fn query(&self, resource: &str, after: u64) -> Result<Value> {
        ensure!(matches!(resource, "status" | "clients" | "registrations" | "plugins" | "proxies" | "connections" | "events"),
            "expected status, clients, registrations, plugins, proxies, connections or events");
        self.state.embedded_snapshot(resource, after, &self.quotas)
    }
}

impl Gateway {
    pub async fn load_frp(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut config = tokio::task::spawn_blocking(move || -> Result<Config> {
            let options = ConfigOptions { strict: true, exec: Default::default() };
            let mut cfg = Config::load(&path, options)?;
            ensure!(cfg.ssh_tunnel_gateway.bind_port == 0, "SSH gateway requires the standalone frp listener");
            ensure!(cfg.web_server.port == 0 && cfg.metrics_server.port == 0 && !cfg.enable_prometheus,
                "embedded gateway does not open HTTP management or metrics listeners");
            ensure!(cfg.tls_required() && (cfg.auth.method() == "oidc" || !cfg.auth.token.is_empty()),
                "embedded gateway requires TLS and non-empty credentials");
            cfg.log.start()?;
            Ok(cfg)
        }).await??;
        config.load_startup_token().await?;
        let state = admin::State::default().with_plugins(&config.http_plugins);
        Ok(Self { config: Arc::new(config), state })
    }

    pub fn observer(&self) -> Observer {
        Observer { state: self.state.clone(), quotas: self.config.quota_info() }
    }

    /// Listen on the configured network ports without any in-process peers.
    /// Drop the serving future to stop the gateway.
    pub async fn serve_network(self) -> Result<()> {
        self.start(None, true).await
    }

    /// Serve one virtual identity. No control port is bound unless network is true.
    /// The caller owns cancellation by dropping the future.
    pub async fn serve(self, peer: VirtualListener, network: bool) -> Result<()> {
        self.start(Some(Local::Single(peer)), network).await
    }

    /// Accept independently revocable virtual identities on this gateway.
    pub async fn serve_pool(self, incoming: VirtualIncoming, network: bool) -> Result<()> {
        self.start(Some(Local::Pool(incoming)), network).await
    }

    async fn start(self, local: Option<Local>, network: bool) -> Result<()> {
        let listener = if network {
            Some(TcpListener::bind((self.config.bind_addr, self.config.bind_port)).await?)
        } else {
            ensure!(self.config.kcp_bind_port == 0 && self.config.quic_bind_port == 0,
                "virtual-only gateway cannot bind KCP or QUIC control ports");
            None
        };
        let (tls, _, _) = self.config.acceptor()?;
        accept_loop(listener, self.config, self.state, local, tls, None).await
    }
}

pub(super) enum Local {
    Single(VirtualListener),
    Pool(VirtualIncoming),
}

#[derive(Clone)]
pub(super) struct LinkServer {
    pub tls: TlsAcceptor,
    pub cfg: Arc<Config>,
    pub services: session::Services,
    pub handshakes: Arc<Semaphore>,
    pub capacity: Arc<Semaphore>,
}

impl LinkServer {
    pub(super) async fn run(self, local: Local) -> Result<()> {
        match local {
            Local::Single(listener) => self.serve_link(listener, None).await.map(drop),
            Local::Pool(incoming) => incoming.serve(self).await,
        }
    }

    async fn serve_link(
        mut self, mut listener: VirtualListener, shutdown: Option<oneshot::Receiver<Option<Instant>>>,
    ) -> Result<DrainOutcome> {
        let lifecycle = Lifecycle::default();
        let _cancel_detached = lifecycle.stopped.clone().drop_guard();
        self.services.identity = Some(listener.identity().clone());
        // Keep non-mux work lookups local even if tenants share the token and CA.
        self.services.direct = crate::transport::DirectSessions::default();
        self.services.lifecycle = shutdown.is_some().then(|| lifecycle.clone());
        let mut workers = JoinSet::new();
        let local = SocketAddr::from(([127, 0, 0, 1], 0));
        let closing = lifecycle.shutdown(shutdown);
        tokio::pin!(closing);
        let outcome = loop {
            tokio::select! {
                biased;
                result = &mut closing => break Ok(result),
                Some(result) = workers.join_next(), if !workers.is_empty() => {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => self.cfg.log.warn(format_args!("virtual session ended: {error}")),
                        Err(error) => break Err(error.into()),
                    }
                }
                stream = listener.accept() => {
                    let Some(stream) = stream else { break Ok(DrainOutcome::Closed) };
                    let Ok(permit) = self.handshakes.clone().try_acquire_owned() else { continue };
                    workers.spawn(handle_stream(stream, (local, local), self.tls.clone(), self.cfg.clone(),
                                                self.services.clone(), permit, self.capacity.clone(), crate::transport::Protocol::Virtual));
                }
            }
        };
        drop(listener);
        lifecycle.draining.cancel();
        lifecycle.stopped.cancel();
        workers.shutdown().await;
        lifecycle.released().await;
        outcome
    }
}
