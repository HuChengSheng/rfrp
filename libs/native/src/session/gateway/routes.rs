//! A published service owns both the socket and its mapping. Accept, removal,
//! and policy updates are serialized by the session's control loop.
use super::*;
use crate::codec::datagram;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio_stream::{Stream, StreamMap};

pub(super) enum Listener {
    Tcp(Bound<TcpListener>),
    Udp(datagram::Listener),
    Web(crate::ingress::Subscription),
    Private(private::Subscription),
}

impl Listener {
    pub(super) async fn bind(
        hub: &crate::ingress::Hub,
        owner: &str,
        service: &str,
        ip: std::net::IpAddr,
        port: u16,
        kind: ServiceKind,
    ) -> Result<Self> {
        Ok(match kind {
            ServiceKind::Tcp if hub.shared_tcp(port) => {
                Self::Web(hub.subscribe(owner, service, port, kind)?)
            }
            ServiceKind::Tcp | ServiceKind::Udp => Self::direct(ip, port, kind).await?,
            ServiceKind::Http | ServiceKind::Https | ServiceKind::Tcpmux => {
                Self::Web(hub.subscribe(owner, service, port, kind)?)
            }
            ServiceKind::Ptcp | ServiceKind::Pudp | ServiceKind::Vnet => {
                bail!("a private service cannot bind a public port")
            }
        })
    }

    pub(super) async fn direct(
        ip: std::net::IpAddr,
        port: u16,
        kind: ServiceKind,
    ) -> std::io::Result<Self> {
        match kind {
            ServiceKind::Tcp => Ok(Self::Tcp(Bound::tcp(ip, port).await?)),
            ServiceKind::Udp => Ok(Self::Udp(datagram::Listener::new(Bound::udp(ip, port).await?))),
            _ => Err(std::io::ErrorKind::InvalidInput.into()),
        }
    }

    pub(super) fn port(&self) -> u16 {
        match self {
            Self::Tcp(tcp) => tcp.port(),
            Self::Udp(udp) => udp.port(),
            Self::Web(web) => web.port,
            Self::Private(_) => 0,
        }
    }

    pub(super) fn kind(&self) -> ServiceKind {
        match self {
            Self::Tcp(_) => ServiceKind::Tcp,
            Self::Udp(_) => ServiceKind::Udp,
            Self::Web(web) => web.kind,
            Self::Private(sub) => sub.kind,
        }
    }
}

pub(super) enum Visitor {
    Tcp(TcpStream),
    Udp(datagram::Peer),
    Web(crate::ingress::Stream, ServiceKind),
    Private(private::Request),
}

pub(super) struct PreparedRoute {
    name: String,
    listener: Listener,
    policy: WorkPolicy,
    report: bool,
    request_source: bool,
}

impl PreparedRoute {
    pub(super) fn new(offer: &Offer, listener: Listener) -> Self {
        Self {
            name: offer.name.clone(),
            listener,
            policy: offer.work_policy(),
            report: offer.report_backend,
            request_source: offer.request_source,
        }
    }
}

struct Route {
    listener: Listener,
    request_source: bool,
    limiter: Option<rfrp_proxy::bandwidth::Limiter>,
    backend: Option<Arc<BackendMapping>>,
    policy: WorkPolicy,
    _guard: Box<dyn Send>,
    stop: watch::Sender<()>,
}

// Work replies can cross a service replacement or a compression change.
// Carry the original owner and codec through assignment. Never look them
// up again by service name or hold the listener open on a visitor's behalf.
pub(super) struct Accepted {
    pub socket: Visitor,
    pub load: Option<crate::ingress::Load>,
    pub destination: Option<SocketAddr>,
    pub peer: SocketAddr,
    pub port: u16,
    pub policy: WorkPolicy,
    pub limiter: Option<rfrp_proxy::bandwidth::Limiter>,
    pub backend: Option<Arc<BackendMapping>>,
    pub stop: watch::Receiver<()>,
}

type IncomingVisitor = (Visitor, SocketAddr, Option<crate::ingress::Load>);

