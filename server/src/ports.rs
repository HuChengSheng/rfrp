use anyhow::{bail, ensure, Context, Result};
use rand::Rng;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::{TcpListener, UdpSocket}, time::Instant};

const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_RELEASED: usize = u16::MAX as usize;
const CLEANUP_BATCH: usize = 256;
const MAX_BIND_ATTEMPTS: usize = 32;

#[derive(Default)]
struct History {
    generation: u64,
    // Socket ownership is independent of the latest binding for a name:
    // another member can keep an older group socket alive.
    active: HashMap<u16, u64>,
    free: Option<BTreeSet<u16>>,
    records: HashMap<Arc<str>, Record>,
    released: BTreeMap<(Instant, u64), Arc<str>>,
}

struct Record {
    port: u16,
    generation: u64,
    closed: Option<Instant>,
}

pub(crate) type Bound<T> = gateway_core::Bound<T, Lease>;

pub(crate) struct Lease {
    history: Arc<Mutex<History>>,
    name: Arc<str>,
    port: u16,
    generation: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut history = self.history.lock().unwrap();
        // A different worker can rebind after the socket closes but before
        // this destructor acquires the mutex. Do not free its new lease.
        if history.active.get(&self.port) == Some(&self.generation) {
            history.active.remove(&self.port);
            if let Some(free) = &mut history.free {
                free.insert(self.port);
            }
        }
        let Some(record) = history.records.get_mut(&self.name) else { return };
        // A TCP group can outlive its first member. A later binding by that
        // member owns the history even if the old group is the last to close.
        if record.generation != self.generation {
            return;
        }
        let now = Instant::now();
        record.closed = Some(now);
        history.released.insert((now, self.generation), self.name.clone());
        // A close adds one record. Leave bulk expiry to the maintenance task.
        if history.released.len() > MAX_RELEASED {
            history.evict_oldest();
        }
    }
}

impl History {
    fn for_ports(ports: &[u16]) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            free: (!ports.is_empty()).then(|| ports.iter().copied().collect()),
            ..Self::default()
        }))
    }

    fn candidates(&self, name: &str, start: u16) -> Vec<u16> {
        let preferred = self.preferred(name).filter(|p| !self.active.contains_key(p));
        let Some(free) = &self.free else {
            return preferred.into_iter().chain([0]).collect();
        };
        let others = free.range(start..).chain(free.range(..start))
            .copied().filter(|p| Some(*p) != preferred);
        preferred.into_iter().chain(others).take(MAX_BIND_ATTEMPTS).collect()
    }

    fn evict_oldest(&mut self) {
        if let Some((_, name)) = self.released.pop_first() {
            self.records.remove(&name);
        }
    }

    fn prune_batch(&mut self, now: Instant) -> bool {
        for _ in 0..CLEANUP_BATCH {
            let Some((&(closed, _), _)) = self.released.first_key_value() else {
                return false;
            };
            if now.duration_since(closed) <= RETENTION {
                return false;
            }
            self.evict_oldest();
        }
        true
    }

    fn preferred(&self, name: &str) -> Option<u16> {
        let previous = self.records.get(name)?;
        (previous.closed?.elapsed() <= RETENTION).then_some(previous.port)
    }

    fn track(history: &Arc<Mutex<Self>>, name: &str, port: u16) -> Lease {
        let name: Arc<str> = name.into();
        let mut state = history.lock().unwrap();
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.active.insert(port, generation);
        if let Some(free) = &mut state.free {
            free.remove(&port);
        }
        let record = Record { port, generation, closed: None };
        if let Some(old) = state.records.insert(name.clone(), record) {
            if let Some(closed) = old.closed {
                state.released.remove(&(closed, old.generation));
            }
        }
        Lease { history: history.clone(), name, port, generation }
    }
}

pub fn uses_port_quota(proxy_type: &str) -> bool {
    matches!(proxy_type, "tcp" | "udp")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    single: Option<u16>,
    start: Option<u16>,
    end: Option<u16>,
}

