//! Local private visitor listeners and their transfers belong to one control session.
mod sudp;

use super::{Opener, TransportStream, DIAL_TIMEOUT};
use crate::config::{Config, Visitor};
use anyhow::{ensure, Context, Result};
use frp_wire::{v1, work_v1};
use frp_wire::websocket::BoxedIo;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{oneshot, Semaphore},
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_util::{compat::FuturesAsyncReadCompatExt, sync::CancellationToken};

// Keep accepted streams and the direct tunnel under the session's ownership.
// The acknowledgement only covers listener release and the end of admission.
pub(super) struct Running {
    tasks: JoinSet<()>,
    stop: CancellationToken,
    unbound: Option<oneshot::Receiver<()>>,
    policy: Option<direct::Policy>,
    direct: Option<Arc<direct::Direct>>,
    relay: Option<Arc<Destination>>,
    datagrams: Option<Arc<crate::status::datagrams::VisitorStats>>,
}

impl Running {
    // Keep the primary tunnel only when the changed fields concern the
    // fallback edge. Credential, endpoint and peer-policy changes retain
    // their normal replacement/revocation semantics.
    pub(super) fn can_rewire(&self, old: &Visitor, next: &Visitor, refresh_relay: bool) -> bool {
        if self.direct.is_none() || old.plugin.is_some() || (!refresh_relay && old.fallback_to == next.fallback_to) {
            return false;
        }
        let mut candidate = old.clone();
        candidate.fallback_to.clone_from(&next.fallback_to);
        candidate.rfrp_server_first = next.rfrp_server_first;
        candidate.fallback_timeout_ms = next.fallback_timeout_ms;
        candidate.rfrp_fast_fallback = next.rfrp_fast_fallback;
        candidate.rfrp_adaptive_fallback = next.rfrp_adaptive_fallback;
        &candidate == next
    }

    fn fallback(&self) -> direct::Fallback {
        if let Some(handle) = &self.direct {
            direct::Fallback::Xtcp(Arc::downgrade(handle))
        } else {
            direct::Fallback::Stcp(self.relay.clone().expect("validated STCP successor"))
        }
    }

    pub(super) fn rewire(&self, cfg: &Visitor, successor: Option<&Running>, next: Option<&Visitor>, user: &str) {
        self.direct.as_ref().expect("XTCP visitor").rewire(cfg, successor.map(Self::fallback),
            next.map(|v| (v.target_name(user), v.kind.as_str())));
    }

    pub(super) async fn update_policy(&self, old: &Visitor, next: &Visitor) -> bool {
        if let Some(stats) = &self.datagrams {
            let mut candidate = old.clone();
            candidate.rfrp_max_sources = next.rfrp_max_sources;
            if &candidate != next { return false; }
            stats.update_limit(next);
            return true;
        }
        let Some(policy) = &self.policy else { return false };
        if old.plugin.is_some() { return false; }
        let mut candidate = old.clone();
        candidate.fallback_timeout_ms = next.fallback_timeout_ms;
        candidate.rfrp_fast_fallback = next.rfrp_fast_fallback;
        candidate.rfrp_adaptive_fallback = next.rfrp_adaptive_fallback;
        candidate.nat_traversal = next.nat_traversal.clone();
        candidate.rfrp_relay_only = next.rfrp_relay_only;
        candidate.rfrp_server_first = next.rfrp_server_first;
        candidate.rfrp_peer_timeout = next.rfrp_peer_timeout;
        candidate.keep_tunnel_open = next.keep_tunnel_open;
        candidate.min_retry_interval = next.min_retry_interval;
        candidate.max_retries_an_hour = next.max_retries_an_hour;
        if &candidate != next { return false; }
        if old.nat_traversal.clone().unwrap_or_default() == next.nat_traversal.clone().unwrap_or_default()
            && old.rfrp_peer_timeout == next.rfrp_peer_timeout && old.rfrp_relay_only == next.rfrp_relay_only {
            policy.update_timing(next);
            return true;
        }
        policy.replace(next).await
    }

    pub(super) fn stop_accepting(&self) { self.stop.cancel(); }

