pub(super) mod lane;
mod pool;
mod pending;
mod grants;
mod expiry;
mod routes;
mod private;
mod ssh;
pub use ssh::{SshRoutes, SshBinding, SshRequest};
mod allocation;
use routes::{Bindings, PreparedRoute};
use gateway_core::Bound;

pub use grants::{GatewayCertificate, GrantReloader};
use grants::Registry;

use super::channel::{GatewayChannel, Wire, WorkWire};
use super::*;
use crate::codec;
use crate::diagnostics::{Fields, Level, Logger, rejection};
use crate::config::{Grant, ServerConfig};
use crate::config::Protocol;
use anyhow::{bail, Context};
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

enum Work {
    RouteHealth { wire: Wire },
    CheckAccess { wire: Wire, targets: Vec<crate::private::Target> },
    OnDemand {
        mode: WorkMode,
        ticket: String,
        service: String,
        ready: bool,
        backend: Option<Outcome>,
        wire: Wire,
    },
    Standby { mode: WorkMode, requested: usize, revision: Option<u64>, limit_revision: Option<u64>, wire: Wire },
}

struct Gateway {
    allocation: allocation::Allocator,
    private: Arc<private::Directory>,
    cfg: Arc<ServerConfig>,
    registry: Registry,
    flows: Arc<Semaphore>,
    events: Arc<dyn Events>,
    writer: Arc<Semaphore>,
}

/// A native gateway whose credentials have already been loaded. The CLI can
/// inspect the public identity before publishing its management socket.
pub struct PreparedServer {
    private: Arc<private::Directory>,
    discovery: Option<direct::Broker>,
    config: Arc<ServerConfig>,
    registry: Registry,
    writer: Arc<Semaphore>,
    certificate: Option<crate::tls::Certificate>,
    auto_quic: bool,
}

impl PreparedServer {
    pub fn new(mut config: ServerConfig) -> Result<Self> {
        config.logger = Logger::start(config.log.as_ref(), "rfrps")?;
        let (channel, certificate) = GatewayChannel::new(&config).inspect_err(|_| {
            config.logger.event(Level::Error, "startup_failed", Fields::code("invalid_credentials"));
        })?;
        // The serving channel holds verifiers. Do not retain the original
        // device secrets in the immutable startup configuration.
        if let Some(auth) = &mut config.auth { auth.discard_secrets(); }
        let ingress = crate::ingress::Hub::new(&config.routes)?;
        let registry = Registry::with_channel(std::mem::take(&mut config.grants), channel,
            config.transport.pool_limit(), ingress);
        let discovery=config.direct_ports.map(direct::Broker::new);
        let private=Arc::new(private::Directory::new(&config.private_services,discovery.as_ref()));
        Ok(Self { config: Arc::new(config), registry, writer: Arc::new(Semaphore::new(1)), certificate, private, discovery, auto_quic: false })
    }

    /// Opt in only for the standalone CLI with automatic worker selection.
    #[doc(hidden)]
    pub fn with_auto_quic(mut self, auto: bool) -> Self {
        self.auto_quic = auto;
        self
    }

    pub fn ssh_routes(&self) -> SshRoutes { SshRoutes::new(self) }

    /// Gateway-terminated HTTPS and TLS CONNECT identities, independent of the tunnel.
    pub fn site_certificates(&self) -> Option<SiteCertificates> {
        self.registry.ingress().sites.clone()
    }

    pub fn grant_reloader(&self, path: std::path::PathBuf) -> GrantReloader {
        GrantReloader::new(self.config.clone(), path, self.registry.clone(), self.writer.clone(), self.private.clone())
    }

    pub fn logger(&self) -> Logger {
        self.config.logger.clone()
    }

    /// The initial certificate. Use the reloader's TLS status for live queries.
    pub fn certificate(&self) -> Option<&crate::tls::Certificate> {
        self.certificate.as_ref()
    }

    pub fn live_certificate(&self) -> GatewayCertificate {
        GatewayCertificate::new(self.registry.clone())
    }

    pub async fn bind(&self) -> std::io::Result<NativeListener> {
        NativeListener::bind(&self.config).await
    }

    pub async fn serve(self, listener: impl Into<NativeListener>, events: Arc<dyn Events>) -> Result<()> {
        self.serve_until(listener, events, std::future::pending()).await
    }

    pub async fn serve_until(self, listener: impl Into<NativeListener>, events: Arc<dyn Events>,
        stop: impl std::future::Future<Output=std::io::Result<()>>) -> Result<()> {
        let listener = listener.into();
        ensure!(matches!((&listener, self.config.transport.protocol),
            (NativeListener::Tcp(_), Protocol::Tcp | Protocol::WebSocket | Protocol::Wss) | (NativeListener::Quic(_), Protocol::Quic)),
            "listener does not match transport.protocol");
        let frontends = self.registry.ingress().bind(self.config.proxy_bind).await?;
        let port = listener.local_addr()?.port();
        let discovery = direct::Discovery::bind(listener.local_addr()?.ip(), self.discovery).await?;
        let lane = if self.auto_quic && matches!(&listener, NativeListener::Quic(_)) {
            Some(lane::Lane::start().await?)
        } else { None };
        let acceptor = match listener {
            NativeListener::Tcp(tcp) => Acceptor::Tcp(tcp),
            NativeListener::Quic(udp) => {
                let create = || quic::endpoint(udp, &self.registry.channel());
                Acceptor::Quic(match &lane {
                    Some(lane) => lane.setup(create)?,
                    None => create()?,
                })
            }
        };
        let gateway = Arc::new(Gateway {
            allocation: allocation::Allocator::new(port, &self.config),
            private: self.private,
            cfg: self.config,
            events,
            writer: self.writer.clone(),
            registry: self.registry,
            flows: Arc::new(Semaphore::new(1024)),
        });
        gateway.cfg.logger.info("gateway_started", Fields { port: Some(port), ..Fields::default() });
        let result = tokio::select! {
            result = listen(&acceptor, gateway.clone(), lane.as_ref()) => result,
            result = frontends.run() => result,
            result = direct::Discovery::serve(discovery.as_ref()) => result,
            signal = stop => signal.map_err(Into::into),
            _ = gateway.registry.watch_token(), if gateway.cfg.auth.is_some() && gateway.cfg.tls.is_none() => bail!("token certificate watcher stopped"),
            _ = gateway.registry.watch_renewals(gateway.cfg.clone(), self.writer), if gateway.cfg.auto_reload_tls =>
                bail!("native TLS renewal watcher stopped"),
        };
        if let Acceptor::Quic(endpoint) = &acceptor {
            endpoint.close(0u8.into(), b"gateway stopping");
            // Bound notification time even if a peer has disappeared.
            let _ = timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
        }
        if let Some(lane) = lane {
            lane.shutdown().await?;
        }
        result
    }
}

pub async fn serve(listener: TcpListener, config: ServerConfig, events: Arc<dyn Events>) -> Result<()> {
    PreparedServer::new(config)?.serve(listener, events).await
}

