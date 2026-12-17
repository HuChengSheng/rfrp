//! A published service owns both the socket and its mapping. Accept, removal,
//! and policy updates are serialized by the session's control loop.
use super::*;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio_stream::{Stream, StreamMap};

pub(super) struct PreparedRoute {
    name: String,
    listener: Bound<TcpListener>,
    compressed: bool,
    report: bool,
}

impl PreparedRoute {
    pub(super) fn new(offer: &Offer, listener: Bound<TcpListener>, compressed: bool) -> Self {
        Self { name: offer.name.clone(), listener, compressed, report: offer.report_backend }
    }
}

struct Route {
    listener: Bound<TcpListener>,
    backend: Option<Arc<BackendMapping>>,
    compressed: bool,
    _guard: Box<dyn Send>,
    stop: watch::Sender<()>,
}

// Work replies can cross a service replacement or a compression change.
// Carry the original owner and codec through assignment. Never look them
// up again by service name or hold the listener open on a visitor's behalf.
pub(super) struct Accepted {
    pub socket: TcpStream,
    pub peer: SocketAddr,
    pub port: u16,
    pub compressed: bool,
    pub backend: Option<Arc<BackendMapping>>,
    pub stop: watch::Receiver<()>,
}

impl Stream for Route {
    type Item = std::io::Result<Accepted>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let next = std::task::ready!(Pin::new(&mut self.listener).poll_next(cx));
        let Some(result) = next else { return Poll::Ready(None) };
        Poll::Ready(Some(result.map(|(socket, peer)| Accepted {
            socket, peer, port: self.listener.port(), compressed: self.compressed,
            backend: self.backend.clone(), stop: self.stop.subscribe(),
        })))
    }
}

#[derive(Default)]
pub(super) struct Bindings(StreamMap<String, Route>);

impl Bindings {
    pub(super) fn publish(&mut self, gateway: &Gateway, run: &str, prepared: PreparedRoute) {
        let PreparedRoute { name, listener, compressed, report } = prepared;
        let port = listener.port();
        let backend = (report && gateway.cfg.accept_backend_reports).then(|| Arc::new(BackendMapping::default()));
        let guard = match &backend {
            Some(mapping) => gateway.events.proxy_with_backend(run, &name, port, compressed, mapping.clone()),
            None => gateway.events.proxy(run, &name, port, compressed),
        };
        let previous = self.0.insert(name, Route {
            listener, compressed, backend, _guard: guard, stop: watch::channel(()).0,
        });
        debug_assert!(previous.is_none(), "service must be withdrawn before replacement");
    }

    pub(super) fn withdraw(&mut self, name: &str) -> Option<watch::Sender<()>> {
        let route = self.0.remove(name)?;
        route.stop.send_replace(());
        Some(route.stop)
    }

    pub(super) fn update_compression(&mut self, events: &dyn Events, run: &str, name: &str, enabled: bool) {
        // A suspended service picks up its new policy on reactivation.
        if let Some((_, route)) = self.0.iter_mut().find(|(key, _)| key == name) {
            if route.compressed != enabled {
                route.compressed = enabled;
                events.proxy_compression_changed(run, name, enabled);
            }
        }
    }

    pub(super) fn ports(&self) -> Vec<u16> {
        self.0.values().map(|route| route.listener.port()).collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) async fn next(&mut self) -> Option<(String, std::io::Result<Accepted>)> {
        self.0.next().await
    }
}

impl Gateway {
    pub(super) async fn bind(
        &self,
        grant: &Grant,
        offers: &[Offer],
        dynamic: bool,
        compression: Compression,
    ) -> Result<Vec<PreparedRoute>> {
        use std::collections::HashSet;
        ensure!(offers.len() <= MAX_SERVICES, "too many services");
        let mut authorized = Vec::new();
        let mut names = HashSet::new();
        let mut ports = HashSet::new();
        for offer in offers {
            ensure!(
                !offer.name.is_empty()
                    && offer.name.len() <= 128
                    && !offer.name.chars().any(char::is_control),
                "invalid service name"
            );
            ensure!(names.insert(&offer.name), "duplicate service name");
            ensure!(offer.port != 0 && ports.insert(offer.port), "invalid or duplicate service port");
            let compressed = codec::negotiate(
                offer.compression,
                compression,
                offer.compressible,
            )?;
            if !grant.allows(offer.port) {
                ensure!(dynamic, "requested port is not granted");
                continue;
            }
            authorized.push((offer, compressed));
        }
        // Validate the full batch before opening even its first listener.
        let mut routes = Vec::with_capacity(authorized.len());
        for (offer, compressed) in authorized {
            let listener = Bound::tcp(self.cfg.proxy_bind, offer.port).await
                .with_context(|| format!("cannot bind service port {}", offer.port))?;
            routes.push(PreparedRoute::new(offer, listener, compressed));
        }
        Ok(routes)
    }