impl Listener {
    pub(super) fn poll_visitor(&mut self, cx: &mut TaskContext<'_>) -> Poll<Option<std::io::Result<IncomingVisitor>>> {
        let mut load = None;
        let result = match self {
            Listener::Tcp(tcp) => std::task::ready!(tcp.socket().poll_accept(cx))
                .map(|(socket, peer)| (Visitor::Tcp(socket), peer)),
            Listener::Udp(udp) => std::task::ready!(udp.poll_peer(cx))
                .map(|(socket, peer)| (Visitor::Udp(socket), peer)),
            Listener::Private(sub) => {
                let Some(request) = std::task::ready!(sub.poll_request(cx)) else {
                    return Poll::Ready(None);
                };
                let peer = request.peer();
                Ok((Visitor::Private(request), peer))
            }
            Listener::Web(web) => loop {
                let Some((socket, peer, assignment)) =
                    std::task::ready!(web.incoming.poll_recv(cx))
                else {
                    return Poll::Ready(None);
                };
                if matches!(&socket, crate::ingress::Stream::Http { cancel, .. } if cancel.is_cancelled()) {
                    continue;
                }
                load = assignment;
                break Ok((Visitor::Web(socket, web.kind), peer));
            },
        };
        Poll::Ready(Some(result.map(|(socket,peer)|(socket,peer,load))))
    }
}

impl Stream for Route {
    type Item = std::io::Result<Accepted>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let Some(result) = std::task::ready!(self.listener.poll_visitor(cx)) else {return Poll::Ready(None)};
        Poll::Ready(Some(result.and_then(|(socket, peer,load)| {
            let destination = if self.request_source
                && !matches!(
                    socket,
                    Visitor::Web(crate::ingress::Stream::TcpProbe { .. }, _)
                ) {
                use crate::ingress::Stream;
                Some(match &socket {
                    Visitor::Tcp(tcp) | Visitor::Web(Stream::Tcp(tcp) | Stream::Tls(tcp, _), _) => {
                        tcp.local_addr()?
                    }
                    Visitor::Web(Stream::Connect(connect), _) => connect.local,
                    Visitor::Udp(_) => match &self.listener {
                        Listener::Udp(udp) => udp.local_addr()?,
                        _ => return Err(std::io::Error::other("invalid datagram listener")),
                    },
                    _ => return Err(std::io::Error::other("unexpected visitor metadata request")),
                })
            } else {
                None
            };
            Ok(Accepted {
                socket,
                peer,
                port: self.listener.port(),
                policy: self.policy,
                destination,
                load,
                limiter: self.limiter.clone(),
                backend: self.backend.clone(),
                stop: self.stop.subscribe(),
            })
        })))
    }
}

#[derive(Default)]
pub(super) struct Bindings {
    routes: StreamMap<String, Route>,
    udp: datagram::Queues,
}

impl Bindings {
    pub(super) fn new(settings: datagram::Settings) -> Self {
        Self { routes: StreamMap::new(), udp: datagram::Queues::new(settings) }
    }
    // Use the ordered offers of this authenticated session. The requester
    // cannot supply a different identity, port, service or route selector.
    pub(super) fn health(&self, view: &crate::ingress::HealthView, offers: &[Offer], service_revision: u64) -> Message {
        let mut rows = std::iter::repeat_with(|| None).take(offers.len()).collect::<Vec<_>>();
        for (name, route) in self.routes.iter() {
            let Listener::Web(web) = &route.listener else { continue };
            if let Some(index) = offers.iter().position(|offer| &offer.name == name) {
                rows[index] = Some(view.counts(&web.status));
            }
        }
        Message::RouteHealthResult { routes_revision: view.revision(), service_revision, rows }
    }

    pub(super) fn publish(&mut self, gateway: &Gateway, run: &str, prepared: PreparedRoute) {
        let PreparedRoute {
            name,
            mut listener,
            policy,
            report,
            request_source,
        } = prepared;
        let port = listener.port();
        let compression = policy.compression;
        let compressed = compression.enabled();
        let backend = (report && gateway.cfg.accept_backend_reports)
            .then(|| Arc::new(BackendMapping::default()));
        let guard = match (&mut listener, &backend) {
            (Listener::Private(sub), _) => {
                let guard = gateway
                    .events
                    .private_proxy(run, &name, sub.kind, compressed);
                sub.publish();
                guard
            }
            (Listener::Web(web), _) => {
                let guard = gateway.events.web_proxy(
                    run,
                    &name,
                    port,
                    compressed,
                    web.kind,
                    &web.hosts,
                    web.status.clone(),
                    backend.clone(),
                );
                web.reset_pool(policy.http_epoch.is_some());
                web.publish();
                guard
            }
            (Listener::Udp(udp), _) => {
                udp.attach(&self.udp);
                gateway
                    .events
                    .udp_proxy(run, &name, port, compressed, udp.stats.clone(), backend.clone())
            }
            (_, Some(mapping)) => {
                gateway
                    .events
                    .proxy_with_backend(run, &name, port, compressed, mapping.clone())
            }
            (_, None) => gateway.events.proxy(run, &name, port, compressed),
        };
        gateway.events.proxy_compression_policy(run, &name, compression);
        gateway.events.proxy_multiplex(run, &name, policy.mode.multiplexed());
        let previous = self.routes.insert(
            name,
            Route {
                request_source,
                limiter: gateway.cfg.port_buckets.get(&port).cloned(),
                listener,
                policy,
                backend,
                _guard: guard,
                stop: watch::channel(()).0,
            },
        );
        debug_assert!(
            previous.is_none(),
            "service must be withdrawn before replacement"
        );
    }

