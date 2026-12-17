use super::{Destination, Visitor};
use crate::config::NatTraversal;
use crate::session::xtcp::{self, Control};
use crate::status::paths::{Reason, VisitorPath, Step};
use anyhow::{Context, Result};
use frp_wire::work_v1;
use frp_wire::websocket::BoxedIo;
use tokio::io::{AsyncBufReadExt, BufReader};
use futures::{stream::FuturesUnordered, StreamExt};
use crate::xtcp_retry::{Scheduler, Settings};
use std::{future::Future, sync::{Arc, Mutex}, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{timeout_at, Instant},
};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

#[derive(Clone)]
enum State {
    Idle,
    Connected(xtcp::Tunnel),
    Failed { retry_at: Instant },
    Closed { retry_at: Instant },
}

impl State {
    fn fallback_reason(&self, now: Instant, fast: bool, waiting: bool) -> Option<Reason> {
        if !fast { return None; }
        match self {
            // An attempt can fail after the cooldown. Its own waiters
            // still saw the failure. The next request can retry at once.
            Self::Failed { retry_at } if waiting || now < *retry_at => Some(Reason::DirectError),
            // A previously healthy tunnel may have outlived its cooldown.
            // Do not start a fresh ten-second delay at disconnection.
            Self::Closed { retry_at } if now < *retry_at => Some(Reason::DirectClosed),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(super) enum Fallback {
    Stcp(Arc<Destination>),
    Xtcp(std::sync::Weak<Direct>),
}

struct Edge {
    next: Option<Fallback>,
    revoked: CancellationToken,
}

// A stream is tied only to the edges it actually traversed. No per-stream
// task, and no cancellation queue for the common primary-direct path.
#[derive(Default)]
pub(super) struct Handoffs {
    edges: Option<FuturesUnordered<WaitForCancellationFutureOwned>>,
    direct: Option<CancellationToken>,
}

impl Handoffs {
    fn follow(&mut self, edge: CancellationToken) {
        self.edges.get_or_insert_with(FuturesUnordered::new).push(edge.cancelled_owned());
    }

    pub(super) async fn revoked(&mut self) {
        match (&mut self.edges, &self.direct) {
            (Some(tokens), Some(epoch)) => tokio::select! {
                _ = tokens.next() => {}
                _ = epoch.cancelled() => {}
            },
            (Some(tokens), None) => { tokens.next().await; }
            (None, Some(epoch)) => epoch.cancelled().await,
            (None, None) => std::future::pending().await,
        }
    }
}

// At most one pending wakeup per visitor. Deadlines may be coalesced
// only among callers admitted by the same live peer policy.
struct Demand {
    deadline: Instant,
    epoch: CancellationToken,
}

impl Demand {
    fn submit(slot: &watch::Sender<Option<Self>>, deadline: Instant, epoch: &CancellationToken) {
        slot.send_if_modified(|queued| {
            if epoch.is_cancelled() { return false; }
            match queued {
                Some(previous) if !previous.epoch.is_cancelled() => {
                    previous.deadline = previous.deadline.max(deadline);
                }
                _ => *queued = Some(Self { deadline, epoch: epoch.clone() }),
            }
            // A retry with the same deadline still needs to wake the worker.
            true
        });
    }

    fn live(&self, now: Instant) -> bool {
        self.deadline > now && !self.epoch.is_cancelled()
    }
}

pub(super) struct Direct {
    ready: watch::Receiver<State>,
    demand: watch::Sender<Option<Demand>>,
    target: Arc<Destination>,
    edge: Mutex<Edge>,
    path: Option<Arc<VisitorPath>>,
    scheduler: Arc<Scheduler>,
}

pub(super) struct Policy {
    updates: mpsc::Sender<Change>,
    scheduler: Arc<Scheduler>,
}

struct Change {
    nat: Option<NatTraversal>,
    peer_timeout: Option<u32>,
    retry: Settings,
    applied: oneshot::Sender<()>,
}

impl Policy {
    pub(super) fn update_timing(&self, next: &Visitor) {
        self.scheduler.update(next.into(), false);
    }

    pub(super) async fn replace(&self, next: &Visitor) -> bool {
        let (tx, rx) = oneshot::channel();
        self.updates.send(Change {
            nat: next.nat_traversal.clone(), peer_timeout: next.rfrp_peer_timeout,
            retry: next.into(), applied: tx,
        }).await.is_ok() && rx.await.is_ok()
    }
}

pub(super) fn start(
    control: Control,
    quic: frp_wire::quic::Options,
    mut cfg: Visitor,
    target: Arc<Destination>,
    fallback: Option<Fallback>,
    path: Option<Arc<VisitorPath>>,
) -> (Direct, Policy, impl Future<Output = ()>) {
    let (updates, mut policies) = mpsc::channel(1);
    let scheduler = path.as_ref().map_or_else(|| Arc::new(Scheduler::new(&cfg)), |p| p.scheduler.clone());
    let policy = Policy { updates, scheduler: scheduler.clone() };
    let (state, ready) = watch::channel(State::Idle);
    let (demand, mut requests) = watch::channel(None::<Demand>);
    let timing = scheduler.clone();
    let name = target.name.clone();
    let log = target.log.clone();
    let observation = path.clone();
    let worker = async move {
        loop {
            // Changing the local peer policy cancels discovery, waits and
            // keepalive for this tunnel only. Retain the hourly attempt budget.
            let serve = async {
                loop {
                    let demand = tokio::select! {
                        biased;
                        changed = requests.changed() => { if changed.is_err() { return; } true }
                        _ = scheduler.due(false) => false,
                    };
                    if demand { scheduler.due(true).await; }
                    let now = Instant::now();
                    // A failed attempt can leave a retry queued through the 10 s
                    // cooldown. Coalesce requests, but never start a fresh lookup for
                    // an expired caller. Keep an already running negotiation alive
                    // across fallback, and keep independent keepalive scheduling.
                    if demand && (!requests.borrow_and_update().as_ref().is_some_and(|d| d.live(now))
                        || state.receiver_count() <= 1) {
                        continue;
                    }
                    let Some(earliest) = scheduler.begin(now, demand) else { continue };
                    let connection = xtcp::connect(&control, quic, &cfg, &name, &log,
                                                   observation.as_deref()).await;
                    // Count the shared negotiation once, never individual caller timeouts.
                    scheduler.negotiated(connection.is_ok());
                    if let Some(path) = &observation {
                        let failure = connection.as_ref().err().and_then(xtcp::strategy_failure);
                        path.negotiated(connection.is_ok(), now.elapsed(), failure);
                    }
                    match connection {
                        Ok(connection) => {
                            state.send_replace(State::Connected(connection.clone()));
                            // A caller may already have fallen back while we were negotiating.
                            requests.borrow_and_update();
                            connection.closed().await;
                            if let Some(path) = &observation { path.closed(connection.close_cause()); }
                            state.send_replace(State::Closed { retry_at: earliest });
                        }
                        Err(error) => {
                            log.warn(format_args!("[{}] XTCP negotiation ended: {error:#}", cfg.name));
                            // Wake every waiter with the same decision. Retain only
                            // the retry boundary, never gateway diagnostics or keys.
                            state.send_replace(State::Failed { retry_at: earliest });
                        }
                    }
                }
            };
            let change = tokio::select! {
                biased;
                change = policies.recv() => change,
                _ = serve => return,
            };
            let Some(Change { nat, peer_timeout, retry, applied }) = change else { return };
            // Remove the old tunnel before issuing a new admission token.
            // Offers queued against the retired token are ignored by the worker.
            let previous = state.send_replace(State::Idle);
            scheduler.update(retry, true);
            if let State::Connected(conn) = &previous { conn.revoke(); }
            cfg.nat_traversal = nat;
            cfg.rfrp_peer_timeout = peer_timeout;
            if let Some(path) = &observation {
                path.policy_changed(cfg.nat_traversal.as_ref(), peer_timeout);
            }
            let _ = applied.send(());
            if let State::Connected(conn) = previous {
                // Keep the KCP driver alive briefly to flush the close frame.
                let _ = tokio::time::timeout(Duration::from_secs(1), conn.closed()).await;
            }
        }
    };
    (
        Direct {
            ready,
            demand,
            target,
            edge: Mutex::new(Edge { next: fallback, revoked: CancellationToken::new() }),
            path,
            scheduler: timing,
        },
        policy, worker,
    )
}

// Keep the first decoded application byte in the reader. The caller's
// socket is not polled until a single path has been selected.
async fn first_byte(io: BoxedIo, deadline: Instant) -> Result<BoxedIo, (Reason, anyhow::Error)> {
    let mut reader = BufReader::with_capacity(1, io);
    match timeout_at(deadline, reader.fill_buf()).await {
        Ok(Ok([])) => Err((Reason::FirstByteError, anyhow::anyhow!("XTCP backend closed before greeting"))),
        Ok(Ok(_)) => Ok(Box::new(reader)),
        Ok(Err(e)) => Err((Reason::FirstByteError, e.into())),
        Err(e) => Err((Reason::FirstByteTimeout, e.into())),
    }
}

impl Direct {
    pub(super) fn caller_reset(&self) {
        if let Some(path) = &self.path { path.caller_reset(); }
    }

    pub(super) fn rewire(&self, cfg: &Visitor, next: Option<Fallback>, info: Option<(String, &str)>) {
        let mut edge = self.edge.lock().unwrap();
        edge.revoked.cancel();
        *edge = Edge { next, revoked: CancellationToken::new() };
        if let Some(path) = &self.path {
            path.rewire(cfg, info);
        } else {
            self.scheduler.update(cfg.into(), false);
        }
    }

    async fn open(&self, deadline: Instant, fast: bool, epoch: &CancellationToken)
        -> Result<(xtcp::PeerStream, xtcp::Tunnel), (Reason, anyhow::Error)>
    {
        let mut ready = self.ready.clone();
        let mut waiting = false;
        let failed = |error| (Reason::DirectError, error);
        loop {
            let snapshot = ready.borrow_and_update().clone();
            // A ready notification and revocation can race inside one poll.
            if epoch.is_cancelled() {
                return Err(failed(anyhow::anyhow!("XTCP direct policy retired")));
            }
            if let Some(reason) = snapshot.fallback_reason(Instant::now(), fast, waiting) {
                return Err((reason, anyhow::anyhow!("XTCP direct path unavailable")));
            }
            if let State::Connected(conn) = snapshot {
                if !conn.is_closed() {
                    let stream = tokio::select! {
                        biased;
                        change = ready.changed() => {
                            change.context("XTCP visitor stopped").map_err(failed)?;
                            continue;
                        }
                        result = conn.open() => result,
                    };
                    if !conn.is_closed() { return Ok((stream.map_err(failed)?, conn)); }
                }
                // Wait for the worker to publish the closure before deciding
                // whether to retry. No application bytes have been sent.
                ready.changed().await.context("XTCP visitor stopped").map_err(failed)?;
                continue;
            }
            Demand::submit(&self.demand, deadline, epoch);
            waiting = true;
            ready.changed().await.context("XTCP visitor stopped").map_err(failed)?;
        }
    }

    pub(super) async fn open_work(self: &Arc<Self>) -> Result<(frp_wire::websocket::BoxedIo, Option<xtcp::Tunnel>, Handoffs)> {
        // Transfer admission, never bytes. Only the visitor that opens the
        // work stream applies its secret, encryption and compression.
        let mut current = self.clone();
        let mut steps = Vec::new();
        let mut handoffs = Handoffs::default();
        let mut tried_fallback;
        let result = loop {
            // Timing changes preserve this deadline. A different successor
            // invalidates the admission instead of forwarding to a new peer.
            let ((policy, direct_epoch), revoked) = {
                let edge = current.edge.lock().unwrap();
                (current.scheduler.admission(), edge.revoked.clone())
            };
            let start = Instant::now();
            if policy.relay_only {
                // Never issue a demand, run a pre-check or follow another
                // XTCP node. The effective graph was checked after Store merge.
                let target = {
                    let edge = current.edge.lock().unwrap();
                    anyhow::ensure!(!revoked.is_cancelled(), "XTCP fallback changed during admission");
                    let Some(Fallback::Stcp(target)) = &edge.next else {
                        anyhow::bail!("XTCP relay-only destination unavailable");
                    };
                    if let Some(path) = &current.path {
                        steps.push(Step::new(path.clone(), Some(Reason::RelayOnly), start, policy));
                    }
                    target.clone()
                };
                tried_fallback = true;
                handoffs.follow(revoked);
                break open_relay(&target, &mut handoffs).await;
            }
            let deadline = start + Duration::from_millis(policy.direct_timeout_ms);
            let pending = current.path.as_ref().map(|path| path.waiting());
            let admit = async {
                let (stream, tunnel) = timeout_at(deadline, current.open(deadline, policy.fast_fallback, &direct_epoch)).await
                    .context("waiting for XTCP direct connection")
                    .map_err(|e| (Reason::DirectTimeout, e))??;
                let wrapped = work_v1::wrap(stream, current.target.compression, current.target.encryption_key);
                let io: BoxedIo = Box::new(wrapped.compat());
                let io = if policy.server_first {
                    first_byte(io, deadline).await?
                } else { io };
                Ok::<_, (Reason, anyhow::Error)>((io, tunnel))
            };
            let opened = tokio::select! {
                biased;
                _ = handoffs.revoked() => anyhow::bail!("XTCP fallback withdrawn"),
                _ = revoked.cancelled() => anyhow::bail!("XTCP fallback changed during admission"),
                _ = direct_epoch.cancelled() => None,
                result = admit => Some(result),
            };
            let Some(opened) = opened.filter(|_| !direct_epoch.is_cancelled()) else {
                if let Some(path) = &current.path { path.policy_cancelled(); }
                anyhow::bail!("XTCP direct access withdrawn");
            };
            drop(pending);
            let fallback = {
                let edge = current.edge.lock().unwrap();
                anyhow::ensure!(!revoked.is_cancelled(), "XTCP fallback changed during admission");
                anyhow::ensure!(!direct_epoch.is_cancelled(), "XTCP direct access withdrawn");
                if let Some(path) = &current.path {
                    steps.push(Step::new(path.clone(), opened.as_ref().err().map(|(r, _)| *r), start, policy));
                }
                if opened.is_err() { edge.next.clone() } else { None }
            };
            tried_fallback = fallback.is_some();
            match opened {
                Ok((io, tunnel)) => {
                    handoffs.direct = Some(direct_epoch);
                    break Ok((io, Some(tunnel)));
                }
                Err((_, error)) => {
                    let Some(fallback) = fallback else { break Err(error) };
                    handoffs.follow(revoked);
                    match fallback {
                        Fallback::Stcp(target) => break open_relay(&target, &mut handoffs).await,
                        Fallback::Xtcp(next) => match next.upgrade() {
                            Some(next) => current = next,
                            None => break Err(anyhow::anyhow!("XTCP fallback visitor stopped")),
                        },
                    }
                },
            }
        };
        match result {
            Ok((io, tunnel)) => Ok((Step::opened(steps, io, tunnel.is_some()), tunnel, handoffs)),
            Err(error) => {
                Step::failed(steps, tried_fallback);
                Err(error)
            }
        }
    }
}

async fn open_relay(target: &Destination, handoffs: &mut Handoffs) -> Result<(BoxedIo, Option<xtcp::Tunnel>)> {
    let stream = tokio::select! {
        biased;
        _ = handoffs.revoked() => anyhow::bail!("XTCP fallback withdrawn"),
        result = target.open() => result?,
    };
    Ok((Box::new(stream.compat()), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[tokio::test(start_paused = true)]
    async fn xtcp_stale_demand_cannot_extend_or_replace_new_waiters() {
        let (tx, mut rx) = watch::channel(None);
        let old = CancellationToken::new();
        let fresh = CancellationToken::new();
        let now = Instant::now();
        let early = now + Duration::from_secs(1);
        let late = now + Duration::from_secs(10);
        Demand::submit(&tx, late, &old);
        Demand::submit(&tx, early, &old);
        assert!(rx.borrow_and_update().as_ref().unwrap().live(early));
        old.cancel();
        assert!(!rx.borrow().as_ref().unwrap().live(now));
        Demand::submit(&tx, early, &fresh);
        assert!(rx.borrow_and_update().as_ref().unwrap().live(now));
        Demand::submit(&tx, late, &old);
        assert!(!rx.has_changed().unwrap());
        assert!(!rx.borrow().as_ref().unwrap().live(early));
        Demand::submit(&tx, early, &fresh);
        assert!(rx.has_changed().unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_closed_tunnel_only_skips_remaining_cooldown_for_fast_fallback() {
        let retry_at = Instant::now() + Duration::from_secs(4);
        let closed = State::Closed { retry_at };
        let failed = State::Failed { retry_at };
        for waiting in [false, true] {
            assert!(closed.fallback_reason(Instant::now(), false, waiting).is_none());
            assert!(matches!(closed.fallback_reason(Instant::now(), true, waiting), Some(Reason::DirectClosed)));
            assert!(matches!(failed.fallback_reason(Instant::now(), true, waiting), Some(Reason::DirectError)));
            assert!(State::Idle.fallback_reason(Instant::now(), true, waiting).is_none());
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(closed.fallback_reason(Instant::now(), true, true).is_none());
        assert!(closed.fallback_reason(Instant::now(), true, false).is_none());
        assert!(failed.fallback_reason(Instant::now(), true, false).is_none());
        assert!(matches!(failed.fallback_reason(Instant::now(), true, true), Some(Reason::DirectError)));
    }

    #[tokio::test(start_paused = true)]
    async fn xtcp_first_byte_preserves_binary_payload_and_uses_remaining_deadline() {
        use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
        let (local, mut remote) = duplex(32);
        let deadline = Instant::now() + Duration::from_millis(500);
        remote.write_all(b"\0hello").await.unwrap();
        let Ok(mut io) = first_byte(Box::new(local), deadline).await else { panic!("missing greeting") };
        let mut data = [0; 6];
        io.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"\0hello");
        io.write_all(b"client").await.unwrap();
        remote.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"client");
        let (local, remote) = duplex(32);
        tokio::time::advance(Duration::from_millis(450)).await;
        assert!(matches!(first_byte(Box::new(local), deadline).await, Err((Reason::FirstByteTimeout, _))));
        assert_eq!(Instant::now(), deadline);
        drop(remote);
        assert!(matches!(first_byte(Box::new(tokio::io::empty()), deadline).await, Err((Reason::FirstByteError, _))));
    }

    #[test]
    fn xtcp_relay_only_preserves_the_relay_and_retires_shared_direct_streams() {
        let edge = CancellationToken::new();
        let epoch = CancellationToken::new();
        let mut forwarded = Handoffs::default();
        forwarded.follow(edge.clone());
        forwarded.direct = Some(epoch.clone());
        let mut relay = Handoffs::default();
        relay.follow(edge.clone());
        assert!(forwarded.revoked().now_or_never().is_none());
        epoch.cancel();
        assert!(forwarded.revoked().now_or_never().is_some());
        assert!(relay.revoked().now_or_never().is_none());
        edge.cancel();
        assert!(relay.revoked().now_or_never().is_some());
    }

    #[test]
    fn xtcp_rewire_revokes_only_traversed_edges() {
        let first = CancellationToken::new();
        let last = CancellationToken::new();
        let mut direct = Handoffs::default();
        let mut primary = Handoffs::default();
        let mut relay = Handoffs::default();
        primary.follow(first.clone());
        relay.follow(first.clone());
        relay.follow(last.clone());
        assert!(relay.revoked().now_or_never().is_none());
        last.cancel();
        assert!(relay.revoked().now_or_never().is_some());
        assert!(primary.revoked().now_or_never().is_none());
        first.cancel();
        assert!(primary.revoked().now_or_never().is_some());
        assert!(direct.revoked().now_or_never().is_none());
    }
}
