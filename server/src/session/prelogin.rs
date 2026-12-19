//! Per-connection admission shared by the stream driver and login future.
use super::{Config, Services, INBOUND_CAPACITY, TIMEOUT};
use crate::transport::{self, Addresses, DirectSession, Inbound, Ingress, Security, Stream};
use anyhow::{ensure, Context, Result};
use futures::StreamExt;
use serde_json::json;
use std::{future::Future, sync::{Arc, atomic::{AtomicU8, Ordering}}, time::Duration};
use tokio::{sync::{mpsc, OwnedSemaphorePermit, Semaphore}, time::{timeout, timeout_at, Instant}};

pub(super) const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STREAMS: u8 = 2;
const ADMITTED: u8 = u8::MAX;

pub(super) enum Link<'a> {
    Direct(DirectSession),
    Multiplexed(&'a PreLogin),
}

impl Link<'_> {
    pub(super) async fn wait<T>(&self, operation: impl Future<Output = T>) -> Result<T> {
        match self {
            Self::Direct(_) => Ok(operation.await),
            Self::Multiplexed(gate) => gate.wait(operation).await,
        }
    }
}

// Take ownership of the handshake permit so no caller can release it before
// reserving a control slot. Work sockets never consume a control slot.
fn reserve(handshake: OwnedSemaphorePermit, capacity: Arc<Semaphore>) -> Result<OwnedSemaphorePermit> {
    let slot = capacity.try_acquire_owned().context("control session limit reached")?;
    drop(handshake);
    Ok(slot)
}

/// Keep polling the transport while reading the login and serving its work
/// queue. Dropping either side cancels the other in this same task.
pub(crate) async fn multiplexed(
    streams: impl futures::Stream<Item = Result<Inbound>>, cfg: &Config,
    services: Services, ingress: Ingress, handshake: OwnedSemaphorePermit, capacity: Arc<Semaphore>,
) -> Result<()> {
    let _slot = reserve(handshake, capacity)?;
    let gate = PreLogin::new();
    let (tx, mut rx) = mpsc::channel(INBOUND_CAPACITY);
    let driver = async {
        futures::pin_mut!(streams);
        while let Some(item) = streams.next().await {
            let item = item?;
            gate.accept_stream()?;
            transport::dispatch(&tx, item).await?;
        }
        Ok(())
    };
    let control = async {
        let (stream, first, peer) = timeout(TIMEOUT, async {
            let mut item = rx.recv().await.context("mux closed before login")?;
            let first = item.read_first().await?;
            ensure!(first.kind == b'o', "expected login");
            Ok::<_, anyhow::Error>((item.stream, first, item.addresses.0))
        }).await.context("reading control login timed out")??;
        super::run((stream,first), rx, cfg, services, Link::Multiplexed(&gate), peer, ingress).await
    };
    tokio::select! {
        result = driver => result,
        result = control => result,
    }
}

/// Non-multiplexed control, work and visitor sockets share the first frame
/// decoder. Only a control login creates a session and a bounded queue.
#[expect(clippy::too_many_arguments, reason = "only a login exchanges the handshake permit for session capacity, while other sockets route by security identity")]
pub(crate) async fn independent(
    mut stream: Stream, endpoints: Addresses, security: Security, cfg: &Config,
    services: Services, ingress: Ingress, handshake: OwnedSemaphorePermit, capacity: Arc<Semaphore>,
) -> Result<()> {
    let frame = timeout(TIMEOUT, frp_wire::session::first(&mut stream)).await??;
    match frame.kind {
        b'o' => {
            let _slot = reserve(handshake, capacity)?;
            let (sender, incoming) = mpsc::channel(INBOUND_CAPACITY);
            let link = Link::Direct(DirectSession { sender, security });
            super::run((stream, frame), incoming, cfg, services, link, endpoints.0, ingress).await
        }
        b'w' | b'v' => {
            let run = frame.body["run_id"].as_str().unwrap_or("");
            match services.direct.route(run, security).await {
                Ok(slot) => {
                    slot.send(Inbound { stream, first: Some(frame), addresses: endpoints });
                    Ok(())
                }
                Err(error) => {
                    let message = if cfg.detailed_errors_to_client() { error.to_string() } else { "connection refused".into() };
                    let (response, body) = if frame.kind == b'w' {
                        (b's', json!({"error":message}))
                    } else {
                        (b'3', json!({"error":message,"proxy_name":frame.body["proxy_name"]}))
                    };
                    super::send_rejection(&mut stream, frame.negotiation.format, response, body).await
                }
            }
        }
        _ => anyhow::bail!("unexpected first message on a physical connection"),
    }
}

pub(super) struct PreLogin {
    deadline: Instant,
    accepted: AtomicU8,
}

impl PreLogin {
    fn new() -> Self {
        Self { deadline: Instant::now() + LOGIN_TIMEOUT, accepted: AtomicU8::new(0) }
    }

    // Both futures run on the same task. Only the driver increments the
    // count. Closing a stream never replenishes the pre-login allowance.
    fn accept_stream(&self) -> Result<()> {
        let count = self.accepted.load(Ordering::Relaxed);
        if count == ADMITTED { return Ok(()); }
        ensure!(count < MAX_STREAMS, "too many streams before login");
        ensure!(Instant::now() < self.deadline, "multiplexed login timed out");
        self.accepted.store(count + 1, Ordering::Relaxed);
        Ok(())
    }

    pub(super) async fn wait<T>(&self, admission: impl Future<Output = T>) -> Result<T> {
        ensure!(Instant::now() < self.deadline, "multiplexed login timed out");
        timeout_at(self.deadline, admission).await.context("multiplexed login timed out")
    }

    pub(super) fn admitted(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, "multiplexed login timed out");
        self.accepted.store(ADMITTED, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frp_wire::{session::Format, websocket::BoxedIo};
    use tokio::time::{advance, sleep};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test(start_paused = true)]
    async fn stream_budget_and_deadline_end_at_admission() {
        let gate = PreLogin::new();
        gate.accept_stream().unwrap();
        gate.accept_stream().unwrap();
        assert!(gate.accept_stream().is_err());
        let another = PreLogin::new();
        advance(Duration::from_secs(9)).await;
        another.wait(sleep(Duration::from_secs(20))).await.unwrap();
        another.admitted().unwrap();
        advance(Duration::from_secs(2)).await;
        for _ in 0..10 { another.accept_stream().unwrap(); }
        assert!(gate.admitted().is_err());
        let expired = PreLogin::new();
        advance(Duration::from_secs(9)).await;
        assert!(expired.wait(sleep(Duration::from_secs(22))).await.is_err());
        assert!(expired.accept_stream().is_err());
        assert!(expired.admitted().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_rejection_writes_are_bounded() {
        for format in [Format::V1, Format::V2Binary] {
            for kind in *b"1s3" {
                let (_peer, server) = tokio::io::duplex(1);
                let server: BoxedIo = Box::new(server);
                let mut stream = Stream::Right(server.compat());
                let start = Instant::now();
                let err = crate::session::send_rejection(&mut stream, format, kind, json!({"error":"denied"}))
                    .await.unwrap_err();
                assert!(err.is::<tokio::time::error::Elapsed>());
                assert_eq!(start.elapsed(), Duration::from_secs(5));
            }
        }
    }
}
