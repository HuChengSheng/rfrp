//! Access listeners are local and session-scoped. The gateway never learns
//! the selected loopback port or the provider's backend address.
use super::*;
use crate::{
    codec::datagram,
    private::{Access, Path, Protocol},
};
use gateway_core::Bound;
use std::{
    pin::Pin,
    sync::Mutex,
    task::{Context as TaskContext, Poll},
    time::Instant,
};
use tokio::net::{TcpListener, UdpSocket};
use tokio_stream::{Stream, StreamMap};

enum Listener {
    Tcp(Bound<TcpListener>),
    Udp(datagram::Listener),
}

enum Peer {
    Vnet(Arc<crate::vnet::Network>, std::net::IpAddr),
    Tcp(TcpStream),
    Udp(datagram::Peer),
}

pub(super) enum Decision {
    RelayOnly,
    Direct { lan: bool },
    Relay(direct::Failure),
    Refused(direct::Failure),
}

// Session-local, isolated by access entry. A slow, failed attempt cannot
// override the result of a newer successful connection.
#[derive(Default)]
struct History {
    latest: Option<Instant>,
    retry_at: Option<Instant>,
}

impl History {
    fn cooling(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|deadline| now < deadline)
    }

    fn record(&mut self, started: Instant, now: Instant, direct: bool) {
        if self.latest.is_some_and(|latest| started < latest) {
            return;
        }
        self.latest = Some(started);
        self.retry_at = (!direct).then(|| now + Duration::from_secs(5));
    }
}

impl Stream for Listener {
    type Item = std::io::Result<Peer>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let item = match &mut *self {
            Self::Tcp(listener) => std::task::ready!(listener.socket().poll_accept(cx))
                .map(|(socket, _)| Peer::Tcp(socket)),
            Self::Udp(listener) => {
                std::task::ready!(listener.poll_peer(cx)).map(|(peer, _)| Peer::Udp(peer))
            }
        };
        Poll::Ready(Some(item))
    }
}

type Entries = Arc<Vec<Arc<Access>>>;

pub(super) fn reconcile(current: &Entries, next: Vec<Access>) -> Entries {
    let entries: Vec<_> = next
        .into_iter()
        .map(|entry| {
            current
                .iter()
                .find(|old| old.as_ref() == &entry)
                .cloned()
                .unwrap_or_else(|| Arc::new(entry))
        })
        .collect();
    if entries == **current {
        current.clone()
    } else {
        Arc::new(entries)
    }
}

pub(super) fn diff(old: &Entries, new: &Entries) -> serde_json::Value {
    use serde_json::json;
    let describe = |entry: &Access| {
        json!({
            "type":entry.protocol,"bind":entry.bind,"provider":entry.provider,
            "service":entry.service,"path":entry.path()
        })
    };
    let removed = old
        .iter()
        .filter(|a| !new.contains(a))
        .map(|a| describe(a))
        .collect::<Vec<_>>();
    let added = new
        .iter()
        .filter(|a| !old.contains(a))
        .map(|a| describe(a))
        .collect::<Vec<_>>();
    json!({"removed":removed, "added":added})
}

struct Route {
    entry: Arc<Access>,
    history: Arc<Mutex<History>>,
    // Dropping the last sender cancels all transfers on just this route.
    stop: watch::Sender<()>,
}

impl Route {
    fn new(entry: Arc<Access>) -> Self {
        Self {
            entry,
            history: Arc::default(),
            stop: watch::channel(()).0,
        }
    }
}

#[derive(Default)]
pub(super) struct Listeners {
    queues: datagram::Queues,
    sockets: StreamMap<usize, Listener>,
    routes: Vec<Route>,
    tasks: JoinSet<()>,
}

// New sockets stay out of the accept loop until the complete update succeeds.
// Existing sockets stay in the active set even while the gateway is deciding.
#[derive(Default)]
pub(super) struct Staged(StreamMap<usize, Listener>);

#[derive(Debug)]
pub(super) struct BindFailure {
    index: usize,
    addr: SocketAddr,
}

impl std::fmt::Display for BindFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot bind access[{}].bind at {}. Choose an available loopback port",
            self.index, self.addr
        )
    }
}