pub enum NativeListener {
    Tcp(TcpListener),
    Quic(tokio::net::UdpSocket),
}

impl From<TcpListener> for NativeListener {
    fn from(value: TcpListener) -> Self { Self::Tcp(value) }
}

impl NativeListener {
    pub async fn bind(config: &ServerConfig) -> std::io::Result<Self> {
        match config.transport.protocol {
            Protocol::Tcp | Protocol::WebSocket | Protocol::Wss => TcpListener::bind(config.listen).await.map(Self::Tcp),
            Protocol::Quic => {
                let socket = tokio::net::UdpSocket::bind(config.listen).await?;
                #[cfg(target_os = "linux")]
                quic::tune_receive_queue(&socket);
                Ok(Self::Quic(socket))
            }
        }
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            Self::Tcp(listener) => listener.local_addr(),
            Self::Quic(socket) => socket.local_addr(),
        }
    }
}

#[expect(clippy::large_enum_variant, reason = "avoid a heap allocation for each incoming QUIC handshake before admission")]
enum Incoming {
    Tcp(TcpStream),
    Quic(quinn::Incoming),
}

enum Acceptor {
    Tcp(TcpListener),
    Quic(quinn::Endpoint),
}

impl Acceptor {
    async fn accept(&self) -> Result<(Incoming, SocketAddr)> {
        Ok(match self {
            Self::Tcp(listener) => {
                let (socket, peer) = listener.accept().await?;
                (Incoming::Tcp(socket), peer)
            }
            Self::Quic(endpoint) => {
                let incoming = endpoint.accept().await.context("native QUIC endpoint closed")?;
                let peer = incoming.remote_address();
                (Incoming::Quic(incoming), peer)
            }
        })
    }
}

async fn listen(listener: &Acceptor, gateway: Arc<Gateway>, lane: Option<&lane::Lane>) -> Result<()> {
    let handshakes = Arc::new(Semaphore::new(128));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (socket, peer) = result?;
                let Ok(slot) = handshakes.clone().try_acquire_owned() else { continue };
                let task = gateway.clone().handle(socket, peer, slot);
                if let Some(lane) = lane {
                    lane.spawn(&mut tasks, task);
                } else {
                    tasks.spawn(task);
                }
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) if !gateway.cfg.logger.enabled() => eprintln!("native peer disconnected: {err}"),
                    Ok(Err(_)) => gateway.cfg.logger.event(Level::Debug, "peer_closed", Fields::default()),
                    Err(err) => gateway.cfg.logger.diagnostic("session_task_failed", format_args!("native session task failed: {err}")),
                }
            }
        }
    }
}

// Quinn's flush queues bytes. Dropping the last handle immediately can
// discard a denial or a renewal certificate before it reaches the peer.
async fn final_reply(wire: &mut Wire, message: Message) -> Result<()> {
    send(wire, &message).await?;
    if let Some(tunnel) = wire.quic().cloned() {
        wire.shutdown().await?;
        let _ = timeout(DEADLINE, tunnel.closed()).await;
    }
    Ok(())
}