    pub(super) fn withdraw(&mut self, name: &str) -> Option<watch::Sender<()>> {
        let route = self.routes.remove(name)?;
        route.stop.send_replace(());
        Some(route.stop)
    }

    /// Release listeners now, but keep mapping IDs available until in-flight
    /// assignments have captured them. Stream cancellation lives independently.
    pub(super) fn drain(&mut self) -> (Vec<watch::Sender<()>>, Vec<Box<dyn Send>>) {
        let mut streams = Vec::new();
        let mut mappings = Vec::new();
        for name in self.routes.keys().cloned().collect::<Vec<_>>() {
            let route = self.routes.remove(&name).expect("route owned by this control task");
            if !matches!(route.listener.kind(), ServiceKind::Udp | ServiceKind::Pudp | ServiceKind::Vnet) {
                streams.push(route.stop);
            }
            mappings.push(route._guard);
        }
        (streams, mappings)
    }

    pub(super) fn update_policy(
        &mut self,
        events: &dyn Events,
        run: &str,
        name: &str,
        policy: WorkPolicy,
    ) {
        // A suspended service picks up its new policy on reactivation.
        if let Some((_, route)) = self.routes.iter_mut().find(|(key, _)| key == name) {
            if route.policy != policy {
                if let Listener::Web(web) = &route.listener {
                    web.reset_pool(policy.http_epoch.is_some());
                }
                route.policy = policy;
                events.proxy_compression_policy(run, name, policy.compression);
                events.proxy_multiplex(run, name, policy.mode.multiplexed());
            }
        }
    }

    pub(super) fn evict_idle(&self) {
        for route in self.routes.values() {
            if matches!(&route.listener, Listener::Web(web) if web.evict_idle()) { break; }
        }
    }

    pub(super) fn expire_idle(&self) {
        for (_, route) in self.routes.iter() {
            if let Listener::Web(web) = &route.listener { web.expire_idle(); }
        }
    }

