//! Spare sockets belong to one authenticated control run. Never wait for a
//! standby write or read in the control loop, including during keepalive.
mod elastic;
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
    probing: JoinSet<Result<Wire>>,
    retiring: JoinSet<()>,
    auto: bool,
    scale: elastic::Elastic,
    replenished: bool,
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
            probing: JoinSet::new(),
            retiring: JoinSet::new(),
            auto: false,
            scale: elastic::Elastic::new(Instant::now()),
            replenished: false,
        }
    }

    fn publish(&mut self) {
        let idle = self.idle.len() + self.probing.len();
        self.scale.observe(idle, Instant::now());
        self.stats.target.store(self.scale.target, Ordering::Release);
        self.stats.idle.store(self.idle.len(), Ordering::Release);
    }

    pub(super) fn configure(&mut self, auto: bool, requested: usize) {
        self.auto = auto;
        {
            let mut policy = self.stats.policy.lock().unwrap();
            policy.automatic = auto;
            policy.requested = Some(requested);
        }
        self.requested = Some(requested);
        self.scale.reset(requested.min(self.limit), Instant::now());
        self.replenished = false;
        self.publish();
    }

    pub(super) fn restart_window(&mut self) {
        self.scale.reset(self.scale.target, Instant::now());
        self.publish();
    }

    pub(super) fn restore_target(&mut self) {
        if let Some(requested) = self.requested { self.configure(self.auto, requested); }
    }

    pub(super) fn target(&self) -> usize { self.scale.target }

    fn adjust(&mut self, target: usize) -> Message {
        let growing = target > self.scale.target;
        self.scale.epoch += 1;
        self.scale.reset(target, Instant::now());
        self.replenished = !growing;
        while self.idle.len() > target {
            let wire = self.idle.pop_back().unwrap();
            self.retire(wire);
        }
        self.publish();
        Message::PoolTarget { epoch: self.scale.epoch, target }
    }

    fn retire(&mut self, mut wire: Wire) {
        let epoch = self.scale.epoch;
        let target = self.scale.target;
        if self.retiring.len() < crate::config::MAX_POOL_COUNT {
            self.retiring.spawn(async move {
                let _ = timeout(CLOSE_TIMEOUT, async {
                    send(&mut wire, &Message::Retire { epoch, target }).await?;
                    wire.shutdown().await?;
                    Ok::<_, anyhow::Error>(())
                }).await;
            });
        }
    }

    pub(super) fn missed(&mut self) -> Option<Message> {
        if !self.auto || !self.probing.is_empty() { return None; }
        if !self.replenished {
            self.restart_window();
            return None;
        }
        let next = self.scale.miss(self.limit, Instant::now())?;
        Some(self.adjust(next))
    }

    pub(super) fn shrink(&mut self) -> Option<Message> {
        if !self.auto || !self.replenished { return None; }
        let target = self.scale.shrink(Instant::now())?;
        Some(self.adjust(target))
    }

    pub(super) async fn shutdown(&mut self) {
        self.idle.clear();
        self.scale.reset(0, Instant::now());
        self.publish();
        self.probing.shutdown().await;
        self.retiring.shutdown().await;
        self.handshakes.shutdown().await;
    }

    pub(super) fn clear_idle(&mut self) {
        self.scale.reset(0, Instant::now());
        self.replenished = false;
        self.probing = JoinSet::new();
        self.retiring = JoinSet::new();
        self.idle.clear();
        self.handshakes = JoinSet::new();
        self.publish();
    }

    pub(super) fn empty_or_disabled(&self) -> bool {
        self.idle.is_empty() && self.probing.is_empty() && self.handshakes.is_empty() && self.requested.unwrap_or(0) == 0
    }

    pub(super) fn dynamic(&self) -> bool {
        self.revision.is_some()
    }

    pub(super) fn set_limit(&mut self, limit: usize, revision: u64) {
        self.clear_idle();
        self.limit = limit;
        self.restore_target();
        self.limit_revision = Some(revision);
        let mut policy = self.stats.policy.lock().unwrap();
        policy.limit = limit;
        policy.limit_revision = Some(revision);
        policy.pending = true;
        drop(policy);
        self.publish();
    }

    // After a batch commits, no idle socket or pending heartbeat from the
    // old pool may return. Active relays are owned by the control session.
    pub(super) fn resize(&mut self, revision: u64, requested: usize) -> usize {
        self.clear_idle();
        self.configure(self.auto,requested);
        self.requested = Some(requested);
        self.revision = Some(revision);
        let target = requested.min(self.limit);
        // Publish the new policy and reset the idle gauge together. Ordinary
        // assignments and refills only touch the atomic counters.
        let mut policy = self.stats.policy.lock().unwrap();
        *policy = PoolPolicy {
            automatic: self.auto,
            requested: Some(requested), limit: self.limit, dynamic: true,
            revision: Some(revision), pending: revision != 0,
            limit_revision: self.limit_revision,
        };
        drop(policy);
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
        let target = if self.auto { self.scale.target } else { requested.min(self.limit) };
        // At most one reply can be pending when the gateway disables pooling.
        if self.idle.len() + self.handshakes.len() + self.probing.len() >= target.max(1) {
            if self.auto { self.retire(wire); }
            return;
        }
        if self.requested.is_none() {
            if !self.auto { self.scale.reset(target, Instant::now()); }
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
            self.probing.spawn(async move {
                timeout(DEADLINE, async {
                    send(&mut wire, &Message::Ping {}).await?;
                    ensure!(matches!(recv(&mut wire).await?, Message::Pong {}), "invalid standby reply");
                    Ok::<_, anyhow::Error>(())
                }).await??;
                Ok(wire)
            });
        }
        self.publish();
    }

    pub(super) async fn maintain(&mut self) {
        tokio::select! {
            Some(result) = self.probing.join_next(), if !self.probing.is_empty() => {
                if let Ok(Ok(wire)) = result { self.return_idle(wire); }
            }
            Some(_) = self.retiring.join_next(), if !self.retiring.is_empty() => {}
            Some(result) = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                if let Ok(Ok(Some(wire))) = result {
                    self.replenished = true;
                    self.return_idle(wire);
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

    fn return_idle(&mut self, wire: Wire) {
        if self.idle.len() < self.scale.target {
            self.idle.push_back(wire);
        } else {
            self.retire(wire);
        }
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
        send(&mut wire, &Message::Open { ticket: ticket.clone(), service: service.into(), stream: None }).await?;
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
    async fn manual_limit_change_invalidates_old_automatic_slots() {
        let mut pool = Pool::new(16, Arc::default());
        pool.configure(true, 1);
        pool.resize(0, 1);
        let mut peer = admitted(&mut pool, 1).await;
        assert!(pool.missed().is_none());
        assert!(pool.missed().is_some());
        pool.set_limit(0, 1);
        assert_eq!(pool.target(), 0);
        assert!(pool.take().is_none());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        pool.confirm_limit(1);
        pool.set_limit(8, 2);
        pool.confirm_limit(2);
        assert_eq!(pool.target(),1);
        let _spare = admitted(&mut pool, 1).await;
        pool.heartbeat();
        assert!(pool.missed().is_none());
        assert!(pool.missed().is_none());
        assert_eq!(pool.target(),1);
    }

    #[tokio::test]
    async fn automatic_retirement_keeps_surviving_spares_and_hits() {
        let mut pool = Pool::new(16, Arc::default());
        pool.configure(true,1);
        let mut first = admitted(&mut pool,1).await;
        assert!(pool.missed().is_none());
        assert!(matches!(pool.missed(),Some(Message::PoolTarget {target:4,..})));
        let mut extras = Vec::new();
        for _ in 0..3 {
            let (socket,mut peer) = tokio::io::duplex(512);
            pool.admit(1,None,Box::new(socket));
            pool.maintain().await;
            assert!(matches!(recv(&mut peer).await.unwrap(),Message::StandingBy{pool_count:4}));
            extras.push(peer);
        }
        assert!(matches!(pool.adjust(1), Message::PoolTarget{epoch:2,target:1}));
        for mut peer in extras {
            assert!(matches!(recv(&mut peer).await.unwrap(),Message::Retire{epoch:2,target:1}));
        }
        let mut wire = pool.take().unwrap();
        wire.write_all(b"ok").await.unwrap();
        assert_eq!(first.read_u16().await.unwrap(),u16::from_be_bytes(*b"ok"));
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
            let Message::Open { ticket, service, stream: None } = recv(&mut peer).await.unwrap() else { panic!() };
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