impl Staged {
    async fn bind(current: &[Arc<Access>], next: &[Arc<Access>]) -> Result<Self> {
        let mut staged = Self::default();
        for (i, entry) in next.iter().enumerate() {
            if entry.protocol == Protocol::Vnet || current.iter().any(|old| same_socket(old, entry))
            {
                continue;
            }
            let addr = entry.bind.context("missing private listener address")?;
            let listener = match entry.protocol {
                Protocol::Tcp => Bound::<TcpListener>::tcp(addr.ip(), addr.port())
                    .await
                    .map(Listener::Tcp),
                Protocol::Udp => Bound::<UdpSocket>::udp(addr.ip(), addr.port())
                    .await
                    .map(|s| Listener::Udp(datagram::Listener::new(s))),
                Protocol::Vnet => unreachable!("vnet has no loopback listener"),
            }
            .context(BindFailure { index: i, addr })?;
            staged.0.insert(i, listener);
        }
        Ok(staged)
    }
}

fn same_socket(a: &Access, b: &Access) -> bool {
    a.protocol == b.protocol && a.bind == b.bind
}

async fn check(agent: &Agent, run: &str, next: &Entries) -> Result<()> {
    if next.is_empty() {
        return Ok(());
    }
    let request = Message::CheckAccess {
        version: VERSION,
        run: run.into(),
        targets: next.iter().map(|a| a.target()).collect(),
    };
    let response = timeout(DEADLINE, async {
        let mut wire = agent.request(&request).await?;
        recv(&mut wire).await
    })
    .await
    .context("private access check timed out. Active mappings unchanged")?
    .context("private access check unavailable. Check the connection and upgrade rfrps")?;
    match response {
        Message::AccessChecked { denied: None } => Ok(()),
        Message::AccessChecked { denied: Some(i) } if i < next.len() =>
            bail!("access[{i}] denied. Check provider, service, type and the gateway private_services.allow list"),
        _ => bail!("invalid private access check reply"),
    }
}

pub(super) async fn prepare(
    agent: Arc<Agent>,
    run: String,
    current: Entries,
    update: targets::Update,
) -> Option<(targets::Update, Staged)> {
    let next = &update.targets.access;
    if Arc::ptr_eq(&current, next) {
        return Some((update, Staged::default()));
    }
    let result = async {
        check(&agent, &run, next).await?;
        Staged::bind(&current, next).await
    }
    .await;
    match result {
        Ok(staged) => Some((update, staged)),
        Err(err) => {
            let _ = update.result.send(Err(err));
            None
        }
    }
}

