//! Idle probes for yamux 0.14. Its RTT sampler only runs on existing activity.
use futures::io::{AsyncRead, AsyncWrite};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::Duration;
use tokio::time::{sleep, Instant, Sleep};

const HEADER: usize = 12;
/// A larger frame reduces scheduling and header overhead for bulk TCP traffic.
pub const TCP_PAYLOAD: usize = 32 * 1024;
// yamux 0.14 writes a frame header and its body separately, then flushes.
// Keep this buffer on the physical TCP/TLS connection, never per stream.
const FRAME_BUFFER: usize = HEADER + TCP_PAYLOAD;

pub fn transport<T: AsyncRead + AsyncWrite + Unpin>(
    io: T,
    interval: Duration,
    tcp_tls: bool,
) -> impl AsyncRead + AsyncWrite + Unpin {
    observed_transport(io, interval, tcp_tls, None)
}

pub fn observed_transport<T: AsyncRead + AsyncWrite + Unpin>(
    io: T,
    interval: Duration,
    tcp_tls: bool,
    observer: Option<Observer>,
) -> impl AsyncRead + AsyncWrite + Unpin {
    use futures::{future::Either, io::BufWriter};
    let io = if tcp_tls {
        Either::Left(BufWriter::with_capacity(FRAME_BUFFER, io))
    } else {
        Either::Right(io)
    };
    let transport = Keepalive::new(io, interval);
    match observer {
        Some(probe) => transport.observe(probe),
        None => transport,
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);
const PING_SYN: [u8; 8] = [0, 2, 0, 1, 0, 0, 0, 0];
const PING_ACK: [u8; 8] = [0, 2, 0, 2, 0, 0, 0, 0];

/// One observation per physical yamux connection. Only local keepalive
/// probes count here. The multiplexer's own RTT probes use other IDs.
#[derive(Clone, Default)]
pub struct Observer(Arc<Mutex<Sample>>);

#[derive(Default, Clone, Copy)]
struct Sample {
    interval: Duration,
    deadline: Option<Duration>,
    sent: u64,
    acknowledged: u64,
    pending_since: Option<Instant>,
    last_ack: Option<Instant>,
    timeout: Option<ProbeTimeout>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeTimeout {
    Write,
    Ack,
}

impl Observer {
    fn sent(&self) {
        let mut sample = self.0.lock().unwrap();
        sample.sent = sample.sent.saturating_add(1);
        sample.pending_since = Some(Instant::now());
    }

    fn acknowledged(&self) {
        let mut sample = self.0.lock().unwrap();
        sample.acknowledged = sample.acknowledged.saturating_add(1);
        sample.pending_since = None;
        sample.last_ack = Some(Instant::now());
    }

    pub fn timeout(&self) -> Option<ProbeTimeout> {
        self.0.lock().unwrap().timeout
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let sample = *self.0.lock().unwrap();
        let now = Instant::now();
        let age = |at: Instant| now.saturating_duration_since(at).as_millis().min(u64::MAX as u128) as u64;
        serde_json::json!({
            "interval_seconds": sample.interval.as_secs(),
            "sent": sample.sent,
            "acknowledged": sample.acknowledged,
            "pending_ms": sample.pending_since.map(age),
            "last_ack_ms_ago": sample.last_ack.map(age),
            "timeout_seconds": sample.deadline.unwrap_or(TIMEOUT).as_secs(),
        })
    }
}

#[derive(PartialEq)]
enum Phase {
    Idle,
    Due,
    Writing(usize),
    AwaitingAck,
}

pub struct Keepalive<T> {
    io: T,
    interval: Duration,
    timeout: Duration,
    timer: Pin<Box<Sleep>>,
    phase: Phase,
    nonce: u32,
    header: [u8; HEADER],
    filled: usize,
    delivered: usize,
    payload: usize,
    observer: Option<Observer>,
    first_ack: Option<tokio::sync::oneshot::Sender<()>>,
}

impl<T> Keepalive<T> {
    pub fn new(io: T, interval: Duration) -> Self {
        Self::with_timeout(io, interval, TIMEOUT)
    }

    pub fn with_timeout(io: T, interval: Duration, timeout: Duration) -> Self {
        Self {
            io,
            interval,
            timeout,
            timer: Box::pin(sleep(interval)),
            phase: Phase::Idle,
            // yamux's own RTT IDs start at zero and increment every 10s.
            nonce: 1 << 31,
            header: [0; HEADER],
            filled: 0,
            delivered: 0,
            payload: 0,
            observer: None,
            first_ack: None,
        }
    }

    pub fn observe(mut self, observer: Observer) -> Self {
        {
            let mut sample = observer.0.lock().unwrap();
            sample.interval = self.interval;
            sample.deadline = Some(self.timeout);
        }
        self.observer = Some(observer);
        self
    }

    /// Send a ping on the first flush. A dropped receiver does not affect
    /// periodic keepalives. Dropping the transport cancels the notification.
    pub fn with_initial_probe(mut self) -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (send, recv) = tokio::sync::oneshot::channel();
        self.first_ack = Some(send);
        self.nonce = rand::random::<u32>() | (1 << 31);
        self.phase = Phase::Due;
        self.timer.as_mut().reset(Instant::now() + self.timeout);
        (self, recv)
    }

    fn arm(&mut self, cx: &mut Context<'_>, phase: Phase, delay: Duration) {
        self.phase = phase;
        self.timer.as_mut().reset(Instant::now() + delay);
        if self.timer.as_mut().poll(cx).is_ready() {
            cx.waker().wake_by_ref();
        }
    }

    fn tick(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.timer.as_mut().poll(cx).is_ready() {
            if self.phase != Phase::Idle {
                if let Some(observer) = &self.observer {
                    observer.0.lock().unwrap().timeout = Some(if self.phase == Phase::AwaitingAck {
                        ProbeTimeout::Ack
                    } else {
                        ProbeTimeout::Write
                    });
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "yamux keepalive timeout",
                ));
            }
            self.arm(cx, Phase::Due, self.timeout);
            cx.waker().wake_by_ref();
        }
        Ok(())
    }
}

