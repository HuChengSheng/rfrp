//! Spare sockets belong to one authenticated control run. Never wait for a
//! standby write or read in the control loop, including during keepalive.
use super::*;
use futures::FutureExt;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::task::Poll;
use tokio::io::ReadBuf;
use tokio::time::timeout_at;

pub(super) struct Pool {
    pub(super) stats: Arc<PoolStats>,
    requested: Option<usize>,
    revision: Option<u64>,
    pub(super) limit: usize,
    pub(super) limit_revision: Option<u64>,
    idle: VecDeque<Wire>,
    handshakes: JoinSet<Result<Option<Wire>>>,
}

impl Pool {
    pub(super) fn new(limit: usize, stats: Arc<PoolStats>) -> Self {
        stats.policy.lock().unwrap().limit = limit;
        Self {
            limit,
            stats,
            requested: None,
            revision: None,
            limit_revision: None,
            idle: VecDeque::new(),
            handshakes: JoinSet::new(),
        }
    }

    fn publish(&self) {
        self.stats.idle.store(self.idle.len(), Ordering::Release);
    }

    pub(super) async fn shutdown(&mut self) {
        self.idle.clear();
        self.publish();
        self.handshakes.shutdown().await;
    }

    pub(super) fn dynamic(&self) -> bool {
        self.revision.is_some()
    }

    pub(super) fn set_limit(&mut self, limit: usize, revision: u64) {
        self.idle.clear();
        self.handshakes = JoinSet::new();
        self.limit = limit;
        self.limit_revision = Some(revision);
        let mut policy = self.stats.policy.lock().unwrap();
        policy.limit = limit;
        policy.limit_revision = Some(revision);
        policy.pending = true;
        self.publish();
    }

    // After a batch commits, no idle socket or pending heartbeat from the
    // old pool may return. Active relays are owned by the control session.
    pub(super) fn resize(&mut self, revision: u64, requested: usize) -> usize {
        self.idle.clear();
        self.handshakes = JoinSet::new();
        self.requested = Some(requested);
        self.revision = Some(revision);
        let target = requested.min(self.limit);
        // Publish the new policy and reset the idle gauge together. Ordinary
        // assignments and refills only touch the atomic counters.
        let mut policy = self.stats.policy.lock().unwrap();
        *policy = PoolPolicy {
            requested: Some(requested), limit: self.limit, dynamic: true,
            revision: Some(revision), pending: revision != 0,
            limit_revision: self.limit_revision,
        };
        self.publish();
        target
    }

    pub(super) fn confirm(&self, revision: u64) {
        if self.revision == Some(revision) {
            self.stats.policy.lock().unwrap().pending = false;
        }
    }

    pub(super) fn confirm_limit(&self, revision: u64) {
        if self.limit_revision == Some(revision) {
            self.stats.policy.lock().unwrap().pending = false;
        }
    }

    pub(super) fn admit(&mut self, requested: usize, revision: Option<u64>, mut wire: Wire) {
        if self.revision != revision || !(1..=crate::config::MAX_POOL_COUNT).contains(&requested)
            || self.requested.is_some_and(|n| n != requested)
        {
            return;
        }
        let target = requested.min(self.limit);
        // At most one reply can be pending when the gateway disables pooling.
        if self.idle.len() + self.handshakes.len() >= target.max(1) {
            return;
        }
        if self.requested.is_none() {
            self.requested = Some(requested);
            self.stats.policy.lock().unwrap().requested = Some(requested);
        }
        self.handshakes.spawn(async move {
            send(&mut wire, &Message::StandingBy { pool_count: target }).await?;
            Ok((target != 0).then_some(wire))
        });
    }

    pub(super) fn take(&mut self) -> Option<Wire> {
        // Accept and idle EOF can both be ready in the same select! turn.
        // No peer bytes are legal until the Open has actually been sent.
        while let Some(mut wire) = self.idle.pop_front() {
            if wire.read(&mut [0]).now_or_never().is_none() {
                self.stats.prewarmed.fetch_add(1, Ordering::Relaxed);
                self.publish();
                return Some(wire);
            }
        }
        self.publish();
        None
    }

