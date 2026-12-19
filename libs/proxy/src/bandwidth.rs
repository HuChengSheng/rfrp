//! Per-proxy token bucket shared by the read and write halves of every work stream.
use futures::io::{AsyncRead, AsyncWrite};
use futures::task::AtomicWaker;
use futures::{ready, Future};
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::time::{sleep_until, Instant, Sleep};

const SCALE: u128 = 1_000_000_000;
const MAX_CHUNK: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub struct Limiter(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    rate: u64,
    burst: usize,
    bucket: Mutex<Bucket>,
}

#[derive(Debug)]
struct Bucket {
    // Fractional bytes are retained even at sub-byte elapsed times.
    credit: u128,
    dropped_packets: u64,
    updated: Instant,
    waiting: VecDeque<Arc<Ticket>>,
}

#[derive(Debug)]
struct Ticket {
    bytes: usize,
    granted: AtomicBool,
    waker: AtomicWaker,
}

struct Wait {
    limiter: Limiter,
    ticket: Arc<Ticket>,
    timer: Pin<Box<Sleep>>,
    claimed: bool,
}

impl Limiter {
    pub fn new(bytes_per_second: u64) -> Option<Self> {
        if bytes_per_second == 0 {
            return None;
        }
        // Cap the one-second burst to a representable I/O length on 32-bit hosts.
        let burst = bytes_per_second.min(isize::MAX as u64) as usize;
        Some(Self(Arc::new(Shared {
            rate: bytes_per_second,
            burst,
            bucket: Mutex::new(Bucket {
                credit: burst as u128 * SCALE,
                dropped_packets: 0,
                updated: Instant::now(),
                waiting: VecDeque::new(),
            }),
        })))
    }

    pub fn bytes_per_second(&self) -> u64 {
        self.0.rate
    }

    pub fn dropped_packets(&self) -> u64 {
        self.0.bucket.lock().unwrap().dropped_packets
    }

    /// Keep a single waiting stream from reserving a full second of credit.
    pub fn quantum(&self) -> usize {
        self.0.burst.div_ceil(20).min(MAX_CHUNK)
    }

    /// Wait without holding the bucket lock. A dropped future withdraws its
    /// queued ticket, so cancellation cannot stall sibling streams.
    pub async fn acquire(&self, mut bytes: usize) {
        while bytes > 0 {
            let mut pending = None;
            let n = bytes.min(self.quantum());
            bytes -= std::future::poll_fn(|cx| self.poll_allow(&mut pending, n, cx)).await;
        }
    }

    /// UDP must stay atomic. Don't backlog a datagram or bypass queued streams.
    pub fn try_packet(&self, bytes: usize) -> bool {
        let mut bucket = self.0.bucket.lock().unwrap();
        self.refill(&mut bucket, Instant::now());
        let cost = bytes.max(1) as u128 * SCALE;
        if !bucket.waiting.is_empty() || cost > bucket.credit {
            bucket.dropped_packets = bucket.dropped_packets.saturating_add(1);
            return false;
        }
        bucket.credit -= cost;
        true
    }

    fn chunk(&self, len: usize) -> usize {
        len.min(self.0.burst).min(MAX_CHUNK)
    }

    fn refill(&self, bucket: &mut Bucket, now: Instant) {
        let elapsed = now
            .saturating_duration_since(bucket.updated)
            .as_nanos()
            .min(SCALE);
        bucket.credit =
            (bucket.credit + elapsed * self.0.rate as u128).min(self.0.burst as u128 * SCALE);
        bucket.updated = now;
    }

    fn refund(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut bucket = self.0.bucket.lock().unwrap();
        self.refill(&mut bucket, Instant::now());
        bucket.credit = (bucket.credit + bytes as u128 * SCALE).min(self.0.burst as u128 * SCALE);
        let wakes: Vec<_> = bucket
            .waiting
            .iter()
            .filter_map(|ticket| ticket.waker.take())
            .collect();
        drop(bucket);
        for waker in wakes {
            waker.wake();
        }
    }

