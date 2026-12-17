//! XTCP provider counters belong to one local registration. Never retain
//! peer endpoints, session IDs, raw transport errors or application payloads.
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::{
    io, pin::Pin,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Default)]
struct Counts {
    last_stun_revision: Option<u64>,
    latest_discovery: u64,
    nat: Option<crate::nathole::Observation>,
    attempts: u64,
    pending: usize,
    cancelled: u64,
    failed: u64,
    last_failure: Option<&'static str>,
    peer_matches: u64,
    active: [usize; 2],
    opened: [u64; 2],
    closed: u64,
    timeouts: u64,
    last_close: Option<&'static str>,
    streams: usize,
    accepted: u64,
    two_way: u64,
    rejected: u64,
    errors: u64,
}

#[derive(Default)]
pub(crate) struct Provider {
    counts: Mutex<Counts>,
    received: AtomicU64,
    sent: AtomicU64,
}

impl Provider {
    pub(crate) fn snapshot(&self) -> Value {
        let c = self.counts.lock().unwrap();
        json!({
            "last_stun_revision":c.last_stun_revision,
            "nat":c.nat,
            "negotiation":{"attempts":c.attempts,"pending":c.pending,"failed":c.failed,
                           "cancelled":c.cancelled,"peer_matches":c.peer_matches,"last_failure":c.last_failure},
            "tunnels":{"active":c.active[0]+c.active[1],
                       "closed":c.closed,"timeouts":c.timeouts,"last_close":c.last_close,
                       "quic":{"active":c.active[0],"opened":c.opened[0]},
                       "kcp":{"active":c.active[1],"opened":c.opened[1]}},
            "streams":{"active":c.streams,"accepted":c.accepted,"two_way":c.two_way,"rejected":c.rejected,"errors":c.errors,
                       "received_bytes":self.received.load(Relaxed),"sent_bytes":self.sent.load(Relaxed)}
        })
    }

    pub(crate) fn begin(self: &Arc<Self>, revision: u64) -> Attempt {
        let mut c = self.counts.lock().unwrap();
        // Parallel work tasks may arrive at the counter in a different
        // order from the configuration snapshots they already acquired.
        c.attempts = c.attempts.saturating_add(1);
        if c.last_stun_revision.is_none_or(|current| revision >= current) {
            c.last_stun_revision = Some(revision);
            c.latest_discovery = c.attempts;
            c.nat = None;
        }
        c.pending += 1;
        Attempt { owner: self.clone(), number: c.attempts, revision, finished: false }
    }

    pub(crate) fn rejected(&self) {
        let mut c = self.counts.lock().unwrap();
        c.rejected = c.rejected.saturating_add(1);
    }

    pub(crate) fn stream(self: &Arc<Self>) -> Stream {
        let mut c = self.counts.lock().unwrap();
        c.streams += 1;
        c.accepted = c.accepted.saturating_add(1);
        Stream(self.clone())
    }
}

pub(crate) struct Attempt {
    owner: Arc<Provider>,
    number: u64,
    revision: u64,
    finished: bool,
}

impl Attempt {
    pub(crate) fn observed(&self, mapping: crate::nathole::Mapping, stun: crate::nathole::Stats) {
        let mut c = self.owner.counts.lock().unwrap();
        if self.number == c.latest_discovery && Some(self.revision) == c.last_stun_revision {
            c.nat = Some(crate::nathole::Observation {
                revision: self.revision, attempt: self.number, mapping, stun,
            });
        }
    }

    pub(crate) fn matched(&self) {
        let mut c = self.owner.counts.lock().unwrap();
        c.peer_matches = c.peer_matches.saturating_add(1);
    }

    pub(crate) fn failed(mut self, reason: &'static str) {
        let mut c = self.owner.counts.lock().unwrap();
        c.pending -= 1;
        c.failed = c.failed.saturating_add(1);
        c.last_failure = Some(reason);
        self.finished = true;
    }

    pub(crate) fn established(mut self, kcp: bool) -> Tunnel {
        let index = usize::from(kcp);
        let mut c = self.owner.counts.lock().unwrap();
        c.pending -= 1;
        c.active[index] += 1;
        c.opened[index] = c.opened[index].saturating_add(1);
        self.finished = true;
        Tunnel { owner: self.owner.clone(), index, cause: "cancelled" }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.finished {
            let mut c = self.owner.counts.lock().unwrap();
            c.pending -= 1;
            c.cancelled = c.cancelled.saturating_add(1);
        }
    }
}

pub(crate) struct Tunnel {
    owner: Arc<Provider>,
    index: usize,
    cause: &'static str,
}

impl Tunnel {
    pub(crate) fn ended(&mut self, cause: &'static str) { self.cause = cause; }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let mut c = self.owner.counts.lock().unwrap();
        c.active[self.index] -= 1;
        c.closed = c.closed.saturating_add(1);
        if matches!(self.cause, "kcp_write_timeout" | "kcp_ack_timeout" | "quic_idle_timeout") {
            c.timeouts = c.timeouts.saturating_add(1);
        }
        c.last_close = Some(self.cause);
    }
}

