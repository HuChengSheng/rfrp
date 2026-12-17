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
        // Go uses the smaller of the configured rate and the platform's max int.
        let burst = bytes_per_second.min(isize::MAX as u64) as usize;
        Some(Self(Arc::new(Shared {
            rate: bytes_per_second,
            burst,
            bucket: Mutex::new(Bucket {
                credit: burst as u128 * SCALE,
                updated: Instant::now(),
                waiting: VecDeque::new(),
            }),
        })))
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

pub(crate) struct Limited<S> {
    stream: S,
    limiter: Limiter,
    read_wait: Option<Wait>,
    write_wait: Option<Wait>,
    buffer: Vec<u8>,
    start: usize,
}

impl<S> Limited<S> {
    pub(crate) fn new(stream: S, limiter: &Limiter) -> Self {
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
    use futures::{
        future::poll_fn,
        io::{AsyncReadExt, AsyncWriteExt, Cursor},
        poll,
    };
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn shares_one_burst_across_read_write_and_connections() {
        let limiter = Limiter::new(1000).unwrap();
        let mut first = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut second = Limited::new(Cursor::new(vec![42; 500]), &limiter);
        let start = Instant::now();
        first.write_all(&[1; 800]).await.unwrap();
        let mut data = [0u8; 500];
        second.read_exact(&mut data).await.unwrap();
        assert_eq!(data, [42; 500]);
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        first.write_all(&[2; 1000]).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(1300));
    }

    #[tokio::test(start_paused = true)]
    async fn partial_writes_return_unused_credit() {
        let limiter = Limiter::new(10).unwrap();
        let mut storage = [0u8; 3];
        let mut fixed = Limited::new(Cursor::new(&mut storage[..]), &limiter);
        let start = Instant::now();
        assert_eq!(fixed.write(b"0123456789").await.unwrap(), 3);
        let mut other = Limited::new(Cursor::new(Vec::new()), &limiter);
        other.write_all(b"3456789").await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        other.write_all(b"0").await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_removes_waiter_and_does_not_delay_sibling() {
        let limiter = Limiter::new(100).unwrap();
        let mut idle = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut short = Limited::new(Cursor::new(Vec::new()), &limiter);
        idle.write_all(&[1; 100]).await.unwrap();
        assert!(poll!(idle.write_all(&[2; 100])).is_pending());
        assert!(poll!(short.write_all(&[3; 10])).is_pending());
        advance(Duration::from_millis(100)).await;
        drop(idle);
        assert!(poll!(short.write_all(&[3; 10])).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_preserves_data_when_caller_changes_buffer() {
        let limiter = Limiter::new(8).unwrap();
        let mut io = Limited::new(Cursor::new(b"abcdefgh".to_vec()), &limiter);
        let mut consume = Limited::new(Cursor::new(Vec::new()), &limiter);
        consume.write_all(b"12345678").await.unwrap();
        assert!(poll!(io.read(&mut [0; 8])).is_pending());
        let mut small = [0; 2];
        io.read_exact(&mut small).await.unwrap();
        assert_eq!(&small, b"ab");
        let mut rest = [0; 6];
        assert_eq!(
            poll!(io.read(&mut rest)).map(Result::unwrap),
            Poll::Ready(6)
        );
        assert_eq!(&rest, b"cdefgh");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unpolled_but_live_waiter_cannot_stop_the_queue() {
        let limiter = Limiter::new(10).unwrap();
        let mut idle = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut active = Limited::new(Cursor::new(Vec::new()), &limiter);
        idle.write_all(b"0123456789").await.unwrap();
        assert!(poll!(idle.write_all(b"xxxxx")).is_pending());
        let start = Instant::now();
        active.write_all(b"y").await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(600));
        drop(idle); // Its five granted bytes are unused.
        assert!(poll!(poll_fn(|cx| Pin::new(&mut active).poll_write(cx, b"zzzzz"))).is_ready());
        assert!(Limiter::new(0).is_none());
    }
}