    fn poll_allow(
        &self,
        pending: &mut Option<Wait>,
        n: usize,
        cx: &mut Context<'_>,
    ) -> Poll<usize> {
        let mut bucket = self.0.bucket.lock().unwrap();
        let now = Instant::now();
        self.refill(&mut bucket, now);
        if pending.is_none() {
            let cost = n as u128 * SCALE;
            if bucket.waiting.is_empty() && cost <= bucket.credit {
                bucket.credit -= cost;
                return Poll::Ready(n);
            }
            let ticket = Arc::new(Ticket {
                bytes: n,
                granted: AtomicBool::new(false),
                waker: AtomicWaker::new(),
            });
            bucket.waiting.push_back(ticket.clone());
            *pending = Some(Wait {
                limiter: self.clone(),
                ticket,
                timer: Box::pin(sleep_until(now)),
                claimed: false,
            });
        }
        let wait = pending.as_mut().expect("queued rate request");
        wait.ticket.waker.register(cx.waker());
        // Any active waiter can advance the queue. A temporarily unpolled
        // direction therefore cannot lock out the other half of the stream.
        let mut wakes = Vec::new();
        while let Some(front) = bucket.waiting.front() {
            let cost = front.bytes as u128 * SCALE;
            if cost > bucket.credit {
                break;
            }
            bucket.credit -= cost;
            let granted = bucket.waiting.pop_front().unwrap();
            granted.granted.store(true, Ordering::Relaxed);
            if !Arc::ptr_eq(&granted, &wait.ticket) {
                if let Some(waker) = granted.waker.take() {
                    wakes.push(waker);
                }
            }
        }
        if wait.ticket.granted.load(Ordering::Relaxed) {
            wait.claimed = true;
            let bytes = wait.ticket.bytes;
            drop(bucket);
            for waker in wakes {
                waker.wake();
            }
            *pending = None;
            return Poll::Ready(bytes);
        }
        let mut needed = 0;
        for ticket in &bucket.waiting {
            needed += ticket.bytes as u128 * SCALE;
            if Arc::ptr_eq(ticket, &wait.ticket) {
                break;
            }
        }
        // Check at least once per burst interval: the bucket cannot bank
        // more than a burst while no task is running.
        let nanos = (needed - bucket.credit)
            .div_ceil(self.0.rate as u128)
            .min(SCALE) as u64;
        drop(bucket);
        for waker in wakes {
            waker.wake();
        }
        let deadline = now + Duration::from_nanos(nanos);
        wait.timer.as_mut().reset(deadline);
        if wait.timer.as_mut().poll(cx).is_ready() {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if self.claimed {
            return;
        }
        let mut bucket = self.limiter.0.bucket.lock().unwrap();
        if self.ticket.granted.load(Ordering::Relaxed) {
            drop(bucket);
            self.limiter.refund(self.ticket.bytes);
            return;
        }
        bucket
            .waiting
            .retain(|ticket| !Arc::ptr_eq(ticket, &self.ticket));
        let wakes: Vec<_> = bucket
            .waiting
            .iter()
            .filter_map(|ticket| ticket.waker.take())
            .collect();
        drop(bucket);
        for waker in wakes {
            waker.wake();
        }
    }
}

pub struct Limited<S> {
    stream: S,
    limiter: Limiter,
    read_wait: Option<Wait>,
    write_wait: Option<Wait>,
    buffer: Vec<u8>,
    start: usize,
}

impl<S> Limited<S> {
    pub fn new(stream: S, limiter: &Limiter) -> Self {
        Self {
            stream,
            limiter: limiter.clone(),
            read_wait: None,
            write_wait: None,
            buffer: Vec::new(),
            start: 0,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Limited<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if out.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.buffer.is_empty() {
            this.buffer.resize(this.limiter.chunk(out.len()), 0);
            match Pin::new(&mut this.stream).poll_read(cx, &mut this.buffer) {
                Poll::Ready(Ok(n)) if n > 0 => this.buffer.truncate(n),
                other => {
                    this.buffer.clear();
                    return other;
                }
            }
        }
        let len = (this.buffer.len() - this.start).min(out.len());
        let allowed = ready!(this.limiter.poll_allow(&mut this.read_wait, len, cx));
        let n = len.min(allowed);
        out[..n].copy_from_slice(&this.buffer[this.start..this.start + n]);
        this.start += n;
        if this.start == this.buffer.len() {
            this.buffer.clear();
            this.start = 0;
        }
        this.limiter.refund(allowed - n);
        Poll::Ready(Ok(n))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Limited<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if input.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let len = this.limiter.chunk(input.len());
        let allowed = ready!(this.limiter.poll_allow(&mut this.write_wait, len, cx));
        let result = Pin::new(&mut this.stream).poll_write(cx, &input[..allowed.min(len)]);
        let written = match result {
            Poll::Ready(Ok(n)) => n,
            _ => 0,
        };
        this.limiter.refund(allowed - written);
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write_wait = None;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.write_wait = None;
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn native_waiters_are_fair_and_cancel_safe() {
        let limiter = Limiter::new(1_000).unwrap();
        assert_eq!(limiter.quantum(), 50);
        limiter.acquire(1_000).await;
        let start = Instant::now();
        {
            let mut first = Box::pin(limiter.acquire(500));
            assert!(futures::poll!(&mut first).is_pending());
            limiter.acquire(10).await;
            assert_eq!(start.elapsed(), Duration::from_millis(60));
        }
        // Cancellation refunds the unclaimed chunk granted by the sibling.
        assert!(limiter.try_packet(50));
        assert!(!limiter.try_packet(0));
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(!limiter.try_packet(1_001));
        assert_eq!(limiter.dropped_packets(), 2);
        assert!(limiter.try_packet(1_000));
        limiter.acquire(2_000).await;
        assert_eq!(start.elapsed(), Duration::from_millis(12_060));
    }
}