impl Listeners {
    pub async fn bind(access: &Entries, agent: Arc<Agent>, run: &str) -> Result<Self> {
        let mut listeners = Self {
            queues: datagram::Queues::new(agent.config.transport.udp),
            ..Default::default()
        };
        listeners.install(access, Staged::bind(&[], access).await?);
        for (index, route) in listeners.routes.iter().enumerate() {
            let entry = route.entry.clone();
            if entry.protocol != Protocol::Vnet {
                continue;
            }
            let agent = agent.clone();
            let run = run.to_owned();
            let history = route.history.clone();
            let net = agent.network.clone().context("missing vnet device")?;
            let peer = entry.peer.context("missing virtual peer")?;
            let mut stop = route.stop.subscribe();
            listeners.tasks.spawn(async move {
                let mut delay = Duration::from_millis(500);
                loop {
                    let start = Instant::now();
                    let result = tokio::select! {
                        _ = stop.changed() => return,
                        result = transfer(&agent, &run, &entry, Peer::Vnet(net.clone(), peer),
                            &history, access_compression(&agent)) => result,
                    };
                    if let Err(error) = result {
                        agent.config.logger.diagnostic(
                            "vnet_disconnected",
                            format_args!("access[{index}] link closed: {error}. Retrying"),
                        );
                    }
                    if start.elapsed() > Duration::from_secs(15) {
                        delay = Duration::from_millis(500);
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            });
        }
        Ok(listeners)
    }

    pub fn drain(&mut self) {
        // Keep the TCP senders alive. Dropping them cancels active PTCP
        // connections including direct transfers which bypass the gateway.
        self.sockets.clear();
        for route in &self.routes {
            if route.entry.protocol != Protocol::Tcp {
                route.stop.send_replace(());
            }
        }
    }

    // All fallible work completed in prepare. Move retained sockets without a
    // rebind gap. A reorder preserves the same route, stats and cancellation.
    pub fn install(&mut self, entries: &Entries, mut staged: Staged) {
        for listener in staged.0.values_mut() {
            if let Listener::Udp(udp) = listener { udp.attach(&self.queues); }
        }
        let mut old = std::mem::take(&mut self.routes)
            .into_iter()
            .map(Some)
            .collect::<Vec<_>>();
        for (i, entry) in entries.iter().enumerate() {
            let prior = old.iter().position(|r| {
                r.as_ref().is_some_and(|r| {
                    Arc::ptr_eq(&r.entry, entry)
                        || (entry.bind.is_some() && same_socket(&r.entry, entry))
                })
            });
            let Some(index) = prior else {
                self.routes.push(Route::new(entry.clone()));
                continue;
            };
            let route = old[index].take().expect("matched route");
            let keep = Arc::ptr_eq(&route.entry, entry);
            if let Some(mut socket) = self.sockets.remove(&index) {
                if !keep {
                    if let Listener::Udp(udp) = &mut socket {
                        udp.reset_peers();
                        udp.attach(&self.queues);
                    }
                }
                staged.0.insert(i, socket);
            }
            self.routes.push(if keep {
                route
            } else {
                Route::new(entry.clone())
            });
        }
        self.sockets = staged.0;
    }

    pub async fn step(&mut self, agent: &Arc<Agent>, run: &Arc<str>) -> Result<()> {
        tokio::select! {
            Some((index,peer)) = self.sockets.next(), if !self.sockets.is_empty() => {
                let peer=peer?;
                if self.tasks.len()>=MAX_FLOWS {
                    while let Some(done) = self.tasks.try_join_next() { done?; }
                    if self.tasks.len()>=MAX_FLOWS {return Ok(());}
                }
                let run=run.clone();
                let agent=agent.clone();
                let route=&self.routes[index];
                let entry=route.entry.clone();
                let history=route.history.clone();
                let mut stop=route.stop.subscribe();
                let compression=access_compression(&agent);
                let stream = agent.status.as_ref().filter(|_| matches!(peer, Peer::Tcp(_)))
                    .map(|status| status.streams().token());
                self.tasks.spawn(async move {
                    let _stream = stream;
                    tokio::select! {
                        _ = stop.changed() => {}
                        result=transfer(&agent,&run,&entry,peer,&history,compression) => {
                            if let Err(error) = result {
                                if let Some(event) = codec::failure(&error).and_then(codec::RelayFailure::event) {
                                    agent.config.logger.event(Level::Debug, event, Fields::session(&run));
                                } else {
                                    agent.config.logger.diagnostic("access_failed",
                                        format_args!("access[{index}] private connection closed: {error}. Check provider availability and access grants"));
                                }
                            }
                        }
                    }
                });
            }
            Some(done)=self.tasks.join_next(), if !self.tasks.is_empty()=>{done?;}
            else => std::future::pending::<()>().await,
        }
        Ok(())
    }
}

// Capture the visitor's policy at admission. A reload during the dial or
// direct path discovery must not change the mode on this connection.
fn access_compression(agent: &Agent) -> Compression {
    agent.status.as_ref().map_or_else(
        || agent.config.transport.compression.unwrap_or_default(),
        |status| status.targets().default_compression,
    )
}

async fn transfer(
    agent: &Agent,
    run: &str,
    entry: &Access,
    peer: Peer,
    history: &Mutex<History>,
    compression: Compression,
) -> Result<()> {
    let mode = super::WorkMode::from_mux(agent.config.transport.multiplex());
    let mut wire = agent.dial_work(mode).await?;
    let started = Instant::now();
    let policy = entry.path();
    let skip = if policy != Path::Auto {
        None
    } else if entry.provider.starts_with("ssh:") {
        Some(direct::Failure::SshRelayOnly)
    } else if agent.config.dial.proxied()
        || agent.config.transport.encryption != crate::config::Encryption::Required
    {
        Some(direct::Failure::Disabled)
    } else if history.lock().unwrap().cooling(started) {
        Some(direct::Failure::Cooldown)
    } else {
        None
    };
    let path = if skip.is_some() { Path::Relay } else { policy };
    agent.submit(
        &mut wire, mode,
        &Message::Access {
            path,
            version: VERSION,
            run: run.to_owned(),
            target: entry.target(),
            compression,
        },
    )
    .await?;
    let response = timeout(DEADLINE, recv(&mut wire)).await??;
    match response {
        Message::AccessReady {} if path.relay() => {}
        Message::DirectLanRequest {} | Message::DirectProbe { .. } | Message::DirectFallback { .. }
            if !path.relay() => {}
        _ => bail!("unexpected private connection decision"),
    }
    if let Some(status) = &agent.status {
        if policy == Path::Relay {
            status.path(run, entry, Decision::RelayOnly);
        } else if let Some(reason) = skip {
            status.path(run, entry, Decision::Relay(reason));
        }
    }
    if let Peer::Tcp(socket) = &peer {
        socket.set_nodelay(true)?;
    }
    if !path.relay() {
        let choice = direct::negotiate(
            wire,
            &agent.config,
            agent.gateway,
            response,
            Some(compression),
        )
        .await?;
        ensure!(
            !matches!(choice, direct::Choice::Relay(..)) || path == Path::Auto,
            "gateway proposed relay for a direct-only request"
        );
        if path == Path::Auto
            && !matches!(choice, direct::Choice::Relay(_, direct::Failure::Disabled))
        {
            history.lock().unwrap().record(
                started,
                Instant::now(),
                matches!(choice, direct::Choice::Direct(_)),
            );
        }
        if let Some(status) = &agent.status {
            status.path(
                run,
                entry,
                match &choice {
                    direct::Choice::Direct(link) => Decision::Direct { lan: link.lan },
                    direct::Choice::Relay(_, reason) => Decision::Relay(*reason),
                    direct::Choice::Refused(reason) => Decision::Refused(*reason),
                },
            );
        }
        match choice {
            direct::Choice::Direct(link) => {
                match peer {
                    Peer::Tcp(socket) => {
                        link.transfer_tcp(socket, None, None).await?;
                    }
                    Peer::Vnet(net, peer) => {
                        link.network(&net, peer, None).await?;
                    }
                    Peer::Udp(_) => bail!("unexpected direct UDP stream"),
                }
                return Ok(());
            }
            direct::Choice::Relay(original, _) => wire = original,
            direct::Choice::Refused(_) => bail!("private direct path unavailable"),
        }
    }
    match peer {
        Peer::Vnet(net, peer) => {
            net.link(wire, peer, compression, None).await?;
        }
        Peer::Tcp(socket) => {
            WorkWire::tcp(wire, codec::TcpEndpoint::new(socket), compression, None, None, None).await?;
        }
        Peer::Udp(peer) => {
            datagram::relay(peer, wire, compression, &Default::default(), None, None).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_defaults_and_reorders_reuse_only_the_same_listener() {
        let make = |port: u16, path: Option<&str>| {
            serde_json::from_value::<Access>(
                serde_json::json!({"type":"ptcp","provider":"studio","service":"echo",
                "bind":format!("127.0.0.1:{port}"),"path":path}),
            )
            .unwrap()
        };
        let initial = reconcile(&Arc::default(), vec![make(16000, None), make(16001, None)]);
        let same = reconcile(&initial, vec![make(16000, Some("auto")), make(16001, None)]);
        assert!(Arc::ptr_eq(&same, &initial));
        let next = reconcile(
            &initial,
            vec![make(16001, None), make(16000, Some("relay"))],
        );
        assert!(Arc::ptr_eq(&next[0], &initial[1]));
        assert!(!Arc::ptr_eq(&next[1], &initial[0]));
        let change = diff(&initial, &next);
        assert_eq!(change["removed"][0]["path"], "auto");
        assert_eq!(change["added"][0]["path"], "relay");
    }

    #[test]
    fn omitted_path_is_auto_for_private_streams() {
        for (kind, expected) in [
            ("ptcp", Path::Auto),
            ("pudp", Path::Relay),
            ("vnet", Path::Auto),
        ] {
            let entry: Access = serde_json::from_value(serde_json::json!({
                "type":kind,"provider":"studio","service":"echo","bind":"127.0.0.1:16000"
            }))
            .unwrap();
            assert_eq!(entry.path(), expected);
        }
        let relay = Message::Access {
            version: VERSION,
            run: "one".into(),
            path: Path::Relay,
            target: crate::private::Target {
                provider: "studio".into(),
                service: "echo".into(),
                protocol: Protocol::Tcp,
            },
            compression: crate::codec::Compression::Auto,
        };
        let frame = serde_json::to_value(relay).unwrap();
        assert!(frame.get("path").is_none());
        assert!(frame.get("compression").is_none());
        assert!(matches!(
            serde_json::from_value::<Message>(frame).unwrap(),
            Message::Access {
                path: Path::Relay,
                compression: Compression::Auto,
                ..
            }
        ));
    }

    #[test]
    fn late_failure_cannot_replace_newer_success() {
        let start = Instant::now();
        let later = start + Duration::from_millis(50);
        let mut history = History::default();
        history.record(start, later, false);
        assert!(history.cooling(later));
        assert!(!history.cooling(later + Duration::from_secs(5)));
        history.record(later, later, true);
        history.record(start, later, false);
        assert!(!history.cooling(later));
    }
}