    pub(super) async fn wait_unbound(&mut self) {
        if let Some(unbound) = self.unbound.take() {
            let _ = unbound.await;
        } else {
            self.shutdown().await;
        }
    }

    pub(super) async fn shutdown(&mut self) { self.tasks.shutdown().await; }
}

enum Listener {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

struct Destination {
    log: rfrp_config::logging::Log,
    format: frp_wire::session::Format,
    name: String,
    run_id: String,
    secret: String,
    encryption_key: Option<[u8; 16]>,
    compression: bool,
    local_providers: Option<Arc<super::SessionProxies>>,
    opens: Opener,
}

async fn open_work(target: &Destination, direct: Option<&Arc<direct::Direct>>)
    -> Result<(BoxedIo, Option<super::xtcp::Tunnel>, direct::Handoffs)> {
    match direct {
        Some(tunnel) => tunnel.open_work().await,
        None => Ok((Box::new(target.open().await?.compat()), None, direct::Handoffs::default())),
    }
}

// Admission must leave all application bytes queued until one path wins.
// Readability (including FIN) is insufficient: callers may shut down their
// write half and still expect a response. Only an actual socket error ends
// the wait. The watcher is dropped before copy_bidirectional starts.
async fn caller_reset(socket: &TcpStream) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        socket.ready(tokio::io::Interest::ERROR).await?;
        if socket.take_error()?.is_some() { return Ok(()); }
        // A readiness indication can be spurious. Never spin on a cached bit.
    }
    // Poll the socket first on *every* wakeup of the biased select, including
    // a short fallback deadline or an upstream greeting, even when the timer
    // below is still asleep. The timer only wakes otherwise idle openers.
    let tick = Duration::from_millis(100);
    let timer = sleep(tick);
    tokio::pin!(timer);
    std::future::poll_fn(|cx| {
        use std::{future::Future, task::Poll};
        #[cfg(windows)]
        {
            use futures::FutureExt;
            // On Windows mio reports AFD_POLL_ABORT as write-closed even
            // when unread bytes remain and SO_ERROR has already cleared.
            if let Some(ready) = socket.ready(tokio::io::Interest::WRITABLE).now_or_never() {
                if ready?.is_write_closed() { return Poll::Ready(Ok(())); }
            }
        }
        if socket.take_error()?.is_some() { return Poll::Ready(Ok(())); }
        if timer.as_mut().poll(cx).is_ready() {
            timer.as_mut().reset(tokio::time::Instant::now() + tick);
            if timer.as_mut().poll(cx).is_ready() { cx.waker().wake_by_ref(); }
        }
        Poll::Pending
    }).await
}