impl Gateway {
    async fn handle(self: Arc<Self>, socket: Incoming, peer: SocketAddr, slot: OwnedSemaphorePermit) -> Result<()> {
        if let Incoming::Tcp(socket) = &socket { socket.set_nodelay(true)?; }
        let (mut wire, identity, grant, first, expiry, oidc) = timeout(DEADLINE, async {
            let (mut wire, identity, grant, oidc, authorized) = self.registry.authenticate(socket, &self.cfg.transport).await.inspect_err(|_| {
                self.cfg.logger.warn("handshake_failed", Fields::code("authentication_failed"));
            })?;
            let expiry = expiry::Expiry::new(
                self.cfg.disconnect_on_device_expiry && grant.method == "mtls", wire.peer_certificate(),
            )?;
            let first = if let Some(first) = authorized { first } else {
                let msg = tokio::select! {
                    biased;
                    _ = expiry.elapsed() => bail!("device certificate expired before admission"),
                    frame = recv(&mut wire) => frame.context("invalid initial frame. Use matching native work protocol builds")?,
                };
                ensure!(grant.method != "token" || matches!(msg, Message::Login { .. }),
                    "Token control login required. Upgrade both native endpoints together");
                msg
            };
            expiry.check()?;
            if let Some(session) = &oidc {
                session.check()?;
                ensure!(matches!(first, Message::Login { multiplex: true, .. }), "OIDC requires a multiplexed login");
            }
            Ok::<_, anyhow::Error>((wire, identity, grant, first, expiry, oidc))
        })
        .await
        .context("native handshake timeout")??;
        let tunnel = wire.quic().cloned();
        ensure!(tunnel.is_none() || matches!(first, Message::Login { multiplex: true, .. }),
            "QUIC requires a multiplexed control login on stream zero");
        match first {
            Message::Login {
                work_format: WORK_FORMAT,
                auto_pool,
                version: VERSION,
                multiplex,
                mut services,
                access,
                dynamic_ports,
                dynamic_services,
                pool_count,
                dynamic_pool_limit,
                compression,
                auto_renew_device,
            } => {
                let default_mux = multiplex;
                Offer::resolve(&mut services, compression, default_mux);
                let multiplex = Offer::needs_mux(&services, default_mux, !access.is_empty());
                if (tunnel.is_some() || oidc.is_some()) && services.iter().any(|s| !s.work_policy().mode.multiplexed()) {
                    final_reply(&mut wire, Message::Denied { reason: "QUIC and OIDC require multiplexed services".into() }).await?;
                    return Ok(());
                }
                if multiplex && !self.cfg.transport.allows_multiplex() {
                    final_reply(&mut wire, Message::Denied { reason: "native multiplexing disabled".into() }).await?;
                    return Ok(());
                }
                ensure!(pool_count.is_none_or(|n| n <= crate::config::MAX_POOL_COUNT), "invalid pool request");
                let initial = usize::from(Offer::standby_mode(&services,default_mux) == WorkMode::Independent);
                ensure!(!auto_pool || pool_count.is_none_or(|v| v == initial), "invalid auto pool request");
                if grant.delivery_only(&identity) {
                    if auto_renew_device {
                        let certificate = self.registry.delivery(&identity, &grant)?;
                        final_reply(&mut wire, Message::DeviceRenewal { certificate }).await?;
                    } else {
                        final_reply(&mut wire, Message::Denied { reason: "device renewal required".into() }).await?;
                    }
                    return Ok(());
                }
                // Allow one simultaneous reply per visitor plus all outstanding
                // spare registrations, even when a full burst arrives together.
                let (tx, rx) = mpsc::channel(MAX_FLOWS + crate::config::MAX_POOL_COUNT);
                let run = new_id();
                let registration = async {
                    let options = grants::SessionOptions {
                        quic: tunnel.as_ref().map(|q| q.stats.clone()),
                        protocol: self.cfg.transport.protocol,
                        dynamic_ports, dynamic_services, dynamic_pool_limit,
                        pool_count, multiplex, default_mux,
                    };
                    let (mut lease, pool) = self.registry.claim_with_policy(&identity, &grant, &run, &services, tx, options)?;
                    let owner = lease.owner.clone();
                    if !access.is_empty() {
                        ensure!(self.private.denied(owner.private()?, &access)?.is_none(), "private access not granted");
                    }
                    let (routes, _) = tokio::select! {
                        biased;
                        _ = lease.retired.changed() => bail!("grant withdrawn during registration"),
                        _ = expiry.elapsed() => bail!("device certificate expired during registration"),
                        _ = crate::oidc::Session::elapsed(oidc.as_ref()) => bail!("OIDC access expired during registration"),
                        result = self.prepare_services(&grant, &owner, &[], &mut services, dynamic_ports) => result?,
                    };
                    if services.iter().any(Offer::automatic) {
                        lease.replace_ports(&grant.grant, &services)?;
                    }
                    Ok::<_, anyhow::Error>((lease, routes, pool))
                }
                .await;
                let (mut lease, routes, mut pool) = match registration {
                    Ok(data) => data,
                    Err(e) => {
                        self.cfg.logger.warn("registration_rejected", Fields {
                            client_id: Some(if self.cfg.auth.is_some() { &identity } else { &grant.name }), code: Some(rejection(&e.to_string())),
                            ..Fields::default()
                        });
                        final_reply(&mut wire, Message::Denied { reason: e.to_string() }).await?;
                        return Err(e);
                    }
                };
                drop(slot);
                ensure!(!*lease.retired.borrow(), "device grant withdrawn");
                expiry.check()?;
                if let Some(session) = &oidc { session.check()?; }
                let stats = lease.stats.clone();
                let pool_count = pool_count.map(|n| n.min(pool.limit));
                if auto_pool { pool.configure(true, initial); }
                if services.is_empty() { pool.clear_idle(); }
                let _session = match &grant.account {
                    Some(account) => self.events.session_with_account(
                        &run, &identity, stats, wire.peer_certificate(), account.name(), grant.method,
                        &crate::token::port_ranges(grant.allowed_ports()),
                    ),
                    None => self.events.session_with_certificate(&run, &grant.name, stats, wire.peer_certificate()),
                };
                if grant.account.is_some() {
                    let key = (grant.method == "token" && tunnel.is_none())
                        .then(|| wire.binding(true)).transpose()?;
                    lease.activate(&grant, &self.events, key)?;
                }
                let _active = tunnel.as_ref().and_then(|_| lane::registered());
                let mut bindings = Bindings::new(self.cfg.transport.udp);
                for route in routes {
                    bindings.publish(&self, &run, route);
                }
                let assigned = self.allocation.confirm(&lease.owner.allocation, &services);
                let mut relays = JoinSet::new();
                let mut retired = lease.retired.clone();
                let result = tokio::select! {
                    biased;
                    _ = retired.changed() => Ok(()),
                    _ = expiry.elapsed() => Err(anyhow::anyhow!("native device certificate expired")),
                    _ = crate::oidc::Session::elapsed(oidc.as_ref()) => Err(anyhow::anyhow!("OIDC access expired")),
                    result = async {
                        send(&mut wire, &Message::Ready {
                            work_format: WORK_FORMAT,
                            pool_limit: pool.limit,
                            multiplex,
                            version: VERSION, run: run.clone(),
                            assigned,
                            active_ports: dynamic_ports.then(|| bindings.ports()),
                            backend_reports: self.cfg.accept_backend_reports && services.iter().any(|s| s.report_backend),
                            dynamic_services,
                            pool_count,
                            pool_limit_revision: pool.limit_revision,
                        }).await?;
                        let control = |wire| self.control(wire, rx, &run, bindings, &mut pool, &mut relays, expiry,
                                     services, &mut lease, dynamic_services, default_mux, oidc.as_ref(), peer.ip());
                        let dispatch = |stream, first| self.dispatch(&identity, grants::Source::Multiplexed(&run), peer, expiry, stream, first);
                        if let Some(tunnel) = tunnel {
                            tokio::select! {
                                result = control(wire) => result,
                                result = tunnel.serve(dispatch) => result,
                            }
                        } else if multiplex {
                            mux::server(wire, control, dispatch).await
                        } else {
                            control(wire).await
                        }
                    } => result,
                };
                // A successful reload waits for the lease to drop. Cancel and
                // join outstanding transfers and spare handshakes before then.
                tokio::join!(relays.shutdown(), pool.shutdown());
                result
            }
            first => self.dispatch(&identity, grants::Source::Independent(&grant), peer, expiry, wire, first),
        }
    }

    // All transports use the same ticket, grant, pool and access checks.
    fn dispatch(&self, identity: &str, source: grants::Source<'_>, peer: SocketAddr,
                expiry: expiry::Expiry, wire: Wire, first: Message) -> Result<()> {
        expiry.check()?;
        match first {
            Message::RouteHealth { version: VERSION, run } => {
                self.registry.dispatch(identity, source, &run, Work::RouteHealth { wire })
            }
            Message::CheckAccess { version: VERSION, run, targets } => {
                ensure!(targets.len() <= MAX_SERVICES, "too many private listeners");
                self.registry.dispatch(identity, source, &run, Work::CheckAccess { wire, targets })
            }
            Message::Access { version: VERSION, run, target, compression, path } => {
                let lease = self.registry.access(identity, source, &run)?;
                self.private.dispatch(target, peer, wire, lease, compression, expiry, path)
            }
            Message::Standby { version: VERSION, run, pool_count, pool_revision, limit_revision } => self.registry.dispatch(
                identity, source, &run, Work::Standby { mode: source.mode(), requested: pool_count, revision: pool_revision, limit_revision, wire },
            ),
            Message::Work {
                version: VERSION,
                run,
                ticket,
                service,
                backend_ready,
                backend,
            } => self.registry.dispatch(
                identity,
                source,
                &run,
                Work::OnDemand {
                    mode: source.mode(),
                    wire,
                    ticket,
                    service,
                    ready: backend_ready,
                    backend,
                },
            ),
            _ => bail!("unexpected initial native frame or version"),
        }
    }

