//! One provider work stream may serve many UDP peers. Only its owner settles
//! counters, so a management snapshot or a peer expiring cannot settle twice.
use futures::{AsyncRead, AsyncWrite};
use serde::Serialize;
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::{
    io,
    pin::Pin,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    task::{Context, Poll},
};

#[derive(Default, Serialize)]
struct Closed {
    streams: u64,
    sent_encoded: u64,
    received_encoded: u64,
    sent_decoded: u64,
    received_decoded: u64,
}

#[derive(Default)]
pub(crate) struct Totals(Mutex<Closed>);

impl Totals {
    fn record(&self, live: &Live) {
        let mut total = self.0.lock().unwrap();
        total.streams = total.streams.saturating_add(1);
        total.sent_encoded = total.sent_encoded.saturating_add(live.sent_encoded.load(Relaxed));
        total.received_encoded = total.received_encoded.saturating_add(live.received_encoded.load(Relaxed));
        total.sent_decoded = total.sent_decoded.saturating_add(live.sent_decoded.load(Relaxed));
        total.received_decoded = total.received_decoded.saturating_add(live.received_decoded.load(Relaxed));
    }

    pub(crate) fn snapshot(&self) -> Value {
        json!(&*self.0.lock().unwrap())
    }
}

pub(crate) struct Live {
    id: u64,
    shared: bool,
    compression: bool,
    encryption: bool,
    sent_encoded: AtomicU64,
    received_encoded: AtomicU64,
    pub(super) sent_decoded: AtomicU64,
    pub(super) received_decoded: AtomicU64,
}

impl Live {
    pub(super) fn new(shared: bool, compression: bool, encryption: bool) -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Relaxed), shared, compression, encryption,
            sent_encoded: 0.into(), received_encoded: 0.into(),
            sent_decoded: 0.into(), received_decoded: 0.into(),
        })
    }

    pub(crate) fn snapshot(&self) -> Value {
        json!({
            "work_id": self.id,
            "scope": if self.shared { "work_stream" } else { "connection" },
            "compression": self.compression, "encryption": self.encryption,
            "sent_encoded": self.sent_encoded.load(Relaxed),
            "received_encoded": self.received_encoded.load(Relaxed),
            "sent_decoded": self.sent_decoded.load(Relaxed),
            "received_decoded": self.received_decoded.load(Relaxed),
        })
    }
}

// Owned only by the I/O wrapper, never by Live (which can outlive the stream).
pub(super) struct Settlement {
    pub live: Arc<Live>,
    pub mapping: Arc<Totals>,
    pub gateway: Arc<Totals>,
}

impl Drop for Settlement {
    fn drop(&mut self) {
        self.mapping.record(&self.live);
        self.gateway.record(&self.live);
    }
}

// Inside the work codecs, above the transport, after StartWorkConn. A short
// write or cancelled flush contributes only bytes the transport accepted.
pub(super) struct Encoded<S> {
    pub stream: S,
    pub settlement: Option<Settlement>,
}

// Each counter has one writer (the stream), readers only take samples.
fn advance(counter: &AtomicU64, n: usize) {
    counter.store(counter.load(Relaxed).saturating_add(n as u64), Relaxed);
}

impl<S: AsyncRead + Unpin> AsyncRead for Encoded<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        let n = futures::ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        if let Some(s) = &self.settlement { advance(&s.live.received_encoded, n); }
        Poll::Ready(Ok(n))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Encoded<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let n = futures::ready!(Pin::new(&mut self.stream).poll_write(cx, buf))?;
        if let Some(s) = &self.settlement { advance(&s.live.sent_encoded, n); }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{AsyncReadExt, AsyncWriteExt, FutureExt};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test]
    async fn partial_io_pending_and_errors_settle_once_even_with_live_snapshots() {
        let (io, peer) = tokio::io::duplex(3);
        let mut peer = peer.compat();
        let live = Live::new(true, false, false);
        let gateway = Arc::new(Totals::default());
        let mapping = Arc::new(Totals::default());
        let mut work = Encoded { stream: io.compat(), settlement: Some(Settlement {
            live: live.clone(), mapping: mapping.clone(), gateway: gateway.clone(),
        }) };
        assert_eq!(work.write(b"abcd").await.unwrap(), 3);
        assert!(work.write(b"d").now_or_never().is_none());
        peer.write_all(b"yz").await.unwrap();
        assert_eq!(work.read(&mut [0; 5]).await.unwrap(), 2);
        drop(peer);
        assert!(work.write(b"d").await.is_err());
        assert_eq!(work.read(&mut [0; 2]).await.unwrap(), 0);
        assert_eq!(gateway.snapshot()["streams"], 0);
        let held = live.clone();
        drop(work);
        assert_eq!(held.snapshot()["sent_encoded"], 3);
        assert_eq!(held.snapshot()["received_encoded"], 2);
        assert_eq!(mapping.snapshot(), gateway.snapshot());
        assert_eq!(gateway.snapshot()["streams"], 1);
        assert_eq!(gateway.snapshot()["sent_encoded"], 3);
        assert_eq!(gateway.snapshot()["received_encoded"], 2);
    }

    #[tokio::test]
    async fn cancelling_during_codec_output_keeps_only_accepted_bytes() {
        let (io, _peer) = tokio::io::duplex(5);
        let live = Live::new(false, true, true);
        let gateway = Arc::new(Totals::default());
        let raw = Encoded { stream: io.compat(), settlement: Some(Settlement {
            live: live.clone(), mapping: Arc::default(), gateway: gateway.clone(),
        }) };
        let mut work = frp_wire::work_v1::wrap_server(raw, true, Some([1; 16]), None);
        assert!(async {
            work.write_all(&[42; 256]).await.unwrap();
            work.flush().await.unwrap();
        }.now_or_never().is_none());
        assert_eq!(live.snapshot()["sent_encoded"], 5);
        drop(work);
        assert_eq!(gateway.snapshot()["sent_encoded"], 5);
        assert_eq!(gateway.snapshot()["streams"], 1);
    }
}
