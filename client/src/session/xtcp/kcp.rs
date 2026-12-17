//! frp's KCP byte stream, wrapped in yamux on the negotiated peer UDP socket.
use super::super::{drive, open_stream, Open};
use anyhow::{Context, Result};
use frp_wire::kcp::{connect_driver, connect_with_reporter, Profile};
use frp_wire::mux_keepalive::{Keepalive, Observer, ProbeTimeout};
use rfrp_config::logging::Log;
use futures::future::poll_fn;
use std::{future::Future, io, net::SocketAddr, pin::Pin, sync::Arc, task::{Context as TaskContext, Poll}, time::Duration};
use tokio::{net::UdpSocket, sync::{mpsc, oneshot}, task::JoinHandle};
use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::{sync::CancellationToken, task::{TaskTracker, task_tracker::TaskTrackerToken}};
use yamux::{Connection, Mode, Stream};

const PEER_INTERVAL: Duration = Duration::from_secs(10);
const INITIAL_PING_TIMEOUT: Duration = Duration::from_secs(2);

struct Driver(JoinHandle<()>);
impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
pub(in crate::session) struct Client {
    opens: mpsc::Sender<Open>,
    probes: Observer,
    revoke: CancellationToken,
    finished: CancellationToken,
    active: TaskTracker,
    _driver: Arc<Driver>,
}

// Drop the yamux handle before notifying the shutdown driver. An active
// connection consumes that drop as RST, whereas poll_close alone skips it.
pub(super) struct Outbound {
    stream: Stream,
    _active: TaskTrackerToken,
}

impl futures::AsyncRead for Outbound {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl futures::AsyncWrite for Outbound {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

pub(super) struct Server {
    probes: Observer,
    streams: mpsc::Receiver<Stream>,
    driver: Driver,
    close: oneshot::Sender<()>,
}

fn spawn(log: Log, service: impl Future<Output = Result<()>> + Send + 'static) -> Driver {
    Driver(tokio::spawn(async move {
        if let Err(error) = service.await {
            log.warn(format_args!("XTCP KCP tunnel ended: {error:#}"));
        }
    }))
}

fn keepalive<T>(io: T, seconds: Option<u32>, probes: &Observer) -> Keepalive<T> {
    match seconds {
        Some(seconds) => {
            let interval = Duration::from_secs(u64::from(seconds / 2));
            let timeout = Duration::from_secs(u64::from(seconds)) - interval;
            Keepalive::with_timeout(io, interval, timeout)
        }
        None => Keepalive::new(io, PEER_INTERVAL),
    }.observe(probes.clone())
}

fn close_cause(probes: &Observer) -> &'static str {
    match probes.timeout() {
        Some(ProbeTimeout::Write) => "kcp_write_timeout",
        Some(ProbeTimeout::Ack) => "kcp_ack_timeout",
        None => "kcp_closed",
    }
}

impl Client {
    pub async fn connect(socket: UdpSocket, peer: SocketAddr, log: &Log, peer_timeout: Option<u32>) -> Result<Self> {
        let (app, pump) = connect_driver(socket, peer, 1, Profile::Peer, || false).await?;
        let mut pump = Box::pin(pump);
        let probes = Observer::default();
        let io = keepalive(app.compat(), peer_timeout, &probes);
        // Even on a stable mapping, rendezvous does not confirm that the
        // provider has opened its KCP socket or that replies reach us.
        // Opening a local yamux stream alone would commit the caller's
        // bytes to a possibly one-way path and prevent safe STCP fallback.
        let (io, ready) = io.with_initial_probe();
        let mut mux = Connection::new(io, yamux::Config::default(), Mode::Client);
        let (opens, requests) = mpsc::channel(128);
        // Own the UDP socket throughout admission. No KCP retransmission
        // task may outlive a failed or cancelled initial ping. Poll yamux
        // in place so an incoming frame or EOF also terminates the wait.
        tokio::select! {
            biased;
            result = &mut pump => {
                result?;
                anyhow::bail!("XTCP KCP transport ended before the initial ping");
            }
            result = poll_fn(|cx| mux.poll_next_inbound(cx)) => {
                if let Some(Err(error)) = result { return Err(error.into()); }
                anyhow::bail!("unexpected XTCP KCP stream during initialization");
            }
            result = tokio::time::timeout(INITIAL_PING_TIMEOUT, ready) => {
                result.context("XTCP KCP peer did not acknowledge the initial ping")?
                    .context("XTCP KCP connection closed during initialization")?;
            }
        }
        // Once admitted, keep the normal final-flush behaviour on teardown.
        let reporter = log.clone();
        tokio::spawn(async move {
            if let Err(error) = pump.await {
                reporter.warn(format_args!("KCP stream ended: {error:#}"));
            }
        });
        let revoke = CancellationToken::new();
        let closing = revoke.clone();
        let finished = CancellationToken::new();
        let done = finished.clone().drop_guard();
        let active = TaskTracker::new();
        let streams = active.clone();
        let driver = spawn(log.clone(), async move {
            let _done = done;
            tokio::select! {
                biased;
                _ = closing.cancelled() => {}
                done = drive(&mut mux, requests) => return done,
            }
            // Go yamux keeps existing streams alive on normal GoAway.
            // Process their close/reset notifications first. Do not wait
            // indefinitely for handles held by a stalled application.
            streams.close();
            let _ = tokio::time::timeout(Duration::from_millis(200), streams.wait()).await;
            poll_fn(|cx| {
                let _ = mux.poll_next_inbound(cx);
                Poll::Ready(())
            }).await;
            tokio::time::timeout(Duration::from_millis(750), poll_fn(|cx| mux.poll_close(cx))).await??;
            Ok(())
        });
        Ok(Self {
            opens,
            probes,
            revoke,
            active,
            finished,
            _driver: Arc::new(driver),
        })
    }
    pub fn revoke(&self) { self.revoke.cancel(); }
    pub(super) async fn open(&self) -> Result<Outbound> {
        let active = self.active.token();
        tokio::select! {
            biased;
            _ = self.revoke.cancelled() => anyhow::bail!("XTCP policy changed"),
            stream = open_stream(&self.opens) => Ok(Outbound { stream: stream?, _active: active }),
        }
    }
    pub async fn closed(&self) {
        self.finished.cancelled().await
    }
    pub fn close_cause(&self) -> &'static str {
        close_cause(&self.probes)
    }
    pub fn is_closed(&self) -> bool {
        self.revoke.is_cancelled() || self.opens.is_closed()
    }
}