    #[expect(clippy::too_many_arguments, reason = "the control loop borrows the live lease, standby pool and relay tasks for one session")]
    async fn control(
        &self,
        wire: Wire,
        mut work: mpsc::Receiver<Work>,
        run: &str,
        mut bindings: Bindings,
        pool: &mut pool::Pool,
        relays: &mut JoinSet<Result<()>>,
        expiry: expiry::Expiry,
        mut offers: Vec<Offer>,
        lease: &mut grants::Lease,
        dynamic_services: bool,
        default_mux: bool,
        oidc: Option<&crate::oidc::Session>,
        provider_ip: std::net::IpAddr,
    ) -> Result<()> {
        let (reader, mut writer) = tokio::io::split(wire);
        let mut changes = match self.registry.channel().as_ref() {
            GatewayChannel::Accounts(server) if self.cfg.tls.is_none() && self.cfg.transport.protocol != Protocol::Quic => server.changes(),
            _ => None,
        };
        // The first snapshot also covers a rotation between TLS and Ready.
        if let Some(rx) = changes.as_mut() { rx.mark_changed(); }
        // A dropped read_exact could consume only part of a frame. Give the
        // control reader its own future for the entire session.
        let stats = &lease.stats;
        let messages = futures::stream::try_unfold(reader, |mut r| async move {
            let start = Instant::now();
            stats.control.lock().unwrap().reading_since = Some(start);
            let msg = tokio::time::timeout_at(start + INACTIVITY, next_control(&mut r)).await??;
            if let Some(frame) = &msg {
                let mut sample = stats.control.lock().unwrap();
                sample.reading_since = None;
                sample.last_control = Some(Instant::now());
                if matches!(frame, Message::Pong {}) {
                    sample.pongs += 1;
                    sample.last_pong = sample.last_control;
                }
            }
            Ok::<_, anyhow::Error>(msg.map(|msg| (msg, r)))
        });
        tokio::pin!(messages);
        let mut applying: Option<(grants::Update, Vec<watch::Sender<()>>)> = None;
        let dynamic = !lease.updates.is_closed();
        let mut limiting: Option<grants::LimitChange> = None;
        let dynamic_limit = pool.limit_revision.is_some();
        let mut service_revision = 0u64;
        let mut standby_mode = Offer::standby_mode(&offers, default_mux);
        let mut generations: HashMap<String, u64> = offers.iter().map(|s| (s.name.clone(), 0)).collect();
        let mut confirmation = None;
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep = tokio::time::interval(Duration::from_secs(1));
        let mut pending = HashMap::<String, Pending>::new();
        let mut cancellable = pending::Assignments::default();
        let mut probes = HashMap::<u64,tokio::sync::oneshot::Sender<bool>>::new();
        let mut probe_id = 0u64;
        let mut sequence = 0u64;
        let mut assigning = futures::stream::FuturesUnordered::new();
        use futures::{future::{Fuse, FusedFuture}, FutureExt};
        let mut renewal = Fuse::terminated();
        let mut health_reply = Fuse::terminated();
        let mut last_renewal = None;
        #[derive(PartialEq)]
        enum Phase { Serving, Withdrawing, Draining, Drained }
        let mut phase = Phase::Serving;
        let mut stream_guards = Vec::new();
        let mut mappings = Vec::new();
        loop {
            // A continuously ready queue must not extend a device lease.
            expiry.check()?;
            if let Some(session) = oidc { session.check()?; }
            if phase == Phase::Withdrawing && confirmation.is_none()
                && applying.is_none() && limiting.is_none()
                && lease.begin_drain(&bindings.ports())? {
                (stream_guards, mappings) = bindings.drain();
                probes.clear();
                pending.retain(|_, p| !p.accepted.stop.has_changed().unwrap_or(true));
                pool.shutdown().await;
                if pending.is_empty() && cancellable.len() == 0 && assigning.is_empty() {
                    // With no outstanding assignments the mapping is gone
                    // before a management client can observe the ACK.
                    mappings.clear();
                }
                send(&mut writer, &Message::Draining {}).await?;
                phase = Phase::Draining;
            }
            if phase == Phase::Draining && pending.is_empty() && cancellable.len() == 0
                && assigning.is_empty() {
                mappings.clear();
                if relays.is_empty() {
                    stream_guards.clear();
                    send(&mut writer, &Message::Drained {}).await?;
                    // The access side may still need its authenticated parent.
                    phase = Phase::Drained;
                }
            }
            tokio::select! {
                _ = &mut health_reply, if !health_reply.is_terminated() => {}
                result = &mut renewal, if !renewal.is_terminated() => {
                    send(&mut writer, &Message::OidcExpiry { expires: result? }).await?;
                }
                message = messages.next() => match message.transpose()? {
                    None => return Ok(()),
                    Some(Message::Pong {}) => {}
                    Some(Message::Drain {}) if phase == Phase::Serving => {
                        phase = Phase::Withdrawing;
                    }
                    Some(Message::OidcRenew { token }) => {
                        let session = oidc.context("unexpected OIDC renewal")?;
                        let now = tokio::time::Instant::now();
                        ensure!(renewal.is_terminated() && last_renewal.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(500)),
                            "excessive OIDC renewals");
                        last_renewal = Some(now);
                        renewal = session.renew(zeroize::Zeroizing::new(token)).boxed().fuse();
                    }
                    Some(Message::CheckedTcp {id,connected}) => {
                        // An expired probe can finish after its client reconnects
                        // or its mapping is removed. Never reuse a probe ID.
                        if let Some(reply) = probes.remove(&id) {
                            let _ = reply.send(connected);
                        }
                    }
                    Some(Message::PoolLimitAck { revision }) => {
                        let change = limiting.take().context("unexpected pool limit acknowledgement")?;
                        ensure!(revision == change.revision, "wrong pool limit acknowledgement");
                        pool.confirm_limit(revision);
                        lease.gate.lock().unwrap().changing = false;
                        let _ = change.ack.send(());
                    }
                    Some(Message::Services { revision, mut services, compression, pool_count, auto_pool })
                        if phase == Phase::Serving && (dynamic_services || pool.dynamic()) && confirmation.is_none() => {
                        ensure!(revision > service_revision, "stale service revision");
                        Offer::resolve(&mut services, compression, default_mux);
                        let idle_assignment_queue = assigning.is_empty();
                        let mut accepted_pool = None;
                        let mut assigned = Vec::new();
                        let update = async {
                            ensure!(services.len() <= MAX_SERVICES, "too many services");
                            ensure!(stats.multiplexed || !services.iter().any(|s| s.work_policy().mode.multiplexed()),
                                "services.multiplex requires a new control tunnel. Restart rfrpc");
                            if oidc.is_some() || stats.quic.is_some() {
                                ensure!(services.iter().all(|s| s.work_policy().mode.multiplexed()),
                                    "QUIC and OIDC require multiplexed services");
                            }
                            if !offers.is_empty() && !services.is_empty() && Offer::standby_mode(&services, default_mux) != standby_mode {
                                ensure!(pool_count == Some(0) || pool.empty_or_disabled(), "changing standby type requires an empty pool. Restart rfrpc");
                            }
                            // Pin surviving automatic requests, including suspended ones.
                            for service in services.iter_mut().filter(|s| s.automatic()) {
                                service.assigned = offers.iter().find(|old| old.kind == service.kind && old.name == service.name)
                                    .and_then(|old| old.assigned);
                            }
                            ensure!(dynamic_services || (services == offers && pool_count.is_some()),
                                    "service change not negotiated");
                            if let Some(count) = pool_count {
                                ensure!(pool.dynamic() && count <= crate::config::MAX_POOL_COUNT, "invalid pool request");
                                ensure!(!auto_pool || count == usize::from(Offer::standby_mode(&services,default_mux) == WorkMode::Independent), "invalid automatic pool start");
                                // A spare carrying Open may not have been read by the agent
                                // yet. Replacing its stream would drop a legitimate visitor.
                                ensure!(idle_assignment_queue, "standby assignment in progress");
                            }
                            let _writer = self.writer.clone().try_acquire_owned().context("gateway policy busy")?;
                            ensure!(applying.is_none() && lease.updates.is_empty()
                                && limiting.is_none() && lease.limits.is_empty(),
                                "port update in progress");
                            let grant = lease.grant_for_update()?;
                            let owner = &lease.owner;
                            let (routes, policies) = self.prepare_services(&grant, owner, &offers, &mut services, dynamic).await?;
                            lease.replace_ports(&grant, &services)?;
                            // No await from lease publication through local registry replacement.
                            for old in &offers {
                                if services.contains(old) { continue; }
                                generations.remove(&old.name);
                                if services.iter().any(|s| old.same_registration(s)) { continue; }
                                pending.retain(|_, p| p.service != old.name);
                                bindings.withdraw(&old.name);
                            }
                            for service in &services {
                                generations.entry(service.name.clone()).or_insert(revision);
                            }
                            for (name, mode) in policies {
                                bindings.update_policy(&*self.events, run, &name, mode);
                            }
                            for route in routes {
                                bindings.publish(self, run, route);
                            }
                            assigned = self.allocation.confirm(&owner.allocation, &services);
                            let availability_changed = offers.is_empty() != services.is_empty();
                            standby_mode = Offer::standby_mode(&services, default_mux);
                            offers = services;
                            if let Some(n) = pool_count {
                                pool.configure(auto_pool,n);
                                accepted_pool = Some(pool.resize(revision, n));
                            } else if availability_changed { pool.restore_target(); }
                            else { pool.restart_window(); }
                            if offers.is_empty() { pool.clear_idle(); }
                            service_revision = revision;
                            confirmation = Some(Instant::now() + DEADLINE);
                            Ok::<_,anyhow::Error>(())
                        }.await;
                        let error = update.err().map(|e| e.to_string());
                        if let Some(reason) = &error {
                            self.cfg.logger.warn("services_rejected", Fields {
                                revision: Some(revision),
                                code: Some(rejection(reason)), ..Fields::session(run)
                            });
                        }
                        send(&mut writer, &Message::ServicesResult {
                            revision, error, assigned,
                            pool_count: accepted_pool,
                            active_ports: bindings.ports(),
                            backend_reports: self.cfg.accept_backend_reports && offers.iter().any(|s| s.report_backend),
                        }).await?;
                    }
                    Some(Message::ServicesAck { revision }) if confirmation.is_some() => {
                        ensure!(revision == service_revision, "wrong service confirmation");
                        pool.confirm(revision);
                        self.cfg.logger.info("services_applied", Fields { revision: Some(revision), ..Fields::session(run) });
                        confirmation = None;
                    }
                    Some(Message::PortsAck { revision }) => {
                        let (update, stops) = applying.take().context("unexpected port acknowledgement")?;
                        ensure!(revision == update.revision, "wrong port acknowledgement");
                        let _ = update.ack.send(stops);
                    }
                    Some(_) => bail!("unexpected client control message"),
                },
                Some(change) = lease.limits.recv(), if dynamic_limit && limiting.is_none()
                    && applying.is_none() && confirmation.is_none() => {
                    pool.set_limit(change.limit, change.revision);
                    if offers.is_empty() { pool.clear_idle(); }
                    send(&mut writer, &Message::PoolLimit {
                        revision: change.revision, limit: change.limit,
                    }).await?;
                    limiting = Some(change);
                }
                Some(mut update) = lease.updates.recv(), if dynamic && applying.is_none() && confirmation.is_none() => {
                    let mut stops = Vec::new();
                    for &port in &update.suspended {
                        for offer in offers.iter().filter(|s| s.effective_port() == port) {
                            pending.retain(|_, p| p.service != offer.name);
                            stops.push(bindings.withdraw(&offer.name).context("missing active service")?);
                        }
                    }
                    for (name,listener) in update.resumed.drain(..) {
                        let offer = offers.iter().find(|s| s.name == name && s.effective_port() == listener.port() && s.kind == listener.kind()).context("missing offer")?;
                        bindings.publish(self, run, PreparedRoute::new(offer, listener));
                    }
                    send(&mut writer, &Message::Ports {
                        revision: update.revision, active_ports: bindings.ports(),
                    }).await?;
                    applying = Some((update, stops));
                }
                _ = async {
                    if let Some(rx) = changes.as_mut() { let _ = rx.changed().await; }
                    else { std::future::pending::<()>().await; }
                } => {
                    let (revision, fingerprint) = *changes.as_mut().unwrap().borrow_and_update();
                    send(&mut writer, &Message::GatewayLeaf { revision, fingerprint }).await?;
                }
                _ = pool.maintain() => {}
                Some((service, accepted)) = bindings.next(), if phase == Phase::Serving && !bindings.is_empty() && applying.is_none()
                    && confirmation.is_none() && lease.updates.is_empty() => {
                    let mut accepted = accepted?;
                    if let routes::Visitor::Web(crate::ingress::Stream::TcpProbe { reply,timeout_ms },_) = accepted.socket {
                        probes.retain(|_,slot|!slot.is_closed());
                        if reply.is_closed() || probes.len()>=16 { continue; }
                        probe_id=probe_id.checked_add(1).context("TCP health sequence exhausted")?;
                        probes.insert(probe_id,reply);
                        send(&mut writer,&Message::CheckTcp{id:probe_id,service,timeout_ms}).await?;
                        continue;
                    }
                    let outstanding = pending.len() + cancellable.len() + assigning.len();
                    if relays.len() + outstanding >= MAX_FLOWS {
                        while let Some(done) = relays.try_join_next() {
                            report_relay(&self.cfg.logger, done);
                        }
                    }
                    if relays.len() + outstanding >= MAX_FLOWS {
                        bindings.evict_idle();
                        continue;
                    }
                    let Ok(permit) = self.flows.clone().try_acquire_owned() else {
                        bindings.evict_idle();
                        continue;
                    };
                    match accepted.socket {
                        routes::Visitor::Private(ref request) if !request.allowed() => continue,
                        routes::Visitor::Private(request) if request.requires_unavailable_path() => {
                            relays.spawn(async move {
                                let _permit = permit;
                                request.refuse().await
                            });
                            continue;
                        }
                        routes::Visitor::Private(ref mut request) => request.select_lan(provider_ip),
                        _ => {}
                    }
                    let mut ticket = if dynamic_services { format!("{}:{}", generations[&service], new_id()) } else { new_id() };
                    if matches!(accepted.socket, routes::Visitor::Web(crate::ingress::Stream::Http { probe: true, .. }, _)) {
                        ticket.push_str(HTTP_PROBE_SUFFIX);
                    }
                    sequence = sequence.checked_add(1).context("native assignment sequence exhausted")?;
                    let mut visitor = Pending {
                        wait: None,
                        accepted, permit, sequence, flow_id: self.cfg.logger.flow_id(&ticket),
                        service: service.clone(), expires: Instant::now() + DEADLINE,
                    };
                    let spare = if visitor.accepted.policy.mode != standby_mode {
                        None
                    } else if dynamic_limit {
                        grants::Gate::take(&lease.gate, pool)
                    } else { pool.take().map(|wire| (wire, None)) };
                    if let Some((wire, reservation)) = spare {
                        if matches!(&visitor.accepted.socket, routes::Visitor::Tcp(_))
                            && visitor.accepted.backend.is_none()
                            && offers.iter().any(|o| o.name == service && o.kind.is_tcp() && o.stream_start) {
                            let stream = TcpStart { addresses: visitor.accepted.destination.map(|dst| (visitor.accepted.peer, dst)) };
                            let open = Message::Open { ticket, service, stream: Some(stream) };
                            stats.stream_starts.fetch_add(1, Ordering::Relaxed);
                            visitor.launch(relays, Some(wire), run, None, self.events.clone(), &self.cfg.logger, Some(open));
                            drop(reservation);
                            continue;
                        }
                        // The ticket lives only in this future. A late or wrong
                        // reply on a different connection cannot claim it.
                        assigning.push(async move {
                            let _reservation = reservation;
                            let expires = visitor.expires;
                            tokio::select! {
                                biased;
                                _ = visitor.cancelled() => None,
                                work = pool::assign(wire, run, ticket, &service, expires) => Some((visitor, work)),
                            }
                        });
                    } else {
                        let eligible = limiting.is_none() && lease.limits.is_empty() && visitor.accepted.policy.mode == WorkMode::Independent
                            && !ticket.ends_with(HTTP_PROBE_SUFFIX);
                        visitor.wait = Some(pending::Wait::start(&pool.stats, visitor.expires));
                        if visitor.needs_cancellation() {
                            cancellable.insert(ticket.clone(), visitor);
                        } else {
                            pending.insert(ticket.clone(), visitor);
                        }
                        send(&mut writer, &Message::Open { ticket, service, stream: None }).await?;
                        if eligible {
                            let previous = pool.target();
                            if let Some(target) = pool.missed() {
                                send(&mut writer, &target).await?;
                                self.cfg.logger.info("pool_grew", Fields { previous_target: Some(previous),
                                    pool_target: Some(pool.target()), ..Fields::session(run) });
                            }
                        }
                    }
                }
                completed = cancellable.next(), if cancellable.len() != 0 => {
                    if let Some((visitor, (wire, report))) = completed {
                        visitor.complete(relays, wire, run, report, self.events.clone(), &self.cfg.logger);
                    }
                }
                Some(assigned) = assigning.next(), if !assigning.is_empty() => {
                    let Some((visitor, result)) = assigned else { continue };
                    match result {
                        Ok((wire, report)) => {
                            visitor.complete(relays, wire, run, report, self.events.clone(), &self.cfg.logger);
                        }
                        Err(err) => self.cfg.logger.diagnostic("standby_assignment_failed", format_args!("native standby assignment failed: {err}")),
                    }
                }
                Some(work) = work.recv() => {
                    match work {
                        Work::RouteHealth { mut wire } => {
                            // No flow slot or standby reservation. At most one
                            // bounded reply can be outstanding per session.
                            if !health_reply.is_terminated() || confirmation.is_some() || applying.is_some() {
                                continue;
                            }
                            let view = self.registry.ingress().health_view();
                            let reply = bindings.health(&view, &offers, service_revision);
                            health_reply = async move {
                                let _ = timeout(Duration::from_secs(2), async {
                                    send(&mut wire, &reply).await?;
                                    wire.shutdown().await?;
                                    Ok::<_, anyhow::Error>(())
                                }).await;
                            }.boxed().fuse();
                        }
                        Work::CheckAccess { mut wire, targets } => {
                            if phase != Phase::Serving || !dynamic_services || relays.len() >= MAX_FLOWS { continue; }
                            let Ok(owner) = lease.owner.private() else { continue; };
                            let denied = self.private.denied(owner, &targets)?;
                            relays.spawn(async move {
                                send(&mut wire, &Message::AccessChecked { denied }).await?;
                                timeout(DEADLINE, wire.shutdown()).await??;
                                Ok(())
                            });
                        }
                        Work::Standby { mode, requested, revision, limit_revision, wire } => {
                            if phase == Phase::Serving && !offers.is_empty() && mode == standby_mode && pool.limit_revision == limit_revision {
                                pool.admit(requested, revision, wire);
                            }
                        }
                        Work::OnDemand { mode, ticket, service, ready, wire, backend } => {
                            let Some(visitor) = take_visitor(&mut pending, &ticket, &service, mode) else {
                                cancellable.respond(ticket, &service, mode, (ready.then_some(wire), backend));
                                continue;
                            };
                            visitor.complete(relays, ready.then_some(wire), run,
                                             backend, self.events.clone(), &self.cfg.logger);
                        }
                    }
                }
                Some(result) = relays.join_next(), if !relays.is_empty() => report_relay(&self.cfg.logger, result),
                _ = heartbeat.tick() => {
                    send(&mut writer, &Message::Ping {}).await?;
                    pool.stats.control.lock().unwrap().sent += 1;
                    pool.heartbeat();
                }
                _ = sweep.tick() => {
                    if phase == Phase::Serving && confirmation.is_none() && applying.is_none() && limiting.is_none()
                        && lease.limits.is_empty() && !offers.is_empty() {
                        let previous = pool.target();
                        if let Some(target) = pool.shrink() {
                            send(&mut writer, &target).await?;
                            self.cfg.logger.info("pool_shrank", Fields { previous_target: Some(previous),
                                pool_target: Some(pool.target()), ..Fields::session(run) });
                        }
                    }
                    bindings.expire_idle();
                    ensure!(!confirmation.is_some_and(|t| Instant::now() >= t), "service confirmation timed out");
                    pending.retain(|_, p| p.expires > Instant::now());
                }
            }
        }
    }
}