    pub(super) fn heartbeat(&mut self) {
        // Ping and Open cannot overlap on a socket. While waiting for the
        // reply, an arriving visitor can still use the on-demand path.
        for mut wire in self.idle.drain(..) {
            self.handshakes.spawn(async move {
                timeout(DEADLINE, async {
                    send(&mut wire, &Message::Ping {}).await?;
                    ensure!(matches!(recv(&mut wire).await?, Message::Pong {}), "invalid standby reply");
                    Ok::<_, anyhow::Error>(())
                }).await??;
                Ok(Some(wire))
            });
        }
        self.publish();
    }

    pub(super) async fn maintain(&mut self) {
        tokio::select! {
            Some(result) = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                if let Ok(Ok(Some(wire))) = result {
                    self.idle.push_back(wire);
                }
            }
            index = poll_fn(|cx| {
                // No data is legal before an assignment or a heartbeat. Drop
                // EOF, protocol violations and socket errors as soon as seen.
                for (i, wire) in self.idle.iter_mut().enumerate() {
                    let mut byte = [0];
                    if std::pin::Pin::new(wire).poll_read(cx, &mut ReadBuf::new(&mut byte)).is_ready() {
                        return Poll::Ready(i);
                    }
                }
                Poll::Pending
            }) => { self.idle.remove(index); }
        }
        self.publish();
    }
}

