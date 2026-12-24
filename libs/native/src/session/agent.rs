mod standby;
mod access;
mod status;
mod targets;
#[cfg(test)]
mod https_close;
pub use status::AgentStatus;
pub use targets::TargetReloader;

use super::channel::{AgentChannel, Wire, WorkWire};
use super::*;
use crate::codec;
use crate::config::ClientConfig;
use crate::diagnostics::{Failure, Fields, Level, Logger, RetryLog, Stage};
use anyhow::{bail, Context};
use futures::{future::{Fuse, FusedFuture}, stream, FutureExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinSet;

struct Agent {
    network: Option<Arc<crate::vnet::Network>>,
    gateway: Option<SocketAddr>,
    config: Arc<ClientConfig>,
    channel: AgentChannel,
    work_auth: Option<work_auth::Client>,
    standby_dials: std::sync::atomic::AtomicUsize,
    status: Option<AgentStatus>,
    streams: Option<Streams>,
}

enum Streams {
    Yamux(mux::Opener),
    Quic(quic::Tunnel),
}

async fn connect_backend_tcp(address: &str) -> std::io::Result<TcpStream> {
    let socket = TcpStream::connect(address).await?;
    socket.set_nodelay(true)?;
    Ok(socket)
}

struct PendingChange {
    update: targets::Update,
    offers: Vec<Offer>,
    deadline: tokio::time::Instant,
    staged: access::Staged,
}

struct Connected<'a>(&'a Logger, &'a str);

#[derive(Debug)]
struct BackendDial;
impl std::fmt::Display for BackendDial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("backend connection failed")
    }
}

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.info("disconnected", Fields::session(self.1));
    }
}

fn can_start_stream(s: &crate::config::Service) -> bool {
    s.kind.is_tcp() && s.handler.is_none() && s.bridge.is_none() && s.visitor.is_none() && !s.report_backend
}

fn offer(s: &crate::config::Service, default_compression: Compression, mux: bool) -> Offer {
    Offer {
        stream_start: can_start_stream(s),
        http_epoch: s.http_epoch,
        multiplex: Some(s.multiplex.unwrap_or(mux)),
        direct: s.direct,
        name: s.name.clone(), port: s.port.unwrap_or(0), kind: s.kind, assigned: None,
        https_input: s.https_input,
        request_source: s.proxy_protocol.is_some(),
        compression: Some(s.compression.unwrap_or(default_compression)),
        report_backend: s.report_backend,
    }
}

impl status::Targets {
    fn offers(&self, mux: bool) -> Vec<Offer> {
        self.routes.iter().map(|s| offer(s, self.default_compression, mux)).collect()
    }
}

fn login(cfg: &ClientConfig, services: &[Offer], compression: Compression,
         entries: &[impl std::borrow::Borrow<crate::private::Access>], requested: usize, auto_pool: bool) -> Message {
    Message::Login {
        auto_pool,
        work_format: WORK_FORMAT,
        version: VERSION,
        multiplex: cfg.transport.multiplex(),
        compression,
        services: Offer::for_wire(services, compression, cfg.transport.multiplex()),
        access: entries.iter().map(|a| a.borrow().target()).collect(),
        dynamic_ports: cfg.dynamic_ports,
        dynamic_services: cfg.dynamic_services,
        pool_count: (cfg.dynamic_pool || cfg.dynamic_pool_limit).then_some(requested),
        dynamic_pool_limit: cfg.dynamic_pool_limit,
        auto_renew_device: cfg.auto_renew_device,
    }
}

// Validate the actual wire representation before a dial or a Store write.
// The JSON size includes escaping, protocol flags and inherited settings.
fn check_login_size(login: &Message) -> Result<()> {
    let bytes = serde_json::to_vec(login)?.len();
    ensure!(bytes <= MAX_MESSAGE,
        "combined services and access need {bytes} bytes, exceeding the login/reconnect frame limit of {} KiB. Shorten names or split the configuration across clients with different identities",
        MAX_MESSAGE / 1024);
    Ok(())
}

pub(crate) fn validate_initial_login(cfg: &ClientConfig) -> Result<()> {
    let default = cfg.transport.compression.unwrap_or_default();
    let offers: Vec<_> = cfg.services.iter().map(|s| offer(s, default, cfg.transport.multiplex())).collect();
    check_login_size(&login(cfg, &offers, default, &cfg.access, cfg.client_pool(), cfg.auto_pool()))
}

// Resolve only explicit automatic requests. A missing assignment must
// never be mistaken for a private listener in the active port mask.
fn resolve_ports(offers: &mut [Offer], assigned: Vec<u16>, previous: &[Offer]) -> Result<Vec<u16>> {
    let mut values = assigned.into_iter();
    let mut ports = Vec::with_capacity(offers.len());
    let mut used = std::collections::HashSet::new();
    for offer in offers {
        if offer.automatic() {
            let port = values.next().filter(|p| *p != 0).context(Failure::new("port_assignment_missing",
                "missing automatic port assignment. Upgrade rfrps or configure a fixed gateway port"
            ))?;
            if let Some(old) = previous.iter().find(|s| s.kind == offer.kind && s.name == offer.name && s.automatic()) {
                ensure!(old.assigned == Some(port), "gateway changed a live automatic port");
            }
            offer.assigned = Some(port);
        }
        let port = offer.effective_port();
        ensure!(offer.kind.shared() || used.insert((offer.kind, port)), "duplicate gateway port");
        ports.push(port);
    }
    ensure!(values.next().is_none(), "unexpected gateway port assignment");
    Ok(ports)
}

// Service positions stay fixed until the next acknowledged service batch.
fn active_mask(offered: &[u16], active: &[u16]) -> Result<u64> {
    ensure!(offered.len() <= MAX_SERVICES && active.len() <= offered.len(), "invalid active port count");
    // Private services have no numeric grant. A successful registration is
    // sufficient, including while an unrelated public port is suspended.
    let mut mask = offered.iter().enumerate().fold(0u64, |bits,(i,p)| bits | (u64::from(*p == 0) << i));
    for &port in active {
        // A numeric grant applies to both registered protocols on that port.
        let mut bits = 0u64;
        for (i, &p) in offered.iter().enumerate() {
            if p == port { bits |= 1 << i; }
        }
        ensure!(bits != 0, "unrequested service port");
        ensure!(port != 0 && mask & bits == 0, "invalid or duplicate active port");
        mask |= bits;
    }
    Ok(mask)
}

fn report_work(log: &Logger, result: Result<Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) if !log.enabled() => eprintln!("native work connection closed: {err}"),
        Ok(Err(_)) => {}
        Err(err) => log.diagnostic("work_task_failed", format_args!("native work task failed: {err}")),
    }
}

// Keep the original generation of untouched mappings. A standby frame
// can arrive after a reconfiguration even though it was sent before it.
fn accepts_ticket(ticket: &str, generation: u64) -> bool {
    ticket.split_once(':').is_some_and(|(prefix, id)| !id.is_empty() &&
        prefix.parse::<u64>().ok() == Some(generation))
}

impl Agent {
    async fn submit(&self, wire: &mut Wire, mode: WorkMode, message: &Message) -> Result<()> {
        if mode == WorkMode::Independent {
            if let Some(auth) = &self.work_auth {
                return auth.send(wire, message).await;
            }
        }
        send(wire, message).await
    }

    async fn request(&self, message: &Message) -> Result<Wire> {
        let mut wire = self.dial().await?;
        self.submit(&mut wire, WorkMode::from_mux(self.streams.is_some()), message).await?;
        Ok(wire)
    }

