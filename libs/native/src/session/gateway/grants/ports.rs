//! The reload writer serializes changes. The control task owns the listeners
//! and cancels only the flows that belong to the withdrawn grants.
use super::*;
use tokio::sync::oneshot;

#[derive(PartialEq, Eq)]
pub(super) struct Change {
    pub id: String,
    pub name: String,
    pub run: String,
    pub suspended: Vec<u16>,
    pub resumed: Vec<u16>,
}

pub(super) fn changes(inner: &Inner, next: &Policy) -> Vec<Change> {
    let mut changes = Vec::new();
    for (id, endpoint) in &inner.entries {
        if endpoint.updates.is_none() || *endpoint.retire.borrow() { continue; }
        let Some(old) = inner.policy.by_identity.get(id) else { continue };
        let Some(new) = next.by_identity.get(id) else { continue };
        if Arc::ptr_eq(old, new) || !same_credentials(old, new) { continue; }
        let mut suspended = Vec::new();
        let mut resumed = Vec::new();
        for &port in &endpoint.ports {
            let before = old.ports.binary_search(&port).is_ok();
            let after = new.ports.binary_search(&port).is_ok();
            match (before, after) {
                (true, false) => suspended.push(port),
                (false, true) => resumed.push(port),
                _ => {}
            }
        }
        if !suspended.is_empty() || !resumed.is_empty() {
            changes.push(Change {
                id: id.clone(), name: old.name.clone(), run: endpoint.run.clone(), suspended, resumed,
            });
        }
    }
    changes.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    changes
}

type Stops = Vec<watch::Sender<()>>;

pub(in crate::session::gateway) struct Update {
    pub revision: u64,
    pub suspended: Vec<u16>,
    pub resumed: Vec<Bound<TcpListener>>,
    pub ack: oneshot::Sender<Stops>,
}

pub(super) struct Applying {
    retire: Option<watch::Sender<bool>>,
    ack: oneshot::Receiver<Stops>,
}

pub(super) fn publish(
    entry: &Endpoint, revision: u64, suspended: &[u16], resumed: Vec<Bound<TcpListener>>,
) -> Applying {
    let (ack, receiver) = oneshot::channel();
    let update = Update { revision, suspended: suspended.to_vec(), resumed, ack };
    if entry.updates.as_ref().expect("dynamic session").try_send(update).is_err() {
        entry.retire.send_replace(true);
    }
    Applying { retire: Some(entry.retire.clone()), ack: receiver }
}

impl Applying {
    async fn finish(&mut self) -> Result<()> {
        for stop in (&mut self.ack).await? {
            stop.closed().await;
        }
        self.retire = None;
        Ok(())
    }
}

pub(super) async fn finish_all(applying: &mut [Applying]) -> Result<()> {
    // Poll all acknowledgements even if another device is slow or disconnects.
    // A timeout must retire only the devices that still owe confirmation.
    futures::future::join_all(applying.iter_mut().map(Applying::finish)).await
        .into_iter().collect()
}

// An interrupted write after publication must never leave a session running
// with an earlier policy, even when the management request is cancelled.
impl Drop for Applying {
    fn drop(&mut self) {
        if let Some(retire) = &self.retire {
            retire.send_replace(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_binds_suspended_ports_to_control_run() {
        let make = |run: &str| Change {
            id: "device".into(), name: "nas".into(), run: run.into(),
            suspended: vec![6000], resumed: vec![6001],
        };
        let sign = |update: Change, id: Option<&str>| {
            let mut plan = preview::Plan::new(&Policy::default(), &Policy::default(), &[1; 32], false);
            plan.ports(&[update]);
            plan.finish(1, &mut [], id)
        };
        let (id, _) = sign(make("A"), None).unwrap();
        assert!(sign(make("A"), Some(&id)).is_ok());
        assert!(sign(make("B"), Some(&id)).is_err());
        let mut changed = make("A");
        changed.suspended.clear();
        assert!(sign(changed, Some(&id)).is_err());
    }

    #[tokio::test]
    async fn unanswered_update_only_retires_the_unconfirmed_device() {
        let (slow, slow_rx) = watch::channel(false);
        let (fast, fast_rx) = watch::channel(false);
        let (_waiting, pending) = oneshot::channel();
        let (done, ready) = oneshot::channel();
        done.send(Vec::new()).unwrap();
        let mut updates = [
            Applying { retire: Some(slow), ack: pending },
            Applying { retire: Some(fast), ack: ready },
        ];
        assert!(futures::poll!(Box::pin(finish_all(&mut updates))).is_pending());
        drop(updates);
        assert!(*slow_rx.borrow());
        assert!(!*fast_rx.borrow());
    }
}