pub(super) async fn assign(
    mut wire: Wire,
    run: &str,
    ticket: String,
    service: &str,
    expires: Instant,
) -> Result<(Option<Wire>, Option<Outcome>)> {
    let message = timeout_at(expires, async {
        send(&mut wire, &Message::Open { ticket: ticket.clone(), service: service.into() }).await?;
        recv(&mut wire).await
    }).await.context("standby assignment deadline exceeded")??;
    match message {
        Message::Work { version: VERSION, run: owner, ticket: id, service: name, backend_ready, backend }
            if owner == run && id == ticket && name == service && Instant::now() < expires =>
        {
            Ok((backend_ready.then_some(wire), backend))
        }
        _ => bail!("unexpected native standby assignment response"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn admitted(pool: &mut Pool, count: usize) -> tokio::io::DuplexStream {
        let (server, mut peer) = tokio::io::duplex(512);
        pool.admit(count, pool.revision, Box::new(server));
        timeout(Duration::from_secs(1), pool.maintain()).await.unwrap();
        assert!(matches!(recv(&mut peer).await.unwrap(), Message::StandingBy { pool_count }
            if pool_count == count.min(pool.limit)));
        peer
    }

    #[tokio::test]
    async fn stale_or_unsolicited_data_retires_the_spare_and_releases_capacity() {
        let stats = Arc::new(PoolStats::default());
        let mut pool = Pool::new(1, stats.clone());
        let mut peer = admitted(&mut pool, 2).await;
        for n in [0, 2, 3, 17] {
            let (server, mut other) = tokio::io::duplex(512);
            pool.admit(n, None, Box::new(server));
            assert_eq!(other.read(&mut [0]).await.unwrap(), 0);
        }
        assert_eq!(stats.snapshot()["idle_work_connections"], 1);
        peer.write_all(b"unexpected").await.unwrap();
        timeout(Duration::from_secs(1), pool.maintain()).await.unwrap();
        assert!(pool.take().is_none());
        assert_eq!(stats.snapshot()["idle_work_connections"], 0);
        drop(admitted(&mut pool, 2).await);
        timeout(Duration::from_secs(1), pool.maintain()).await.unwrap();
        assert!(pool.take().is_none());
        let mut peer = admitted(&mut pool, 2).await;
        drop(pool);
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn resizing_retires_heartbeats_and_stale_handshakes_even_if_count_returns() {
        let mut pool = Pool::new(2, Arc::default());
        assert!(pool.stats.snapshot()["pool_policy"]["requested"].is_null());
        assert_eq!(pool.resize(0, 3), 2);
        assert_eq!(pool.stats.snapshot()["pool_policy"], serde_json::json!({
            "requested":3, "limit":2, "revision":0, "dynamic":true, "pending":false
        }));
        let mut peer = admitted(&mut pool, 3).await;
        pool.heartbeat();
        assert!(matches!(recv(&mut peer).await.unwrap(), Message::Ping {}));
        let (server, mut joining) = tokio::io::duplex(256);
        pool.admit(3, Some(0), Box::new(server));
        assert!(matches!(recv(&mut joining).await.unwrap(), Message::StandingBy { pool_count: 2 }));
        assert_eq!(pool.resize(2, 0), 0);
        for old in [&mut peer, &mut joining] {
            assert_eq!(timeout(DEADLINE, old.read(&mut [0])).await.unwrap().unwrap(), 0);
        }
        assert_eq!(pool.resize(3, 3), 2);
        pool.confirm(2);
        assert_eq!(pool.stats.snapshot()["pool_policy"]["pending"], true);
        pool.confirm(3);
        assert_eq!(pool.stats.snapshot()["pool_policy"]["pending"], false);
        for stale in [Some(0), Some(2), None] {
            let (server, mut other) = tokio::io::duplex(256);
            pool.admit(3, stale, Box::new(server));
            assert_eq!(other.read(&mut [0]).await.unwrap(), 0);
        }
        assert!(pool.take().is_none());
        let _active = admitted(&mut pool, 3).await;
        let _leased = pool.take().unwrap();
        pool.resize(4, 0);
        assert_eq!(pool.stats.snapshot()["prewarmed_connections"], 1);
        assert_eq!(pool.stats.snapshot()["idle_work_connections"], 0);
    }

    #[tokio::test]
    async fn closing_standby_cannot_steal_a_simultaneous_accept() {
        let stats = Arc::new(PoolStats::default());
        let mut pool = Pool::new(2, stats.clone());
        let first = admitted(&mut pool, 2).await;
        let mut second = admitted(&mut pool, 2).await;
        drop(first);
        let mut good = pool.take().unwrap();
        good.write_all(b"ok").await.unwrap();
        let mut reply = [0; 2];
        second.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ok");
        drop(admitted(&mut pool, 2).await);
        assert!(pool.take().is_none());
        assert_eq!(stats.snapshot()["prewarmed_connections"], 1);
        assert_eq!(stats.snapshot()["idle_work_connections"], 0);
    }

    #[tokio::test]
    async fn heartbeat_must_finish_before_single_use_assignment() {
        let stats = Arc::new(PoolStats::default());
        let mut pool = Pool::new(4, stats.clone());
        let mut peer = admitted(&mut pool, 1).await;
        pool.heartbeat();
        assert!(pool.take().is_none());
        assert!(matches!(recv(&mut peer).await.unwrap(), Message::Ping {}));
        send(&mut peer, &Message::Pong {}).await.unwrap();
        timeout(Duration::from_secs(1), pool.maintain()).await.unwrap();
        let wire = pool.take().unwrap();
        assert!(pool.take().is_none());
        assert_eq!(stats.snapshot()["prewarmed_connections"], 1);
        let assign = assign(wire, "run", "ticket".into(), "docs", Instant::now() + DEADLINE);
        let reply = async {
            let Message::Open { ticket, service } = recv(&mut peer).await.unwrap() else { panic!() };
            send(&mut peer, &Message::Work {
                version: VERSION, run: "run".into(), ticket, service, backend_ready: true, backend: None,
            }).await.unwrap();
        };
        let (assigned, _) = tokio::join!(assign, reply);
        assert!(assigned.unwrap().0.is_some());
    }

    #[tokio::test]
    async fn stale_mismatched_or_failed_work_cannot_claim_the_assignment() {
        for (run, ticket, name, ready) in [
            ("old", "once", "docs", true),
            ("run", "other", "docs", true),
            ("run", "once", "db", true),
            ("run", "once", "docs", false),
        ] {
            let (wire, mut peer) = tokio::io::duplex(512);
            send(&mut peer, &Message::Work {
                version: VERSION, run: run.into(), ticket: ticket.into(),
                service: name.into(), backend_ready: ready, backend: None,
            }).await.unwrap();
            let result = assign(Box::new(wire), "run", "once".into(), "docs", Instant::now() + DEADLINE).await;
            if ready {
                assert!(result.is_err());
            } else {
                assert!(matches!(result, Ok((None, None))));
            }
        }
        let (wire, _silent) = tokio::io::duplex(512);
        assert!(assign(Box::new(wire), "run", "once".into(), "docs", Instant::now()).await.is_err());
    }
}
