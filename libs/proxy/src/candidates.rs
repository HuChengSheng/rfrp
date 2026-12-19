//! Race socket establishment only. The caller owns the overall deadline and
//! starts the proxy handshake or application protocol on the winning socket.
use futures::future::poll_fn;
use std::{collections::{HashSet, VecDeque}, future::Future, net::{IpAddr, SocketAddr}, task::Poll, time::Duration};
use tokio::time::{sleep_until, Instant};

// Classify IPv4-mapped literals like IPv4, keeping scoped IPv6 addresses intact.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => SocketAddr::new(ip.into(), addr.port()),
        IpAddr::V6(_) => addr,
    }
}

const STAGGER: Duration = Duration::from_millis(250);
const MAX_IN_FLIGHT: usize = 4;

// Own both lists and iterate lazily. A DNS answer with many source and
// destination addresses should not allocate their Cartesian product.
pub struct Pairs {
    peers: Vec<SocketAddr>,
    sources: [Vec<SocketAddr>; 2],
    peer: usize,
    source: usize,
}

pub fn pairs(peers: Vec<SocketAddr>, locals: Vec<SocketAddr>, tcp: bool) -> Pairs {
    let mut sources = [Vec::new(), Vec::new()];
    for local in locals {
        if tcp && local.ip().is_unspecified() {
            // On TCP a wildcard means leave the source choice to the OS.
            for family in &mut sources {
                if !family.iter().any(|a: &SocketAddr| a.ip().is_unspecified()) {
                    family.push(local);
                }
            }
        } else {
            sources[usize::from(local.is_ipv6())].push(local);
        }
    }
    Pairs { peers, sources, peer: 0, source: 0 }
}

impl Iterator for Pairs {
    type Item = (SocketAddr, SocketAddr);

    fn next(&mut self) -> Option<Self::Item> {
        // Try the preferred matching source on each remote before cycling
        // through additional source addresses.
        while self.source < self.sources[0].len().max(self.sources[1].len()) {
            while let Some(&peer) = self.peers.get(self.peer) {
                self.peer += 1;
                if let Some(&local) = self.sources[usize::from(peer.is_ipv6())].get(self.source) {
                    return Some((local, peer));
                }
            }
            self.peer = 0;
            self.source += 1;
        }
        None
    }
}

// Preserve resolver preference within each family. Give the other family
// the second slot even when the resolver grouped all its answers together.
pub fn ordered(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if addrs.is_empty() { return addrs; }
    if addrs.len() == 1 { return addrs.into_iter().map(canonical).collect(); }
    let mut seen = HashSet::new();
    let (mut primary, mut other) = (VecDeque::new(), VecDeque::new());
    let v4_first = canonical(addrs[0]).is_ipv4();
    for address in addrs {
        let address = canonical(address);
        if !seen.insert(address) { continue; }
        if address.is_ipv4() == v4_first { primary.push_back(address); }
        else { other.push_back(address); }
    }
    let mut sorted = Vec::with_capacity(seen.len());
    while !primary.is_empty() || !other.is_empty() {
        if let Some(addr) = primary.pop_front() { sorted.push(addr); }
        if let Some(addr) = other.pop_front() { sorted.push(addr); }
    }
    sorted
}