impl Server {
    pub fn close_cause(&self) -> &'static str { close_cause(&self.probes) }

    pub async fn accept(socket: UdpSocket, peer: SocketAddr, log: &Log, peer_timeout: Option<u32>) -> Result<Self> {
        let reporter = log.clone();
        let app = connect_with_reporter(socket, peer, 1, Profile::Peer, move |error|
            reporter.warn(format_args!("KCP stream ended: {error:#}"))).await?;
        let probes = Observer::default();
        let io = keepalive(app.compat(), peer_timeout, &probes);
        let mut mux = Connection::new(io, yamux::Config::default(), Mode::Server);
        let (deliver, streams) = mpsc::channel(128);
        let (close, mut closing) = oneshot::channel();
        let driver = spawn(log.clone(), async move {
            loop {
                let stream = tokio::select! {
                    biased;
                    _ = &mut closing => {
                        // KCP has no FIN. Notify a connected visitor through
                        // yamux GoAway before dropping the byte stream.
                        poll_fn(|cx| mux.poll_close(cx)).await?;
                        break;
                    }
                    stream = poll_fn(|cx| mux.poll_next_inbound(cx)) => stream,
                };
                let Some(stream) = stream else { break };
                deliver
                    .try_send(stream?)
                    .context("XTCP incoming stream limit reached")?;
            }
            Ok(())
        });
        Ok(Self { streams, driver, close, probes })
    }
    pub async fn revoke(mut self) {
        let _ = self.close.send(());
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.driver.0).await;
    }
    pub async fn next(&mut self) -> Option<Stream> {
        self.streams.recv().await
    }
}
