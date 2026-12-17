use anyhow::{ensure, Result};
use frp_auth::Principal;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

#[derive(Clone, Default)]
pub(crate) struct Controls(Arc<Mutex<HashMap<String, Entry>>>);

struct Entry {
    origin: Origin,
    user: String,
    client: String,
    principal: Option<Principal>,
    owner: Option<watch::Sender<bool>>,
    next: Option<Waiting>,
}

struct Waiting {
    id: Arc<()>,
    wake: Option<oneshot::Sender<()>>,
}

// A cancelled or timed-out waiter releases only its own reservation, even
// when an earlier owner has already released the last listener.
struct Ticket<'a> {
    controls: &'a Controls,
    run: &'a str,
    id: Arc<()>,
}

impl Ticket<'_> {
    fn current(&self, entry: &Entry) -> bool {
        entry.next.as_ref().is_some_and(|next| Arc::ptr_eq(&next.id, &self.id))
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut active = self.controls.0.lock().unwrap();
        if let Some(entry) = active.get_mut(self.run).filter(|entry| self.current(entry)) {
            entry.next = None;
            if entry.owner.is_none() {
                active.remove(self.run);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Network,
    Virtual,
    Ssh,
}

pub(super) struct Lease {
    controls: Controls,
    run: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = self.controls.0.lock().unwrap();
        let entry = active.get_mut(&self.run).expect("active control owns its run");
        entry.owner = None;
        if let Some(next) = &mut entry.next {
            if let Some(wake) = next.wake.take() {
                let _ = wake.send(());
            }
        } else {
            active.remove(&self.run);
        }
    }
}

impl Lease {
    pub(super) fn listen(
        self: &Arc<Self>,
        listener: impl std::future::Future<Output = ()> + Send + 'static,
        tracker: Option<&tokio_util::task::TaskTracker>,
    ) -> JoinHandle<()> {
        let lease = self.clone();
        let task = async move {
            let _lease = lease;
            listener.await;
        };
        match tracker {
            Some(tracker) => tracker.spawn(task),
            None => tokio::spawn(task),
        }
    }
}

impl Controls {
    pub(super) async fn acquire(
        &self,
        run: &str,
        user: &str,
        client: &str,
        principal: Option<&Principal>,
        origin: Origin,
    ) -> Result<(Arc<Lease>, watch::Receiver<bool>)> {
        let (ticket, ready) = {
            let mut active = self.0.lock().unwrap();
            if let Some(entry) = active.get_mut(run) {
                ensure!(
                    entry.origin == origin && origin != Origin::Ssh && entry.user == user
                        && entry.client == client && entry.principal.as_ref() == principal,
                    "run ID belongs to another client identity"
                );
                let Some(owner) = &entry.owner else {
                    // Release has woken an older waiter which hasn't resumed yet.
                    return Ok(self.install(entry, run));
                };
                let (wake, ready) = oneshot::channel();
                let id = Arc::new(());
                // Dropping the former sender supersedes just that waiter.
                entry.next = Some(Waiting { id: id.clone(), wake: Some(wake) });
                if !*owner.borrow() {
                    owner.send_replace(true);
                }
                (Ticket { controls: self, run, id }, ready)
            } else {
                ensure!(
                    !active.values().any(|entry| entry.user == user && entry.client == client),
                    "client identity already online"
                );
                let mut entry = Entry {
                    origin, user: user.to_owned(), client: client.to_owned(),
                    principal: principal.cloned(), owner: None, next: None,
                };
                let result = self.install(&mut entry, run);
                active.insert(run.to_owned(), entry);
                return Ok(result);
            }
        };
        ready.await.map_err(|_| anyhow::anyhow!("control replaced during login"))?;
        let mut active = self.0.lock().unwrap();
        let entry = active.get_mut(run).filter(|entry| ticket.current(entry))
            .ok_or_else(|| anyhow::anyhow!("control replaced during login"))?;
        debug_assert!(entry.owner.is_none());
        Ok(self.install(entry, run))
    }

    fn install(&self, entry: &mut Entry, run: &str) -> (Arc<Lease>, watch::Receiver<bool>) {
        let (stop, replaced) = watch::channel(false);
        entry.next = None;
        entry.owner = Some(stop);
        (Arc::new(Lease { controls: self.clone(), run: run.to_owned() }), replaced)
    }
}

#[cfg(test)]
mod login;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_replacement_cannot_release_a_live_listener() {
        let registry = Controls::default();
        let login = || registry.acquire("run", "team", "edge", None, Origin::Network);
        let (owner, replaced) = login().await.unwrap();
        let listener = owner.listen(std::future::pending(), None);
        let mut first = Box::pin(login());
        let mut second = Box::pin(login());
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert!(*replaced.borrow());
        drop(first);
        drop(owner);
        assert!(futures::poll!(&mut second).is_pending());
        listener.abort();
        assert!(listener.await.unwrap_err().is_cancelled());
        let (next, stop) = second.await.unwrap();
        assert!(!*stop.borrow());
        drop(next);
        assert!(registry.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn newest_authenticated_waiter_wins_even_if_old_waiter_resumes_first() {
        let registry = Controls::default();
        let login = || registry.acquire("run", "team", "edge", None, Origin::Network);
        let (initial, retired) = login().await.unwrap();
        let mut stale = Box::pin(login());
        let mut newest = Box::pin(login());
        assert!(futures::poll!(&mut stale).is_pending());
        assert!(futures::poll!(&mut newest).is_pending());
        assert!(*retired.borrow());
        drop(initial);
        assert!(stale.await.is_err());
        assert!(registry.acquire("run", "different", "edge", None, Origin::Network).await.is_err());
        assert!(registry.acquire("another", "team", "edge", None, Origin::Network).await.is_err());
        let (winner, stop) = newest.await.unwrap();
        assert!(!*stop.borrow());
        drop(winner);
        assert!(registry.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn delayed_wakeup_cannot_displace_an_already_installed_successor() {
        let registry = Controls::default();
        let login = || registry.acquire("run", "team", "edge", None, Origin::Network);
        let (initial, _) = login().await.unwrap();
        let mut earlier = Box::pin(login());
        assert!(futures::poll!(&mut earlier).is_pending());
        drop(initial);
        let (latest, stop) = login().await.unwrap();
        assert!(earlier.await.is_err());
        assert!(!*stop.borrow());
        drop(latest);
        assert!(registry.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_before_and_after_release_leaves_no_pending_identity() {
        for before in [false, true] {
            let registry = Controls::default();
            let login = || registry.acquire("run", "team", "edge", None, Origin::Network);
            let (initial, _) = login().await.unwrap();
            let mut pending = Box::pin(login());
            assert!(futures::poll!(&mut pending).is_pending());
            if before {
                drop(pending);
                assert_eq!(registry.0.lock().unwrap().len(), 1);
                drop(initial);
            } else {
                drop(initial);
                drop(pending);
            }
            assert!(registry.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn conflicts_leave_current_control_running() {
        let registry = Controls::default();
        let a = Principal { issuer: "one".into(), subject: "a".into() };
        let b = Principal { issuer: "one".into(), subject: "b".into() };
        let same_name = Principal { issuer: "two".into(), subject: "a".into() };
        let (_owner, stop) = registry
            .acquire("run", "team", "edge", Some(&a), Origin::Network)
            .await
            .unwrap();
        for (run, user, client, principal) in [
            ("run", "other", "edge", Some(&a)),
            ("run", "team", "different", Some(&a)),
            ("run", "team", "edge", Some(&b)),
            ("run", "team", "edge", Some(&same_name)),
            ("run", "team", "edge", None),
            ("other", "team", "edge", Some(&a)),
        ] {
            assert!(registry.acquire(run, user, client, principal, Origin::Network).await.is_err());
            assert!(!*stop.borrow());
        }
        assert!(registry.acquire("run", "team", "edge", Some(&a), Origin::Virtual).await.is_err());
        assert!(!*stop.borrow());
        assert!(registry
            .acquire("other", "different", "edge", Some(&a), Origin::Network)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn ssh_run_is_never_a_replacement_target() {
        let registry = Controls::default();
        let (_lease, signal) = registry.acquire("run", "team", "edge", None, Origin::Ssh).await.unwrap();
        for origin in [Origin::Network, Origin::Virtual, Origin::Ssh] {
            assert!(registry.acquire("run", "team", "edge", None, origin).await.is_err());
            assert!(registry.acquire("other", "team", "edge", None, origin).await.is_err());
            assert!(!*signal.borrow());
        }
    }
}
