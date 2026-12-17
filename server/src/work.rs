//! Obtain a session work stream; the session's single control writer owns pool requests.
use super::{admin, TIMEOUT};
pub(crate) mod waiting;
pub(crate) mod traffic;
use anyhow::{Context, Result};
use frp_wire::bandwidth::Limiter;
use serde_json::json;
use std::{future::Future, net::SocketAddr, sync::{Arc, OnceLock}, time::Duration};
use rfrp_native::codec::RelayProgress;
use tokio::{
    sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use crate::transport::Stream;
use futures::{AsyncRead, AsyncWrite};
use std::{io, pin::Pin, task::{Context as TaskContext, Poll}};

// Observe the provider side after frp compression/encryption is removed.
// SUDP keeps the inner datagram framing, including any keepalives.
pub(crate) struct Meter {
    stream: frp_wire::work_v1::WorkStream<traffic::Encoded<Stream>>,
    live: Option<Arc<traffic::Live>>,
    traffic: Option<admin::dashboard::TrafficMeter>,
    progress: Option<Arc<RelayProgress>>,
    incoming: u64,
    outgoing: u64,
}
impl Drop for Meter {
    fn drop(&mut self) {
        if let Some(history) = &self.traffic { history.record(self.incoming, self.outgoing); }
    }
}
impl AsyncRead for Meter {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        let n = futures::ready!(Pin::new(&mut self.stream).poll_read(cx,buf))?;
        self.outgoing = self.outgoing.saturating_add(n as u64);
        if let Some(live) = &self.live {
            live.received_decoded.store(self.outgoing, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(progress) = &self.progress { progress.received(self.outgoing); }
        Poll::Ready(Ok(n))
    }
}
impl AsyncWrite for Meter {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let n = futures::ready!(Pin::new(&mut self.stream).poll_write(cx,buf))?;
        self.incoming = self.incoming.saturating_add(n as u64);
        if let Some(live) = &self.live {
            live.sent_decoded.store(self.incoming, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(progress) = &self.progress { progress.sent(self.incoming); }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

pub struct Request {
    pub stream: oneshot::Sender<Stream>,
    pub requested: oneshot::Sender<waiting::Ticket>,
}

#[derive(Clone)]
pub(crate) enum Source {
    Frp(mpsc::Sender<Request>),
    Ssh(Arc<crate::session::ssh::Forward>),
}

impl Source {
    pub(crate) async fn closed(&self) {
        match self {
            Self::Frp(tx) => tx.closed().await,
            Self::Ssh(link) => link.stopped.cancelled().await,
        }
    }
}

#[derive(Clone)]
pub struct Pool {
    pub(crate) reports: Option<admin::backends::Session>,
    pub lifecycle: Option<crate::embedded::Lifecycle>,
    pub hooks: Option<Arc<crate::plugins::SessionHooks>>,
    pub format: frp_wire::session::Format,
    pub work_key: [u8; 16],
    pub source: Source,
    pub wait: Duration,
    pub capacity: Arc<Semaphore>,
    pub state: admin::State,
    pub run: String,
    pub client_id: Arc<str>,
}

impl Pool {
    pub(crate) fn shutdown(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.lifecycle.as_ref().map(|l| l.stopped.clone())
    }

    // Detached HTTP drivers outlive a route withdrawal, but must stop when
    // this control's work receiver closes, even on independent work sockets.
    // Keep only the original session signals. A later login can reuse the ID.
    pub(crate) fn session_closed(&self) -> impl Future<Output = ()> + Send + 'static {
        let source = self.source.clone();
        let shutdown = self.shutdown();
        async move {
            tokio::select! {
                _ = source.closed() => {}
                _ = stopped(shutdown) => {}
            }
        }
    }

    async fn take(&self, requests: &mpsc::Sender<Request>) -> Result<Stream> {
        let (stream, mut receive) = oneshot::channel();
        let (requested, start_wait) = oneshot::channel();
        requests
            .try_send(Request { stream, requested })
            .map_err(|_| anyhow::anyhow!("work queue unavailable"))?;

        // An idle stream requires no wait. The session sets the deadline
        // when it sends ReqWorkConn, independent of when this task resumes.
        let dispatch = async {
            tokio::select! {
                biased;
                ready = &mut receive => Ok::<_, anyhow::Error>(Ok(ready?)),
                Ok(ticket) = start_wait => Ok(Err(ticket)),
            }
        };
        let ticket = match timeout(TIMEOUT, dispatch).await.context("work queue dispatch timeout")?? {
            Ok(ready) => return Ok(ready),
            Err(ticket) => ticket,
        };
        tokio::time::timeout_at(ticket.deadline, receive)
            .await
            .context("timeout trying to get work connection")?
            .context("session closed or work allocation expired")
    }
}

pub(crate) async fn stopped(signal: Option<tokio_util::sync::CancellationToken>) {
    match signal {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Captured once after binding, shared with queued and already-open work.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Registration {
    pub id: u64,
    pub port: Option<u16>,
}

#[derive(Clone)]
pub struct Dialer {
    pub(crate) totals: Option<Arc<traffic::Totals>>,
    pub(crate) backend: Option<Arc<admin::backends::Mapping>>,
    // Clones in shared routes retain their registration, even if the same
    // (session, name) is withdrawn and re-registered before a dial finishes.
    pub(crate) registration: Arc<OnceLock<Registration>>,
    pub meter: Option<admin::dashboard::TrafficMeter>,
    pub use_compression: bool,
    pub use_encryption: bool,
    pub limiter: Option<Limiter>,
    pub pool: Pool,
    pub name: String,
    pub kind: admin::ProxyType,
    pub alive: watch::Receiver<()>,
}

#[derive(Clone, Default)]
pub(crate) struct Observation {
    pub attempt: Option<Arc<admin::backends::Attempt>>,
    pub live: Option<Arc<traffic::Live>>,
}

pub(crate) struct StreamScope {
    _permit: OwnedSemaphorePermit,
    active: admin::Guard,
    _flow: Option<tokio_util::task::task_tracker::TaskTrackerToken>,
}

impl StreamScope {
    pub(crate) fn upgraded(&self) {
        self.active.mark_http_upgrade();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum HttpFlow {
    Request(hyper::Version),
    Connect(hyper::Version),
}

impl HttpFlow {
    pub(crate) fn annotate(self, value: &mut serde_json::Value) {
        let (version, kind) = match self {
            Self::Request(version) => (version, "request"),
            Self::Connect(version) => (version, "connect"),
        };
        value["http_version"] = match version {
            hyper::Version::HTTP_10 => "HTTP/1.0",
            hyper::Version::HTTP_11 => "HTTP/1.1",
            hyper::Version::HTTP_2 => "HTTP/2",
            _ => "unknown",
        }.into();
        value["http_kind"] = kind.into();
    }
}

impl Dialer {
    pub async fn open_tracked(
        &self, peer: SocketAddr, dst: Option<SocketAddr>,
    ) -> Result<(Meter, StreamScope)> {
        self.open_scoped(peer, dst, None).await
    }

    pub(crate) async fn open_http(
        &self, peer: SocketAddr, http: HttpFlow,
    ) -> Result<(Meter, StreamScope)> {
        self.open_scoped(peer, None, Some(http)).await
    }

    async fn open_scoped(
        &self, peer: SocketAddr, dst: Option<SocketAddr>, http: Option<HttpFlow>,
    ) -> Result<(Meter, StreamScope)> {
        let flow = self.pool.lifecycle.as_ref().filter(|_| self.kind != admin::ProxyType::Sudp)
            .map(|l| l.enter()).transpose()?;
        let progress = Arc::new(RelayProgress::default());
        let opening = self.open_metered(Some(peer), dst, Some(progress.clone()));
        let (work, permit, attempt) = match &self.pool.lifecycle {
            Some(l) => tokio::select! {
                biased;
                _ = l.draining.cancelled() => anyhow::bail!("virtual identity is draining"),
                result = opening => result?,
            },
            None => opening.await?,
        };
        let registration = *self.registration.get().context("mapping registration is incomplete")?;
        let active = self.pool.state.track_flow(self, peer, registration, progress, http, attempt);
        Ok((work, StreamScope { _permit: permit, active, _flow: flow }))
    }

    // Public TCP tracks successful writes to each destination independently.
    // Public UDP multiplexes several sources over a single work connection.
    pub async fn open(
        &self,
        src: Option<SocketAddr>,
        dst: Option<SocketAddr>,
    ) -> Result<(Meter, OwnedSemaphorePermit, Observation)> {
        self.open_metered(src, dst, None).await
    }

    async fn open_metered(
        &self, src: Option<SocketAddr>, dst: Option<SocketAddr>, progress: Option<Arc<RelayProgress>>,
    ) -> Result<(Meter, OwnedSemaphorePermit, Observation)> {
        let (stream, permit, attempt) = self.open_raw(src, dst).await?;
        let settlement = self.totals.as_ref().map(|mapping| traffic::Settlement {
            live: traffic::Live::new(
                matches!(self.kind, admin::ProxyType::Udp | admin::ProxyType::Sudp),
                self.use_compression, self.use_encryption,
            ),
            mapping: mapping.clone(),
            gateway: self.pool.state.closed_work.clone(),
        });
        let live = settlement.as_ref().map(|s| s.live.clone());
        let work = frp_wire::work_v1::wrap_server(
            traffic::Encoded { stream, settlement }, self.use_compression,
            self.use_encryption.then_some(self.pool.work_key),
            self.limiter.as_ref(),
        );
        let traffic = self.meter.as_ref().filter(|_| self.kind != admin::ProxyType::Udp);
        let meter = Meter { stream: work, live: live.clone(), traffic: traffic.cloned(), progress,
            incoming: 0, outgoing: 0 };
        Ok((meter, permit, Observation { attempt, live }))
    }

    pub async fn open_raw(
        &self, src: Option<SocketAddr>, dst: Option<SocketAddr>,
    ) -> Result<(Stream, OwnedSemaphorePermit, Option<Arc<admin::backends::Attempt>>)> {
        let permit = self
            .pool
            .capacity
            .clone()
            .try_acquire_owned()
            .context("session flow limit reached")?;
        let mut alive = self.alive.clone();
        let allocate = async {
            // Only accepted stream listeners run this hook. HTTP, UDP and XTCP
            // request work directly without a local listener address.
            if let (Some(peer), Some(_), Some(hooks)) = (src, dst, &self.pool.hooks) {
                if hooks.handles("NewUserConn") {
                    hooks.apply("NewUserConn", json!({
                        "proxy_name": self.name,
                        "proxy_type": self.kind.as_str(),
                        "remote_addr": peer.to_string(),
                    })).await?;
                }
            }
            let mut stream = match &self.pool.source {
                Source::Frp(requests) => self.pool.take(requests).await?,
                Source::Ssh(link) => {
                    if let Some(hooks) = self.pool.hooks.as_ref().filter(|h| h.handles("NewWorkConn")) {
                        let mut request = json!({"run_id": self.pool.run});
                        if let Some(token) = &link.work_token {
                            frp_wire::v1::sign_token_message(&mut request, token)?;
                        }
                        let request = hooks.apply("NewWorkConn", request).await?;
                        anyhow::ensure!(request["run_id"] == self.pool.run, "SSH work identity changed");
                        if let Some(token) = &link.work_token {
                            anyhow::ensure!(frp_wire::v1::authenticated_message(&request, token),
                                            "SSH work authentication failed");
                        }
                    }
                    // SSH carries the application directly. A StartWorkConn
                    // frame here would become part of the backend payload.
                    // A timed-out channel can still be pending inside the SSH
                    // driver. Retire the transport if its confirmation stalls.
                    let stream = timeout(self.pool.wait.min(TIMEOUT), link.open(src)).await
                        .inspect_err(|_| link.stopped.cancel()).context("SSH channel open timeout")??;
                    return Ok((stream, permit, None));
                }
            };
            let mut start = json!({"proxy_name":self.name,
                "src_addr":src.map(|a|a.ip()),"src_port":src.map(|a|a.port()),
                "dst_addr":dst.map(|a|a.ip()),"dst_port":dst.map(|a|a.port())});
            let attempt = self.backend.as_ref().zip(self.pool.reports.as_ref())
                .and_then(|(mapping, session)| session.issue(mapping))
                .map(|(ticket, attempt)| {
                    start["rfrp_backend_ticket"] = ticket.into();
                    attempt
                });
            timeout(TIMEOUT, self.pool.format.send(&mut stream, b's', start))
                .await.context("StartWorkConn write timeout")??;
            Ok((stream, permit, attempt))
        };
        tokio::select! {
            biased;
            _ = alive.changed() => anyhow::bail!("proxy was closed"),
            result = allocate => result,
        }
    }
    pub async fn write_payload(&self, write: impl Future<Output = Result<()>>) -> Result<()> {
        tokio::select! {
            _ = stopped(self.pool.shutdown()), if self.pool.lifecycle.is_some() => anyhow::bail!("virtual identity closed"),
            result = self.write_with_limit(write) => result,
        }
    }

    async fn write_with_limit(&self, write: impl Future<Output = Result<()>>) -> Result<()> {
        if self.limiter.is_none() {
            return timeout(TIMEOUT, write).await?;
        }
        // Token waits may exceed the normal work-message write deadline.
        // A withdrawn proxy still cancels a throttled UDP frame or TLS prefix.
        let mut alive = self.alive.clone();
        tokio::select! {
            biased;
            _ = alive.changed() => anyhow::bail!("proxy was closed"),
            result = write => result,
        }
    }
    pub fn track(&self, peer: SocketAddr, progress: Arc<RelayProgress>,
                 attempt: Observation) -> Result<admin::Guard> {
        let registration = *self.registration.get().context("mapping registration is incomplete")?;
        Ok(self.pool.state.track_flow(self, peer, registration, progress, None, attempt))
    }
}
