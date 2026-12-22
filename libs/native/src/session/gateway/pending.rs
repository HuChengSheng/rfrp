//! Assignments with an independent cancellation source (private access or
//! HTTP) must release their capacity even if Open never gets a reply.
use super::{Outcome, Pending, PoolStats, Wire, WorkMode};
use futures::{future::BoxFuture, stream::FuturesUnordered, StreamExt};
use std::collections::HashMap;
use std::sync::{atomic::Ordering, Arc};
use tokio::sync::oneshot;
use tokio::time::{sleep_until, Instant};

type Reply = (Option<Wire>, Option<Outcome>);
type Completion = (String, Option<(Pending, Reply)>);

// Both on-demand queues own this guard. Removing a mapping, revoking access
// or timing out drops the same ticket regardless of which queue it used.
pub(super) struct Wait {
    stats: Arc<PoolStats>,
    expires: Instant,
    done: bool,
}

impl Wait {
    pub fn start(stats: &Arc<PoolStats>, expires: Instant) -> Self {
        stats.demand.fetch_add(1, Ordering::Relaxed);
        Self { stats: stats.clone(), expires, done: false }
    }

    pub fn finish(mut self, ready: bool) {
        let counter = if ready { &self.stats.fulfilled } else { &self.stats.backend_failed };
        counter.fetch_add(1, Ordering::Relaxed);
        self.done = true;
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if !self.done {
            let counter = if Instant::now() >= self.expires {
                &self.stats.timed_out
            } else {
                &self.stats.cancelled
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Slot {
    mode: WorkMode,
    service: String,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
pub(super) struct Assignments {
    slots: HashMap<String, Slot>,
    waiting: FuturesUnordered<BoxFuture<'static, Completion>>,
}

impl Assignments {
    pub fn len(&self) -> usize {
        self.waiting.len()
    }

    pub fn insert(&mut self, ticket: String, mut visitor: Pending) {
        let (reply, receiver) = oneshot::channel();
        let slot = Slot {
            mode: visitor.accepted.policy.mode,
            service: visitor.service.clone(),
            reply,
        };
        self.slots.insert(ticket.clone(), slot);
        self.waiting.push(Box::pin(async move {
            let expires = visitor.expires;
            let result = tokio::select! {
                biased;
                _ = visitor.cancelled() => None,
                _ = sleep_until(expires) => None,
                result = receiver => result.ok().filter(|_| Instant::now() < expires),
            };
            (ticket, result.map(|reply| (visitor, reply)))
        }));
    }

    pub fn respond(&mut self, ticket: String, service: &str, mode: WorkMode, response: Reply) {
        if let std::collections::hash_map::Entry::Occupied(slot) = self.slots.entry(ticket) {
            if slot.get().service == service && slot.get().mode == mode {
                let _ = slot.remove().reply.send(response);
            }
        }
    }

    pub async fn next(&mut self) -> Option<(Pending, Reply)> {
        let (ticket, result) = self.waiting.next().await?;
        self.slots.remove(&ticket);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private::{Path, Protocol, Rule, Target};
    use crate::session::gateway::{
        expiry, grants, private, routes, Compression, Registry, ServiceKind, DEADLINE,
    };
    use tokio::io::{duplex, AsyncReadExt};
    use tokio::sync::{mpsc, watch, Semaphore};

    #[tokio::test(start_paused = true)]
    async fn demand_counts_each_outcome_once_and_follows_the_control_run() {
        let pool = Arc::new(PoolStats::default());
        let deadline = Instant::now() + DEADLINE;
        let start = || Wait::start(&pool, deadline);
        let timed_out = start();
        let cancelled = start();
        let ready = start();
        let failed = start();
        assert_eq!(pool.work_waits(), [4, 0, 0, 0, 0]);
        ready.finish(true);
        failed.finish(false);
        drop(cancelled);
        assert_eq!(pool.work_waits(), [1, 1, 0, 1, 1]);
        tokio::time::advance(DEADLINE).await;
        drop(timed_out);
        assert_eq!(pool.work_waits(), [0, 1, 1, 1, 1]);
        assert_eq!(pool.snapshot()["on_demand_connections"], 4);
        assert_eq!(PoolStats::default().work_waits(), [0; 5]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_probe_discards_a_simultaneous_work_reply() -> anyhow::Result<()> {
        let peers = Arc::new(Semaphore::new(1));
        let (_stop, signal) = watch::channel(());
        let (http, _caller) = duplex(64);
        let cancel = tokio_util::sync::CancellationToken::new();
        let pending = Pending {
            wait: None,
            flow_id: None,
            accepted: routes::Accepted {
                peer: "127.0.0.1:0".parse()?,
                socket: routes::Visitor::Web(
                    crate::ingress::Stream::Http {
                        socket: http,
                        cancel: cancel.clone(),
                        probe: true,
                        current_peer: None,
                    },
                    ServiceKind::Http,
                ),
                port: 8080,
                policy: super::super::WorkPolicy { http_epoch: None, mode: WorkMode::Independent, compression: crate::codec::Compression::Off },
                backend: None,
                stop: signal,
                limiter: None,
                destination: None,
                load: None,
            },
            sequence: 1,
            service: "web".into(),
            expires: Instant::now() + DEADLINE,
            permit: peers.clone().try_acquire_owned()?,
        };
        assert!(pending.needs_cancellation());
        let mut waiting = Assignments::default();
        waiting.insert("ticket".into(), pending);
        assert!(futures::poll!(Box::pin(waiting.next())).is_pending());
        let (wire, mut remote) = duplex(64);
        waiting.respond("ticket".into(), "web", WorkMode::Independent, (Some(Box::new(wire)), None));
        cancel.cancel();
        assert!(waiting.next().await.is_none());
        assert_eq!(peers.available_permits(), 1);
        assert_eq!(remote.read(&mut [0]).await?, 0);
        assert!(waiting.slots.is_empty() && waiting.waiting.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_assignments_release_capacity_and_never_accept_late_work() -> anyhow::Result<()>
    {
        let grant = serde_json::from_str(r#"{"name":"visitor","ports":[]}"#)?;
        let registry = Registry::new(vec![grant]);
        let admission = registry.grant("visitor");
        let (tx, _rx) = mpsc::channel(1);
        let _session = registry.claim("visitor", &admission, "run", &[], tx)?;
        let target = Target {
            provider: "office".into(),
            service: "shell".into(),
            protocol: Protocol::Tcp,
        };
        let directory = private::Directory::new(
            &[Rule {
                provider: target.provider.clone(),
                service: target.service.clone(),
                protocol: target.protocol,
                allow: vec!["visitor".into()],
                direct: false,
            }],
            None,
        );
        let mut subscription = directory.subscribe("office", "shell", ServiceKind::Ptcp, false)?;
        subscription.publish();
        let capacity = Arc::new(Semaphore::new(1));
        let mut waiting = Assignments::default();
        let stats = Arc::new(PoolStats::default());
        for action in ["timeout", "withdraw", "reply", "shutdown"] {
            let (wire, mut peer) = duplex(64);
            let lease =
                registry.access("visitor", grants::Source::Independent(&admission), "run")?;
            directory.dispatch(
                target.clone(),
                "127.0.0.1:4000".parse()?,
                Box::new(wire),
                lease,
                Compression::Off,
                expiry::Expiry::new(false, None)?,
                Path::Relay,
            )?;
            let request = std::future::poll_fn(|cx| subscription.poll_request(cx))
                .await
                .unwrap();
            let (stop, signal) = watch::channel(());
            let ticket = action.to_owned();
            waiting.insert(
                ticket.clone(),
                Pending {
                    wait: Some(Wait::start(&stats, Instant::now() + DEADLINE)),
                    flow_id: None,
                    accepted: routes::Accepted {
                        peer: request.peer(),
                        socket: routes::Visitor::Private(request),
                        port: 0,
                        policy: super::super::WorkPolicy { http_epoch: None, mode: WorkMode::Independent, compression: crate::codec::Compression::Off },
                        backend: None,
                        stop: signal,
                        limiter: None,
                        destination: None,
                        load: None,
                    },
                    sequence: 1,
                    service: "shell".into(),
                    expires: Instant::now() + DEADLINE,
                    permit: capacity.clone().try_acquire_owned()?,
                },
            );
            assert_eq!(capacity.available_permits(), 0);
            assert!(futures::poll!(Box::pin(waiting.next())).is_pending());
            match action {
                "timeout" => {
                    tokio::time::advance(DEADLINE).await;
                    waiting.respond(ticket.clone(), "shell", WorkMode::Independent, (None, None));
                    assert!(waiting.next().await.is_none());
                }
                "withdraw" => {
                    waiting.respond(ticket.clone(), "shell", WorkMode::Independent, (None, None));
                    stop.send_replace(());
                    assert!(waiting.next().await.is_none());
                }
                "reply" => {
                    waiting.respond(ticket.clone(), "shell", WorkMode::Multiplexed, (None, None));
                    waiting.respond(ticket.clone(), "wrong", WorkMode::Independent, (None, None));
                    assert!(futures::poll!(Box::pin(waiting.next())).is_pending());
                    waiting.respond(ticket.clone(), "shell", WorkMode::Independent, (None, None));
                    let (visitor, (wire, _)) = waiting.next().await.unwrap();
                    visitor.wait.unwrap().finish(wire.is_some());
                }
                "shutdown" => drop(std::mem::take(&mut waiting)),
                _ => unreachable!(),
            }
            assert!(waiting.slots.is_empty() && waiting.waiting.is_empty());
            assert_eq!(capacity.available_permits(), 1);
            assert_eq!(peer.read(&mut [0]).await?, 0);
            waiting.respond(ticket, "shell", WorkMode::Independent, (None, None));
            assert_eq!(waiting.len(), 0);
        }
        assert_eq!(stats.work_waits(), [0, 0, 1, 2, 1]);
        Ok(())
    }
}
