mod pool;
mod grants;
mod expiry;
mod routes;
use routes::{Bindings, PreparedRoute};
use gateway_core::Bound;

pub use grants::{GatewayCertificate, GrantReloader};
use grants::Registry;

use super::channel::{GatewayChannel, Wire};
use super::*;
use crate::codec;
use crate::diagnostics::{Fields, Level, Logger, rejection};
use crate::config::{Grant, ServerConfig};
use anyhow::{bail, Context};
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

enum Work {
    OnDemand {
        ticket: String,
        service: String,
        ready: bool,
        backend: Option<Outcome>,
        wire: Wire,
    },
    Standby { requested: usize, revision: Option<u64>, limit_revision: Option<u64>, wire: Wire },
}

struct Gateway {
    cfg: Arc<ServerConfig>,
    registry: Registry,
    flows: Arc<Semaphore>,
    events: Arc<dyn Events>,
    writer: Arc<Semaphore>,
}

/// A native gateway whose credentials have already been loaded. The CLI can
/// inspect the public identity before publishing its management socket.
pub struct PreparedServer {
    config: Arc<ServerConfig>,
    registry: Registry,
    writer: Arc<Semaphore>,
    certificate: Option<crate::tls::Certificate>,
}

impl PreparedServer {
    pub fn new(mut config: ServerConfig) -> Result<Self> {
        config.logger = Logger::start(config.log.as_ref(), "rfrps")?;
        let (channel, certificate) = GatewayChannel::new(&config).inspect_err(|_| {
            config.logger.event(Level::Error, "startup_failed", Fields::code("invalid_credentials"));
        })?;
        let registry = Registry::with_channel(std::mem::take(&mut config.grants), channel,
                                              config.transport.compression, config.transport.pool_limit());
        Ok(Self { config: Arc::new(config), registry, writer: Arc::new(Semaphore::new(1)), certificate })
    }

