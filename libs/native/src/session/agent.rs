mod standby;
mod status;
mod targets;
pub use status::AgentStatus;
pub use targets::TargetReloader;

use super::channel::{AgentChannel, Wire};
use super::*;
use crate::codec;
use crate::config::ClientConfig;
use crate::diagnostics::{Fields, Level, Logger, rejection};
use anyhow::{bail, Context};
use futures::{stream, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinSet;

struct Agent {
    config: Arc<ClientConfig>,
    channel: AgentChannel,
    status: Option<AgentStatus>,
}

struct Connected<'a>(&'a Logger, &'a str);

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.info("disconnected", Fields::session(self.1));
    }
}

fn offer(s: &crate::config::Service, default_compression: Compression) -> Offer {
    Offer {
        name: s.name.clone(), port: s.port,
        compression: s.compression.unwrap_or(default_compression),
        compressible: s.compressible, report_backend: s.report_backend,
    }
}

impl status::Targets {
    fn offers(&self) -> Vec<Offer> {
        self.routes.iter().map(|s| offer(s, self.default_compression)).collect()
    }
}

// Service positions stay fixed until the next acknowledged service batch.
fn active_mask(offered: &[u16], active: &[u16]) -> Result<u64> {
    ensure!(offered.len() <= MAX_SERVICES && active.len() <= offered.len(), "invalid active port count");
    let mut mask = 0u64;
    for &port in active {
        let index = offered.iter().position(|&p| p == port).context("unrequested service port")?;
        ensure!(port != 0 && mask & (1 << index) == 0, "invalid or duplicate active port");
        mask |= 1 << index;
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

#[cfg(test)]
mod port_tests {
    use super::*;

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
        let login = Message::Login { version: VERSION, services: vec![], dynamic_ports: false,
            dynamic_services: false, pool_count: None, dynamic_pool_limit: false, dynamic_compression: false, auto_renew_device: false };
        assert_eq!(serde_json::to_value(login).unwrap(),
                   serde_json::json!({"type":"login","version":VERSION,"services":[]}));
    }
}

impl Agent {
    async fn dial(&self) -> Result<Wire> {
        timeout(DEADLINE, self.channel.connect(&self.config))
            .await
            .context("gateway connection deadline exceeded")?
    }

    async fn session(self: &Arc<Self>, ready: &mut Option<Ready>, published: &mut bool) -> Result<()> {
        let mut wire = self.dial().await.inspect_err(|_| {
            self.config.logger.warn("connect_failed", Fields::code("gateway_connect"));
        })?;
        if let Some(status) = &self.status { status.registering(); }
        let cfg = &self.config;
        let (mut services, requested): (Vec<_>, _) = match &self.status {
            Some(status) => {
                let targets = status.targets();
                (targets.offers(), targets.pool_count)
            }
            None => (cfg.services.iter().map(|s| offer(s,cfg.transport.compression)).collect(),
                     cfg.transport.pool_count.unwrap_or(1)),
        };
        let negotiated_pool = cfg.dynamic_pool || cfg.dynamic_pool_limit;
        send(
            &mut wire,
            &Message::Login {
                version: VERSION,
                services: services.clone(),
                dynamic_ports: cfg.dynamic_ports,
                dynamic_services: cfg.dynamic_services,
                pool_count: negotiated_pool.then_some(requested),
                dynamic_pool_limit: cfg.dynamic_pool_limit,
                dynamic_compression: cfg.dynamic_compression,
                auto_renew_device: cfg.auto_renew_device,
            },
        )
        .await?;
        let (run, mut server_policy, active_ports, mut reports, pool_target, limit_revision) = match timeout(DEADLINE, recv(&mut wire)).await?? {
            Message::Ready {
                version: VERSION,
                run,
                compression,
                active_ports,
                backend_reports,
                dynamic_services,
                pool_count,
                pool_limit_revision,
                dynamic_compression,
            } if dynamic_services == cfg.dynamic_services && dynamic_compression == cfg.dynamic_compression =>
                (run, compression, active_ports, backend_reports, pool_count, pool_limit_revision),
            Message::DeviceRenewal { certificate } if cfg.auto_renew_device => {
                let old = self.channel.certificate().context("renewal requires mutual TLS")?.fingerprint();
                let config = cfg.clone();
                drop(wire);
                let updated = tokio::task::spawn_blocking(move || {
                    let files = config.tls.as_ref().context("missing device identity")?;
                    crate::renewal::install(files, old, &certificate)
                }).await.context("device renewal task stopped")?;
                if let Some(status) = &self.status { status.renewal(updated.is_ok()); }
                updated.context("device certificate renewal rejected")?;
                return Ok(());
            }
            Message::Denied { reason } => {
                cfg.logger.warn("registration_rejected", Fields::code(rejection(&reason)));
                if let Some(status) = &self.status { status.rejected(); }
                bail!("registration rejected: {reason}");
            }
            _ => bail!("unexpected gateway login response"),
        };
        ensure!(cfg.dynamic_ports == active_ports.is_some(), "dynamic port negotiation mismatch");
        ensure!(negotiated_pool == pool_target.is_some() && pool_target.is_none_or(|n| n <= requested)
                && cfg.dynamic_pool_limit == limit_revision.is_some() && limit_revision != Some(0),
                "dynamic pool negotiation mismatch");
        let mut pool_request = standby::Request { count: requested, revision: negotiated_pool.then_some(0), limit_revision };
        let mut offered: Vec<_> = services.iter().map(|s| s.port).collect();
        let mut active = active_mask(&offered, active_ports.as_ref().unwrap_or(&offered))?;
        if let Some(callback) = ready.take() {
            ensure!(active.count_ones() as usize == offered.len(), "not all requested services were authorized");
            let server = cfg.server.clone();
            tokio::task::spawn_blocking(callback).await.context("configuration publisher stopped")??;
            *published = true;
            eprintln!("Connected to {server} (TLS 1.3, token verified). Gateway ports may be publicly reachable.");
            for service in &cfg.services {
                eprintln!("TCP :{} -> {}", service.port, service.target);
            }
        }
        let mut revision = 0;
        let mut compression_revision = 0u64;
        let mut stops: Vec<_> = offered.iter().map(|_| watch::channel(()).0).collect();
        let mut plans = HashMap::new();
        cfg.logger.info("connected", Fields::session(&run));
        let _connected = Connected(&cfg.logger, &run);
        for (index, s) in services.iter().enumerate() {
            let compressed = codec::negotiate(
                s.compression,
                server_policy,
                s.compressible,
            )?;
            plans.insert(s.name.clone(), (index, compressed));
            let state = if active & (1 << index) == 0 { "suspended" } else { "registered" };
            if cfg.logger.enabled() {
                cfg.logger.info(state, Fields {
                    proxy: Some(&s.name), port: Some(s.port), ..Fields::session(&run)
                });
            } else {
                eprintln!("[{}] native proxy {state} on {}", s.name, s.port);
            }
        }
        let (publish, mut changes) = tokio::sync::mpsc::channel::<targets::Update>(1);
        let mut generations = vec![0u64; services.len()];
        let mut changing: Option<(targets::Update, Vec<Offer>, Vec<bool>, tokio::time::Instant)> = None;
        let mut live = self.status.as_ref().map(|status| {
            let compression = services.iter().map(|s| plans[s.name.as_str()].1).collect();
            status.online(&run, wire.peer_certificate(), self.channel.certificate(), server_policy, pool_target, limit_revision,
                          compression, active, reports, (cfg.dynamic_services || cfg.dynamic_pool).then_some(publish))
        });
        let (reader, mut writer) = tokio::io::split(wire);
        // Retain partially read frames and their deadlines across task completions.
        let messages = stream::try_unfold(reader, |mut r| async move {
            let msg = timeout(INACTIVITY, recv(&mut r)).await??;
            Ok::<_, anyhow::Error>(Some((msg, r)))
        });
        tokio::pin!(messages);
        let mut pool = Box::pin(standby::assignments(self, &run, pool_request, pool_target));
        let mut tasks = JoinSet::new();
        loop {
            let limit = changing.as_ref().map(|v| v.3);
            let (ticket, service, ready) = tokio::select! {
                _ = async { tokio::time::sleep_until(limit.unwrap()).await }, if limit.is_some() => {
                    bail!("gateway service update timed out");
                }
                Some(update) = changes.recv(), if changing.is_none() => {
                    if update.result.is_closed() { continue; }
                    let next = update.targets.offers();
                    let policy = next.iter().map(|s|
                        codec::negotiate(s.compression, server_policy, s.compressible)).collect::<Result<Vec<_>>>();
                    let Ok(policy) = policy else {
                        let _ = update.result.send(Err(anyhow::anyhow!("incompatible service compression")));
                        continue;
                    };
                    let pool_count = (update.targets.pool_count != pool_request.count).then_some(update.targets.pool_count);
                    let request = Message::Services { revision: update.targets.revision, services: next.clone(), pool_count };
                    if serde_json::to_vec(&request)?.len() > MAX_MESSAGE {
                        let _ = update.result.send(Err(anyhow::anyhow!("service definitions exceed wire limit")));
                        continue;
                    }
                    send(&mut writer, &request).await?;
                    changing = Some((update, next, policy, tokio::time::Instant::now() + DEADLINE));
                    continue;
                }
                message = messages.next() => {
                    match message.context("gateway control closed")?? {
                        Message::Ping => {
                            send(&mut writer, &Message::Pong).await?;
                            continue;
                        }
                        Message::Open { ticket, service } => (ticket, service, None),
                        Message::PoolLimit { revision, limit } if cfg.dynamic_pool_limit => {
                            ensure!(limit <= crate::config::MAX_POOL_COUNT
                                    && pool_request.limit_revision.is_some_and(|old| revision > old),
                                    "invalid gateway pool limit");
                            pool_request.limit_revision = Some(revision);
                            let target = pool_request.count.min(limit);
                            pool.set(standby::assignments(self, &run, pool_request, Some(target)));
                            if let Some(status) = &self.status {
                                live = Some(status.replace_pool_limit(target, revision));
                            }
                            send(&mut writer, &Message::PoolLimitAck { revision }).await?;
                            cfg.logger.info("pool_limit_applied", Fields {
                                revision: Some(revision), ..Fields::session(&run)
                            });
                            continue;
                        }
                        Message::Compression { revision: next, compression } if cfg.dynamic_compression => {
                            ensure!(next > compression_revision, "stale gateway compression revision");
                            let enabled = services.iter().map(|s|
                                codec::negotiate(s.compression, compression, s.compressible)).collect::<Result<Vec<_>>>()?;
                            for (i, s) in services.iter().enumerate() {
                                plans.get_mut(&s.name).context("missing service plan")?.1 = enabled[i];
                            }
                            server_policy = compression;
                            compression_revision = next;
                            if let Some(status) = &self.status {
                                live = Some(status.replace_compression(compression, enabled));
                            }
                            send(&mut writer, &Message::CompressionAck { revision: next }).await?;
                            continue;
                        }
                        Message::ServicesResult { revision: next_revision, error, active_ports, backend_reports, pool_count } => {
                            let (update, next, compression, _) = changing.take().context("unsolicited service result")?;
                            ensure!(next_revision == update.targets.revision, "service revision mismatch");
                            if let Some(error) = error {
                                cfg.logger.warn("services_rejected", Fields {
                                    revision: Some(next_revision), code: Some(rejection(&error)), ..Fields::session(&run)
                                });
                                let reason = match error.as_str() {
                                    "requested port is not granted" => "port not granted",
                                    "gateway policy busy" | "port update in progress" => "gateway policy busy",
                                    "standby assignment in progress" => "standby assignment in progress, retry reload",
                                    "remove old port before reusing" => "remove old port before reusing",
                                    s if s.starts_with("cannot bind service port ") => "port unavailable",
                                    _ => "service definition rejected",
                                };
                                let _ = update.result.send(Err(anyhow::anyhow!("gateway rejected reload: {reason}")));
                                continue;
                            }
                            offered = next.iter().map(|s| s.port).collect();
                            active = active_mask(&offered, &active_ports)?;
                            ensure!(cfg.dynamic_ports || active_ports.len() == offered.len(), "partial service update");
                            let resizing = update.targets.pool_count != pool_request.count;
                            ensure!(resizing == pool_count.is_some() && pool_count.is_none_or(|n|
                                cfg.dynamic_pool && n <= update.targets.pool_count), "invalid gateway pool confirmation");
                            if resizing {
                                pool_request = standby::Request {
                                    count: update.targets.pool_count, revision: Some(next_revision),
                                    limit_revision: pool_request.limit_revision,
                                };
                                pool.set(standby::assignments(self, &run, pool_request, pool_count));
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
                            plans = services.iter().enumerate().map(|(i,s)| (s.name.clone(),(i,compression[i]))).collect();
                            reports = backend_reports;
                            live = Some(self.status.as_ref().context("missing managed session")?
                                .replace_services(update.targets, compression, active, reports, pool_count));
                            send(&mut writer, &Message::ServicesAck { revision: next_revision }).await?;
                            cfg.logger.info("services_applied", Fields {
                                revision: Some(next_revision), ..Fields::session(&run)
                            });
                            let _ = update.result.send(Ok(()));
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
                            if let Some(session) = &live { session.update_ports(active); }
                            send(&mut writer, &Message::PortsAck { revision }).await?;
                            continue;
                        }
                        _ => bail!("unexpected control frame"),
                    }
                }
                Some((ticket, service, wire)) = pool.next() => (ticket, service, Some(wire)),
                Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                    report_work(&cfg.logger, done);
                    continue;
                }
            };
            let Some(&(index, compressed)) = plans.get(service.as_str()) else {
                if ready.is_some() {
                    cfg.logger.diagnostic("standby_unknown_service", format_args!("native standby requested an unregistered service"));
                    continue;
                }
                bail!("gateway requested unregistered service");
            };
            // A delayed standby Open travels independently of control. Refuse
            // any stale epoch before opening the backend or processing bytes.
            let current = if cfg.dynamic_compression {
                ticket.split_once('/').and_then(|(epoch, raw)| {
                    (epoch.parse::<u64>().ok() == Some(compression_revision) && !raw.is_empty()).then_some(raw)
                })
            } else { Some(ticket.as_str()) };
            if current.is_none_or(|raw| cfg.dynamic_services && !accepts_ticket(raw, generations[index])) {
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
            if tasks.len() < MAX_FLOWS {
                let mut work = live.as_ref().map(|session| session.work(index));
                // Select once at admission. A later reload cannot redirect
                // a pending dial, a keep-alive connection or an active flow.
                let target = self.status.as_ref().filter(|_| cfg.local_reload)
                    .map(|status| status.targets().routes[index].clone());
                let mut retired = target.as_ref().and_then(|s| s.plugin_stop.as_ref()).map(|s| s.subscribe());
                let mut stop = (cfg.dynamic_ports || cfg.dynamic_services).then(|| stops[index].subscribe());
                let agent = self.clone();
                let session_id = run.clone();
                tasks.spawn(async move {
                    let log = agent.config.logger.clone();
                    let flow = log.flow_id(&ticket);
                    let fields = || Fields {
                        proxy: Some(&service), flow_id: flow.as_deref(), ..Fields::session(&session_id)
                    };
                    log.event(Level::Debug, "work_assigned", fields());
                    let result = {
                        let forward = agent.forward(&session_id, ticket, index, compressed, ready, &mut work, reports, target);
                        tokio::select! {
                            biased;
                            _ = async {
                                // Replacement can precede the first poll of a work task.
                                let _ = retired.as_mut().unwrap().wait_for(|removed| *removed).await;
                            }, if retired.is_some() => None,
                            _ = async { stop.as_mut().unwrap().changed().await }, if stop.is_some() => {
                                log.event(Level::Debug, "work_cancelled", fields());
                                return Ok(());
                            }
                            result = forward => Some(result),
                        }
                    };
                    if let Some(result) = result {
                        match &result {
                            Ok(()) => log.event(Level::Debug, "work_completed", fields()),
                            Err(_) => log.warn("work_failed", fields()),
                        }
                        result
                    } else {
                        if let Some(counter) = work { counter.policy_closed(); }
                        log.event(Level::Debug, "work_cancelled", fields());
                        Ok(())
                    }
                });
            } else if let Some(session) = &live {
                session.busy(index);
            }
        }
    }

    async fn forward(
        self: Arc<Self>,
        run: &str,
        ticket: String,
        index: usize,
        compressed: bool,
        ready: Option<Wire>,
        work: &mut Option<status::Work>,
        reports: bool,
        target: Option<Arc<crate::config::Service>>,
    ) -> Result<()> {
        let service = target.as_deref().unwrap_or_else(|| &self.config.services[index]);
        let (address, bridge) = (&service.target, &service.bridge);
        let connect_backend = async {
            if bridge.is_some() || service.handler.is_some() { return Ok(None); }
            let socket = timeout(DEADLINE, TcpStream::connect(address)).await
                .context("backend connection deadline")??;
            Ok::<_,anyhow::Error>(Some(socket))
        };
        let connect_wire = async {
            match ready {
                Some(wire) => Ok(wire),
                None => self.dial().await,
            }
        };
        let (wire, backend) = tokio::join!(connect_wire, connect_backend);
        if backend.is_err() {
            self.config.logger.warn("backend_failed", Fields {
                proxy: Some(&service.name), port: Some(service.port), code: Some("backend_connect"),
                flow_id: self.config.logger.flow_id(&ticket).as_deref(), ..Fields::session(run)
            });
            if let Some(counter) = work.as_mut() { counter.backend_failed(); }
        }
        let mut wire = wire?;
        let report = if reports && service.report_backend && self.channel.certificate().is_some() {
            match &backend {
                Ok(Some(socket)) => socket.peer_addr().ok().map(Outcome::Connected),
                Ok(None) => None,
                Err(error) => Some(Outcome::failed(error)),
            }
        } else { None };
        send(
            &mut wire,
            &Message::Work {
                version: VERSION,
                run: run.to_owned(),
                ticket,
                service: service.name.clone(),
                backend_ready: backend.is_ok(),
                backend: report,
            },
        )
        .await?;
        let backend = backend?;
        ensure!(
            matches!(timeout(DEADLINE, recv(&mut wire)).await??, Message::Begin),
            "work connection not accepted"
        );
        if let Some(counter) = work.as_mut() { counter.begin(); }
        let stats = if let Some(socket) = backend {
            codec::relay(socket, wire, compressed).await?
        } else {
            let (framed, http) = tokio::io::duplex(64 * 1024);
            let name = service.name.clone();
            let logger = self.config.logger.clone();
            let report = move |err: &anyhow::Error| logger.diagnostic("bridge_request_failed",
                format_args!("[{name}] HTTP bridge backend request failed: {err:#}"));
            if let Some((route, status)) = service.request_route.clone().zip(self.status.clone()) {
                let tls = service.visitor.as_ref().map(|identity| identity.acceptor());
                // Retain only the selector and TLS snapshot, so the old
                // backend pool can be released after the last active RPC.
                drop(target);
                let serve = rfrp_http::Bridge::serve_routed(http, tls.as_ref(), None, report,
                    move || status.request_bridge(&route));
                let stats = tokio::try_join!(codec::relay(framed, wire, compressed), serve)?.0;
                if let Some(counter) = work.take() { counter.complete(stats); }
                return Ok(());
            }
            let serve = async {
                if let Some(handler) = &service.handler {
                    use crate::config::LocalHandler;
                    return match handler {
                        LocalHandler::Static(plugin) => plugin.serve(http).await,
                        LocalHandler::Http(plugin) => plugin.serve(http).await,
                        LocalHandler::Socks(plugin) => plugin.serve(http).await,
                    };
                }
                let bridge = bridge.as_ref().context("missing HTTP backend")?;
                if let Some(identity) = &service.visitor {
                    // The native work frame carries no gateway-authenticated visitor IP.
                    bridge.clone().serve_tls(http, &identity.acceptor(), None, report).await
                } else {
                    bridge.serve(http, report).await
                }
            };
            tokio::try_join!(codec::relay(framed, wire, compressed), serve)?.0
        };
        if let Some(counter) = work.take() { counter.complete(stats); }
        Ok(())
    }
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
    let task = async move { startup?; connect_inner(Arc::new(config), Some(observer), None).await };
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

async fn connect_inner(config: Arc<ClientConfig>, status: Option<AgentStatus>, mut ready: Option<Ready>) -> Result<()> {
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
    loop {
        let start = tokio::time::Instant::now();
        if let Some(status) = &status { status.connecting(); }
        let channel = match initial.take() {
            Some(first) => Ok(first),
            None if roots.is_none() => AgentChannel::new(&config, None),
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
                let agent = Arc::new(Agent { config: config.clone(), channel, status: status.clone() });
                let mut published = ready.is_none();
                match agent.session(&mut ready, &mut published).await {
                    Ok(()) => {
                        delay = Duration::from_millis(500);
                        if config.logger.enabled() {
                            config.logger.info("device_renewed", Fields::default());
                        } else { eprintln!("native device certificate renewed, reconnecting"); }
                        continue;
                    }
                    Err(err) => {
                        if !published {
                            return Err(err);
                        }
                        if let Some(status) = &status { status.disconnected(); }
                        config.logger.diagnostic("session_retry", format_args!("native session ended: {err}; reconnecting"));
                    }
                }
            }
            Err(_) => {
                if let Some(status) = &status { status.identity_unavailable(); }
                config.logger.diagnostic("identity_unavailable",
                    format_args!("native device certificate or private key unavailable, retrying (check trust roots too)"));
            }
        }
        if start.elapsed() > Duration::from_secs(30) {
            delay = Duration::from_millis(500);
        }
        tokio::time::sleep(delay + Duration::from_millis(u64::from(rand::random::<u8>()))).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}