#[derive(Default, Deserialize)]
#[serde(try_from = "Vec<Range>")]
pub struct PortPolicy {
    ports: Vec<u16>,
    pub(crate) declared_ranges: String,
    tcp: Arc<Mutex<History>>,
    udp: Arc<Mutex<History>>,
}

/// Only the gateway's own TCP/UDP listeners are counted. Other processes may
/// still own sockets on ports which this instance has not leased.
#[derive(Clone)]
pub(crate) struct PortUsage {
    tcp: Arc<Mutex<History>>,
    udp: Arc<Mutex<History>>,
}

impl PortUsage {
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        let counts = |history: &Mutex<History>| {
            let (leased, unleased) = {
                let state = history.lock().unwrap();
                (state.active.len(), state.free.as_ref().map(BTreeSet::len))
            };
            serde_json::json!({"leased":leased, "unleased":unleased})
        };
        serde_json::json!({"tcp":counts(&self.tcp), "udp":counts(&self.udp)})
    }
}

impl TryFrom<Vec<Range>> for PortPolicy {
    type Error = &'static str;

    fn try_from(input: Vec<Range>) -> Result<Self, Self::Error> {
        let mut ranges = Vec::with_capacity(input.len());
        let mut declared = Vec::with_capacity(input.len());
        for range in input {
            let span = match (range.single, range.start, range.end) {
                (Some(p), None, None) if p > 0 => (p, p),
                (None, Some(a), Some(b)) if 0 < a && a <= b => (a, b),
                _ => return Err("allowPorts entries require a positive single or start <= end"),
            };
            ranges.push(span);
            declared.push(if range.single.is_some() { span.0.to_string() } else { format!("{}-{}",span.0,span.1) });
        }
        ranges.sort_unstable();
        let mut ports: Vec<u16> = Vec::new();
        for (a, b) in ranges {
            let first = ports.last().map_or(u32::from(a), |&last| u32::from(a).max(u32::from(last) + 1));
            ports.extend((first..=u32::from(b)).map(|p| p as u16));
        }
        Ok(Self {
            tcp: History::for_ports(&ports),
            udp: History::for_ports(&ports),
            ports,
            declared_ranges: declared.join(","),
        })
    }
}

impl PortPolicy {
    pub(crate) fn usage(&self) -> PortUsage {
        PortUsage { tcp: self.tcp.clone(), udp: self.udp.clone() }
    }

    pub fn ranges(&self) -> Vec<String> {
        let mut ranges = Vec::new();
        let mut ports = self.ports.iter().copied().peekable();
        while let Some(start) = ports.next() {
            let mut end = start;
            while end.checked_add(1).is_some_and(|next| ports.peek() == Some(&next)) {
                end = ports.next().expect("next port was peeked");
            }
            ranges.push(if start == end {start.to_string()} else {format!("{start}-{end}")});
        }
        ranges
    }

    pub async fn prune_history(&self) {
        let now = Instant::now();
        for history in [&self.tcp, &self.udp] {
            while history.lock().unwrap().prune_batch(now) {
                tokio::task::yield_now().await;
            }
        }
    }

    pub async fn bind(&self, name: &str, addr: IpAddr, port: u16) -> Result<Bound<TcpListener>> {
        let socket = self.allocate(&self.tcp, name, port, |p| gateway_core::Bound::tcp(addr, p)).await?;
        Ok(socket.with_guard(|assigned| History::track(&self.tcp, name, assigned)))
    }

    pub async fn bind_udp(&self, name: &str, addr: IpAddr, port: u16) -> Result<Bound<UdpSocket>> {
        let socket = self.allocate(&self.udp, name, port, |p| gateway_core::Bound::udp(addr, p)).await
            .map_err(|err| {
                let detail = format!("acquire port {port} error: {err}");
                err.context(detail)
            })?;
        Ok(socket.with_guard(|assigned| History::track(&self.udp, name, assigned)))
    }

