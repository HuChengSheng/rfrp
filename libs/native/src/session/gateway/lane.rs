//! Scheduling for the standalone native QUIC gateway in automatic worker mode.
//! A single busy sender can otherwise spend most of its time waiting for
//! Quinn's connection driver to release the same lock on another worker.
use quinn::{AsyncTimer, AsyncUdpSocket, Runtime, TokioRuntime};
use std::{future::Future, io, pin::Pin, sync::Arc, time::Instant};
use tokio::{
    runtime::{Builder, Handle},
    sync::{oneshot, watch},
    task::{JoinHandle, JoinSet},
};

pub(super) struct Lane {
    policy: Policy,
    stop: oneshot::Sender<()>,
    worker: JoinHandle<io::Result<()>>,
}

impl Lane {
    pub(super) async fn start() -> anyhow::Result<Self> {
        let (ready, started) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        // One I/O thread per standalone listener. Dropping the owner also
        // signals shutdown when the outer serve future is cancelled.
        let worker = tokio::task::spawn_blocking(move || {
            let rt = Builder::new_current_thread().enable_all().build()?;
            if ready.send(rt.handle().clone()).is_ok() {
                let _ = rt.block_on(stopped);
            }
            rt.shutdown_timeout(std::time::Duration::from_secs(1));
            Ok(())
        });
        let Ok(local) = started.await else {
            worker.await??;
            anyhow::bail!("QUIC worker stopped during startup");
        };
        let policy = Policy {
            local,
            workers: Handle::current(),
            sessions: watch::channel(0).0,
        };
        Ok(Self {
            policy,
            stop,
            worker,
        })
    }

    pub(super) fn setup<T>(&self, create: impl FnOnce() -> T) -> T {
        let _guard = self.policy.local.enter();
        POLICY.sync_scope(self.policy.clone(), create)
    }

    pub(super) fn spawn<T: Send + 'static>(
        &self,
        tasks: &mut JoinSet<T>,
        task: impl Future<Output = T> + Send + 'static,
    ) {
        tasks.spawn(POLICY.scope(self.policy.clone(), task));
    }

    pub(super) async fn shutdown(self) -> anyhow::Result<()> {
        let _ = self.stop.send(());
        self.worker.await??;
        Ok(())
    }
}

#[derive(Clone)]
struct Policy {
    local: Handle,
    workers: Handle,
    sessions: watch::Sender<usize>,
}

tokio::task_local! {
    static POLICY: Policy;
}

// Only transitions across the single-session boundary wake the drivers.
// Pending handshakes and refused registrations never change the policy.
pub(super) struct Session(watch::Sender<usize>);

pub(super) fn registered() -> Option<Session> {
    POLICY
        .try_with(|policy| {
            policy.sessions.send_if_modified(|n| {
                *n += 1;
                *n == 2
            });
            Session(policy.sessions.clone())
        })
        .ok()
}

impl Drop for Session {
    fn drop(&mut self) {
        self.0.send_if_modified(|n| {
            *n -= 1;
            *n == 1
        });
    }
}

// Control, compressed transfers and multi-session traffic use the caller's
// runtime. The assignment of an existing relay lasts for its entire lifetime.
pub(super) fn single_session() -> Option<Handle> {
    POLICY
        .try_with(|policy| (*policy.sessions.borrow() == 1).then(|| policy.local.clone()))
        .ok()
        .flatten()
}

type Driver = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Debug)]
pub(in crate::session) struct GatewayRuntime;

impl Runtime for GatewayRuntime {
    fn new_timer(&self, at: Instant) -> Pin<Box<dyn AsyncTimer>> {
        TokioRuntime.new_timer(at)
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(socket)
    }

    fn spawn(&self, task: Driver) {
        // Endpoint and connection drivers use the same scheduling policy.
        if let Ok(policy) = POLICY.try_with(Clone::clone) {
            drive(
                policy.local,
                policy.workers,
                policy.sessions.subscribe(),
                task,
            );
        } else {
            TokioRuntime.spawn(task);
        }
    }
}

// Transfer ownership of the pinned future only between polls. The next
// poll registers the new waker on the same connection, socket and timers.
fn drive(local: Handle, workers: Handle, mut sessions: watch::Receiver<usize>, mut task: Driver) {
    let owner = if *sessions.borrow_and_update() > 1 {
        &workers
    } else {
        &local
    };
    let owner = owner.clone();
    owner.spawn(async move {
        tokio::select! {
            biased;
            _ = &mut task => return,
            result = sessions.changed() => {
                if result.is_err() {
                    return task.await;
                }
            }
        }
        drive(local, workers, sessions, task);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn registered_sessions_switch_the_same_driver_in_both_directions() {
        timeout(Duration::from_secs(5), async {
            let lane = Lane::start().await.unwrap();
            let local = lane.policy.local.id();
            let shared = Handle::current().id();
            assert_ne!(local, shared);
            assert!(registered().is_none());
            assert!(single_session().is_none());

            let mut tasks = JoinSet::new();
            lane.spawn(&mut tasks, async move {
                let (ping, mut requests) = tokio::sync::mpsc::channel::<oneshot::Sender<_>>(1);
                GatewayRuntime.spawn(Box::pin(async move {
                    while let Some(reply) = requests.recv().await {
                        reply.send(Handle::current().id()).unwrap();
                    }
                }));
                let check = async |expected| loop {
                    let (tx, rx) = oneshot::channel();
                    ping.send(tx).await.unwrap();
                    if rx.await.unwrap() == expected {
                        break;
                    }
                    tokio::task::yield_now().await;
                };
                let first = registered().unwrap();
                assert_eq!(single_session().unwrap().id(), local);
                check(local).await;
                let second = registered().unwrap();
                assert!(single_session().is_none());
                check(shared).await;
                let third = registered().unwrap();
                drop(first);
                assert!(single_session().is_none());
                drop(third);
                assert_eq!(single_session().unwrap().id(), local);
                check(local).await;
                drop(second);
                assert!(single_session().is_none());
            });
            tasks.join_next().await.unwrap().unwrap();
            assert_eq!(*lane.policy.sessions.borrow(), 0);
            lane.shutdown().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_session_releases_its_slot_and_stops_the_local_worker() {
        timeout(Duration::from_secs(5), async {
            let lane = Lane::start().await.unwrap();
            let mut tasks = JoinSet::new();
            let (started, ready) = oneshot::channel();
            lane.spawn(&mut tasks, async move {
                let _session = registered().unwrap();
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            ready.await.unwrap();
            assert_eq!(*lane.policy.sessions.borrow(), 1);
            tasks.shutdown().await;
            assert_eq!(*lane.policy.sessions.borrow(), 0);
            let (guard, released) = oneshot::channel::<()>();
            lane.policy.local.spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            });
            drop(lane);
            assert!(released.await.is_err());
        })
        .await
        .unwrap();
    }
}