    async fn dial_work(&self, mode: WorkMode) -> Result<Wire> {
        match mode {
            WorkMode::Independent => Ok(self.connect_gateway().await?.0),
            WorkMode::Multiplexed => {
                ensure!(self.streams.is_some(), "service requires a multiplexed tunnel");
                self.dial().await
            }
        }
    }

    async fn dial(&self) -> Result<Wire> {
        let Some(streams) = &self.streams else { return Ok(self.connect_gateway().await?.0); };
        timeout(DEADLINE, async {
            match streams {
                Streams::Yamux(streams) => streams.open().await,
                Streams::Quic(tunnel) => tunnel.open().await,
            }
        }).await.context("opening a work stream timed out")?
    }

    async fn connect_gateway(&self) -> Result<(Wire, SocketAddr)> {
        timeout(self.config.transport.timeout(), async {
            if self.config.transport.protocol == crate::config::Protocol::Quic {
                quic::connect(&self.channel, &self.config).await
            } else {
                self.channel.connect(&self.config, self.work_auth.as_ref()).await
            }
        }).await.map_err(|_| if self.config.dial.proxied() {
            Failure::new("proxy_timeout", "proxy dial deadline exceeded. Check the selected proxy route, gateway and transport.dial_timeout_ms")
        } else if self.config.transport.protocol == crate::config::Protocol::Quic {
            Failure::new("quic_timeout", "QUIC connection deadline exceeded. Check transport.protocol on both peers, UDP port publishing and transport.dial_timeout_ms")
        } else {
            Failure::new("dial_timeout", "gateway connection deadline exceeded. Check server, transport.protocol, network reachability and transport.dial_timeout_ms")
        })?
    }