/// All attempts are owned by this future, so cancellation drops their sockets.
/// Keep the preferred address alive for the caller's full budget. When all
/// slots are occupied, rotate the oldest fallback to try the next address.
pub async fn race<I, F, T, E>(
    candidates: I,
    mut connect: impl FnMut(I::Item) -> F,
    empty: impl FnOnce() -> E,
) -> Result<T, E>
where
    I: IntoIterator,
    F: Future<Output = Result<T, E>>,
{
    let mut addresses = candidates.into_iter().peekable();
    let first = addresses.next().ok_or_else(empty)?;
    if addresses.peek().is_none() { return connect(first).await; }
    let mut attempts = VecDeque::from([Box::pin(connect(first))]);
    let mut next = Instant::now() + STAGGER;
    loop {
        let completed = poll_fn(|cx| {
            for (i, attempt) in attempts.iter_mut().enumerate() {
                if let Poll::Ready(result) = attempt.as_mut().poll(cx) {
                    return Poll::Ready((i, result));
                }
            }
            Poll::Pending
        });
        tokio::select! {
            biased;
            (index, result) = completed => {
                attempts.remove(index);
                match result {
                    Ok(value) => return Ok(value),
                    Err(error) if attempts.is_empty() && addresses.peek().is_none() => return Err(error),
                    Err(_) => next = Instant::now(),
                }
            }
            _ = sleep_until(next), if addresses.peek().is_some() => {
                if attempts.len() == MAX_IN_FLIGHT {
                    attempts.remove(1);
                }
                attempts.push_back(Box::pin(connect(addresses.next().unwrap())));
                next = Instant::now() + STAGGER;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn alternates_families_and_keeps_scope_and_order() {
        let v6a = "[::1]:7".parse().unwrap();
        let v6b = "[fe80::1%3]:7".parse().unwrap();
        let v6c = "[fe80::1%4]:7".parse().unwrap();
        let v4a = "127.0.0.1:7".parse().unwrap();
        let v4b = "127.0.0.2:7".parse().unwrap();
        let mapped = "[::ffff:127.0.0.1]:7".parse().unwrap();
        assert_eq!(ordered(vec![v6a, v6b, v6c, v4a, v4b, mapped, v6b]), [v6a, v4a, v6b, v4b, v6c]);
        assert_eq!(ordered(vec![mapped, v4b, v6a]), [v4a, v6a, v4b]);
        assert_eq!(ordered(vec![mapped]), [v4a]);
    }

    #[test]
    fn sources_match_family_and_cycle_after_each_remote() {
        let a = "127.0.0.1:7".parse().unwrap();
        let b = "127.0.0.2:7".parse().unwrap();
        let c = "[::1]:7".parse().unwrap();
        let x = "127.0.0.3:0".parse().unwrap();
        let y = "127.0.0.4:0".parse().unwrap();
        let z = "[::1]:0".parse().unwrap();
        let any = "0.0.0.0:0".parse().unwrap();
        assert_eq!(pairs(vec![a, c, b], vec![x, y, z], true).collect::<Vec<_>>(),
                   [(x, a), (z, c), (x, b), (y, a), (y, b)]);
        assert_eq!(pairs(vec![c], vec![x], true).next(), None);
        assert_eq!(pairs(vec![c], vec![any], true).next(), Some((any, c)));
        assert_eq!(pairs(vec![c], vec![any], false).next(), None);
        assert_eq!(pairs(vec![a], vec![], true).next(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn early_refusal_skips_delay_and_success_stops_new_attempts() {
        let start = Instant::now();
        let result = race(0..5, |address| async move {
            match address {
                0 => Err("refused"),
                1 => Ok(1),
                _ => panic!("attempt after success"),
            }
        }, || "empty").await;
        assert_eq!(result, Ok(1));
        assert!(start.elapsed() < STAGGER);
        assert_eq!(race(0..0, |n| async move { Ok(n) }, || "empty").await, Err("empty"));
        assert_eq!(race(0..3, |n| async move { Err::<(), _>(n) }, || 10).await, Err(2));
    }

    struct Attempt<'a>(&'a Cell<usize>);
    impl Drop for Attempt<'_> {
        fn drop(&mut self) { self.0.set(self.0.get() - 1); }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_addresses_are_bounded_and_losers_are_dropped() {
        let live = Cell::new(0usize);
        let start = Instant::now();
        let result = race(0..7, |n| {
            live.set(live.get() + 1);
            assert!(live.get() <= MAX_IN_FLIGHT);
            let attempt = Attempt(&live);
            async move {
                let _attempt = attempt;
                if n == 6 { Ok(n) } else { std::future::pending().await }
            }
        }, || "empty").await;
        assert_eq!(result, Ok(6));
        assert!(start.elapsed() >= STAGGER * 6);
        assert_eq!(live.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_releases_all_pending_dials_under_one_deadline() {
        let live = Cell::new(0usize);
        let attempts = Cell::new(0usize);
        let dial = race(0..20, |_| {
            attempts.set(attempts.get() + 1);
            live.set(live.get() + 1);
            let attempt = Attempt(&live);
            async move {
                let _attempt = attempt;
                std::future::pending::<Result<(), ()>>().await
            }
        }, || ());
        assert!(tokio::time::timeout(Duration::from_millis(620), dial).await.is_err());
        assert_eq!(attempts.get(), 3);
        assert_eq!(live.get(), 0);
    }
}