    // Reserve every new listener before changing the lease or any live
    // mapping. Never reassign an existing socket's queued visitors to a
    // different service. Moving a name to an unused port is safe.
    pub(super) async fn prepare_services(&self, lease: &grants::Lease, previous: &[Offer], next: &[Offer],
        dynamic: bool) -> Result<(Vec<PreparedRoute>, Vec<(String, bool)>)> {
        let grant = lease.grant_for_update()?;
        ensure!(next.len() <= MAX_SERVICES, "too many services");
        let mut additions = Vec::new();
        let mut policies = Vec::new();
        let mut ports = Vec::with_capacity(next.len());
        for (i, offer) in next.iter().enumerate() {
            ensure!(!ports.contains(&offer.port) && !next[..i].iter().any(|s| s.name == offer.name),
                    "duplicate service or port");
            ports.push(offer.port);
            if previous.contains(offer) { continue; }
            if previous.iter().any(|old| old.same_registration(offer)) {
                let compressed = codec::negotiate(offer.compression, lease.compression,
                                                  offer.compressible)?;
                policies.push((offer.name.clone(), compressed));
                continue;
            }
            ensure!(!previous.iter().any(|s| s.port == offer.port), "remove old port before reusing");
            additions.push(offer.clone());
        }
        let routes = self.bind(&grant, &additions, dynamic, lease.compression).await?;
        lease.replace_ports(&grant, ports, next)?;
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
        fn session(&self, _: &str, _: &str) -> Box<dyn Send> { Box::new(()) }
        fn proxy(&self, _: &str, _: &str, _: u16, _: bool) -> Box<dyn Send> { Box::new(()) }
        fn connection(&self, _: &str, _: &str, _: SocketAddr, _: bool) -> Box<dyn Send> {
            panic!("withdrawn service must not create a connection on the replacement")
        }
    }

    fn gateway() -> Gateway {
        let config = serde_json::from_value(json!({
            "proxy_bind": "127.0.0.1", "accept_backend_reports": true
        })).unwrap();
        Gateway {
            cfg: Arc::new(config), registry: Registry::new(vec![]), events: Arc::new(Observer),
            writer: Arc::new(Semaphore::new(1)), flows: Arc::new(Semaphore::new(1)),
        }
    }

    fn offer(name: &str, port: u16) -> Offer {
        Offer {
            name: name.into(), port, compression: Compression::Auto,
            compressible: true, report_backend: true,
        }
    }

    #[tokio::test]
    async fn batch_checks_all_permissions_before_attempting_a_bind() {
        let gateway = gateway();
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = busy.local_addr().unwrap().port();
        let denied = if port == 65535 { 65534 } else { port + 1 };
        let grant = serde_json::from_value(json!({"name":"device","ports":[port]})).unwrap();
        let offers = [offer("first", port), offer("second", denied)];
        let error = gateway.bind(&grant, &offers, false, Compression::Auto).await.err().unwrap();
        assert_eq!(error.to_string(), "requested port is not granted");
        drop(busy);
        let prepared = gateway.bind(&grant, &offers, true, Compression::Auto).await.unwrap();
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
        let service = offer("echo", addr.port());
        bindings.publish(&gateway, "run", PreparedRoute::new(&service, listener, true));
        let _client = TcpStream::connect(addr).await.unwrap();
        let (key, first) = timeout(DEADLINE, bindings.next()).await.unwrap().unwrap();
        let first = first.unwrap();
        assert!(first.compressed);
        assert_eq!(first.port, addr.port());
        let stop = bindings.withdraw(&key).unwrap();
        assert!(bindings.is_empty());
        assert!(first.stop.has_changed().unwrap());
        let new = Bound::tcp(gateway.cfg.proxy_bind, addr.port()).await.unwrap();
        bindings.publish(&gateway, "run", PreparedRoute::new(&service, new, false));
        let _client2 = TcpStream::connect(addr).await.unwrap();
        let (_, second) = timeout(DEADLINE, bindings.next()).await.unwrap().unwrap();
        let second = second.unwrap();
        assert!(!second.compressed);
        assert!(!Arc::ptr_eq(first.backend.as_ref().unwrap(), second.backend.as_ref().unwrap()));
        let visitor = Pending {
            accepted: first, flow_id: None, sequence: 1, service: key.clone(),
            permit: gateway.flows.clone().try_acquire_owned().unwrap(),
            expires: Instant::now() + DEADLINE,
        };
        let mut relays = JoinSet::new();
        let wire = Box::new(tokio::io::duplex(64).0);
        visitor.complete(&mut relays, Some(wire), "run", None, gateway.events.clone(), &gateway.cfg.logger);
        assert!(relays.is_empty());
        assert_eq!(gateway.flows.available_permits(), 1);
        timeout(DEADLINE, stop.closed()).await.unwrap();
        assert!(!second.stop.has_changed().unwrap());
        assert_eq!(bindings.ports(), vec![addr.port()]);
        bindings.withdraw(&key).unwrap();
        let _rebound = Bound::tcp(gateway.cfg.proxy_bind, addr.port()).await.unwrap();
    }
}