impl<T: AsyncWrite + Unpin> Keepalive<T> {
    fn write_probe(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Phase::Writing(mut pos) = self.phase else {
            return Poll::Ready(Ok(()));
        };
        let mut ping = [0; HEADER];
        ping[..8].copy_from_slice(&PING_SYN);
        ping[8..].copy_from_slice(&self.nonce.to_be_bytes());
        while pos < HEADER {
            let n = ready!(Pin::new(&mut self.io).poll_write(cx, &ping[pos..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            pos += n;
            self.phase = Phase::Writing(pos);
            if pos == HEADER {
                if let Some(observer) = &self.observer { observer.sent(); }
            }
        }
        ready!(Pin::new(&mut self.io).poll_flush(cx))?;
        self.arm(cx, Phase::AwaitingAck, self.timeout);
        Poll::Ready(Ok(()))
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Keepalive<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.tick(cx)?;
        ready!(self.write_probe(cx))?;
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tick(cx)?;
        // yamux::frame::Io drains the entire outgoing frame before flushing.
        // A partial probe must also finish before the next application write.
        if self.phase == Phase::Due {
            self.phase = Phase::Writing(0);
        }
        if matches!(self.phase, Phase::Writing(_)) {
            return self.write_probe(cx);
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.write_probe(cx))?;
        Pin::new(&mut self.io).poll_close(cx)
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Keepalive<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            this.tick(cx)?;
            if this.payload > 0 {
                let limit = this.payload.min(buf.len());
                let n = ready!(Pin::new(&mut this.io).poll_read(cx, &mut buf[..limit]))?;
                this.payload -= n;
                return Poll::Ready(Ok(n));
            }
            while this.filled < HEADER {
                let n =
                    ready!(Pin::new(&mut this.io).poll_read(cx, &mut this.header[this.filled..]))?;
                if n == 0 {
                    if this.filled != 0 {
                        return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                    }
                    return Poll::Ready(Ok(0));
                }
                this.filled += n;
            }
            let length = u32::from_be_bytes(this.header[8..].try_into().unwrap());
            if this.header[..8] == PING_ACK
                && length == this.nonce
                && matches!(this.phase, Phase::AwaitingAck | Phase::Writing(HEADER))
            {
                this.filled = 0;
                if let Some(observer) = &this.observer { observer.acknowledged(); }
                if let Some(ready) = this.first_ack.take() { let _ = ready.send(()); }
                this.nonce = this.nonce.wrapping_add(1) | (1 << 31);
                this.arm(cx, Phase::Idle, this.interval);
                continue;
            }
            let n = buf.len().min(HEADER - this.delivered);
            buf[..n].copy_from_slice(&this.header[this.delivered..this.delivered + n]);
            this.delivered += n;
            if this.delivered == HEADER {
                // Only DATA has a body. For other frames length is a control value.
                if this.header[1] == 0 {
                    this.payload = length as usize;
                }
                this.filled = 0;
                this.delivered = 0;
            }
            return Poll::Ready(Ok(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::{AsyncReadExt, AsyncWriteExt};
    use std::collections::VecDeque;
    use tokio::time::advance;

    #[derive(Default)]
    struct Fragmented {
        incoming: VecDeque<u8>,
        outgoing: Vec<u8>,
        blocked: bool,
        resume: bool,
    }

    impl AsyncRead for Fragmented {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            let Some(byte) = self.incoming.pop_front() else {
                return Poll::Pending;
            };
            buf[0] = byte;
            Poll::Ready(Ok(1))
        }
    }

    impl AsyncWrite for Fragmented {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.blocked {
                if self.resume {
                    self.blocked = false;
                    cx.waker().wake_by_ref();
                }
                return Poll::Pending;
            }
            let n = buf.len().min(3);
            self.outgoing.extend_from_slice(&buf[..n]);
            self.blocked = self.outgoing.len() == 3;
            Poll::Ready(Ok(n))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    const INTERVAL: Duration = Duration::from_secs(30);
    const PING: [u8; HEADER] = [0, 2, 0, 1, 0, 0, 0, 0, 128, 0, 0, 0];
    const ACK: [u8; HEADER] = [0, 2, 0, 2, 0, 0, 0, 0, 128, 0, 0, 0];

    #[tokio::test(start_paused = true)]
    async fn coalesced_frame_survives_partial_flush_probe_and_close() {
        let mut sink = Fragmented::default();
        let data = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0x80, 0];
        let payload = [0x5a; TCP_PAYLOAD];
        {
            let mut conn = transport(&mut sink, INTERVAL, true);
            conn.write_all(&data).await.unwrap();
            conn.write_all(&payload).await.unwrap();
            assert!(futures::poll!(conn.flush()).is_pending());
        }
        assert_eq!(sink.outgoing, data[..3]);
        let mut sink = Fragmented { resume: true, ..Default::default() };
        {
            let mut conn = transport(&mut sink, INTERVAL, true);
            conn.write_all(&data).await.unwrap();
            advance(INTERVAL).await;
            conn.write_all(&payload).await.unwrap();
            conn.flush().await.unwrap();
            conn.write_all(&ACK).await.unwrap();
            conn.close().await.unwrap();
        }
        assert_eq!(sink.outgoing, [&data[..], &payload, &PING, &ACK].concat());
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_coalesced_write_times_out_and_plain_io_bypasses_buffer() {
        for buffered in [false, true] {
            let mut sink = Fragmented::default();
            let mut conn = transport(&mut sink, INTERVAL, buffered);
            let n = conn.write(&PING).await.unwrap();
            assert_eq!(n, if buffered { HEADER } else { 3 });
            if buffered {
                assert!(futures::poll!(conn.flush()).is_pending());
                advance(INTERVAL + TIMEOUT).await;
                assert!(futures::poll!(conn.flush()).is_pending());
                advance(TIMEOUT).await;
                assert_eq!(conn.flush().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn initial_probe_requires_its_own_reply_before_admission() {
        let (mut stream, mut ready) = Keepalive::new(Fragmented::default(), INTERVAL).with_initial_probe();
        assert!(futures::poll!(stream.flush()).is_pending());
        stream.io.blocked = false;
        stream.flush().await.unwrap();
        assert_eq!(stream.io.outgoing.len(), HEADER);
        assert_eq!(stream.io.outgoing[..8], PING_SYN);
        let mut reply = ACK;
        reply[8..].copy_from_slice(&stream.io.outgoing[8..]);
        let mut unrelated = reply;
        unrelated[11] ^= 1;
        stream.io.incoming.extend(unrelated);
        let mut frame = [0; HEADER];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, unrelated);
        assert!(futures::poll!(&mut ready).is_pending());
        stream.io.incoming.extend([reply, PING].concat());
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, PING);
        ready.await.unwrap();
        assert!(stream.phase == Phase::Idle);
        let (cancelled, ready) = Keepalive::new(Fragmented::default(), INTERVAL).with_initial_probe();
        drop(cancelled);
        assert!(ready.await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn partial_ping_precedes_data_and_only_matching_ack_resets_deadline() {
        let mut stream = Keepalive::new(Fragmented::default(), INTERVAL);
        let observer = Observer::default();
        stream.observer = Some(observer.clone());
        advance(INTERVAL).await;
        assert!(futures::poll!(stream.flush()).is_pending());
        assert_eq!(stream.io.outgoing, PING[..3]);
        assert_eq!(observer.snapshot()["sent"], 0);
        stream.io.blocked = false;
        let data = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 12];
        stream.write_all(&data).await.unwrap();
        assert_eq!(stream.io.outgoing, [PING, data].concat());

        let rtt = [0, 2, 0, 2, 0, 0, 0, 0, 0, 0, 0, 1];
        stream
            .io
            .incoming
            .extend([data, ACK, rtt, ACK, PING].concat());
        let mut buf = [0; 3 * HEADER];
        for chunk in buf.chunks_mut(5) {
            stream.read_exact(chunk).await.unwrap();
        }
        assert_eq!(buf.as_slice(), [data, ACK, rtt].concat());
        assert!(stream.phase == Phase::AwaitingAck);
        assert_eq!(observer.snapshot()["sent"], 1);
        assert_eq!(observer.snapshot()["acknowledged"], 0);
        assert!(observer.snapshot()["pending_ms"].is_number());
        let mut peer_probe = [0; HEADER];
        stream.read_exact(&mut peer_probe).await.unwrap();
        assert_eq!(peer_probe, PING);
        assert_eq!(observer.snapshot()["acknowledged"], 1);
        assert!(observer.snapshot()["pending_ms"].is_null());
        assert!(stream.phase == Phase::Idle);
        advance(INTERVAL - Duration::from_secs(1)).await;
        stream.flush().await.unwrap();
        assert_eq!(stream.io.outgoing.len(), 2 * HEADER);
        advance(Duration::from_secs(1)).await;
        stream.flush().await.unwrap();
        assert_eq!(stream.io.outgoing.len(), 3 * HEADER);
        assert_eq!(stream.io.outgoing.last(), Some(&1));
        assert_eq!(observer.snapshot()["last_ack_ms_ago"], 30_000);
        advance(TIMEOUT).await;
        assert_eq!(stream.flush().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(observer.timeout(), Some(ProbeTimeout::Ack));
    }

    #[tokio::test(start_paused = true)]
    async fn peer_deadline_is_local_and_separates_ack_from_write_expiry() {
        let interval = Duration::from_secs(2);
        let timeout = Duration::from_secs(3);
        for blocked in [true, false] {
            let observer = Observer::default();
            let io = Fragmented { resume: !blocked, ..Default::default() };
            let mut stream = Keepalive::with_timeout(io, interval, timeout).observe(observer.clone());
            assert_eq!(observer.snapshot()["timeout_seconds"], 3);
            advance(interval).await;
            if blocked {
                assert!(futures::poll!(stream.flush()).is_pending());
            } else {
                stream.flush().await.unwrap();
            }
            advance(timeout - Duration::from_millis(1)).await;
            assert!(futures::poll!(stream.read(&mut [0])).is_pending());
            assert_eq!(observer.timeout(), None);
            advance(Duration::from_millis(1)).await;
            assert_eq!(stream.read(&mut [0]).await.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(observer.timeout(), Some(if blocked { ProbeTimeout::Write } else { ProbeTimeout::Ack }));
        }
        let observer = Observer::default();
        let _default = Keepalive::new(Fragmented::default(), interval).observe(observer.clone());
        assert_eq!(observer.snapshot()["timeout_seconds"], 10);
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_probe_write_expires() {
        let mut stream = Keepalive::new(Fragmented::default(), INTERVAL);
        let observer = Observer::default();
        stream.observer = Some(observer.clone());
        advance(INTERVAL).await;
        assert!(futures::poll!(stream.flush()).is_pending());
        advance(TIMEOUT).await;
        assert_eq!(
            stream.flush().await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(observer.timeout(), Some(ProbeTimeout::Write));
        assert_eq!(observer.snapshot()["sent"], 0);
    }
}