    pub(super) fn ports(&self) -> Vec<u16> {
        let mut ports: Vec<_> = self
            .routes
            .values()
            .map(|route| route.listener.port())
            .filter(|p| *p != 0)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    pub(super) fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    pub(super) async fn next(&mut self) -> Option<(String, std::io::Result<Accepted>)> {
        self.routes.next().await
    }
}

impl Gateway {
    // Login and reload prepare the same batch. Keep every socket owned by
    // the candidate until all checks succeed. Dropping it rolls back the batch.
    pub(super) async fn prepare_services(
        &self,
        grant: &Grant,
        owner: &grants::Owner,
        previous: &[Offer],
        next: &mut [Offer],
        dynamic: bool,
    ) -> Result<(Vec<PreparedRoute>, Vec<(String, WorkPolicy)>)> {
        use std::collections::HashSet;
        ensure!(next.len() <= MAX_SERVICES, "too many services");
        let mut additions = Vec::new();
        let mut policies = Vec::new();
        let mut names = HashSet::new();
        let mut ports = HashSet::new();
        for (index, offer) in next.iter().enumerate() {
            ensure!(
                !offer.name.is_empty()
                    && offer.name.len() <= 128
                    && !offer.name.chars().any(char::is_control),
                "invalid service name"
            );
            ensure!(names.insert(&offer.name), "duplicate service name");
            if let Some(epoch) = offer.http_epoch {
                ensure!(epoch > 0 && matches!(offer.kind, ServiceKind::Http | ServiceKind::Https),
                    "invalid HTTP service revision");
            }
            ensure!(!offer.kind.is_tcp() || !self.cfg.ssh.as_ref().is_some_and(|ssh|ssh.reserves(offer.port)),
                "TCP port reserved for SSH");
            ensure!(!offer.direct || offer.kind.supports_direct(), "direct requires ptcp or vnet");
            ensure!(offer.kind != ServiceKind::Udp || !self.cfg.direct_ports.is_some_and(|ports| ports.contains(&offer.port)),
                "UDP port reserved for private endpoint discovery");
            ensure!(
                matches!(offer.kind, ServiceKind::Tcp | ServiceKind::Udp) || !offer.report_backend,
                "backend reports require direct TCP or UDP"
            );
            if offer.request_source {
                ensure!(
                    self.cfg.transport.encryption == crate::config::Encryption::Required
                        && (matches!(
                            offer.kind,
                            ServiceKind::Tcp | ServiceKind::Udp | ServiceKind::Tcpmux
                        ) || (offer.kind == ServiceKind::Https
                            && offer.https_input == Some(crate::config::HttpsInput::Tls))),
                    "invalid source metadata request"
                );
            }
            let port = offer.effective_port();
            ensure!(
                (offer.automatic() || offer.kind.private() == (port == 0))
                    && (offer.kind.shared() || port == 0 || ports.insert((offer.kind, port))),
                "invalid or duplicate service port"
            );
            if previous.contains(offer) {
                continue;
            }
            if previous.iter().any(|old| old.same_registration(offer)) {
                policies.push((offer.name.clone(), offer.work_policy()));
                continue;
            }
            // Never redirect a live listener's queued visitors to a new owner.
            ensure!(
                offer.kind.shared() || port == 0 || !previous.iter()
                    .any(|old| old.kind == offer.kind && old.effective_port() == port),
                "remove old port before reusing"
            );
            if offer.kind.routed()
                || (offer.kind.is_tcp() && self.registry.ingress().shared_tcp(port))
            {
                self.registry.ingress().authorize(
                    &owner.route, &offer.name, port, offer.kind, offer.https_input,
                )?;
            }
            if port != 0 && !grant.allows(port) {
                ensure!(dynamic, "requested port is not granted");
                continue;
            }
            additions.push((index, None));
        }
        // Fixed requests win regardless of declaration order. Include removed
        // and suspended ports so they cannot change ownership in this batch.
        ports.extend(previous.iter().map(|s| (s.kind, s.effective_port())));
        for (index, hint) in &mut additions {
            let offer = &next[*index];
            if offer.automatic() {
                *hint = self.allocation.reserve_hint(grant, &owner.allocation, offer, &mut ports);
            }
        }
        let mut routes = Vec::with_capacity(additions.len());
        for (index, hint) in additions {
            let offer = &mut next[index];
            let listener = if offer.kind.private() {
                Listener::Private(self.private.subscribe(owner.private()?, &offer.name, offer.kind, offer.direct)?)
            } else if offer.automatic() {
                let listener = self.allocation.bind(grant, offer, hint, &mut ports).await?;
                offer.assigned = Some(listener.port());
                listener
            } else {
                Listener::bind(
                    self.registry.ingress(), &owner.route, &offer.name, self.cfg.proxy_bind,
                    offer.port, offer.kind,
                )
                .await
                .with_context(|| format!("cannot bind service port {}", offer.port))?
            };
            routes.push(PreparedRoute::new(offer, listener));
        }
        Ok((routes, policies))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::Ipv4Addr;

    struct Observer;

    impl Events for Observer {
        fn session(&self, _: &str, _: &str) -> Box<dyn Send> {
            Box::new(())
        }
        fn proxy(&self, _: &str, _: &str, _: u16, _: bool) -> Box<dyn Send> {
            Box::new(())
        }
        fn connection(&self, _: &str, _: &str, _: SocketAddr, _: bool) -> Box<dyn Send> {
            panic!("withdrawn service must not create a connection on the replacement")
        }
    }

    fn gateway() -> Gateway {
        let config = serde_json::from_value(json!({
            "proxy_bind": "127.0.0.1", "accept_backend_reports": true
        }))
        .unwrap();
        Gateway {
            allocation: allocation::Allocator::new(7443, &config),
            private: Arc::new(private::Directory::new(&[], None)),
            cfg: Arc::new(config),
            registry: Registry::new(vec![]),
            events: Arc::new(Observer),
            writer: Arc::new(Semaphore::new(1)),
            flows: Arc::new(Semaphore::new(1)),
        }
    }

    fn offer(name: &str, port: u16) -> Offer {
        Offer {
            stream_start: false,
            direct: false,
            name: name.into(),
            port,
            assigned: None,
            kind: ServiceKind::Tcp,
            https_input: None,
            http_epoch: None,
            multiplex: None,
            compression: Some(Compression::Auto),
            report_backend: true,
            request_source: false,
        }
    }

    #[tokio::test]
    async fn history_cannot_grant_a_port_and_competing_batches_cannot_share_it() {
        let gateway = gateway();
        let allocate = || Bound::tcp(gateway.cfg.proxy_bind, 0);
        let old = allocate().await.unwrap();
        let new = allocate().await.unwrap();
        let mut last = offer("app", 0);
        last.assigned = Some(old.port());
        gateway.allocation.confirm("device", &[last]);
        let port = new.port();
        let grant = serde_json::from_value(json!({"name":"device","ports":[port]})).unwrap();
        drop((old, new));
        let mut one = [offer("app", 0)];
        let mut two = [offer("app", 0)];
        let first = grants::Owner::device("device");
        let second = grants::Owner::device("other");
        let (first, second) = tokio::join!(
            gateway.prepare_services(&grant, &first, &[], &mut one, true),
            gateway.prepare_services(&grant, &second, &[], &mut two, true)
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let (winner, _) = first.or(second).unwrap();
        assert_eq!(winner[0].listener.port(), port);
        drop(winner);
        let _reused = Bound::tcp(gateway.cfg.proxy_bind, port).await.unwrap();
    }

    #[tokio::test]
    async fn batch_checks_all_permissions_before_attempting_a_bind() {
        let gateway = gateway();
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = busy.local_addr().unwrap().port();
        let denied = if port == 65535 { 65534 } else { port + 1 };
        let grant = serde_json::from_value(json!({"name":"device","ports":[port]})).unwrap();
        let mut offers = [offer("first", port), offer("second", denied)];
        let error = gateway
            .prepare_services(&grant, &grants::Owner::device("device"), &[], &mut offers, false)
            .await
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "requested port is not granted");
        drop(busy);
        let (prepared, _) = gateway
            .prepare_services(&grant, &grants::Owner::device("device"), &[], &mut offers, true)
            .await
            .unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].listener.port(), port);
        drop(prepared);
        let _retry = Bound::tcp(gateway.cfg.proxy_bind, port).await.unwrap();
    }