#[expect(clippy::too_many_arguments, reason = "visitor setup borrows the route and its fallback separately from session transport and resource limits")]
pub(super) fn start(config: &Config, routes: &crate::config::Routes, cfg: &Visitor, successor: Option<&Running>, run_id: &str,
                    opens: &Opener, nat: &super::xtcp::Control, format: frp_wire::session::Format,
                    capacity: Arc<Semaphore>, backends: &Arc<super::SessionProxies>,
                    budget: &Arc<crate::status::datagrams::Budget>) -> Running {
    let mut listeners = Running { tasks: JoinSet::new(), stop: CancellationToken::new(), unbound: None,
                                  policy: None, direct: None, relay: None, datagrams: None };
    if cfg.bind_port >= 0 || cfg.plugin.is_some() || matches!(cfg.kind.as_str(), "xtcp" | "stcp") {
        let destination = |cfg: &Visitor| Destination {
            log: config.log.clone(),
            format,
            name: cfg.target_name(&config.user),
            run_id: run_id.to_owned(),
            secret: cfg.secret_key.clone(),
            encryption_key: cfg
                .transport
                .use_encryption
                .then(|| v1::stream_key(cfg.secret_key.as_bytes())),
            compression: cfg.transport.use_compression,
            local_providers: (cfg.kind == "stcp" && config.protocol() == "kcp"
                && config.transport.tcp_mux == Some(false) && config.tunnel_tls()).then(|| backends.clone()),
            opens: opens.clone(),
        };
        let target = Arc::new(destination(cfg));
        if cfg.kind == "stcp" { listeners.relay = Some(target.clone()); }
        let tunnel = if cfg.kind == "xtcp" {
            let fallback = successor.map(Running::fallback);
            let next = routes.visitors.get(&cfg.fallback_to);
            let path = config.status.register_path(cfg, &target.name, next.map(|v| (v.target_name(&config.user), v.kind.as_str())));
            let (handle, policy, worker) = direct::start(nat.clone(), config.transport.quic,
                                                cfg.clone(), target.clone(), fallback, path);
            listeners.policy = Some(policy);
            let stop = listeners.stop.clone();
            listeners.tasks.spawn(async move {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {}
                    _ = worker => {}
                }
            });
            listeners.direct = Some(Arc::new(handle));
            listeners.direct.clone()
        } else { None };
        if let Some(crate::vnet::VisitorPlugin::VirtualNet { destination }) = cfg.plugin {
            let controller = config.controller.clone().expect("validated VirtualNet controller");
            let name = cfg.name.clone();
            let target = target.clone();
            let direct = tunnel.clone();
            let capacity = capacity.clone();
            listeners.tasks.spawn(async move {
                loop {
                    let Ok(permit) = capacity.acquire().await else { return };
                    let stream = open_work(&target, direct.as_ref()).await;
                    let result = match stream {
                        Ok((work, _tunnel, mut handoffs)) => {
                            target.log.info(format_args!("[{name}] VirtualNet visitor connected to {destination}"));
                            tokio::select! {
                                biased;
                                _ = handoffs.revoked() => Ok(()),
                                result = controller.bridge(work, Some(destination)) => result,
                            }
                        }
                        Err(error) => Err(error),
                    };
                    drop(permit);
                    if let Err(error) = result { target.log.debug(format_args!("[{name}] VirtualNet visitor ended: {error}")); }
                    sleep(Duration::from_secs(1)).await;
                }
            });
        }
        if cfg.bind_port < 0 { return listeners; }
        let host = cfg.bind_addr.clone();
        let port = cfg.bind_port as u16; // validated by the configuration loader
        let name = cfg.name.clone();
        let udp = cfg.is_udp();
        let limit = config.udp_packet_size.min(format.udp_limit());
        let datagrams = udp.then(|| config.status.register_datagrams(cfg, &target.name, limit, budget.clone()));
        listeners.datagrams = datagrams.clone();
        let stop = listeners.stop.clone();
        let transfers = config.stream_transfers.clone();
        let (released, unbound) = oneshot::channel();
        if !udp && cfg.plugin.is_none() { listeners.unbound = Some(unbound); }
        listeners.tasks.spawn(async move {
            let listener = loop {
                let addr = (host.as_str(), port);
                let bound = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    bound = UdpSocket::bind(addr), if udp => bound.map(Listener::Udp),
                    bound = TcpListener::bind(addr), if !udp => bound.map(Listener::Tcp),
                };
                match bound {
                    Ok(listener) => break listener,
                    Err(error) => {
                        target.log.warn(format_args!("[{name}] visitor bind failed: {error}; retrying"));
                        tokio::select! {
                            _ = stop.cancelled() => return,
                            _ = sleep(Duration::from_secs(10)) => {}
                        }
                    }
                }
            };
            target.log.info(format_args!("[{name}] start visitor success"));
            let listener = match listener {
                Listener::Tcp(listener) => listener,
                Listener::Udp(socket) => {
                    sudp::serve(socket, &target, &name, limit, &capacity, datagrams.unwrap()).await;
                    return;
                }
            };
            let mut flows = JoinSet::new();
            let report = |result: std::result::Result<Result<()>, tokio::task::JoinError>| match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => target.log.warn(format_args!("[{name}] visitor connection closed: {error:#}")),
                Err(error) => target.log.error(format_args!("[{name}] visitor task failed: {error}")),
            };
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    Some(result) = flows.join_next(), if !flows.is_empty() => report(result),
                    accepted = listener.accept() => match accepted {
                        Ok((socket, _)) => {
                            let Ok(permit) = capacity.clone().try_acquire_owned() else { continue; };
                            let target = target.clone();
                            let tunnel = tunnel.clone();
                            let stop = stop.clone();
                            // Acquire before spawning. Once the listener
                            // acknowledges withdrawal no token can be missed.
                            let transfer = transfers.as_ref().map(|tracker| tracker.token());
                            flows.spawn(async move {
                                let _transfer = transfer;
                                let _permit = permit;
                                let mut socket = socket;
                                let (mut remote, peer, mut handoffs) = tokio::select! {
                                    biased;
                                    _ = stop.cancelled() => return Ok::<_, anyhow::Error>(()),
                                    reset = caller_reset(&socket), if tunnel.is_some() => {
                                        reset?;
                                        if let Some(tunnel) = &tunnel { tunnel.caller_reset(); }
                                        return Ok(());
                                    }
                                    opened = open_work(&target, tunnel.as_ref()) => opened?,
                                };
                                let copy = tokio::io::copy_bidirectional(&mut socket, &mut remote);
                                if let Some(peer) = peer {
                                    // A stream FIN is a normal half-close. Only a full
                                    // tunnel shutdown invalidates the other direction.
                                    // Let buffered data drain before releasing idle TCP.
                                    tokio::pin!(copy);
                                    tokio::select! {
                                        biased;
                                        _ = handoffs.revoked() => {}
                                        done = &mut copy => { done?; }
                                        _ = peer.closed() => {
                                            tokio::select! {
                                                _ = handoffs.revoked() => {}
                                                result = timeout(Duration::from_secs(1), copy) => {
                                                    if let Ok(done) = result { done?; }
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    tokio::select! {
                                        biased;
                                        _ = handoffs.revoked() => {}
                                        result = copy => { result?; }
                                    }
                                }
                                Ok(())
                            });
                        }
                        Err(error) => {
                            target.log.warn(format_args!("[{name}] visitor accept failed: {error}"));
                            tokio::select! {
                                _ = stop.cancelled() => break,
                                _ = sleep(Duration::from_millis(100)) => {}
                            }
                        }
                    },
                }
            }
            drop(listener);
            let _ = released.send(());
            while let Some(result) = flows.join_next().await { report(result); }
        });
    }
    listeners
}

