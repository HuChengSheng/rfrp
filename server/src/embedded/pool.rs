//! Bounded, host-controlled admission for virtual clients.
use super::LinkServer;
use anyhow::{ensure, Context, Result};
use frp_wire::virtual_link::{channel, Identity, VirtualConnector, VirtualListener};
use futures::{stream::FuturesUnordered, StreamExt};
use std::{collections::HashSet, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{timeout_at, Instant},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Clone)]
pub struct VirtualPool(mpsc::Sender<Request>);

pub struct VirtualIncoming {
    limit: usize,
    requests: mpsc::Receiver<Request>,
}

struct Request {
    listener: VirtualListener,
    lease: VirtualLease,
    stop: oneshot::Receiver<Option<Instant>>,
    finished: oneshot::Sender<Result<DrainOutcome>>,
    reply: oneshot::Sender<Result<VirtualLease>>,
}

/// The host keeps this lease, and hands only connector clones to the client.
/// Dropping the lease revokes all of those connectors.
#[must_use = "dropping the lease revokes the virtual identity"]
pub struct VirtualLease {
    connector: VirtualConnector,
    stop: oneshot::Sender<Option<Instant>>,
    finished: oneshot::Receiver<Result<DrainOutcome>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainOutcome {
    /// Immediate shutdown or the virtual transport ended.
    Closed,
    /// Listener tasks and tracked gateway streams have finished.
    Drained,
    /// The drain budget expired and outstanding streams were cancelled.
    TimedOut,
}

/// Start the gateway's serve_pool future before awaiting the first attach.
pub fn virtual_pool(limit: usize) -> Result<(VirtualPool, VirtualIncoming)> {
    ensure!((1..=crate::MAX_SESSIONS).contains(&limit),
        "virtual pool limit must be between 1 and {}", crate::MAX_SESSIONS);
    let (tx, requests) = mpsc::channel(limit.min(32));
    Ok((VirtualPool(tx), VirtualIncoming { limit, requests }))
}

impl VirtualPool {
    pub async fn attach(&self, user: &str, client_id: &str) -> Result<VirtualLease> {
        let slot = self.0.reserve().await.context("virtual gateway stopped")?;
        let (connector, listener) = channel(user, client_id)?;
        let (stop_tx, stop) = oneshot::channel();
        let (finished, finished_rx) = oneshot::channel();
        let (reply, result) = oneshot::channel();
        let lease = VirtualLease { connector, stop: stop_tx, finished: finished_rx };
        slot.send(Request { listener, lease, stop, finished, reply });
        result.await.context("virtual gateway stopped during admission")?
    }
}

impl VirtualLease {
    pub fn connector(&self) -> VirtualConnector {
        self.connector.clone()
    }

    /// Revoke immediately, waiting for the gateway to release the identity.
    pub async fn close(self) -> Result<()> {
        self.finish(None).await.map(drop)
    }

    /// Withdraw ingress and wait for TCP, HTTP(S), TCPMUX and STCP streams.
    /// UDP associations and XTCP peer streams are outside this gateway drain.
    pub async fn drain(self, grace: Duration) -> Result<DrainOutcome> {
        let deadline = Instant::now().checked_add(grace).context("virtual drain deadline overflow")?;
        self.finish(Some(deadline)).await
    }

    async fn finish(self, deadline: Option<Instant>) -> Result<DrainOutcome> {
        self.stop.send(deadline).map_err(|_| anyhow::anyhow!("virtual gateway already stopped"))?;
        self.finished.await.context("virtual gateway stopped during shutdown")?
    }
}

impl VirtualIncoming {
    pub(super) async fn serve(mut self, server: LinkServer) -> Result<()> {
        let mut active = HashSet::<Identity>::new();
        let mut links = FuturesUnordered::new();
        let mut accepting = true;
        while accepting || !links.is_empty() {
            tokio::select! {
                biased;
                Some((id, finished, result)) = links.next(), if !links.is_empty() => {
                    active.remove(&id);
                    let _ = oneshot::Sender::send(finished, result);
                }
                request = self.requests.recv(), if accepting => {
                    let Some(request) = request else { accepting = false; continue };
                    let Request { listener, lease, stop, finished, reply } = request;
                    let id = listener.identity().clone();
                    if active.contains(&id) {
                        let _ = reply.send(Err(anyhow::anyhow!("virtual identity already attached")));
                    } else if active.len() == self.limit {
                        let _ = reply.send(Err(anyhow::anyhow!("virtual pool capacity reached")));
                    } else if reply.send(Ok(lease)).is_ok() {
                        active.insert(id.clone());
                        let link = server.clone();
                        links.push(async move {
                            let result = link.serve_link(listener, Some(stop)).await;
                            (id, finished, result)
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// Track listener tasks separately from the control worker. They may still own
/// a socket for one or more polls after aborting the worker that spawned them.
#[derive(Clone, Default)]
pub(crate) struct Lifecycle {
    pub(crate) draining: CancellationToken,
    pub(crate) stopped: CancellationToken,
    pub(crate) tasks: TaskTracker,
}

impl Lifecycle {
    // Register first, then check shutdown. A concurrent shutdown either sees
    // the token in its wait set or the stream cannot enter the relay.
    pub(crate) fn enter(&self) -> Result<tokio_util::task::task_tracker::TaskTrackerToken> {
        let guard = self.tasks.token();
        ensure!(!self.draining.is_cancelled(), "virtual identity is draining");
        Ok(guard)
    }

    pub(super) async fn shutdown(&self, command: Option<oneshot::Receiver<Option<Instant>>>) -> DrainOutcome {
        let Some(command) = command else { return std::future::pending().await };
        let Ok(Some(deadline)) = command.await else { return DrainOutcome::Closed };
        self.draining.cancel();
        if timeout_at(deadline, self.released()).await.is_ok() {
            DrainOutcome::Drained
        } else {
            DrainOutcome::TimedOut
        }
    }

    pub(super) async fn released(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}