fn report_relay(log: &Logger, result: Result<Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log.diagnostic("relay_failed", format_args!("native relay closed: {err}")),
        Err(err) => log.diagnostic("relay_task_failed", format_args!("native relay task failed: {err}")),
    }
}

// Drop also runs when session teardown cancels the task mid-frame.
struct Accounting {
    events: Option<Arc<dyn Events>>,
    progress: Arc<codec::RelayProgress>,
}

impl Drop for Accounting {
    fn drop(&mut self) {
        if let Some(events) = &self.events {
            events.interrupted(&self.progress.snapshot());
        }
    }
}

struct Pending {
    wait: Option<pending::Wait>,
    flow_id: Option<String>,
    accepted: routes::Accepted,
    sequence: u64,
    permit: OwnedSemaphorePermit,
    service: String,
    expires: Instant,
}

impl Pending {
    fn needs_cancellation(&self) -> bool {
        matches!(self.accepted.socket, routes::Visitor::Private(_) |
            routes::Visitor::Web(crate::ingress::Stream::Http { .. }, _))
    }

    async fn cancelled(&mut self) {
        let stop = self.accepted.stop.changed();
        match &mut self.accepted.socket {
            routes::Visitor::Private(request) => tokio::select! {
                _ = stop => {}
                _ = request.assignment_cancelled() => {}
            },
            routes::Visitor::Web(crate::ingress::Stream::Http { cancel, .. }, _) => tokio::select! {
                _ = stop => {}
                _ = cancel.cancelled() => {}
            },
            _ => { let _ = stop.await; }
        }
    }