    pub fn grant_reloader(&self, path: std::path::PathBuf) -> GrantReloader {
        GrantReloader::new(self.config.clone(), path, self.registry.clone(), self.writer.clone())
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

    pub async fn serve(self, listener: TcpListener, events: Arc<dyn Events>) -> Result<()> {
        let gateway = Arc::new(Gateway {
            cfg: self.config,
            events,
            writer: self.writer.clone(),
            registry: self.registry,
            flows: Arc::new(Semaphore::new(1024)),
        });
        if gateway.cfg.auth.is_some() {
            tokio::select! {
                result = listen(listener, gateway.clone()) => result,
                _ = gateway.registry.watch_token() => bail!("token certificate watcher stopped"),
            }
        } else if gateway.cfg.auto_reload_tls {
            tokio::select! {
                result = listen(listener, gateway.clone()) => result,
                _ = gateway.registry.watch_renewals(gateway.cfg.clone(), self.writer) =>
                    bail!("native TLS renewal watcher stopped"),
            }
        } else {
            listen(listener, gateway).await
        }
    }
}

pub async fn serve(listener: TcpListener, config: ServerConfig, events: Arc<dyn Events>) -> Result<()> {
    PreparedServer::new(config)?.serve(listener, events).await
}

async fn listen(listener: TcpListener, gateway: Arc<Gateway>) -> Result<()> {
    gateway.cfg.logger.info("gateway_started", Fields {
        port: listener.local_addr().ok().map(|a| a.port()), ..Fields::default()
    });
    let handshakes = Arc::new(Semaphore::new(128));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (socket, _) = result?;
                let Ok(slot) = handshakes.clone().try_acquire_owned() else { continue };
                tasks.spawn(gateway.clone().handle(socket, slot));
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

impl Gateway {
    async fn handle(self: Arc<Self>, socket: TcpStream, slot: OwnedSemaphorePermit) -> Result<()> {
        socket.set_nodelay(true)?;
        let (mut wire, identity, grant, first, expiry) = timeout(DEADLINE, async {
            let (mut wire, identity, grant) = self.registry.authenticate(socket).await.inspect_err(|_| {
                self.cfg.logger.warn("handshake_failed", Fields::code("authentication_failed"));
            })?;
            let expiry = expiry::Expiry::new(self.cfg.disconnect_on_device_expiry, wire.peer_certificate())?;
            let first = tokio::select! {
                biased;
                _ = expiry.elapsed() => bail!("device certificate expired before admission"),
                frame = recv(&mut wire) => frame?,
            };
            expiry.check()?;
            Ok::<_, anyhow::Error>((wire, identity, grant, first, expiry))
        })
        .await
        .context("native handshake timeout")??;
        match first {
            Message::Login {
                version: VERSION,
                services,
                dynamic_ports,
                dynamic_services,
                pool_count,
                dynamic_pool_limit,
                dynamic_compression,
                auto_renew_device,
            } => {
                ensure!(pool_count.is_none_or(|n| n <= crate::config::MAX_POOL_COUNT), "invalid pool request");
                if grant.previous_fingerprint.as_deref() == Some(identity.as_str()) {
                    if auto_renew_device {
                        let certificate = self.registry.delivery(&identity, &grant)?;
                        send(&mut wire, &Message::DeviceRenewal { certificate }).await?;
                    } else {
                        send(&mut wire, &Message::Denied { reason: "device renewal required".into() }).await?;
                    }
                    return Ok(());
                }
                // Allow one simultaneous reply per visitor plus all outstanding
                // spare registrations, even when a full burst arrives together.
                let (tx, rx) = mpsc::channel(MAX_FLOWS + crate::config::MAX_POOL_COUNT);
                let run = new_id();
                let registration = async {
                    let (mut lease, pool) = self.registry.claim_with_policy(&identity, &grant, &run, &services, tx,
                        dynamic_ports, dynamic_compression, dynamic_services, dynamic_pool_limit, pool_count)?;
                    let routes = tokio::select! {
                        biased;
                        _ = lease.retired.changed() => bail!("grant withdrawn during registration"),
                        _ = expiry.elapsed() => bail!("device certificate expired during registration"),
                        result = self.bind(&grant, &services, dynamic_ports, lease.compression) => result?,
                    };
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
                        send(
                            &mut wire,
                            &Message::Denied {
                                reason: e.to_string(),
                            },
                        )
                        .await?;
                        return Err(e);
                    }
                };
                drop(slot);
                ensure!(!*lease.retired.borrow(), "device grant withdrawn");
                expiry.check()?;
                let stats = lease.stats.clone();
                let pool_count = pool_count.map(|n| n.min(pool.limit));
                let _session = self.events.session_with_certificate(
                    &run, if self.cfg.auth.is_some() { &identity } else { &grant.name }, stats, wire.peer_certificate(),
                );
                let mut bindings = Bindings::default();
                for route in routes {
                    bindings.publish(&self, &run, route);
                }
                let mut relays = JoinSet::new();
                let mut retired = lease.retired.clone();
                let result = tokio::select! {
                    biased;
                    _ = retired.changed() => Ok(()),
                    _ = expiry.elapsed() => Err(anyhow::anyhow!("native device certificate expired")),
                    result = async {
                        send(&mut wire, &Message::Ready {
                            version: VERSION, run: run.clone(), compression: lease.compression,
                            active_ports: dynamic_ports.then(|| bindings.ports()),
                            backend_reports: self.cfg.accept_backend_reports && services.iter().any(|s| s.report_backend),
                            dynamic_services,
                            pool_count,
                            pool_limit_revision: pool.limit_revision,
                            dynamic_compression,
                        }).await?;
                        self.control(wire, rx, &run, bindings, &mut pool, &mut relays, expiry,
                                     services, &mut lease, dynamic_services).await
                    } => result,
                };
                // A successful reload waits for the lease to drop. Cancel and
                // join outstanding transfers and spare handshakes before then.
                tokio::join!(relays.shutdown(), pool.shutdown());
                result
            }
            Message::Standby { version: VERSION, run, pool_count, pool_revision, limit_revision } => self.registry.dispatch(
                &identity, &grant, &run, Work::Standby { requested: pool_count, revision: pool_revision, limit_revision, wire },
            ),
            Message::Work {
                version: VERSION,
                run,
                ticket,
                service,
                backend_ready,
                backend,
            } => self.registry.dispatch(
                &identity,
                &grant,
                &run,
                Work::OnDemand {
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
    ) -> Result<()> {
        let (reader, mut writer) = tokio::io::split(wire);
        // A dropped read_exact could consume only part of a frame. Give the
        // control reader its own future for the entire session.
        let messages = futures::stream::try_unfold(reader, |mut r| async move {
            let msg = timeout(INACTIVITY, recv(&mut r)).await??;
            Ok::<_, anyhow::Error>(Some((msg, r)))
        });
        tokio::pin!(messages);
        let mut applying: Option<(grants::Update, Vec<watch::Sender<()>>)> = None;
        let dynamic = !lease.updates.is_closed();
        let dynamic_compression = !lease.changes.is_closed();
        let mut compression_revision = 0u64;
        let mut transition: Option<grants::CompressionChange> = None;
        let mut limiting: Option<grants::LimitChange> = None;
        let dynamic_limit = pool.limit_revision.is_some();
        let mut service_revision = 0u64;
        let mut generations: HashMap<String, u64> = offers.iter().map(|s| (s.name.clone(), 0)).collect();
        let mut confirmation = None;
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep = tokio::time::interval(Duration::from_secs(1));
        let mut pending = HashMap::<String, Pending>::new();
        let mut sequence = 0u64;
        let mut assigning = futures::stream::FuturesUnordered::new();
        loop {
            // A continuously ready queue must not extend a device lease.
            expiry.check()?;
            tokio::select! {
                message = messages.next() => match message.context("control closed")?? {
                    Message::Pong => {}
                    Message::PoolLimitAck { revision } => {
                        let change = limiting.take().context("unexpected pool limit acknowledgement")?;
                        ensure!(revision == change.revision, "wrong pool limit acknowledgement");
                        pool.confirm_limit(revision);
                        lease.gate.lock().unwrap().changing = false;
                        let _ = change.ack.send(());
                    }
                    Message::CompressionAck { revision } => {
                        let update = transition.take().context("unexpected compression acknowledgement")?;
                        ensure!(revision == update.revision, "wrong compression acknowledgement");
                        for offer in &offers {
                            let enabled = codec::negotiate(offer.compression, update.policy, offer.compressible)?;
                            bindings.update_compression(&*self.events, run, &offer.name, enabled);
                        }
                        lease.compression = update.policy;
                        compression_revision = revision;
                        *lease.stats.compression.lock().unwrap() = SessionCompression {
                            policy: update.policy, revision, dynamic: true, pending_revision: None,
                        };
                        let _ = update.ack.send(());
                    }
                    Message::Services { revision, services, pool_count }
                        if (dynamic_services || pool.dynamic()) && confirmation.is_none() => {
                        ensure!(revision > service_revision, "stale service revision");
                        let idle_assignment_queue = assigning.is_empty();
                        let mut accepted_pool = None;
                        let update = async {
                            ensure!(dynamic_services || (services == offers && pool_count.is_some()),
                                    "service change not negotiated");
                            if let Some(count) = pool_count {
                                ensure!(pool.dynamic() && count <= crate::config::MAX_POOL_COUNT, "invalid pool request");
                                // A spare carrying Open may not have been read by the agent
                                // yet. Replacing its stream would drop a legitimate visitor.
                                ensure!(idle_assignment_queue, "standby assignment in progress");
                            }
                            let _writer = self.writer.clone().try_acquire_owned().context("gateway policy busy")?;
                            ensure!(applying.is_none() && lease.updates.is_empty() && transition.is_none()
                                && lease.changes.is_empty() && limiting.is_none() && lease.limits.is_empty(),
                                "port update in progress");
                            let (routes, policies) = self.prepare_services(lease, &offers, &services, dynamic).await?;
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
                            for (name, compressed) in policies {
                                bindings.update_compression(&*self.events, run, &name, compressed);
                            }
                            for route in routes {
                                bindings.publish(self, run, route);
                            }
                            offers = services;
                            accepted_pool = pool_count.map(|n| pool.resize(revision, n));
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
                            revision, error,
                            pool_count: accepted_pool,
                            active_ports: bindings.ports(),
                            backend_reports: self.cfg.accept_backend_reports && offers.iter().any(|s| s.report_backend),
                        }).await?;
                    }
                    Message::ServicesAck { revision } if confirmation.is_some() => {
                        ensure!(revision == service_revision, "wrong service confirmation");
                        pool.confirm(revision);
                        self.cfg.logger.info("services_applied", Fields { revision: Some(revision), ..Fields::session(run) });
                        confirmation = None;
                    }
                    Message::PortsAck { revision } => {
                        let (update, stops) = applying.take().context("unexpected port acknowledgement")?;
                        ensure!(revision == update.revision, "wrong port acknowledgement");
                        let _ = update.ack.send(stops);
                    }
                    _ => bail!("unexpected client control message"),
                },
                Some(change) = lease.limits.recv(), if dynamic_limit && limiting.is_none()
                    && applying.is_none() && confirmation.is_none() && transition.is_none() => {
                    pool.set_limit(change.limit, change.revision);
                    send(&mut writer, &Message::PoolLimit {
                        revision: change.revision, limit: change.limit,
                    }).await?;
                    limiting = Some(change);
                }
                Some(update) = lease.changes.recv(), if dynamic_compression && transition.is_none()
                    && applying.is_none() && confirmation.is_none() => {
                    send(&mut writer, &Message::Compression { revision:update.revision, compression:update.policy }).await?;
                    transition = Some(update);
                }
                Some(mut update) = lease.updates.recv(), if dynamic && applying.is_none() && confirmation.is_none() && transition.is_none() => {
                    let mut stops = Vec::new();
                    for &port in &update.suspended {
                        let offer = offers.iter().find(|s| s.port == port).context("missing offer")?;
                        pending.retain(|_, p| p.service != offer.name);
                        stops.push(bindings.withdraw(&offer.name).context("missing active service")?);
                    }
                    for listener in update.resumed.drain(..) {
                        let offer = offers.iter().find(|s| s.port == listener.port()).context("missing offer")?;
                        let compressed = codec::negotiate(offer.compression, lease.compression,
                                                          offer.compressible)?;
                        bindings.publish(self, run, PreparedRoute::new(offer, listener, compressed));
                    }
                    send(&mut writer, &Message::Ports {
                        revision: update.revision, active_ports: bindings.ports(),
                    }).await?;
                    applying = Some((update, stops));
                }
                _ = pool.maintain() => {}
                Some((service, accepted)) = bindings.next(), if !bindings.is_empty() && applying.is_none()
                    && confirmation.is_none() && transition.is_none() && lease.changes.is_empty() => {
                    let accepted = accepted?;
                    if relays.len() + pending.len() + assigning.len() >= MAX_FLOWS {
                        while let Some(done) = relays.try_join_next() {
                            report_relay(&self.cfg.logger, done);
                        }
                    }
                    if relays.len() + pending.len() + assigning.len() >= MAX_FLOWS { continue; }
                    let Ok(permit) = self.flows.clone().try_acquire_owned() else { continue };
                    let ticket = if dynamic_services { format!("{}:{}", generations[&service], new_id()) } else { new_id() };
                    let ticket = if dynamic_compression { format!("{compression_revision}/{ticket}") } else { ticket };
                    sequence = sequence.checked_add(1).context("native assignment sequence exhausted")?;
                    let mut visitor = Pending {
                        accepted, permit, sequence, flow_id: self.cfg.logger.flow_id(&ticket),
                        service: service.clone(), expires: Instant::now() + DEADLINE,
                    };
                    let spare = if dynamic_limit {
                        grants::Gate::take(&lease.gate, pool)
                    } else { pool.take().map(|wire| (wire, None)) };
                    if let Some((wire, reservation)) = spare {
                        // The ticket lives only in this future. A late or wrong
                        // reply on a different connection cannot claim it.
                        assigning.push(async move {
                            let _reservation = reservation;
                            tokio::select! {
                                biased;
                                _ = visitor.accepted.stop.changed() => None,
                                work = pool::assign(wire, run, ticket, &service, visitor.expires) => Some((visitor, work)),
                            }
                        });
                    } else {
                        pending.insert(ticket.clone(), visitor);
                        send(&mut writer, &Message::Open { ticket, service }).await?;
                        pool.stats.demand.fetch_add(1, Ordering::Relaxed);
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
                        Work::Standby { requested, revision, limit_revision, wire } => {
                            if pool.limit_revision == limit_revision { pool.admit(requested, revision, wire); }
                        }
                        Work::OnDemand { ticket, service, ready, wire, backend } => {
                            let Some(visitor) = take_visitor(&mut pending, &ticket, &service) else {
                                continue;
                            };
                            visitor.complete(relays, ready.then_some(wire), run,
                                             backend, self.events.clone(), &self.cfg.logger);
                        }
                    }
                }
                Some(result) = relays.join_next(), if !relays.is_empty() => report_relay(&self.cfg.logger, result),
                _ = heartbeat.tick() => {
                    send(&mut writer, &Message::Ping).await?;
                    pool.heartbeat();
                }
                _ = sweep.tick() => {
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

struct Pending {
    flow_id: Option<String>,
    accepted: routes::Accepted,
    sequence: u64,
    permit: OwnedSemaphorePermit,
    service: String,
    expires: Instant,
}

impl Pending {
    fn complete(self, relays: &mut JoinSet<Result<()>>, wire: Option<Wire>, run: &str,
                report: Option<Outcome>, events: Arc<dyn Events>, log: &Logger) {
        let routes::Accepted { socket, peer, port, backend, compressed, mut stop } = self.accepted;
        if stop.has_changed().unwrap_or(true) { return; }
        let observation = backend.as_ref().and_then(|mapping|
            mapping.record(self.sequence, wire.is_some(), report));
        let Some(mut wire) = wire else {
            log.warn("backend_failed", Fields {
                proxy: Some(&self.service), port: Some(port), code: Some("backend_connect"),
                flow_id: self.flow_id.as_deref(),
                ..Fields::session(run)
            });
            return;
        };
        // Capture ownership while the session guard is still held. A task
        // scheduled after disconnect must never look up a retired session.
        let progress = Arc::new(codec::RelayProgress::default());
        let guard = match (self.flow_id.as_deref(), observation) {
            (Some(flow), obs) => events.connection_with_flow(run, &self.service, peer, compressed,
                                                            progress.clone(), obs, flow),
            (None, Some(obs)) => events.connection_with_backend(run, &self.service, peer, compressed,
                                                               progress.clone(), obs),
            (None, None) => events.connection_with_progress(run, &self.service, peer, compressed, progress.clone()),
        };
        relays.spawn(async move {
            let _permit = self.permit;
            let _guard = guard;
            tokio::select! {
                biased;
                _ = stop.changed() => Ok(()),
                result = async move {
                    send(&mut wire, &Message::Begin).await?;
                    let stats = codec::relay_with_progress(socket, wire, compressed, Some(&progress)).await?;
                    events.completed(&stats);
                    Ok(())
                } => result,
            }
        });
    }
}

fn take_visitor(
    pending: &mut HashMap<String, Pending>,
    ticket: &str,
    service: &str,
) -> Option<Pending> {
    if pending
        .get(ticket)
        .is_some_and(|p| p.service == service && p.expires > Instant::now())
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
    async fn work_dispatch_requires_matching_authenticated_identity_and_run() {
        let registry = registry("agent1");
        let grant = registry.grant("agent1");
        let (sender, mut receiver) = mpsc::channel(1);
        let _lease = registry.claim("agent1", &grant, "session1", &[], sender).unwrap();
        let work = || Work::OnDemand {
            backend: None,
            service: "service".into(),
            ticket: "ticket".into(),
            ready: true,
            wire: Box::new(tokio::io::duplex(64).0),
        };
        assert!(registry.dispatch("agent2", &grant, "session1", work()).is_err());
        assert!(registry.dispatch("agent1", &grant, "previous-session", work()).is_err());
        assert!(receiver.try_recv().is_err());
        registry.dispatch("agent1", &grant, "session1", work()).unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), Work::OnDemand { service, .. } if service == "service"));
        let standby = || Work::Standby { requested: 1, revision: None, limit_revision:None, wire: Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("agent2", &grant, "session1", standby()).is_err());
        assert!(registry.dispatch("agent1", &grant, "previous-session", standby()).is_err());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn tickets_bind_one_service_and_can_be_redeemed_once_before_expiry() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, peer) = listener.accept().await.unwrap();
        let grant = Pending {
            flow_id: None,
            accepted: routes::Accepted {
                socket, peer, port: listener.local_addr().unwrap().port(),
                compressed: false, backend: None, stop: watch::channel(()).1,
            },
            sequence: 1,
            service: "example".into(),
            expires: Instant::now() + DEADLINE,
            permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        };
        let mut pending = HashMap::from([("ticket".into(), grant)]);
        assert!(take_visitor(&mut pending, "ticket", "different").is_none());
        let mut grant = take_visitor(&mut pending, "ticket", "example").unwrap();
        assert!(take_visitor(&mut pending, "ticket", "example").is_none());
        grant.expires = Instant::now();
        pending.insert("older".into(), grant);
        assert!(take_visitor(&mut pending, "older", "example").is_none());
    }
}
