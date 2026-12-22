//! Scheduling is per gateway rule. The selected backend owns the work until
//! cancellation or completion, including time waiting for a work connection.
use super::{Group, Member, Sender, Stream, MAX_MEMBERS};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Strategy {
    RoundRobin,
    LeastConn,
    IpHash,
}

pub(super) struct Scheduler {
    strategy: Strategy,
    // Configuration caps each group at 32 members. No per-request allocation
    // or process-wide lock, and no await while holding the schedule lock.
    credit: Mutex<[i64; MAX_MEMBERS]>,
}

impl Scheduler {
    pub(super) fn new(strategy: Strategy) -> Self {
        Self {
            strategy,
            credit: Mutex::new([0; MAX_MEMBERS]),
        }
    }
}

pub(crate) struct Load(Arc<AtomicUsize>);
impl Drop for Load {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct Selection {
    tx: Sender,
    load: Load,
}

impl Selection {
    pub(super) fn into_parts(self) -> (Sender, Load) {
        (self.tx, self.load)
    }

    pub(super) fn owner(&self) -> &Sender {
        &self.tx
    }

    // The registration outlives a rule or strategy change. A later least_conn
    // decision needs the work admitted under the previous policy as well.
    fn new(tx: Sender, inflight: Arc<AtomicUsize>) -> Self {
        inflight.fetch_add(1, Ordering::Relaxed);
        Self {
            tx,
            load: Load(inflight),
        }
    }

    pub(super) fn try_send(self, (stream, peer): (Stream, SocketAddr)) -> Result<(), ()> {
        self.tx
            .try_send((stream, peer, Some(self.load)))
            .map_err(|_| ())
    }
}

pub(super) fn identity(client: &str, service: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(client.as_bytes())
        .chain_update([0])
        .chain_update(service.as_bytes())
        .finalize()
        .into()
}

impl Member {
    fn available(&self) -> Option<(Sender, Arc<AtomicUsize>)> {
        let (tx, load) = {
            let slot = self.slot.lock().unwrap();
            (slot.active.as_ref()?.clone(), slot.inflight.clone())
        };
        if tx.is_closed()
            || tx.capacity() == 0
            || self
                .healthy
                .as_ref()
                .is_some_and(|c| c.status(&tx) != Some(true))
        {
            return None;
        }
        Some((tx, load))
    }