    fn complete(self, relays: &mut JoinSet<Result<()>>, wire: Option<Wire>, run: &str,
                report: Option<Outcome>, events: Arc<dyn Events>, log: &Logger) {
        self.launch(relays, wire, run, report, events, log, None);
    }

    #[expect(clippy::too_many_arguments, reason = "both dispatch paths transfer the same ownership guards")]
    fn launch(self, relays: &mut JoinSet<Result<()>>, wire: Option<Wire>, run: &str,
              report: Option<Outcome>, events: Arc<dyn Events>, log: &Logger, open: Option<Message>) {
        let routes::Accepted { socket, peer, port, backend, policy, mut stop, limiter, destination, load } = self.accepted;
        let compression = policy.compression;
        if stop.has_changed().unwrap_or(true) { return; }
        if let routes::Visitor::Private(request) = &socket {
            if !request.allowed() { return; }
        }
        let (probe, cancel) = match &socket {
            routes::Visitor::Web(crate::ingress::Stream::Http { cancel, probe, .. }, _) => {
                if cancel.is_cancelled() { return; }
                (*probe, Some(cancel.clone()))
            }
            _ => (false, None),
        };
        if let Some(wait) = self.wait {
            wait.finish(wire.is_some());
        }
        let observation = backend.as_ref().and_then(|mapping|
            mapping.record(self.sequence, wire.is_some(), report));
        let Some(mut wire) = wire else {
            if probe { return; }
            log.warn("backend_failed", Fields {
                proxy: Some(&self.service), port: Some(port), code: Some("backend_connect"),
                flow_id: self.flow_id.as_deref(),
                ..Fields::session(run)
            });
            return;
        };
        // Capture ownership while the session guard is still held. A task
        // scheduled after disconnect must never look up a retired session.
        let peer_state = match &socket {
            routes::Visitor::Web(crate::ingress::Stream::Http { current_peer, .. }, _) => current_peer.clone(),
            _ => None,
        };
        let progress = Arc::new(codec::RelayProgress::with_transport(compression, policy.mode.multiplexed(), peer_state));
        let compressed = compression.enabled();
        let guard: Box<dyn Send> = match (&socket, self.flow_id.as_deref(), observation) {
            _ if probe => Box::new(()),
            (routes::Visitor::Private(request),flow,_) =>
                events.private_connection_policy(run, &self.service, request.kind(), request.visitor(),
                    peer, compression, request.compression(), progress.clone(), flow),
            (routes::Visitor::Web(_, kind), flow, _) if !kind.is_tcp() =>
                events.web_connection(run, &self.service, peer, compressed, progress.clone(), *kind, flow),
            (routes::Visitor::Udp(_), flow, obs) =>
                events.udp_source(run, &self.service, peer, compressed, progress.clone(), flow, obs),
            (_, Some(flow), obs) => events.connection_with_flow(run, &self.service, peer, compressed,
                                                            progress.clone(), obs, flow),
            (_, None, Some(obs)) => events.connection_with_backend(run, &self.service, peer, compressed,
                                                               progress.clone(), obs),
            (_, None, None) => events.connection_with_progress(run, &self.service, peer, compressed, progress.clone()),
        };
        let log = log.clone();
        let mut accounting = Accounting { events: (!probe).then_some(events), progress };
        let local = if !compressed && wire.quic().is_some() {
            lane::single_session()
        } else { None };
        let relay = async move {
            let _permit = self.permit;
            let _guard = guard;
            let _load = load;
            let progress = &accounting.progress;
            if !matches!(socket, routes::Visitor::Private(_)) {
                let begin = open.unwrap_or_else(|| destination.map_or(Message::Begin {},|destination|
                    Message::BeginWithSource {source:peer,destination}));
                tokio::select! {
                    biased;
                    _ = stop.changed() => return Ok(()),
                    _ = async { if let Some(c) = &cancel { c.cancelled().await; } }, if cancel.is_some() => return Ok(()),
                    result = send(&mut wire, &begin) => result?,
                }
            }
            let cap = limiter.as_ref();
            let result: Result<RelayStats> = match socket {
                routes::Visitor::Web(crate::ingress::Stream::Tcp(tcp),_) | routes::Visitor::Tcp(tcp) =>
                    WorkWire::tcp(wire, codec::TcpEndpoint::new(tcp), compression, Some(progress), cap, Some(&mut stop)).await,
                routes::Visitor::Web(crate::ingress::Stream::Tls(socket, prefix),_) =>
                    WorkWire::tcp(wire, codec::TcpEndpoint::prefixed(socket,prefix), compression, Some(progress), cap, Some(&mut stop)).await,
                routes::Visitor::Web(crate::ingress::Stream::TcpProbe { .. }, _) =>
                    bail!("TCP probe on data channel"),
                routes::Visitor::Web(crate::ingress::Stream::Connect(pending), _) => {
                    use hyper_util::rt::TokioIo;
                    let visitor = tokio::select! {
                        biased;
                        _ = stop.changed() => return Ok(()),
                        result = pending.accept() => result?,
                    };
                    // Preserve Hyper's early bytes. Only a raw, exclusive
                    // socket allows a TCP reset on the upgraded connection.
                    match visitor.into_inner().downcast::<TokioIo<TcpStream>>() {
                        Ok(parts) => {
                            let tcp = codec::TcpEndpoint::prefixed(parts.io.into_inner(), parts.read_buf.to_vec());
                            WorkWire::tcp(wire, tcp, compression, Some(progress), cap, Some(&mut stop)).await
                        }
                        Err(upgraded) => tokio::select! {
                            biased;
                            _ = stop.changed() => return Ok(()),
                            result = codec::transfer(TokioIo::new(upgraded), wire, compression, Some(progress), cap) => result,
                        },
                    }
                }
                routes::Visitor::Web(crate::ingress::Stream::Http { socket, cancel, .. }, _) => tokio::select! {
                    biased;
                    _ = stop.changed() => return Ok(()),
                    _ = cancel.cancelled() => return Ok(()),
                    result = codec::transfer_http(socket, wire, compression, Some(progress), cap) => result,
                },
                routes::Visitor::Udp(udp) => {
                    let packets = wire.datagrams();
                    tokio::select! {
                        biased;
                        _ = stop.changed() => return Ok(()),
                        result = codec::datagram::relay(udp, wire, compression, progress, cap, packets) => result,
                    }
                }
                routes::Visitor::Private(request) => tokio::select! {
                    biased;
                    _ = stop.changed() => return Ok(()),
                    result = request.relay(wire, compression, progress) => result,
                },
            };
            match result {
                Ok(stats) => {
                    if let Some(events) = accounting.events.take() { events.completed(&stats); }
                }
                Err(err) => {
                    let Some(failure) = codec::failure(&err) else { return Err(err) };
                    let details = Fields {
                        proxy: Some(&self.service), flow_id: self.flow_id.as_deref(), code: Some(failure.code(true)),
                        ..Fields::default()
                    };
                    if let Some(event) = failure.event() {
                        log.event(Level::Debug, event, details);
                    } else if log.enabled() {
                        log.warn("relay_failed", details);
                    } else {
                        return Err(err);
                    }
                }
            }
            Ok(())
        };
        if let Some(local) = local {
            relays.spawn_on(relay, &local);
        } else {
            relays.spawn(relay);
        }
    }
}