    async fn allocate<T, F: std::future::Future<Output=std::io::Result<T>>>(
        &self, history: &Mutex<History>, name: &str, port: u16, bind: impl Fn(u16) -> F
    ) -> Result<T> {
        if port != 0 {
            ensure!(self.ports.is_empty() || self.ports.binary_search(&port).is_ok(),
                    crate::admin::registrations::Rejection::PortNotAllowed);
            ensure!(!history.lock().unwrap().active.contains_key(&port),
                    crate::admin::registrations::Rejection::PortAlreadyUsed);
            return bind(port).await.context("port unavailable");
        }
        // A preference is a hint only. Keep the successfully bound socket
        // instead of probing availability and racing a second bind.
        // Only unleased entries consume the attempt budget. The OS remains
        // authoritative if another session or process wins a concurrent bind.
        let start = if self.ports.is_empty() { 0 } else {
            self.ports[rand::thread_rng().gen_range(0..self.ports.len())]
        };
        let candidates = history.lock().unwrap().candidates(name, start);
        for candidate in candidates {
            match bind(candidate).await {
                Ok(listener) => return Ok(listener),
                Err(e) if candidate != 0 && matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) => continue,
                Err(e) => return Err(e).context("port unavailable"),
            }
        }
        bail!(crate::admin::registrations::Rejection::NoAvailablePort);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn allowed(start: u16, end: u16) -> PortPolicy {
        PortPolicy::try_from(vec![Range { single: None, start: Some(start), end: Some(end) }]).unwrap()
    }

    #[test]
    fn last_free_port_is_found_at_every_start_and_after_wraparound() {
        let policy = allowed(65472, 65535);
        let mut leases: Vec<_> = (65472..65535)
            .map(|p| History::track(&policy.tcp, &p.to_string(), p)).collect();
        for start in 65472..=65535 {
            assert_eq!(policy.tcp.lock().unwrap().candidates("new", start), [65535]);
        }
        let last = History::track(&policy.tcp, "new", 65535);
        assert!(policy.tcp.lock().unwrap().candidates("full", 65535).is_empty());
        assert_eq!(policy.udp.lock().unwrap().candidates("new", 65535)[..2], [65535, 65472]);
        drop(leases.remove(0));
        assert_eq!(policy.tcp.lock().unwrap().candidates("new", 65535), [65472]);
        drop(last);
        assert_eq!(policy.tcp.lock().unwrap().candidates("new", 65472), [65535, 65472]);
        drop(leases);
        assert_eq!(policy.tcp.lock().unwrap().free.as_ref().unwrap().len(), 64);
    }

    #[test]
    fn lease_release_tracks_port_and_name_independently() {
        let policy = allowed(6000, 6001);
        let group = History::track(&policy.tcp, "app", 6000);
        let solo = History::track(&policy.tcp, "app", 6001);
        drop(group);
        assert_eq!(policy.tcp.lock().unwrap().candidates("app", 6001), [6000]);
        // A stale destructor cannot release a newer owner's port.
        let rebound = History::track(&policy.tcp, "new-owner", 6001);
        drop(solo);
        assert_eq!(policy.tcp.lock().unwrap().candidates("app", 6001), [6000]);
        drop(rebound);
        assert_eq!(policy.tcp.lock().unwrap().candidates("app", 6000), [6001, 6000]);
    }

    #[tokio::test]
    async fn reserved_port_cannot_be_awarded_to_two_owners() {
        let ip = Ipv4Addr::LOCALHOST.into();
        let policy = PortPolicy::default();
        let previous = policy.bind("original",ip,0).await.unwrap();
        let port = previous.port();
        drop(previous);
        let other = policy.bind("other",ip,port).await.unwrap();
        let retry = policy.bind("original",ip,0).await.unwrap();
        assert_ne!(retry.port(),other.port());
        assert_eq!(policy.usage().snapshot()["tcp"]["leased"],2);
        let previous = policy.bind_udp("original",ip,0).await.unwrap();
        let port = previous.port();
        drop(previous);
        let other = policy.bind_udp("other",ip,port).await.unwrap();
        let retry = policy.bind_udp("original",ip,0).await.unwrap();
        assert_ne!(retry.port(),other.port());
        assert_eq!(policy.usage().snapshot()["udp"]["leased"],2);
    }

