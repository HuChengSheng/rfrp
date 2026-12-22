//! Session-owned spare channels. A slot dials and authenticates, then waits
//! for a single Open. Only the resulting assignment consumes a relay task.
use super::*;
use futures::stream::FuturesUnordered;
use futures::future::BoxFuture;

type Assignment = (String, String, Wire, Option<TcpStart>);

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub mode: WorkMode,
    pub has_services: bool,
    pub count: usize,
    pub revision: Option<u64>,
    pub limit_revision: Option<u64>,
    pub automatic: bool,
}

enum Slot {
    Idle(Wire),
    Assigned(Assignment),
    Retired { epoch: u64, target: usize },
}

pub(super) struct Slots<'a> {
    agent: &'a Agent,
    run: &'a str,
    requested: Request,
    epoch: u64,
    target: usize,
    slots: FuturesUnordered<BoxFuture<'a, Slot>>,
    dialing: Arc<tokio::sync::Semaphore>,
}

impl<'a> Slots<'a> {
    pub fn new(agent: &'a Agent, run: &'a str, requested: Request, target: usize) -> Self {
        Self { agent, run, requested, epoch: 0, target, slots: FuturesUnordered::new(),
            dialing: Arc::new(tokio::sync::Semaphore::new(if requested.automatic {2} else {crate::config::MAX_POOL_COUNT})) }
    }

    pub fn adjust(&mut self, epoch: u64, target: usize) -> bool {
        if epoch < self.epoch || (epoch == self.epoch && target != self.target) { return false; }
        self.epoch = epoch;
        self.target = target;
        true
    }

    pub async fn next(&mut self) -> Assignment {
        loop {
            if self.requested.has_services && !self.agent.status.as_ref().is_some_and(AgentStatus::is_draining) {
                while self.slots.len() < self.target {
                    self.slots.push(slot(self.agent, self.run, self.requested, self.dialing.clone()).boxed());
                }
            }
            match self.slots.next().await {
                Some(Slot::Idle(_)) => unreachable!("slot returned before assignment"),
                Some(Slot::Assigned(work)) => return work,
                Some(Slot::Retired {epoch, target}) => {
                    // A retirement can beat the target update on the control socket.
                    if self.requested.automatic && target > 0 && target <= self.target { self.adjust(epoch,target); }
                }
                None => return std::future::pending().await,
            }
        }
    }
}

struct Backoff(Duration);

impl Backoff {
    fn new() -> Self {
        Self(Duration::from_millis(500))
    }

    async fn retry(&mut self) {
        let jitter = Duration::from_millis(rand::random::<u8>().into());
        tokio::time::sleep(self.0 + jitter).await;
        self.0 = (self.0 * 2).min(Duration::from_secs(30));
    }
}

async fn register(agent: Option<&Agent>, mut wire: Wire, run: &str, requested: Request) -> Result<Slot> {
    let message = Message::Standby {
        version: VERSION, run: run.to_owned(), pool_count: requested.count, pool_revision: requested.revision,
        limit_revision: requested.limit_revision,
    };
    match agent {
        Some(agent) => agent.submit(&mut wire, requested.mode, &message).await?,
        None => send(&mut wire, &message).await?,
    }
    let target = match timeout(DEADLINE, recv(&mut wire)).await?? {
        Message::StandingBy { pool_count } => pool_count,
        Message::Retire { epoch, target } if requested.automatic => return Ok(Slot::Retired { epoch, target }),
        _ => bail!("unexpected native standby response"),
    };
    ensure!(target > 0 && target <= crate::config::MAX_POOL_COUNT
        && (requested.automatic || target <= requested.count), "invalid standby target");
    Ok(Slot::Idle(wire))
}

async fn wait_for_open(mut wire: Wire) -> Result<Slot> {
    loop {
        match timeout(INACTIVITY, recv(&mut wire)).await?? {
            Message::Ping {} => send(&mut wire, &Message::Pong {}).await?,
            Message::Open { ticket, service, stream } => return Ok(Slot::Assigned((ticket,service,wire,stream))),
            Message::Retire { epoch, target } => return Ok(Slot::Retired { epoch, target }),
            _ => bail!("unexpected native standby frame"),
        }
    }
}

struct Dialing<'a>(&'a std::sync::atomic::AtomicUsize);
impl Drop for Dialing<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

async fn slot(agent: &Agent, run: &str, requested: Request, dialing: Arc<tokio::sync::Semaphore>) -> Slot {
    let mut backoff = Backoff::new();
    loop {
        if agent.status.as_ref().is_some_and(AgentStatus::is_draining) {
            return std::future::pending().await;
        }
        let started = tokio::time::Instant::now();
        let open = async {
            let _permit = dialing.acquire().await?;
            agent.standby_dials.fetch_add(1, Ordering::Relaxed);
            let _dial = Dialing(&agent.standby_dials);
            let wire = agent.dial_work(requested.mode).await?;
            register(Some(agent),wire,run,requested).await
        };
        let result = match open.await {
            Ok(Slot::Idle(wire)) => wait_for_open(wire).await,
            other => other,
        };
        match result {
            Ok(assignment) => return assignment,
            Err(err) => agent.config.logger.diagnostic("standby_closed", format_args!("native standby failed: {err}")),
        }
        if started.elapsed() >= INACTIVITY { backoff = Backoff::new(); }
        backoff.retry().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn negotiated_socket_survives_heartbeats_and_becomes_the_work_socket() {
        let (wire, mut peer) = tokio::io::duplex(32);
        let gateway = async {
            assert!(matches!(recv(&mut peer).await.unwrap(),
                Message::Standby { version: VERSION, run, pool_count: 5, pool_revision: None, limit_revision: None } if run == "live"));
            send(&mut peer, &Message::StandingBy { pool_count: 2 }).await.unwrap();
            send(&mut peer, &Message::Ping {}).await.unwrap();
            assert!(matches!(recv(&mut peer).await.unwrap(), Message::Pong {}));
            send(&mut peer, &Message::Open { ticket: "one".into(), service: "docs".into(), stream: None })
                .await.unwrap();
            peer.write_all(b"tail").await.unwrap();
        };
        let agent = async {
            let Slot::Idle(wire) = register(None, Box::new(wire), "live", Request {mode: WorkMode::Independent, has_services: true, count:5, revision:None, limit_revision:None,automatic:false}).await.unwrap() else {panic!()};
            let Slot::Assigned((ticket, service, mut wire, _)) = wait_for_open(wire).await.unwrap() else {panic!()};
            assert_eq!((ticket.as_str(), service.as_str()), ("one", "docs"));
            let mut buf = [0; 4];
            wire.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"tail");
        };
        tokio::join!(gateway, agent);
    }

    #[tokio::test]
    async fn disabled_excessive_and_unconfirmed_counts_never_grant_work() {
        for response in [Some(0), Some(3), None] {
            let (wire, mut peer) = tokio::io::duplex(1024);
            if let Some(pool_count) = response {
                send(&mut peer, &Message::StandingBy { pool_count }).await.unwrap();
            }
            peer.shutdown().await.unwrap();
            let outcome = register(None, Box::new(wire), "live", Request {mode: WorkMode::Independent, has_services: true, count:2, revision:None, limit_revision:None,automatic:false}).await;
            assert!(outcome.is_err());
        }
    }
}