fn take_visitor(
    pending: &mut HashMap<String, Pending>,
    ticket: &str,
    service: &str,
    mode: WorkMode,
) -> Option<Pending> {
    if pending
        .get(ticket)
        .is_some_and(|p| p.service == service && p.accepted.policy.mode == mode && p.expires > Instant::now())
    {
        pending.remove(ticket)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(id: &str) -> Registry {
        let g = serde_json::from_value(serde_json::json!({"name":id, "ports":[6000]})).unwrap();
        Registry::new(vec![g])
    }

    #[test]
    fn same_identity_must_finish_one_session_before_claiming_another() {
        let registry = registry("device");
        let grant = registry.grant("device");
        let (sender, _receiver) = mpsc::channel(1);
        let first = registry.claim("device", &grant, "run1", &[], sender.clone()).unwrap();
        assert!(registry.claim("device", &grant, "run2", &[], sender.clone()).is_err());
        drop(first);
        assert!(registry.claim("device", &grant, "run2", &[], sender).is_ok());
    }

    #[tokio::test]
    async fn control_eof_only_between_complete_messages() {
        let mut data = Vec::new();
        send(&mut data, &Message::Ping {}).await.unwrap();
        for n in 1..data.len() {
            assert!(next_control(&mut &data[..n]).await.is_err());
        }
        let mut input = data.as_slice();
        assert!(matches!(next_control(&mut input).await.unwrap(), Some(Message::Ping {})));
        assert!(next_control(&mut input).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn work_dispatch_requires_matching_authenticated_identity_and_run() {
        let registry = registry("agent1");
        let grant = registry.grant("agent1");
        let (sender, mut receiver) = mpsc::channel(1);
        let _lease = registry.claim("agent1", &grant, "session1", &[], sender).unwrap();
        let work = || Work::OnDemand {
            mode: WorkMode::Independent,
            backend: None,
            service: "service".into(),
            ticket: "ticket".into(),
            ready: true,
            wire: Box::new(tokio::io::duplex(64).0),
        };
        let source = grants::Source::Independent(&grant);
        assert!(registry.dispatch("agent2", source, "session1", work()).is_err());
        assert!(registry.dispatch("agent1", source, "previous-session", work()).is_err());
        assert!(registry.dispatch("agent1", grants::Source::Multiplexed("session1"), "session1", work()).is_err());
        assert!(receiver.try_recv().is_err());
        registry.dispatch("agent1", source, "session1", work()).unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), Work::OnDemand { service, .. } if service == "service"));
        let standby = || Work::Standby { mode: WorkMode::Independent, requested: 1, revision: None, limit_revision:None, wire: Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("agent2", source, "session1", standby()).is_err());
        assert!(registry.dispatch("agent1", source, "previous-session", standby()).is_err());
        let health = || Work::RouteHealth { wire: Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("agent2", source, "session1", health()).is_err());
        assert!(registry.dispatch("agent1", source, "previous-session", health()).is_err());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn multiplexed_streams_require_the_original_live_parent() {
        use grants::Source::{Independent, Multiplexed};
        let registry = registry("device");
        let grant = registry.grant("device");
        let (tx, mut rx) = mpsc::channel(2);
        let options = grants::SessionOptions { multiplex: true, default_mux: true, ..Default::default() };
        let (_lease, _pool) = registry.claim_with_policy("device", &grant, "run", &[], tx, options).unwrap();
        let work = || Work::Standby { mode: WorkMode::Multiplexed, requested: 1, revision: None, limit_revision:None,
                                      wire: Box::new(tokio::io::duplex(64).0) };
        for source in [Independent(&grant), Multiplexed("stale")] {
            assert!(registry.dispatch("device", source, "run", work()).is_err());
            let health = Work::RouteHealth { wire: Box::new(tokio::io::duplex(64).0) };
            assert!(registry.dispatch("device", source, "run", health).is_err());
            assert!(registry.access("device", source, "run").is_err());
        }
        assert!(rx.try_recv().is_err());
        registry.dispatch("device", Multiplexed("run"), "run", work()).unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(registry.access("device", Multiplexed("run"), "run").is_ok());
    }

    #[tokio::test]
    async fn tickets_bind_one_service_and_can_be_redeemed_once_before_expiry() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, peer) = listener.accept().await.unwrap();
        let grant = Pending {
            wait: None,
            flow_id: None,
            accepted: routes::Accepted {
                socket: routes::Visitor::Tcp(socket), peer, port: listener.local_addr().unwrap().port(),
                policy: WorkPolicy { mode: WorkMode::Independent, compression: Compression::Off, http_epoch: None }, backend: None, stop: watch::channel(()).1, limiter: None,destination:None,load:None,
            },
            sequence: 1,
            service: "example".into(),
            expires: Instant::now() + DEADLINE,
            permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        };
        let mut pending = HashMap::from([("ticket".into(), grant)]);
        assert!(take_visitor(&mut pending, "ticket", "different", WorkMode::Independent).is_none());
        assert!(take_visitor(&mut pending, "ticket", "example", WorkMode::Multiplexed).is_none());
        let mut grant = take_visitor(&mut pending, "ticket", "example", WorkMode::Independent).unwrap();
        assert!(take_visitor(&mut pending, "ticket", "example", WorkMode::Independent).is_none());
        grant.expires = Instant::now();
        pending.insert("older".into(), grant);
        assert!(take_visitor(&mut pending, "older", "example", WorkMode::Independent).is_none());
    }
}