    async fn session(mut self, ready: &mut Option<Ready>, published: &mut bool, stage: &mut Stage) -> Result<()> {
        let (mut wire, gateway) = self.connect_gateway().await?;
        self.gateway = Some(gateway);
        *stage = Stage::Registering;
        if let Some(status) = &self.status { status.registering(); }
        let cfg = self.config.clone();
        let default_mux = cfg.transport.multiplex();
        let oidc = match &self.channel {
            AgentChannel::Accounts(client) => client.oidc.clone(),
            _ => None,
        };
        let mut expires = if oidc.is_some() {
            timeout(DEADLINE, crate::oidc::accepted(&mut wire, cfg.client_id.as_deref().context("missing client_id")?))
                .await.map_err(|_| Failure::new("oidc_timeout", "OIDC login timed out. Check issuer discovery and JWKS reachability from the gateway"))?
                .map_err(|_| Failure::new("oidc_login", "OIDC login failed. Check auth.name, token type, issuer, audience, expiry and account subject"))?
        } else { 0 };
        let (mut services, default, requested, mut automatic, mut entries): (Vec<_>, _, _, _, _) = match &self.status {
            Some(status) => {
                let targets = status.targets();
                (targets.offers(default_mux), targets.default_compression, targets.pool_count, targets.auto_pool, targets.access)
            }
            None => {
                let default = cfg.transport.compression.unwrap_or_default();
                (cfg.services.iter().map(|s| offer(s, default, cfg.transport.multiplex())).collect(), default,
                 cfg.client_pool(), cfg.auto_pool(), Arc::new(cfg.access.iter().cloned().map(Arc::new).collect()))
            }
        };
        let multiplex = Offer::needs_mux(&services, default_mux, !entries.is_empty());
        let negotiated_pool = cfg.dynamic_pool || cfg.dynamic_pool_limit;
        ensure!(services.len() <= MAX_SERVICES, "a native session allows at most 64 services");
        let login_error = |err: anyhow::Error| Failure::login(&err, self.channel.certificate().is_some(),
            cfg.transport.protocol == crate::config::Protocol::Quic, multiplex);
        send(&mut wire, &login(&cfg, &services, default, &entries, requested, automatic)).await.map_err(login_error)?;
        let response = timeout(DEADLINE, recv(&mut wire)).await
            .map_err(|err| login_error(err.into()))?.map_err(login_error)?;
        let (run, active_ports, assigned, mut reports, pool_target, limit_revision, mut pool_limit) = match response {
            Message::Ready {
                work_format: WORK_FORMAT,
                version: VERSION,
                multiplex: accepted,
                run,
                active_ports,
                assigned,
                backend_reports,
                dynamic_services,
                pool_count,
                pool_limit_revision,
                pool_limit,
            } if dynamic_services == cfg.dynamic_services => {
                ensure!(accepted == multiplex, Failure::new("multiplex_mismatch",
                    "Gateway did not confirm requested multiplex mode. Check transport.multiplex on both peers"));
                ensure!(pool_limit <= crate::config::MAX_POOL_COUNT && pool_count.is_none_or(|n| n <= pool_limit), "invalid gateway pool cap");
                (run, active_ports, assigned, backend_reports, pool_count, pool_limit_revision, pool_limit)
            }
            Message::DeviceRenewal { certificate } if cfg.auto_renew_device => {
                *stage = Stage::Renewal;
                let old = self.channel.certificate().context("renewal requires mutual TLS")?.fingerprint();
                let config = cfg.clone();
                drop(wire);
                let updated = tokio::task::spawn_blocking(move || {
                    let files = config.tls.as_ref().context("missing device identity")?;
                    crate::renewal::install(files, old, &certificate)
                }).await.context("device renewal task stopped")?;
                updated.map_err(|err| stage.failure(&err))?;
                if let Some(status) = &self.status { status.renewed(); }
                return Ok(());
            }
            Message::Denied { reason } => {
                *stage = Stage::Rejected;
                return Err(anyhow::Error::new(Failure::registration(&reason)).context("registration rejected"));
            }
            _ => bail!(Failure::new("login_protocol",
                "Unexpected gateway login response. Upgrade both native endpoints to matching work protocol builds")),
        };
        ensure!(cfg.dynamic_ports == active_ports.is_some(), Failure::new("dynamic_ports_mismatch",
            "Dynamic port negotiation mismatch. Check dynamic_ports and use compatible native builds"));
        ensure!(negotiated_pool == pool_target.is_some() && pool_target.is_none_or(|n| n <= requested)
                && cfg.dynamic_pool_limit == limit_revision.is_some() && limit_revision != Some(0),
                Failure::new("dynamic_pool_mismatch",
                    "Dynamic pool negotiation mismatch. Check dynamic_pool, dynamic_pool_limit and native versions"));
        let pool_target = if services.is_empty() { 0 } else { pool_target.unwrap_or(requested.min(pool_limit)) };
        let mut pool_request = standby::Request { mode: Offer::standby_mode(&services, default_mux), has_services: !services.is_empty(), count: requested, revision: negotiated_pool.then_some(0), limit_revision, automatic };
        let mut offered = resolve_ports(&mut services, assigned, &[])?;
        let mut active = match &active_ports {
            Some(ports) => active_mask(&offered, ports)?,
            None => u64::MAX.checked_shr((MAX_SERVICES - offered.len()) as u32).unwrap_or(0),
        };
        let gateway_certificate = wire.peer_certificate();
        if cfg.auth.as_ref().is_some_and(|a| a.method() == "token") && wire.quic().is_none() {
            self.work_auth = Some(work_auth::Client::new(&*wire, &cfg, &run)?);
        }
        let mut driver = JoinSet::new();
        if let Some(tunnel) = wire.quic().cloned() {
            self.streams = Some(Streams::Quic(tunnel.clone()));
            driver.spawn(async move { tunnel.pump().await });
        } else if multiplex {
            let (control, streams) = timeout(DEADLINE, mux::client(wire, &mut driver))
                .await.map_err(|_| Failure::new("multiplex_timeout",
                    "Native multiplex handshake timed out. Check gateway load and network latency"))?
                .map_err(|_| Failure::new("multiplex_handshake",
                    "Native multiplex handshake failed. Check transport.multiplex and peer versions"))?;
            wire = control;
            self.streams = Some(Streams::Yamux(streams));
        }
        if let Some(settings) = cfg.vnet {
            self.network = Some(crate::vnet::Network::open(settings, gateway, &cfg).await?);
        }
        let session = Arc::new(self);
        // A denied login must not occupy a local port, even while retrying.
        let mut listeners = access::Listeners::bind(&entries, session.clone(), &run).await?;
        if let Some(callback) = ready.take() {
            ensure!(active.count_ones() as usize == offered.len(), "not all requested services were authorized");
            let server = cfg.server.clone();
            tokio::task::spawn_blocking(callback).await.context("configuration publisher stopped")??;
            *published = true;
            eprintln!("Connected to {server} (TLS 1.3, token verified). Gateway ports may be publicly reachable.");
            for (service, port) in cfg.services.iter().zip(&offered) {
                if !service.kind.private() {
                    eprintln!("{} :{} -> {}", service.kind.name().to_ascii_uppercase(), port, service.target);
                }
            }
        }
        let mut revision = 0;
        let mut stops: Vec<_> = offered.iter().map(|_| watch::channel(()).0).collect();
        let mut plans = HashMap::new();
        cfg.logger.info("connected", Fields::session(&run));
        *stage = Stage::Online;
        let _connected = Connected(&cfg.logger, &run);
        for (index, s) in services.iter().enumerate() {
            plans.insert(s.name.clone(), index);
            let state = if active & (1 << index) == 0 { "suspended" } else { "registered" };
            if cfg.logger.enabled() {
                cfg.logger.info(state, Fields {
                    proxy: Some(&s.name), port: (!s.kind.private()).then_some(offered[index]), ..Fields::session(&run)
                });
            } else if s.kind.private() {
                eprintln!("[{}] private service {state}", s.name);
            } else {
                eprintln!("[{}] native proxy {state} on {}", s.name, offered[index]);
            }
        }
        let (publish, mut changes) = tokio::sync::mpsc::channel::<targets::Update>(1);
        let mut generations = vec![0u64; services.len()];
        let mut changing: Option<PendingChange> = None;
        let mut preparing = Fuse::terminated();
        let mut live = session.status.as_ref().map(|status| {
            if oidc.is_some() { status.oidc_deadline(expires, None); }
            status.online(&session, &run, session.network.as_ref().map(|n| n.stats.clone()), wire.quic().map(|q| q.stats.clone()), gateway_certificate, session.channel.certificate(), Some(pool_target), limit_revision,
                          offered.clone(), active, reports, (cfg.dynamic_services || cfg.dynamic_pool).then_some(publish))
        });
        let (reader, mut writer) = tokio::io::split(wire);
        // Retain partially read frames and their deadlines across task completions.
        let messages = stream::try_unfold(reader, |mut r| async move {
            let msg = timeout(INACTIVITY, recv(&mut r)).await.map_err(|_| Failure::new(
                "control_timeout", "Gateway control timed out. Check tunnel reachability and gateway load"))??;
            Ok::<_, anyhow::Error>(Some((msg, r)))
        });
        tokio::pin!(messages);
        let mut pool = standby::Slots::new(&session, &run, pool_request, pool_target);
        let mut tasks = JoinSet::new();
        let mut checks = JoinSet::new();
        let request_drain = async {
            let Some(status) = &session.status else { return std::future::pending().await };
            status.requested().await;
            status.wait_for_writer().await;
        }.fuse();
        tokio::pin!(request_drain);
        #[derive(PartialEq)]
        enum Drain { Serving, Requested, Acknowledged, GatewayDone }
        let mut drain = Drain::Serving;
        let mut renewal = Fuse::terminated();
        if let Some(source) = &oidc { renewal = source.refresh(expires).boxed().fuse(); }
        let access_run = Arc::<str>::from(run.as_str());
        let network = async {
            match &session.network {
                Some(net) => net.pump().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(network);
        loop {
            let limit = changing.as_ref().map(|v| v.deadline);
            let (ticket, service, ready) = tokio::select! {
                _ = &mut request_drain, if drain == Drain::Serving => {
                    listeners.drain();
                    changes.close();
                    send(&mut writer, &Message::Drain {}).await?;
                    drain = Drain::Requested;
                    continue;
                }
                _ = async {
                    if let Some(status) = &session.status { status.streams().wait().await; }
                }, if drain == Drain::GatewayDone => {
                    // The peer has acknowledged drain. Bound the entire best-effort
                    // close, including the carrier underneath the control stream.
                    let _ = timeout(CLOSE_TIMEOUT, async {
                        let _ = writer.shutdown().await;
                        if let Some(Streams::Yamux(opener)) = &session.streams {
                            opener.shutdown(&mut driver).await;
                        }
                    }).await;
                    return Ok(());
                }
                result = &mut renewal, if !renewal.is_terminated() => {
                    match result {
                        Ok(mut token) => {
                            send(&mut writer, &Message::OidcRenew { token: std::mem::take(&mut *token) }).await?;
                        }
                        Err(_) => {
                            cfg.logger.warn("oidc_refresh_failed", Fields::code("credential_unavailable"));
                            if let Some(status) = &session.status { status.oidc_deadline(expires, Some(false)); }
                            renewal = oidc.as_ref().context("missing OIDC source")?.refresh(expires).boxed().fuse();
                        }
                    }
                    continue;
                }
                Some(done) = driver.join_next(), if !driver.is_empty() => {
                    done.context("multiplexer task stopped")??;
                    bail!("native multiplexed connection stopped");
                }
                Some(result) = checks.join_next(), if !checks.is_empty() => {
                    let (id, connected) = result.context("TCP health task stopped")?;
                    send(&mut writer,&Message::CheckedTcp{id,connected}).await?;
                    continue;
                }
                result = listeners.step(&session, &access_run) => { result?; continue; }
                result = &mut network => return result,
                _ = async { tokio::time::sleep_until(limit.unwrap()).await }, if limit.is_some() => {
                    bail!(Failure::new("service_update_timeout",
                        "Gateway service update timed out. Check gateway availability and active mappings"));
                }
                Some(update) = changes.recv(), if changing.is_none() && preparing.is_terminated() => {
                    if update.result.is_closed() { continue; }
                    preparing = access::prepare(session.clone(), run.clone(), entries.clone(), update).boxed().fuse();
                    continue;
                }
                prepared = &mut preparing, if !preparing.is_terminated() => {
                    let Some((mut update, staged)) = prepared else {continue};
                    if update.result.is_closed() { continue; }
                    if !update.registration {
                        let synced = match update.publish_store().await {
                            Ok(synced) => synced,
                            Err(err) => { let _ = update.result.send(Err(err)); continue; }
                        };
                        entries = update.targets.access.clone();
                        listeners.install(&entries, staged);
                        session.status.as_ref().context("missing managed session")?.publish(update.targets);
                        let _ = update.result.send(Ok(synced));
                        continue;
                    }
                    let next = update.targets.offers(default_mux);
                    let pool_count = (update.targets.pool_count != pool_request.count || update.targets.auto_pool != automatic)
                        .then_some(update.targets.pool_count);
                    let compression = update.targets.default_compression;
                    let request = Message::Services {
                        auto_pool: update.targets.auto_pool,
                        revision: update.targets.revision, compression,
                        services: Offer::for_wire(&next, compression, default_mux), pool_count,
                    };
                    let frame = match encode_control(&request) {
                        Ok(frame) => frame,
                        Err(error) => {
                            let _ = update.result.send(Err(error.context("cannot encode service update")));
                            continue;
                        }
                    };
                    write_control(&mut writer, &frame).await?;
                    changing = Some(PendingChange {
                        update, offers: next,
                        deadline: tokio::time::Instant::now() + DEADLINE, staged,
                    });
                    continue;
                }
                message = messages.next() => {
                    match message.context("gateway control closed")?? {
                        Message::Draining {} if drain == Drain::Requested => {
                            drain = Drain::Acknowledged;
                            session.status.as_ref().expect("drain requested").acknowledge_drain();
                            continue;
                        }
                        Message::Drained {} if drain == Drain::Acknowledged => {
                            // The gateway has settled all assignments, including
                            // those sent on independent standby connections.
                            drain = Drain::GatewayDone;
                            pool = standby::Slots::new(&session, &run, pool_request, 0);
                            session.status.as_ref().expect("drain requested").streams().close();
                            continue;
                        }
                        Message::OidcExpiry { expires: next } if oidc.is_some() && renewal.is_terminated() => {
                            ensure!(next >= expires, "invalid OIDC renewal deadline");
                            if next == expires { cfg.logger.warn("oidc_refresh_failed", Fields::code("token_not_extended")); }
                            if let Some(status) = &session.status { status.oidc_deadline(next, Some(next > expires)); }
                            expires = next;
                            renewal = oidc.as_ref().context("unexpected OIDC expiry")?.refresh(expires).boxed().fuse();
                            continue;
                        }
                        Message::GatewayLeaf { revision, fingerprint } => {
                            session.work_auth.as_ref().context("unexpected gateway certificate update")?
                                .rotate(revision, fingerprint)?;
                            continue;
                        }
                        Message::Ping {} => {
                            send(&mut writer, &Message::Pong {}).await?;
                            continue;
                        }
                        Message::Open { ticket, service, stream: None } if drain != Drain::GatewayDone => (ticket, service, None),
                        Message::CheckTcp { id, service, timeout_ms } => {
                            let index = plans.get(&service).copied()
                                .filter(|i| services[*i].kind.is_tcp() && active & (1 << *i) != 0);
                            let Some(index) = index.filter(|_|checks.len()<16 && (100..=10000).contains(&timeout_ms)) else {
                                send(&mut writer,&Message::CheckedTcp{id,connected:false}).await?;
                                continue;
                            };
                            let agent=session.clone();
                            let target=session.status.as_ref().filter(|_|cfg.local_reload)
                                .map(|status|status.targets().routes[index].clone());
                            let mut stop=stops[index].subscribe();
                            checks.spawn(async move {
                                let service=target.as_deref().unwrap_or_else(|| &agent.config.services[index]);
                                let connected=tokio::select! {
                                    _=stop.changed()=>false,
                                    result=timeout(Duration::from_millis(timeout_ms),service.check_tcp())=>result.unwrap_or(false)
                                };
                                (id,connected)
                            });
                            continue;
                        }
                        Message::PoolTarget { epoch, target } if automatic => {
                            ensure!(target <= pool_limit && target != 0 && pool_request.count == 1 && pool_request.mode == WorkMode::Independent, "invalid automatic pool target");
                            if drain == Drain::Serving && pool.adjust(epoch, target) {
                                if let Some(status) = &session.status { live = Some(status.replace_pool_limit(target, None)); }
                            }
                            continue;
                        }
                        Message::PoolLimit { revision, limit } if cfg.dynamic_pool_limit => {
                            ensure!(limit <= crate::config::MAX_POOL_COUNT
                                    && pool_request.limit_revision.is_some_and(|old| revision > old),
                                    "invalid gateway pool limit");
                            pool_request.limit_revision = Some(revision);
                            pool_limit = limit;
                            let target = if drain == Drain::Serving && pool_request.has_services { pool_request.count.min(limit) } else { 0 };
                            pool = standby::Slots::new(&session, &run, pool_request, target);
                            if let Some(status) = &session.status {
                                live = Some(status.replace_pool_limit(target, Some(revision)));
                            }
                            send(&mut writer, &Message::PoolLimitAck { revision }).await?;
                            cfg.logger.info("pool_limit_applied", Fields {
                                revision: Some(revision), ..Fields::session(&run)
                            });
                            continue;
                        }
                        Message::ServicesResult { revision: next_revision, error, assigned, active_ports, backend_reports, pool_count } => {
                            let PendingChange {mut update, offers: mut next, staged, ..} =
                                changing.take().context("unsolicited service result")?;
                            ensure!(next_revision == update.targets.revision, "service revision mismatch");
                            if let Some(error) = error {
                                let failure = Failure::registration(&error);
                                cfg.logger.warn("services_rejected", Fields {
                                    revision: Some(next_revision), code: Some(failure.code), ..Fields::session(&run)
                                });
                                let _ = update.result.send(Err(anyhow::anyhow!("gateway rejected reload: {failure}")));
                                continue;
                            }
                            offered = resolve_ports(&mut next, assigned, &services)?;
                            active = active_mask(&offered, &active_ports)?;
                            ensure!(cfg.dynamic_ports || active.count_ones() as usize == offered.len(), "partial service update");
                            let resizing = update.targets.pool_count != pool_request.count || update.targets.auto_pool != automatic;
                            ensure!(resizing == pool_count.is_some() && pool_count.is_none_or(|n|
                                cfg.dynamic_pool && n <= update.targets.pool_count), "invalid gateway pool confirmation");
                            // The gateway has switched its bindings but is waiting for
                            // our ACK. A failed final rename requires a fresh login
                            // with the previous snapshot, never an ACK for unsaved data.
                            let synced = match update.publish_store().await {
                                Ok(synced) => synced,
                                Err(err) => {
                                    let _ = update.result.send(Err(err.context("Store commit failed. Reconnecting with the previous mappings")));
                                    bail!(Failure::new("store_commit",
                                        "Store commit failed after registration. Check store_file directory permissions and free space"));
                                }
                            };
                            let mut applied_pool = pool_count;
                            if resizing || services.is_empty() != next.is_empty() {
                                pool_request.has_services = !next.is_empty();
                                pool_request.mode = Offer::standby_mode(&next, default_mux);
                                if resizing {
                                    automatic = update.targets.auto_pool;
                                    pool_request.automatic = automatic;
                                    pool_request.count = update.targets.pool_count;
                                    pool_request.revision = Some(next_revision);
                                }
                                let confirmed = if next.is_empty() { 0 } else { pool_count.unwrap_or(pool_request.count.min(pool_limit)) };
                                applied_pool = Some(confirmed);
                                pool = standby::Slots::new(&session, &run, pool_request, confirmed);
                            }
                            let next_stops = next.iter().map(|s| {
                                services.iter().position(|old| old.same_registration(s)).map(|i| stops[i].clone())
                                    .unwrap_or_else(|| watch::channel(()).0)
                            }).collect();
                            // Retain the stop channel for live streams, but expire
                            // unclaimed standby tickets when the offer changed.
                            generations = next.iter().map(|s| services.iter().position(|a| a == s)
                                .map_or(next_revision, |i| generations[i])).collect();
                            for (i, old) in services.iter().enumerate() {
                                if !next.iter().any(|s| s.same_registration(old)) { stops[i].send_replace(()); }
                            }
                            stops = next_stops;
                            services = next;
                            plans = services.iter().enumerate().map(|(i,s)| (s.name.clone(),i)).collect();
                            reports = backend_reports;
                            if !Arc::ptr_eq(&entries, &update.targets.access) {
                                entries = update.targets.access.clone();
                                listeners.install(&entries, staged);
                            }
                            live = Some(session.status.as_ref().context("missing managed session")?
                                .replace_services(update.targets, offered.clone(), active, reports, applied_pool));
                            send(&mut writer, &Message::ServicesAck { revision: next_revision }).await?;
                            cfg.logger.info("services_applied", Fields {
                                revision: Some(next_revision), ..Fields::session(&run)
                            });
                            let _ = update.result.send(Ok(synced));
                            continue;
                        }
                        Message::Ports { revision: next, active_ports } if cfg.dynamic_ports => {
                            ensure!(next > revision, "stale port update");
                            let mask = active_mask(&offered, &active_ports)?;
                            for (index, stop) in stops.iter().enumerate() {
                                if active & !mask & (1 << index) != 0 {
                                    stop.send_replace(());
                                }
                            }
                            active = mask;
                            revision = next;
                            if let Some(status) = &session.status { status.update_ports(revision, active); }
                            send(&mut writer, &Message::PortsAck { revision }).await?;
                            continue;
                        }
                        _ => bail!("unexpected control frame"),
                    }
                }
                (ticket, service, wire, start) = pool.next() => (ticket, service, Some((wire,start))),
                Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                    report_work(&cfg.logger, done);
                    continue;
                }
            };
            let Some(&index) = plans.get(service.as_str()) else {
                if ready.is_some() {
                    cfg.logger.diagnostic("standby_unknown_service", format_args!("native standby requested an unregistered service"));
                    continue;
                }
                bail!("gateway requested unregistered service");
            };
            // A delayed standby Open travels independently of control. Refuse
            // any stale epoch before opening the backend or processing bytes.
            let policy = services[index].work_policy();
            if ready.is_some() && pool_request.mode != policy.mode { continue; }
            if cfg.dynamic_services && !accepts_ticket(&ticket, generations[index]) {
                if ready.is_some() { continue; }
                bail!("service assignment revision mismatch");
            }
            if active & (1 << index) == 0 {
                // An assignment already sent on a spare can race the control update.
                if ready.is_some() { continue; }
                bail!("gateway requested a suspended service");
            }
            if tasks.len() >= MAX_FLOWS {
                while let Some(done) = tasks.try_join_next() {
                    report_work(&cfg.logger, done);
                }
            }
            // Probe traffic shares the normal flow budget and rate limiter.
            // The gateway closes it as soon as it has the HTTP status, which
            // must not turn a successful probe into a failed business relay.
            let probe = matches!(services[index].kind, ServiceKind::Http | ServiceKind::Https)
                && ticket.ends_with(HTTP_PROBE_SUFFIX);
            let accounting = live.as_ref().filter(|_| !probe);
            if tasks.len() < MAX_FLOWS {
                let mut work = accounting.map(|session| session.work(index));
                let stream = session.status.as_ref().filter(|_| !probe &&
                    !matches!(services[index].kind, ServiceKind::Udp | ServiceKind::Pudp | ServiceKind::Vnet))
                    .map(|status| status.streams().token());
                let public_port = offered[index];
                // Select once at admission. A later reload cannot redirect
                // a pending dial, a keep-alive connection or an active flow.
                let target = session.status.as_ref().filter(|_| cfg.local_reload)
                    .map(|status| status.targets().routes[index].clone());
                let mut retired = target.as_ref().and_then(|s| s.plugin_stop.as_ref()).map(|s| s.subscribe());
                let mut stop = (cfg.dynamic_ports || cfg.dynamic_services).then(|| stops[index].subscribe());
                let agent = session.clone();
                let session_id = run.clone();
                tasks.spawn(async move {
                    let _stream = stream;
                    let log = agent.config.logger.clone();
                    let flow = log.flow_id(&ticket);
                    let fields = || Fields {
                        proxy: Some(&service), flow_id: flow.as_deref(), ..Fields::session(&session_id)
                    };
                    if !probe { log.event(Level::Debug, "work_assigned", fields()); }
                    let result = {
                        let forward = agent.forward(&session_id, ticket, index, public_port, policy, ready, &mut work, reports, target);
                        tokio::select! {
                            biased;
                            _ = async {
                                // Replacement can precede the first poll of a work task.
                                let _ = retired.as_mut().unwrap().wait_for(|removed| *removed).await;
                            }, if retired.is_some() => None,
                            _ = async { stop.as_mut().unwrap().changed().await }, if stop.is_some() => {
                                None
                            }
                            result = forward => Some(result),
                        }
                    };
                    if probe {
                        // The gateway owns the probe result and thresholds. A
                        // cancelled HTTP stream need not exchange a pair of FINs.
                        if matches!(result, Some(Err(_))) {
                            log.event(Level::Debug, "http_probe_closed", fields());
                        }
                        return Ok(());
                    }
                    if let Some(result) = result {
                        match &result {
                            Ok(()) => log.event(Level::Debug, "work_completed", fields()),
                            Err(err) => {
                                let failure = codec::failure(err);
                                if let Some(mut counter) = work {
                                    if err.is::<BackendDial>() { counter.backend_failed(); }
                                    counter.finish(failure);
                                }
                                let details = Fields { code: failure.map(|f| f.code(false)), ..fields() };
                                if let Some(event) = failure.and_then(codec::RelayFailure::event) {
                                    log.event(Level::Debug, event, details);
                                    return Ok(());
                                }
                                log.warn("work_failed", details);
                            }
                        }
                        result
                    } else {
                        if let Some(counter) = work { counter.policy_closed(); }
                        log.event(Level::Debug, "work_cancelled", fields());
                        Ok(())
                    }
                });
            } else if let Some(session) = accounting {
                session.busy(index);
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "a work ticket must retain the mapping and compression selected before a reload")]
    async fn forward(
        self: Arc<Self>,
        run: &str,
        ticket: String,
        index: usize,
        public_port: u16,
        policy: WorkPolicy,
        ready: Option<(Wire, Option<TcpStart>)>,
        work: &mut Option<status::Work>,
        reports: bool,
        target: Option<Arc<crate::config::Service>>,
    ) -> Result<()> {
        let compression = policy.compression;
        let service = target.as_deref().unwrap_or_else(|| &self.config.services[index]);
        let (address, bridge) = (&service.target, &service.bridge);
        enum Backend {
            Vnet(Arc<crate::vnet::Network>,std::net::IpAddr),
            Tcp(TcpStream),
            Udp(tokio::net::UdpSocket),
            #[cfg(unix)]
            Unix(tokio::net::UnixStream),
            Plugin,
        }
        let connect_backend = async {
            #[cfg(unix)]
            if let Some(crate::config::LocalHandler::Unix(endpoint)) = &service.handler {
                return Ok(Backend::Unix(timeout(DEADLINE, endpoint.connect())
                    .await.context("Unix socket connect deadline")??));
            }
            if bridge.is_some() || service.handler.is_some() || service.visitor.is_some() {
                return Ok(Backend::Plugin);
            }
            let socket = timeout(DEADLINE, async {
                match service.kind {
                    ServiceKind::Vnet => self.network.clone().zip(service.peer)
                        .map(|(net,peer)|Backend::Vnet(net,peer))
                        .ok_or_else(||std::io::Error::other("missing vnet device or peer")),
                    ServiceKind::Tcp | ServiceKind::Http | ServiceKind::Https | ServiceKind::Tcpmux | ServiceKind::Ptcp =>
                        connect_backend_tcp(address).await.map(Backend::Tcp),
                    ServiceKind::Udp | ServiceKind::Pudp => codec::datagram::connect(address).await.map(Backend::Udp),
                }
            }).await.context("backend connection deadline")??;
            Ok::<_,anyhow::Error>(socket)
        };
        let ready = match ready {
            Some((wire, Some(start))) => {
                ensure!(can_start_stream(service), "invalid direct TCP assignment");
                return stream_tcp(service, public_port, start, wire, work, compression).await;
            }
            Some((wire, None)) => Some(wire),
            None => None,
        };
        let prewarmed = ready.is_some();
        let connect_wire = async {
            match ready {
                Some(wire) => Ok(wire),
                None => self.dial_work(policy.mode).await,
            }
        };
        let (wire, backend) = tokio::join!(connect_wire, connect_backend);
        if backend.is_err() {
            self.config.logger.warn("backend_failed", Fields {
                proxy: Some(&service.name), port: (public_port != 0).then_some(public_port), code: Some("backend_connect"),
                flow_id: self.config.logger.flow_id(&ticket).as_deref(), ..Fields::session(run)
            });
            if let Some(counter) = work.as_mut() { counter.backend_failed(); }
        }
        let mut wire = wire?;
        // Subscribe before Work. A QUIC datagram may overtake Begin, but
        // cannot reach the local target until Begin has been validated.
        let packets = if service.kind == ServiceKind::Udp && backend.is_ok() { wire.datagrams() } else { None };
        let report = if reports && service.report_backend && self.channel.certificate().is_some() {
            match &backend {
                Ok(Backend::Tcp(socket)) => socket.peer_addr().ok().map(Outcome::Connected),
                // The socket is connected to this destination for one UDP source.
                // A successful connect does not say the application received a packet.
                Ok(Backend::Udp(socket)) => socket.peer_addr().ok().map(Outcome::Connected),
                Ok(_) => None,
                Err(error) => Some(Outcome::failed(error)),
            }
        } else { None };
        let message = Message::Work {
                version: VERSION,
                run: run.to_owned(),
                ticket,
                service: service.name.clone(),
                backend_ready: backend.is_ok(),
                backend: report,
            };
        if prewarmed { send(&mut wire, &message).await?; }
        else { self.submit(&mut wire, policy.mode, &message).await?; }
        let mut backend = backend?;
        let response = timeout(DEADLINE, recv(&mut wire)).await??;
        let mut prefix = match (service.proxy_protocol, response) {
            (None, Message::Begin {}) => None,
            (None, probe @ (Message::DirectLanRequest {} | Message::DirectProbe { .. })) if service.direct && service.kind.supports_direct() => {
                let kind = if matches!(backend, Backend::Vnet(..)) { direct::Kind::Vnet } else { direct::Kind::Ptcp };
                match direct::negotiate(wire, &self.config, self.gateway, probe, kind, None).await? {
                    direct::Choice::Direct(link) => {
                        if let Some(counter) = work.as_mut() { counter.begin(); }
                        let limit = service.limiter.as_ref();
                        let stats = match backend {
                            Backend::Vnet(net,peer) => link.network(&net,peer,limit).await?,
                            Backend::Tcp(socket) => link.transfer_tcp(socket, limit, work.as_ref().map(|w| &w.progress)).await?,
                            #[cfg(unix)]
                            Backend::Unix(socket) => link.transfer(socket, limit, work.as_ref().map(|w| &w.progress)).await?,
                            _ => bail!("unsupported direct backend"),
                        };
                        if let Some(counter) = work.take() { counter.complete(stats); }
                        return Ok(());
                    }
                    direct::Choice::Relay(original, _) => wire = original,
                    direct::Choice::Refused(_) => bail!("private direct path unavailable"),
                }
                None
            }
            (Some(version), Message::BeginWithSource {source,destination}) => {
                ensure!(source.port()!=0 && !source.ip().is_unspecified() && destination.port()==public_port,
                    "invalid gateway visitor address");
                Some(version.header(service.kind==ServiceKind::Udp,source,destination))
            }
            _ => bail!("missing or unexpected visitor metadata on work connection"),
        };
        if let Some(header)=prefix.as_deref() {
            match &mut backend {
                Backend::Tcp(socket)=>timeout(DEADLINE,socket.write_all(header)).await??,
                #[cfg(unix)]
                Backend::Unix(socket)=>timeout(DEADLINE,socket.write_all(header)).await??,
                Backend::Plugin | Backend::Udp(_) | Backend::Vnet(..) => {}
            }
        }
        if let Some(counter) = work.as_mut() { counter.begin(); }
        let limiter = service.limiter.clone();
        let progress = work.as_ref().map(|w| &w.progress);
        let http = service.kind == ServiceKind::Http
            || service.https_input == Some(crate::config::HttpsInput::Http);
        let stats = match backend {
            Backend::Vnet(net,peer) => net.link(wire,peer,compression,limiter.as_ref()).await?,
            Backend::Tcp(socket) if http => codec::transfer_http(socket, wire, compression, progress, limiter.as_ref()).await?,
            Backend::Tcp(socket) => WorkWire::tcp(wire, codec::TcpEndpoint::new(socket), compression, progress, limiter.as_ref(), None).await?,
            Backend::Udp(socket) => codec::datagram::relay_backend(socket, wire, compression, limiter.as_ref(),prefix.take(), packets).await?,
            #[cfg(unix)]
            Backend::Unix(socket) => codec::transfer(socket, wire, compression, progress, limiter.as_ref()).await?,
            Backend::Plugin => {
                let (framed, http) = tokio::io::duplex(64 * 1024);
                let plain_http = bridge.is_some() && service.visitor.is_none();
                let relay = async move {
                    if plain_http {
                        codec::transfer_http(framed, wire, compression, progress, limiter.as_ref()).await
                    } else {
                        codec::transfer(framed, wire, compression, progress, limiter.as_ref()).await
                    }
                };
                let name = service.name.clone();
                let logger = self.config.logger.clone();
                let report = move |err: &anyhow::Error| logger.diagnostic("bridge_request_failed",
                    format_args!("[{name}] HTTP bridge backend request failed: {err:#}"));
                if let Some((route, status)) = service.request_route.clone().zip(self.status.clone()) {
                    let tls = service.visitor.as_ref().map(|identity| identity.acceptor());
                    // Retain only the selector and TLS snapshot, so the old
                    // backend pool can be released after the last active RPC.
                    drop(target);
                    let serve = serve_bridge(http, tls.as_ref(), report,
                        move || status.request_bridge(&route));
                    let stats = tokio::try_join!(relay, serve)?.0;
                    if let Some(counter) = work.take() { counter.complete(stats); }
                    return Ok(());
                }
                let serve = async {
                    if let Some(handler) = &service.handler {
                        use crate::config::LocalHandler;
                        return match handler {
                            #[cfg(unix)]
                            LocalHandler::Unix(_) => bail!("unexpected Unix backend on plugin stream"),
                            LocalHandler::Static(plugin) => plugin.serve(http).await,
                            LocalHandler::Http(plugin) => plugin.serve(http).await,
                            LocalHandler::Socks(plugin) => plugin.serve(http).await,
                        };
                    }
                    if let (None, Some(identity)) = (bridge, &service.visitor) {
                        // Finish the visitor handshake before resolving or dialing the private target.
                        let stats = work.as_ref().map(status::Work::tls_forward);
                        let tls = timeout(DEADLINE, identity.acceptor().accept(http)).await;
                        if let Some(stats) = &stats { stats.handshake(&tls); }
                        let mut visitor = tls.context("visitor TLS handshake deadline")??;
                        let dial = timeout(DEADLINE, connect_backend_tcp(address)).await;
                        if let Some(stats) = &stats { stats.dial(&dial); }
                        let socket = dial.context("backend connection deadline").context(BackendDial)?.context(BackendDial)?;
                        let mut local = codec::TcpEndpoint::new(socket);
                        if let Some(header)=prefix {timeout(DEADLINE,local.write_all(&header)).await??;}
                        tokio::io::copy_bidirectional(&mut visitor, &mut local).await?;
                        return local.finish(Ok(()));
                    }
                    let bridge = bridge.as_ref().context("missing HTTP backend")?;
                    if let Some(identity) = &service.visitor {
                        let bridge = bridge.clone();
                        serve_bridge(http, Some(&identity.acceptor()), report, move || Some(bridge.clone())).await
                    } else {
                        bridge.serve(http, report).await
                    }
                };
                tokio::try_join!(relay, serve)?.0
            }
        };
        if let Some(counter) = work.take() { counter.complete(stats); }
        Ok(())
    }
}

async fn serve_bridge(
    http: tokio::io::DuplexStream,
    tls: Option<&tokio_rustls::TlsAcceptor>,
    report: impl Fn(&anyhow::Error) + Send + Sync + 'static,
    select: impl Fn() -> Option<Arc<rfrp_http::Bridge>> + Send + Sync + 'static,
) -> Result<()> {
    // The work frame carries no gateway-authenticated visitor IP.
    let Some(visitor) = rfrp_http::Bridge::serve_routed(http, tls, None, report, select).await? else {
        return Ok(());
    };
    crate::tls::finish_https(visitor, true).await
}

async fn stream_tcp(service: &crate::config::Service, port: u16, start: TcpStart,
                    mut wire: Wire, work: &mut Option<status::Work>, compression: Compression) -> Result<()> {
    let header = match (service.proxy_protocol, start.addresses) {
        (None, None) => None,
        (Some(version), Some((source, destination))) if source.port() != 0
            && !source.ip().is_unspecified() && destination.port() == port =>
            Some(version.header(false, source, destination)),
        _ => bail!("unexpected TCP source metadata"),
    };
    let dial = async {
        let mut socket = connect_backend_tcp(&service.target).await?;
        if let Some(bytes) = header { socket.write_all(&bytes).await?; }
        Ok::<_,std::io::Error>(socket)
    };
    tokio::pin!(dial);
    // Only peek at the first byte while dialing. Preserve DATA and FIN exactly.
    let result = timeout(DEADLINE, async {
        tokio::select! {
            next = wire.read_u8() => {
                let byte = codec::before_backend(next.context(codec::RelayFailure::Interrupted)?, &mut wire).await?;
                Ok::<_,anyhow::Error>((dial.await, Some(byte)))
            }
            connected = &mut dial => Ok((connected,None)),
        }
    }).await;
    let (socket, first) = match result {
        Ok(Err(err)) => return Err(err),
        Ok(Ok((Ok(socket), byte))) => (socket,byte),
        failed => {
            if let Some(counter) = work.as_mut() { counter.backend_failed(); }
            let reason = if failed.is_err() { codec::ResetReason::BackendTimeout }
                else { codec::ResetReason::BackendConnect };
            reason.send(&mut wire).await?;
            return Err(anyhow::Error::msg(codec::RelayFailure::Local(reason)));
        }
    };
    if let Some(counter) = work.as_mut() { counter.begin(); }
    if let Some(byte) = first { wire = channel::prefixed(wire, byte); }
    let stats = WorkWire::tcp(wire, codec::TcpEndpoint::new(socket), compression,
        work.as_ref().map(|w| &w.progress), service.limiter.as_ref(), None).await?;
    if let Some(counter) = work.take() { counter.complete(stats); }
    Ok(())
}

pub async fn connect(mut config: ClientConfig) -> Result<()> {
    config.logger = Logger::start(config.log.as_ref(), "rfrpc")?;
    connect_inner(Arc::new(config), None, None).await
}

/// Observe one instance without changing its wire protocol or starting a network listener.
pub fn connect_observed(mut config: ClientConfig) -> (AgentStatus, impl std::future::Future<Output = Result<()>>) {
    let startup = Logger::start(config.log.as_ref(), "rfrpc").map(|logger| config.logger = logger);
    let status = AgentStatus::new(&config);
    let observer = status.clone();
    let task = async move {
        startup?;
        connect_inner(Arc::new(config), Some(observer), None).await
    };
    (status, task)
}

/// Local management can only reload the original configuration file.
pub type Ready = Box<dyn FnOnce() -> Result<()> + Send>;

pub fn connect_managed(config: ClientConfig, file: std::path::PathBuf)
    -> Result<(AgentStatus, Option<TargetReloader>, impl std::future::Future<Output = Result<()>>)> {
    connect_with_ready(config, file, None)
}

pub fn connect_with_ready(mut config: ClientConfig, file: std::path::PathBuf, ready: Option<Ready>)
    -> Result<(AgentStatus, Option<TargetReloader>, impl std::future::Future<Output = Result<()>>)> {
    config.logger = Logger::start(config.log.as_ref(), "rfrpc")?;
    let status = AgentStatus::new(&config);
    if config.local_reload {
        // The active target table owns the bridge. Retaining the initial
        // pool here would pin its idle origin connections until shutdown.
        for service in &mut config.services {
            if config.dynamic_plugins { service.release_plugin(); }
            else { service.bridge = None; }
        }
    }
    let config = Arc::new(config);
    let reload = if config.local_reload {
        Some(TargetReloader::new(config.clone(), status.clone(), file)?)
    } else { None };
    let task = connect_inner(config, Some(status.clone()), ready);
    Ok((status, reload, task))
}

async fn connect_inner(config: Arc<ClientConfig>, status: Option<AgentStatus>, ready: Option<Ready>) -> Result<()> {
    let Some(status) = status else { return run_client(config, None, ready).await; };
    let result = tokio::select! {
        biased;
        _ = status.stop_if_offline() => Ok(()),
        result = run_client(config, Some(status.clone()), ready) => result,
    };
    if !status.is_draining() { return result; }
    // The session, its listeners and transport drivers have been dropped.
    // Keep the local management endpoint available until the caller stops us.
    status.wait_for_writer().await;
    status.finish_drain(result.is_ok());
    std::future::pending().await
}

async fn run_client(config: Arc<ClientConfig>, status: Option<AgentStatus>, mut ready: Option<Ready>) -> Result<()> {
    config.logger.info("client_started", Fields::default());
    // By default pin trust roots for the process lifetime. An opt-in
    // rotation always snapshots roots and keys for an entire session.
    let startup = config.clone();
    let (roots, channel) = tokio::task::spawn_blocking(move || {
        let roots = AgentChannel::roots(&startup)?;
        let channel = AgentChannel::new(&startup, roots.clone())?;
        Ok::<_, anyhow::Error>((roots, channel))
    }).await.context("native identity loader stopped")?.inspect_err(|_| {
        config.logger.event(Level::Error, "startup_failed", Fields::code("invalid_credentials"));
    })?;
    let mut initial = Some(channel);
    if let Some(status) = &status { status.refresh_watchers(); }
    let mut certificate_watchers = JoinSet::new();
    for service in config.services.iter().filter(|_| status.is_none() || !config.dynamic_plugins) {
        if let Some(identity) = &service.visitor {
            if config.logger.enabled() {
                config.logger.info("visitor_certificate_loaded", Fields { proxy:Some(&service.name), ..Fields::default() });
            } else {
                eprintln!("[{}] active visitor certificate SHA-256 {}", service.name, identity.fingerprint());
            }
            certificate_watchers.spawn(identity.clone().watch(service.name.clone(), config.logger.clone()));
        }
    }
    let mut delay = Duration::from_millis(500);
    let mut retry = RetryLog::default();
    loop {
        let start = tokio::time::Instant::now();
        if let Some(status) = &status { status.connecting(); }
        let channel = match initial.take() {
            Some(first) => Ok(first),
            None if roots.is_none() && config.tls.is_none() && !config.auth.as_ref().is_some_and(|a|a.reads_token_file()) => AgentChannel::new(&config, None),
            None => {
                let cfg = config.clone();
                let trusted = roots.clone();
                tokio::task::spawn_blocking(move || {
                    let roots = if cfg.reload_ca_on_reconnect { AgentChannel::roots(&cfg)? } else { trusted };
                    AgentChannel::new(&cfg, roots)
                })
                    .await.context("native identity loader stopped")?
            }
        };
        match channel {
            Ok(channel) => {
                let agent = Agent { config: config.clone(), channel, status: status.clone(), streams: None, gateway: None, network: None, work_auth: None, standby_dials: Default::default() };
                let mut published = ready.is_none();
                let mut stage = Stage::Connecting;
                let result = agent.session(&mut ready, &mut published, &mut stage).await;
                if status.as_ref().is_some_and(AgentStatus::is_draining) {
                    return if stage == Stage::Online { result } else { Ok(()) };
                }
                match result {
                    Ok(()) => {
                        delay = Duration::from_millis(500);
                        if config.logger.enabled() {
                            config.logger.info("device_renewed", Fields::default());
                        } else { eprintln!("native device certificate renewed, reconnecting"); }
                        continue;
                    }
                    Err(err) => {
                        if err.downcast_ref::<access::BindFailure>().is_some() || err.is::<crate::vnet::OpenFailed>() {
                            return Err(err);
                        }
                        let failure = stage.failure(&err);
                        if let Some(status) = &status { status.disconnected(stage, failure); }
                        retry.warn(&config.logger, stage, failure, published);
                        if !published { return Err(err); }
                    }
                }
            }
            Err(_) => {
                let hint=if config.auth.as_ref().is_some_and(|a|a.reads_token_file()) {
                    "check auth.token_file and TLS trust settings"
                } else { "check the device certificate, private key and trust roots" };
                let failure = Failure::new("device_identity_unavailable", hint);
                if let Some(status) = &status { status.disconnected(Stage::Credentials, failure); }
                retry.warn(&config.logger, Stage::Credentials, failure, true);
            }
        }
        if start.elapsed() > Duration::from_secs(30) {
            delay = Duration::from_millis(500);
        }
        tokio::time::sleep(delay + Duration::from_millis(u64::from(rand::random::<u8>()))).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[tokio::test]
    async fn backend_tcp_disables_nagle() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = connect_backend_tcp(&listener.local_addr()?.to_string()).await?;
        assert!(socket.nodelay()?);
        Ok(())
    }

    #[test]
    fn login_limit_counts_serialized_bytes_including_escapes() {
        let cfg: ClientConfig = toml::from_str("server='localhost:7443'").unwrap();
        let mut message = login(&cfg, &[], Compression::Auto, &cfg.access, 0, true);
        let Message::Login { access, .. } = &mut message else { unreachable!() };
        for i in 0..MAX_SERVICES {
            access.push(crate::private::Target {
                provider: "p".repeat(128),
                service: format!("s{i}"),
                protocol: crate::private::Protocol::Tcp,
            });
        }
        let remaining = MAX_MESSAGE - serde_json::to_vec(&message).unwrap().len();
        let Message::Login { access, .. } = &mut message else { unreachable!() };
        // Exercise the byte limit independently of the 128-byte field constraint.
        access[0].service.push_str(&"x".repeat(remaining));
        assert_eq!(serde_json::to_vec(&message).unwrap().len(), MAX_MESSAGE);
        check_login_size(&message).unwrap();
        let Message::Login { access, .. } = &mut message else { unreachable!() };
        access[0].service.replace_range(..1, "\\");
        assert_eq!(serde_json::to_vec(&message).unwrap().len(), MAX_MESSAGE + 1);
        assert!(check_login_size(&message).is_err());
    }

    #[test]
    fn only_automatic_services_receive_one_nonzero_port_each() {
        let service = |name: &str, port, kind| Offer {
            stream_start: false,
            direct: false,
            name: name.into(), port, kind, assigned: None, https_input: None,
            http_epoch: None, multiplex: None, compression: Some(Compression::Auto), report_backend: false,
            request_source: false,
        };
        let batch = [
            service("private", 0, ServiceKind::Ptcp),
            service("a", 0, ServiceKind::Tcp),
            service("fixed", 6000, ServiceKind::Tcp),
            service("b", 0, ServiceKind::Udp),
        ];
        for bad in [vec![], vec![6001], vec![0, 6000], vec![6000, 6001], vec![6001, 6002, 6003]] {
            assert!(resolve_ports(&mut batch.clone(), bad, &[]).is_err());
        }
        let mut live = batch.clone();
        assert_eq!(resolve_ports(&mut live, vec![6001, 6001], &[]).unwrap(), [0, 6001, 6000, 6001]);
        assert_eq!(serde_json::to_value(&live).unwrap(), serde_json::to_value(&batch).unwrap());
        assert!(resolve_ports(&mut batch.clone(), vec![6002, 6001], &live).is_err());
        let mut unexpected = serde_json::to_value(&batch[1]).unwrap();
        unexpected["assigned"] = 6000.into();
        assert!(serde_json::from_value::<Offer>(unexpected).is_err());
    }

    #[test]
    fn stale_assignment_cannot_claim_a_recreated_service() {
        assert!(accepts_ticket("0:pending", 0));
        assert!(!accepts_ticket("0:pending", 2));
        assert!(accepts_ticket("2:fresh", 2));
        for ticket in ["2:", "2", "unversioned", "x:pending", "1:late"] {
            assert!(!accepts_ticket(ticket, 2));
        }
    }

    #[test]
    fn validate_dynamic_grants_and_default_frames() {
        let ports: Vec<_> = (1..=64).collect();
        assert_eq!(active_mask(&ports, &[64, 1]).unwrap(), (1 << 63) | 1);
        assert_eq!(active_mask(&ports, &[]).unwrap(), 0);
        assert!(active_mask(&ports, &[2, 2]).is_err());
        assert!(active_mask(&ports, &[65]).is_err());
        assert_eq!(active_mask(&[53, 80, 53], &[53]).unwrap(), 5);
        assert_eq!(active_mask(&[0, 80, 0], &[]).unwrap(), 5);
        assert_eq!(active_mask(&[0, 80, 0], &[80]).unwrap(), 7);
        assert!(active_mask(&[0, 80], &[0]).is_err());
        let login = Message::Login { version: VERSION, work_format: WORK_FORMAT, auto_pool: false, multiplex: false, services: vec![], access: vec![], dynamic_ports: false,
            dynamic_services: false, pool_count: None, dynamic_pool_limit: false, compression: Compression::Auto, auto_renew_device: false };
        assert_eq!(serde_json::to_value(login).unwrap(),
                   serde_json::json!({"type":"login","version":VERSION,"work_format":WORK_FORMAT,"services":[]}));
    }
}