    #[tokio::test]
    async fn external_failures_are_bounded_and_do_not_consume_ports() {
        let policy = allowed(6000, 6063);
        drop(History::track(&policy.tcp, "edge", 6012));
        let attempts = Mutex::new(Vec::new());
        let error = policy.allocate(&policy.tcp, "edge", 0, |port| {
            attempts.lock().unwrap().push(port);
            std::future::ready(Err::<(), _>(std::io::Error::from(std::io::ErrorKind::AddrInUse)))
        }).await.unwrap_err();
        assert_eq!(error.to_string(), "no available port");
        let attempts = attempts.into_inner().unwrap();
        assert_eq!(attempts[0], 6012);
        assert_eq!(attempts.len(), MAX_BIND_ATTEMPTS);
        assert_eq!(attempts.into_iter().collect::<BTreeSet<_>>().len(), MAX_BIND_ATTEMPTS);
        let state = policy.tcp.lock().unwrap();
        assert_eq!(state.free.as_ref().unwrap().len(), 64);
        assert!(state.active.is_empty());
        assert_eq!(state.preferred("edge"), Some(6012));
    }

    #[test]
    fn ranges_overlap_without_duplicates_or_overflow() {
        let policy = PortPolicy::try_from(vec![
            Range {single: None, start: Some(65533), end: Some(65535)},
            Range {single: Some(65535), start: None, end: None}
        ]).unwrap();
        assert_eq!(policy.ports, vec![65533, 65534, 65535]);
        assert_eq!(policy.declared_ranges, "65533-65535,65535");
        assert!(PortPolicy::try_from(vec![Range {single: None, start: Some(9), end: Some(3)}]).is_err());
    }