mod direct;

impl Destination {
    async fn open(&self) -> Result<work_v1::WorkStream<TransportStream>> {
        let mut stream = self.opens.open().await?;
        let timestamp = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let request = json!({
            "run_id": self.run_id, "proxy_name": self.name, "timestamp": timestamp,
            "sign_key": v1::token_key(&self.secret, timestamp),
            "use_encryption": self.encryption_key.is_some(), "use_compression": self.compression,
        });
        timeout(DIAL_TIMEOUT, self.format.open(&mut stream, b'v', request)).await??;
        let (kind, response) = timeout(DIAL_TIMEOUT, self.format.receive(&mut stream))
            .await
            .context("waiting for NewVisitorConnResp")??;
        ensure!(kind == b'3', "expected NewVisitorConnResp");
        let error = response["error"].as_str().unwrap_or_default();
        ensure!(
            error.is_empty(),
            "start new visitor connection error: {error:?}"
        );
        ensure!(
            response["proxy_name"].as_str() == Some(self.name.as_str()),
            "visitor response target mismatch"
        );
        // frps closes both STCP legs on the first TLS alert. If our session
        // also owns the provider, a later visitor alert could reopen the
        // discarded KCP conversation. Check live registrations after reload.
        let stream = match (&self.opens, &self.local_providers) {
            (Opener::Direct(config, ..), Some(providers)) if !providers.get(&self.name).is_some_and(|b|
                b.proxy.kind == "stcp" && b.registered.load(std::sync::atomic::Ordering::Acquire)
            ) => super::close_assigned(stream, config),
            _ => stream,
        };
        Ok(work_v1::wrap(stream, self.compression, self.encryption_key))
    }
}