    // Weighted rendezvous hashing. The member identity is stable across
    // configuration reordering. Only the socket peer is used for affinity.
    fn score(&self, ip: IpAddr) -> f64 {
        let bytes = match ip.to_canonical() {
            IpAddr::V4(ip) => ip.to_ipv6_mapped().octets(),
            IpAddr::V6(ip) => ip.octets(),
        };
        let hash = Sha256::new()
            .chain_update(self.identity)
            .chain_update(bytes)
            .finalize();
        let bits = u64::from_be_bytes(hash[..8].try_into().unwrap()) >> 12;
        let u = (bits as f64 + 0.5) / (1u64 << 52) as f64;
        -u.ln() / f64::from(self.weight)
    }
}

impl Group {
    pub(super) fn choose(&self, ip: IpAddr) -> Option<Selection> {
        if let [member] = self.members.as_slice() {
            let (tx, count) = member.available()?;
            return Some(Selection::new(tx, count));
        }
        if self.scheduler.strategy == Strategy::IpHash {
            let (_, (tx, count)) = self
                .members
                .iter()
                .filter_map(|m| m.available().map(|live| (m.score(ip), live)))
                .min_by(|a, b| a.0.total_cmp(&b.0))?;
            return Some(Selection::new(tx, count));
        }
        let mut credit = self.scheduler.credit.lock().unwrap();
        let least = self.scheduler.strategy == Strategy::LeastConn;
        // Capture each registration once. A reconnect between selection and
        // delivery must not redirect work to the new owner.
        let mut candidates = [const { None }; MAX_MEMBERS];
        let mut best = f64::INFINITY;
        for (i, m) in self.members.iter().enumerate() {
            let Some((tx, count)) = m.available() else {
                credit[i] = 0;
                continue;
            };
            let load = if least {
                count.load(Ordering::Relaxed) as f64 / f64::from(m.weight)
            } else {
                0.0
            };
            best = best.min(load);
            candidates[i] = Some((load, tx, count));
        }
        // Smooth weighted round robin is also the tie-break for equal loads.
        let mut total = 0;
        let mut chosen = None;
        let mut highest = i64::MIN;
        for (i, m) in self.members.iter().enumerate() {
            let Some((load, tx, count)) = candidates[i].take() else {
                continue;
            };
            if load > best {
                continue;
            }
            let weight = i64::from(m.weight);
            credit[i] += weight;
            total += weight;
            if credit[i] > highest {
                chosen = Some((i, tx, count));
                highest = credit[i];
            }
        }
        let (i, tx, count) = chosen?;
        credit[i] -= total;
        Some(Selection::new(tx, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress::{Entry, Job};
    use tokio::sync::mpsc;

    fn member(id: &str) -> (Member, mpsc::Receiver<Job>) {
        let (tx, rx) = mpsc::channel(1);
        let slot = Entry {
            active: Some(tx),
            ..Entry::default()
        };
        (
            Member {
                slot: Arc::new(Mutex::new(slot)),
                weight: 1,
                identity: identity(id, "web"),
                healthy: None,
            },
            rx,
        )
    }

    fn pool() -> (Group, mpsc::Receiver<Job>, mpsc::Receiver<Job>) {
        let (a, first) = member("a");
        let (b, second) = member("b");
        let group = Group {
            rule_id: 0,
            members: vec![a, b],
            scheduler: Scheduler::new(Strategy::LeastConn),
            connect_port: None,
            health: None,
            health_path: None,
            auth: None,
        };
        (group, first, second)
    }

    #[test]
    fn busy_queues_and_cancellation_return_capacity() {
        let (group, mut first, mut second) = pool();
        let peer = SocketAddr::from(([127, 0, 0, 1], 1234));
        for _ in 0..2 {
            let choice = group.choose(peer.ip()).unwrap();
            choice
                .try_send((Stream::http(tokio::io::duplex(1).0, false).0, peer))
                .unwrap();
        }
        assert!(group.choose(peer.ip()).is_none());
        let pending = first.try_recv().unwrap();
        let other = second.try_recv().unwrap();
        drop(other);
        let chosen = group.choose(peer.ip()).unwrap();
        let count = group.members[1].slot.lock().unwrap().inflight.clone();
        assert!(Arc::ptr_eq(&chosen.load.0, &count));
        drop(chosen);
        assert_eq!(count.load(Ordering::Relaxed), 0);
        drop(pending);
        assert_eq!(
            group.members[0]
                .slot
                .lock()
                .unwrap()
                .inflight
                .load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn least_conn_sees_work_selected_before_a_strategy_or_membership_change() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        for (strategy, single) in [
            (Strategy::RoundRobin, false),
            (Strategy::IpHash, false),
            (Strategy::LeastConn, true),
        ] {
            let (mut group, _first, _second) = pool();
            group.scheduler = Scheduler::new(strategy);
            let removed = single.then(|| group.members.pop().unwrap());
            let live = group.choose(ip).unwrap();
            assert_eq!(live.load.0.load(Ordering::Relaxed), 1);
            group.members.extend(removed);
            group.scheduler = Scheduler::new(Strategy::LeastConn);
            let other = group.choose(ip).unwrap();
            assert!(!live.tx.same_channel(&other.tx));
            let count = live.load.0.clone();
            drop(live);
            assert_eq!(count.load(Ordering::Relaxed), 0);
            assert!(!group.choose(ip).unwrap().tx.same_channel(&other.tx));
        }
    }

    #[test]
    fn selection_cannot_follow_a_new_registration() {
        let (group, old, _second) = pool();
        let peer = SocketAddr::from(([127, 0, 0, 1], 1234));
        let choice = group.choose(peer.ip()).unwrap();
        let original = choice.load.0.clone();
        let (new, mut replacement) = mpsc::channel(1);
        drop(old);
        *group.members[0].slot.lock().unwrap() = Entry {
            active: Some(new),
            ..Entry::default()
        };
        assert!(choice
            .try_send((Stream::http(tokio::io::duplex(1).0, false).0, peer))
            .is_err());
        assert_eq!(original.load(Ordering::Relaxed), 0);
        assert!(replacement.try_recv().is_err());
    }
}