pub(crate) struct Stream(Arc<Provider>);
impl Stream {
    pub(crate) fn error(&self) {
        let mut c = self.0.counts.lock().unwrap();
        c.errors = c.errors.saturating_add(1);
    }
}
impl Drop for Stream {
    fn drop(&mut self) { self.0.counts.lock().unwrap().streams -= 1; }
}

// Measure application-facing reads and writes after decrypt/decompress.
// The provider may still fail to dial its backend after accepting the stream.
pub(crate) struct Metered<S> {
    io: S,
    stats: Option<Arc<Provider>>,
    directions: u8,
}

impl<S> Metered<S> {
    pub(crate) fn new(io: S, stats: Option<Arc<Provider>>) -> Self {
        Self { io, stats, directions: 0 }
    }

    fn progress(&mut self, n: usize, sent: bool) {
        let Some(stats) = &self.stats else { return };
        if n == 0 { return; }
        let bytes = if sent { &stats.sent } else { &stats.received };
        bytes.fetch_add(n as u64, Relaxed);
        if self.directions != 3 {
            self.directions |= if sent { 1 } else { 2 };
            if self.directions == 3 {
                let mut c = stats.counts.lock().unwrap();
                c.two_way = c.two_way.saturating_add(1);
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            self.progress(buf.filled().len() - before, false);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &result { self.progress(*n, true); }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    #[test]
    fn xtcp_provider_observation_cannot_regress_on_late_completion() {
        let stats = Arc::new(Provider::default());
        let a = "192.0.2.7:5000".parse().unwrap();
        let easy = crate::nathole::Mapping::from_pair([a, a]);
        let hard = crate::nathole::Mapping::from_pair([a, "192.0.2.7:4995".parse().unwrap()]);
        let first = stats.begin(7);
        let current = stats.begin(7);
        let delayed = stats.begin(6);
        current.observed(hard, Default::default());
        first.observed(easy, Default::default());
        delayed.observed(easy, Default::default());
        let sample = stats.snapshot();
        assert_eq!(sample["nat"]["attempt"], 2);
        assert_eq!(sample["nat"]["revision"], 7);
        assert_eq!(sample["nat"]["ports_difference"], 5);
        assert_eq!(sample["nat"]["regular_ports_change"], true);
        assert!(!sample.to_string().contains("192.0.2.7"));
        stats.begin(8).failed("stun");
        current.observed(hard, Default::default());
        assert!(stats.snapshot()["nat"].is_null());
    }

    #[tokio::test]
    async fn xtcp_provider_close_reasons_do_not_cross_tunnels() {
        let stats = Arc::new(Provider::default());
        let mut first = stats.begin(7).established(true);
        let mut second = stats.begin(5).established(false);
        first.ended("kcp_ack_timeout");
        drop(first);
        let sample = stats.snapshot();
        assert_eq!(sample["tunnels"]["active"], 1);
        assert_eq!(sample["last_stun_revision"], 7);
        assert_eq!(sample["tunnels"]["last_close"], "kcp_ack_timeout");
        second.ended("withdrawn");
        drop(second);
        let sample = stats.snapshot();
        assert_eq!(sample["tunnels"]["closed"], 2);
        assert_eq!(sample["tunnels"]["timeouts"], 1);
        assert_eq!(sample["tunnels"]["last_close"], "withdrawn");
        assert_eq!(sample["negotiation"]["failed"], 0);
    }

    #[tokio::test]
    async fn xtcp_provider_partial_io_and_cancellation_are_accounted_once() {
        let stats = Arc::new(Provider::default());
        let first = stats.begin(1);
        first.matched();
        first.failed("transport");
        drop(stats.begin(1));
        let second = stats.begin(1);
        second.matched();
        let tunnel = second.established(true);
        let other = stats.begin(1).established(false);
        let flow = stats.stream();
        let (io, mut peer) = duplex(3);
        let mut stream = Metered::new(io, Some(stats.clone()));
        assert_eq!(stream.write(b"abcdef").await.unwrap(), 3);
        assert_eq!(stats.snapshot()["streams"]["two_way"], 0);
        assert!(futures::poll!(std::pin::pin!(stream.write(b"pending"))).is_pending());
        peer.write_all(b"ok").await.unwrap();
        let mut data = [0u8; 8];
        let mut buf = ReadBuf::new(&mut data);
        buf.put_slice(b"x");
        futures::future::poll_fn(|cx| Pin::new(&mut stream).poll_read(cx, &mut buf)).await.unwrap();
        assert_eq!(buf.filled(), b"xok");
        stats.rejected();
        flow.error();
        let sample = stats.snapshot();
        assert_eq!(sample["negotiation"], json!({"attempts":4,"pending":0,"failed":1,
            "cancelled":1,"peer_matches":2,"last_failure":"transport"}));
        assert_eq!(sample["tunnels"]["active"], 2);
        assert_eq!(sample["streams"], json!({"accepted":1,"active":1,"errors":1,"rejected":1,"two_way":1,
            "received_bytes":2,"sent_bytes":3}));
        drop((stream, flow, tunnel, other));
        let sample = stats.snapshot();
        assert_eq!(sample["streams"]["active"], 0);
        assert_eq!(sample["tunnels"]["active"], 0);
        assert_eq!(sample["tunnels"]["kcp"]["opened"], 1);
        let mut bytes = [0; 3];
        peer.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"abc");
    }
}
