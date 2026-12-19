//! Session-owned spare channels. A slot dials and authenticates, then waits
//! for a single Open. Only the resulting assignment consumes a relay task.
use super::*;
use futures::stream::FuturesUnordered;
use futures::Stream;

type Assignment = (String, String, Wire);

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub count: usize,
    pub revision: Option<u64>,
    pub limit_revision: Option<u64>,
}

pub(super) fn assignments<'a>(
    agent: &'a Agent,
    run: &'a str,
    requested: Request,
    confirmed: Option<usize>,
) -> impl Stream<Item = Assignment> + 'a {
    // The stream owns the in-flight handshakes and partially read frames.
    // Dropping the session also drops every idle socket and retry timer.
    stream::unfold(None, move |existing| async move {
        let (target, mut slots) = if let Some(existing) = existing {
            existing
        } else {
            if requested.count == 0 || confirmed == Some(0)
                || (agent.config.services.is_empty() && !agent.config.dynamic_services) {
                return None;
            }
            let (wire, target) = match confirmed {
                Some(n) => (None, n),
                None => {
                    // Probe once with a legacy gateway. Dynamic peers already
                    // confirmed the limit and can retry even their first slot.
                    let mut backoff = Backoff::new();
                    let (wire, target) = reserve(agent, run, requested, None, &mut backoff).await?;
                    (Some(wire), target)
                }
            };
            let slots = FuturesUnordered::new();
            slots.push(slot(agent, run, requested, target, wire));
            for _ in 1..target {
                slots.push(slot(agent, run, requested, target, None));
            }
            (target, slots)
        };
        let assignment = slots.next().await??;
        slots.push(slot(agent, run, requested, target, None));
        Some((assignment, Some((target, slots))))
    })
    .fuse()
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

async fn negotiate(mut wire: Wire, run: &str, requested: Request) -> Result<Option<(Wire, usize)>> {
    send(&mut wire, &Message::Standby {
        version: VERSION, run: run.to_owned(), pool_count: requested.count, pool_revision: requested.revision,
        limit_revision: requested.limit_revision,
    }).await?;
    match timeout(DEADLINE, recv(&mut wire)).await?? {
        Message::StandingBy { pool_count: 0 } if requested.revision.is_none() => Ok(None),
        Message::StandingBy { pool_count }
            if pool_count > 0 && pool_count <= requested.count.min(crate::config::MAX_POOL_COUNT) =>
        {
            Ok(Some((wire, pool_count)))
        }
        _ => bail!("unexpected native standby response"),
    }
}

async fn reserve(
    agent: &Agent,
    run: &str,
    requested: Request,
    target: Option<usize>,
    backoff: &mut Backoff,
) -> Option<(Wire, usize)> {
    loop {
        if agent.status.as_ref().is_some_and(AgentStatus::is_draining) {
            // Other slots may still carry an Open already sent by the gateway.
            // Ending this slot with None would drop the whole assignment stream.
            return std::future::pending().await;
        }
        match agent.dial().await {
            Err(err) => agent.config.logger.diagnostic("standby_dial_failed", format_args!("native standby dial failed: {err}")),
            Ok(wire) => match negotiate(wire, run, requested).await {
                Ok(None) => return None,
                Ok(Some(pair)) if target.is_none_or(|n| n == pair.1) => return Some(pair),
                Ok(Some(_)) => agent.config.logger.diagnostic("standby_count_changed", format_args!("native standby count changed during a session")),
                Err(err) if target.is_none() => {
                    agent.config.logger.diagnostic("standby_unavailable", format_args!("native standby unavailable, continuing on demand: {err}"));
                    return None;
                }
                Err(err) => agent.config.logger.diagnostic("standby_registration_failed", format_args!("native standby registration failed: {err}")),
            },
        }
        backoff.retry().await;
    }
}

async fn wait_for_open(mut wire: Wire) -> Result<Assignment> {
    loop {
        match timeout(INACTIVITY, recv(&mut wire)).await?? {
            Message::Ping {} => send(&mut wire, &Message::Pong {}).await?,
            Message::Open { ticket, service } => return Ok((ticket, service, wire)),
            _ => bail!("unexpected native standby frame"),
        }
    }
}

async fn slot(
    agent: &Agent,
    run: &str,
    requested: Request,
    target: usize,
    mut first: Option<Wire>,
) -> Option<Assignment> {
    let mut backoff = Backoff::new();
    loop {
        let wire = match first.take() {
            Some(wire) => wire,
            None => reserve(agent, run, requested, Some(target), &mut backoff).await?.0,
        };
        let started = tokio::time::Instant::now();
        match wait_for_open(wire).await {
            Ok(assignment) => return Some(assignment),
            Err(_) if agent.status.as_ref().is_some_and(AgentStatus::is_draining) => {
                return std::future::pending().await;
            }
            Err(err) => agent.config.logger.diagnostic("standby_closed", format_args!("native standby closed: {err}")),
        }
        if started.elapsed() >= INACTIVITY {
            backoff = Backoff::new();
        }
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
            send(&mut peer, &Message::Open { ticket: "one".into(), service: "docs".into() })
                .await.unwrap();
            peer.write_all(b"tail").await.unwrap();
        };
        let agent = async {
            let (wire, count) = negotiate(Box::new(wire), "live", Request {count:5, revision:None, limit_revision:None}).await.unwrap().unwrap();
            assert_eq!(count, 2);
            let (ticket, service, mut wire) = wait_for_open(wire).await.unwrap();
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
            let outcome = negotiate(Box::new(wire), "live", Request {count:2, revision:None, limit_revision:None}).await;
            match response {
                Some(0) => assert!(matches!(outcome, Ok(None))),
                _ => assert!(outcome.is_err()),
            }
        }
    }
}
