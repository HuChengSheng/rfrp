//! The reload writer serializes changes. The control task owns the listeners
//! and cancels only the flows that belong to the withdrawn grants.
use super::*;
use tokio::sync::oneshot;

#[derive(PartialEq, Eq, serde::Serialize)]
pub(super) struct Change {
    pub id: String,
    pub name: String,
    pub run: String,
    pub suspended: Vec<u16>,
    pub resumed: Vec<u16>,
    pub bindings: Vec<(u16, ServiceKind, String)>,
    pub suspended_count: usize,
}

pub(super) fn changes(inner: &Inner, next: &Policy) -> Vec<Change> {
    collect(inner, |id, _| {
        let old = inner.policy.by_identity.get(id)?;
        let new = next.by_identity.get(id)?;
        (!Arc::ptr_eq(old, new) && same_credentials(old, new)).then_some((old.as_ref(), new.as_ref()))
    })
}

pub(super) fn collect<'a>(
    inner: &'a Inner,
    grants: impl Fn(&str, &Endpoint) -> Option<(&'a Grant, &'a Grant)>,
) -> Vec<Change> {
    let mut changes = Vec::new();
    for (id, endpoint) in &inner.entries {
        if endpoint.updates.is_none() || *endpoint.retire.borrow() { continue; }
        let Some((old, new)) = grants(id, endpoint) else { continue };
        let mut suspended = Vec::new();
        let mut resumed = Vec::new();
        for &port in &endpoint.ports {
            let before = old.allows(port);
            let after = new.allows(port);
            match (before, after) {
                (true, false) => suspended.push(port),
                (false, true) => resumed.push(port),
                _ => {}
            }
        }
        if !suspended.is_empty() || !resumed.is_empty() {
            let bindings = endpoint.offers.iter().filter(|s| resumed.contains(&s.effective_port()))
                .map(|s| (s.effective_port(), s.kind, s.name.clone())).collect();
            let suspended_count = endpoint.offers.iter().filter(|s| suspended.contains(&s.effective_port())).count();
            changes.push(Change {
                id: id.clone(), name: endpoint.owner.route.clone(), run: endpoint.run.clone(), suspended, resumed, bindings, suspended_count,
            });
        }
    }
    changes.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.run.cmp(&b.run)));
    changes
}

type Listeners = HashMap<(String, String), routes::Listener>;

pub(super) async fn prepare(
    reloader: &GrantReloader,
    updates: &[Change],
    preview: bool,
) -> Result<Listeners> {
    let mut listeners = HashMap::new();
    if preview { return Ok(listeners); }
    for update in updates {
        for (port, kind, service) in &update.bindings {
            ensure!(!kind.is_tcp() || !reloader.config.ssh.as_ref().is_some_and(|s|s.reserves(*port)),
                "TCP port reserved for SSH");
            let listener = routes::Listener::bind(reloader.registry.ingress(), &update.name,
                service, reloader.config.proxy_bind, *port, *kind).await.map_err(|err| {
                    let action = match err.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
                        Some(std::io::ErrorKind::AddrInUse) => "The port is already in use. Free it or change the mapping and retry.",
                        Some(std::io::ErrorKind::PermissionDenied) => "Check whether the gateway process can bind this port or choose a different port.",
                        _ => "Check the listener, proxy_bind and shared route membership, then retry.",
                    };
                    crate::config::reload::rejected(
                        if reloader.config.auth.is_some() { "auth.allow_ports / auth.users" } else { "grants" },
                        &format!("Cannot resume {} port {port}", kind.name()), action)
                })?;
            listeners.insert((update.run.clone(), service.clone()), listener);
        }
    }
    Ok(listeners)
}

pub(super) fn publish_all(
    inner: &Inner,
    revision: u64,
    updates: &[Change],
    mut listeners: Listeners,
) -> Vec<Applying> {
    updates.iter().map(|update| {
        let entry = &inner.entries[&update.id];
        let resumed = update.bindings.iter().map(|(_, _, name)| {
            (name.clone(), listeners.remove(&(update.run.clone(), name.clone())).expect("prebound port"))
        }).collect();
        publish(entry, revision, &update.suspended, resumed)
    }).collect()
}

type Stops = Vec<watch::Sender<()>>;

pub(in crate::session::gateway) struct Update {
    pub revision: u64,
    pub suspended: Vec<u16>,
    pub resumed: Vec<(String, routes::Listener)>,
    pub ack: oneshot::Sender<Stops>,
}

pub(super) struct Applying {
    retire: Option<watch::Sender<bool>>,
    ack: oneshot::Receiver<Stops>,
}

pub(super) fn publish(
    entry: &Endpoint, revision: u64, suspended: &[u16], resumed: Vec<(String, routes::Listener)>,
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
            suspended: vec![6000], resumed: vec![6001], bindings: vec![(6001, ServiceKind::Tcp,"docs".into())], suspended_count: 1,
        };
        let sign = |update: Change, id: Option<&str>| {
            let mut plan = preview::Plan::new(&Policy::default(), &Policy::default(), &[1; 32], false);
            plan.ports(&[update]);
            plan.finish(1, &mut [], id)
        };
        let (id, _) = sign(make("A"), None).unwrap();
        assert!(sign(make("A"), Some(&id)).is_ok());
        assert!(sign(make("B"), Some(&id)).is_err());
        let mut udp = make("A");
        udp.bindings[0].1 = ServiceKind::Udp;
        assert!(sign(udp, Some(&id)).is_err());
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