    #[tokio::test]
    async fn retired_visitor_cannot_follow_a_reused_service_name_and_port() {
        let gateway = gateway();
        let mut bindings = Bindings::default();
        let listener = Bound::tcp(gateway.cfg.proxy_bind, 0).await.unwrap();
        let addr = listener.socket().local_addr().unwrap();
        let mut service = offer("echo", addr.port());
        bindings.publish(
            &gateway,
            "run",
            PreparedRoute::new(&service, Listener::Tcp(listener)),
        );
        let _client = TcpStream::connect(addr).await.unwrap();
        let (key, first) = timeout(DEADLINE, bindings.next()).await.unwrap().unwrap();
        let first = first.unwrap();
        assert_eq!(first.policy.compression, Compression::Auto);
        assert_eq!(first.port, addr.port());
        let stop = bindings.withdraw(&key).unwrap();
        assert!(bindings.is_empty());
        assert!(first.stop.has_changed().unwrap());
        let new = Bound::tcp(gateway.cfg.proxy_bind, addr.port())
            .await
            .unwrap();
        service.compression = Some(Compression::Off);
        bindings.publish(
            &gateway,
            "run",
            PreparedRoute::new(&service, Listener::Tcp(new)),
        );
        let _client2 = TcpStream::connect(addr).await.unwrap();
        let (_, second) = timeout(DEADLINE, bindings.next()).await.unwrap().unwrap();
        let second = second.unwrap();
        assert_eq!(second.policy.compression, Compression::Off);
        assert!(!Arc::ptr_eq(
            first.backend.as_ref().unwrap(),
            second.backend.as_ref().unwrap()
        ));
        let visitor = Pending {
            wait: None,
            accepted: first,
            flow_id: None,
            sequence: 1,
            service: key.clone(),
            permit: gateway.flows.clone().try_acquire_owned().unwrap(),
            expires: Instant::now() + DEADLINE,
        };
        let mut relays = JoinSet::new();
        let wire = Box::new(tokio::io::duplex(64).0);
        visitor.complete(
            &mut relays,
            Some(wire),
            "run",
            None,
            gateway.events.clone(),
            &gateway.cfg.logger,
        );
        assert!(relays.is_empty());
        assert_eq!(gateway.flows.available_permits(), 1);
        timeout(DEADLINE, stop.closed()).await.unwrap();
        assert!(!second.stop.has_changed().unwrap());
        assert_eq!(bindings.ports(), vec![addr.port()]);
        bindings.withdraw(&key).unwrap();
        let _rebound = Bound::tcp(gateway.cfg.proxy_bind, addr.port())
            .await
            .unwrap();
    }
}