    #[tokio::test]
    async fn allowed_socket_is_held_and_released() {
        let ip = Ipv4Addr::LOCALHOST.into();
        let occupied = TcpListener::bind((ip, 0)).await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let policy = PortPolicy::try_from(vec![Range { single:Some(port), start:None, end:None }]).unwrap();
        let usage = policy.usage();
        assert!(policy.bind("app", ip, 0).await.is_err());
        assert_eq!(usage.snapshot()["tcp"]["unleased"], 1);
        drop(occupied);
        let held = policy.bind("app", ip, 0).await.unwrap();
        assert_eq!(held.port(), port);
        assert_eq!(usage.snapshot()["tcp"]["leased"], 1);
        assert_eq!(usage.snapshot()["udp"]["leased"], 0);
        assert!(policy.bind("app", ip, if port == 1 { 2 } else { 1 }).await.is_err());
        drop(held);
        assert_eq!(usage.snapshot()["tcp"]["unleased"], 1);
        assert!(PortPolicy::default().usage().snapshot()["tcp"]["unleased"].is_null());
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_starts_on_release_and_is_checked_before_the_next_sweep() {
        let policy = PortPolicy::default();
        let socket = policy.bind_udp("edge", Ipv4Addr::LOCALHOST.into(), 0).await.unwrap();
        let port = socket.port();
        tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
        policy.prune_history().await;
        assert!(policy.udp.lock().unwrap().records.contains_key("edge"));
        drop(socket);
        tokio::time::advance(RETENTION).await;
        policy.prune_history().await;
        assert_eq!(policy.udp.lock().unwrap().preferred("edge"), Some(port));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(policy.udp.lock().unwrap().preferred("edge"), None);
        policy.prune_history().await;
        let history = policy.udp.lock().unwrap();
        assert!(history.records.is_empty() && history.released.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_binds_preserve_the_last_success_and_reuse_renews_expiry() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let policy = PortPolicy::default();
        let original = policy.bind("app", ip, 0).await.unwrap();
        let port = original.port();
        let taken = TcpListener::bind((ip, 0)).await.unwrap();
        drop(original);
        tokio::time::advance(RETENTION / 2).await;
        assert!(policy.bind("app", ip, taken.local_addr().unwrap().port()).await.is_err());
        let rebound = policy.bind("app", ip, 0).await.unwrap();
        assert_eq!(rebound.port(), port);
        assert!(policy.tcp.lock().unwrap().released.is_empty());
        drop(rebound);
        tokio::time::advance(RETENTION / 2 + Duration::from_secs(1)).await;
        policy.prune_history().await;
        let history = policy.tcp.lock().unwrap();
        assert_eq!(history.preferred("app"), Some(port));
        assert_eq!(history.released.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_an_older_binding_never_extends_the_newer_preference() {
        let policy = PortPolicy::default();
        let old = History::track(&policy.tcp, "app", 6000);
        drop(History::track(&policy.tcp, "app", 7000));
        tokio::time::advance(RETENTION).await;
        drop(old);
        assert_eq!(policy.tcp.lock().unwrap().preferred("app"), Some(7000));
        tokio::time::advance(Duration::from_millis(1)).await;
        policy.prune_history().await;
        assert!(policy.tcp.lock().unwrap().records.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_history_evicts_only_the_oldest_closed_name() {
        let policy = PortPolicy::default();
        let _live = History::track(&policy.tcp, "live", 6000);
        for i in 0..=MAX_RELEASED {
            drop(History::track(&policy.tcp, &i.to_string(), 7000));
        }
        let history = policy.tcp.lock().unwrap();
        assert_eq!(history.released.len(), MAX_RELEASED);
        assert_eq!(history.records.len(), MAX_RELEASED + 1);
        assert!(history.records.contains_key("live"));
        assert!(!history.records.contains_key("0"));
        assert_eq!(history.preferred("1"), Some(7000));
    }

    #[tokio::test(start_paused = true)]
    async fn bulk_expiry_yields_and_preserves_live_and_renewed_bindings() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let policy = PortPolicy::default();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let listener = policy.bind("live", ip, 0).await.unwrap();
        let mut client = TcpStream::connect((ip, listener.port())).await.unwrap();
        let (mut peer, _) = listener.socket().accept().await.unwrap();
        for i in 0..MAX_RELEASED {
            let name = i.to_string();
            drop(History::track(&policy.tcp, &name, 6000));
            drop(History::track(&policy.udp, &name, 7000));
        }
        tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
        drop(History::track(&policy.tcp, "fresh", 8000));
        assert_eq!(policy.tcp.lock().unwrap().released.len(), MAX_RELEASED);

        let sweep = policy.prune_history();
        tokio::pin!(sweep);
        assert!(futures::poll!(&mut sweep).is_pending());
        {
            let history = policy.tcp.try_lock().expect("cleanup held its lock across a yield");
            assert_eq!(history.released.len(), MAX_RELEASED - CLEANUP_BATCH);
            assert_eq!(history.preferred("50000"), None);
        }
        let rebound = policy.bind("50000", ip, 0).await.unwrap();
        let udp = policy.bind_udp("50000", ip, 0).await.unwrap();
        client.write_all(b"live").await.unwrap();
        let mut data = [0; 4];
        peer.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"live");
        sweep.await;

        let tcp = policy.tcp.lock().unwrap();
        assert_eq!(tcp.records.len(), 3);
        assert_eq!(tcp.released.len(), 1);
        assert_eq!(tcp.preferred("fresh"), Some(8000));
        assert_eq!(tcp.records["live"].port, listener.port());
        assert_eq!(tcp.records["50000"].port, rebound.port());
        drop(tcp);
        let datagrams = policy.udp.lock().unwrap();
        assert!(datagrams.released.is_empty());
        assert_eq!(datagrams.records.len(), 1);
        assert_eq!(datagrams.records["50000"].port, udp.port());
    }
}
