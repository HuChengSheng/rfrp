//! HTTP/1.1 uses an ordered writer, HTTP/2 has one queue per stream.
//! A slow visitor must not block the backend callback.
use crate::headers::strip_hop;
use hyper::{body::Bytes, header, HeaderMap, Request, StatusCode};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, sync::mpsc};

pub const MAX_HEADS: usize = 8;
const MAX_BYTES: usize = 64 * 1024;
pub type Sender = mpsc::Sender<Bytes>;

pub enum Target {
    Http1(Sender),
    Http2(mpsc::Sender<hyper::Response<()>>),
}

pub struct Writer<W> {
    inner: W,
    rx: Option<mpsc::Receiver<Bytes>>,
    pending: Bytes,
    writing_http: bool,
}

pub fn channel<W>(inner: W, enabled: bool) -> (Option<Sender>, Writer<W>) {
    let (tx, rx) = if enabled {
        let (tx, rx) = mpsc::channel(MAX_HEADS);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    (tx, Writer { inner, rx, pending: Bytes::new(), writing_http: false })
}

// This guard belongs to one service future. Locking the same gate as the
// callback prevents a cancelled driver from enqueueing into a later request.
pub struct Guard(Arc<Mutex<Option<Budget>>>);

struct Budget {
    tx: Target,
    remaining: usize,
    bytes: usize,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}

pub fn observe<B>(request: &mut Request<B>, tx: Target) -> Guard {
    let guard = Guard(Arc::new(Mutex::new(Some(Budget {
        tx, remaining: MAX_HEADS, bytes: MAX_BYTES,
    }))));
    let gate = guard.0.clone();
    hyper::ext::on_informational(request, move |response| {
        if let Some(budget) = gate.lock().unwrap().as_mut() {
            budget.forward(response.status(), response.headers());
        }
    });
    guard
}

impl Budget {
    fn forward(&mut self, status: StatusCode, headers: &HeaderMap) {
        // The visitor transport answers Expect locally and handles 101 separately.
        let line: &[u8] = match status.as_u16() {
            102 => b"HTTP/1.1 102 Processing\r\n",
            103 => b"HTTP/1.1 103 Early Hints\r\n",
            _ => return,
        };
        if self.remaining == 0 || self.bytes < line.len() + 2 { return; }
        self.remaining -= 1;
        let mut fields = headers.clone();
        strip_hop(&mut fields);
        fields.retain(|name, value| {
            !matches!(*name, header::CONTENT_LENGTH | header::HOST | header::SET_COOKIE |
                header::COOKIE | header::AUTHORIZATION | header::WWW_AUTHENTICATE)
                && !value.is_sensitive() && !value.as_bytes().iter().any(|b| matches!(b, b'\r' | b'\n' | 0))
        });
        // Count uncompressed HTTP/2 header list size, including :status.
        let h2 = matches!(self.tx, Target::Http2(_));
        let size = fields.iter().fold(if h2 { 42 } else { line.len() + 2 }, |n, (name, value)| {
            n + name.as_str().len() + value.as_bytes().len() + if h2 { 32 } else { 4 }
        });
        if size > self.bytes { return; }
        self.bytes -= size;
        let sent = match &self.tx {
            Target::Http1(tx) => {
                let mut out = Vec::with_capacity(size);
                out.extend_from_slice(line);
                for (name, value) in &fields {
                    out.extend_from_slice(name.as_str().as_bytes());
                    out.extend_from_slice(b": ");
                    out.extend_from_slice(value.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(b"\r\n");
                tx.try_send(Bytes::from(out)).is_ok()
            }
            Target::Http2(tx) => {
                let mut head = hyper::Response::new(());
                *head.status_mut() = status;
                *head.version_mut() = hyper::Version::HTTP_2;
                *head.headers_mut() = fields;
                tx.try_send(head).is_ok()
            }
        };
        if !sent { self.remaining = 0; }
    }
}

// A bridge owns both halves of its visitor socket. Leave reads and the
// underlying transport intact, including any subsequent upgrade.
impl<W: AsyncRead + Unpin> AsyncRead for Writer<W> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    pub(super) fn into_inner(self) -> W {
        self.inner
    }

    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(rx) = &mut self.rx else { return Poll::Ready(Ok(())) };
        loop {
            if self.pending.is_empty() {
                // Poll even when the final response is still outstanding.
                // Incoming hints wake the HTTP/1 connection's flush poll.
                // poll_recv may yield for cooperative scheduling even if
                // hints are queued. Never let a final status overtake them.
                match rx.try_recv() {
                    Ok(head) => self.pending = head,
                    Err(mpsc::error::TryRecvError::Disconnected) => return Poll::Ready(Ok(())),
                    Err(mpsc::error::TryRecvError::Empty) => match rx.poll_recv(cx) {
                        Poll::Ready(Some(head)) => self.pending = head,
                        Poll::Ready(None) | Poll::Pending => return Poll::Ready(Ok(())),
                    },
                }
            }
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.pending))?;
            if n == 0 { return Poll::Ready(Err(io::ErrorKind::WriteZero.into())); }
            self.pending = self.pending.slice(n..);
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Writer<W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        // Never splice a newly arrived hint into a partial 100 Continue.
        if !self.writing_http { ready!(self.drain(cx))?; }
        let n = ready!(Pin::new(&mut self.inner).poll_write(cx, data))?;
        self.writing_http |= n != 0;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.writing_http = false;
        ready!(self.drain(cx))?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain(cx))?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn upgrade_flushes_accepted_bytes_before_propagating_read_failure() {
        struct Abrupt(bool);
        impl AsyncRead for Abrupt {
            fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>)
                -> Poll<io::Result<()>>
            {
                if self.0 { return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into())); }
                self.0 = true;
                buf.put_slice(b"readyping");
                Poll::Ready(Ok(()))
            }
        }
        let (down, mut client) = duplex(256);
        let mut down = tokio::io::BufWriter::new(down);
        down.write_all(b"101\r\n").await.unwrap();
        let up = tokio::io::join(Abrupt(false), tokio::io::sink());
        let err = crate::relay_upgrade(down, up).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"101\r\nreadyping");
    }

    #[tokio::test]
    async fn partial_writes_keep_continue_hints_and_final_in_order() {
        let (sink, mut client) = duplex(3);
        let (tx, mut writer) = channel(sink, true);
        let tx = tx.unwrap();
        let upload = b"HTTP/1.1 100 Continue\r\n\r\n";
        let hint = b"HTTP/1.1 103 Early Hints\r\nlink: </a>\r\n\r\n";
        let end = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx";
        let send = async {
            let n = writer.write(upload).await.unwrap();
            assert_eq!(n, 3);
            tx.try_send(Bytes::from_static(hint)).unwrap();
            writer.write_all(&upload[n..]).await.unwrap();
            writer.flush().await.unwrap();
            tx.try_send(Bytes::from_static(hint)).unwrap();
            writer.write_all(end).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let mut output = Vec::new();
        let (_, result) = tokio::join!(send, client.read_to_end(&mut output));
        result.unwrap();
        assert_eq!(output, [upload.as_slice(), hint, hint, end].concat());
    }

    #[test]
    fn cancellation_detaches_the_request_callback() {
        let (tx, _rx) = mpsc::channel(1);
        let mut request = Request::new(());
        let guard = observe(&mut request, Target::Http1(tx.clone()));
        let gate = guard.0.clone();
        assert_eq!(tx.strong_count(), 2);
        drop(guard);
        assert!(gate.lock().unwrap().is_none());
        assert_eq!(tx.strong_count(), 1);
        drop(request);
    }

    #[test]
    fn byte_limit_drops_whole_heads_and_keeps_other_statuses_local() {
        let (tx, mut rx) = mpsc::channel(MAX_HEADS);
        let mut budget = Budget { tx: Target::Http1(tx), remaining: MAX_HEADS, bytes: 64 };
        let mut headers = HeaderMap::new();
        headers.insert("link", header::HeaderValue::from_static("</a>"));
        budget.forward(StatusCode::CONTINUE, &headers);
        budget.forward(StatusCode::SWITCHING_PROTOCOLS, &headers);
        budget.forward(StatusCode::OK, &headers);
        assert_eq!(budget.remaining, MAX_HEADS);
        for _ in 0..3 { budget.forward(StatusCode::EARLY_HINTS, &headers); }
        assert_eq!(rx.try_recv().unwrap(), &b"HTTP/1.1 103 Early Hints\r\nlink: </a>\r\n\r\n"[..]);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn disabled_channel_is_transparent() {
        let (tx, mut writer) = channel(Vec::new(), false);
        assert!(tx.is_none());
        writer.write_all(b"untouched").await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(writer.inner, b"untouched");
    }

    #[test]
    fn h2_counts_uncompressed_header_size_and_preserves_the_next_hint() {
        let (tx, mut rx) = mpsc::channel(MAX_HEADS);
        let mut budget = Budget { tx: Target::Http2(tx), remaining: MAX_HEADS, bytes: 82 };
        let mut headers = HeaderMap::new();
        headers.insert("link", header::HeaderValue::from_static("</ab>"));
        budget.forward(StatusCode::EARLY_HINTS, &headers);
        assert_eq!(budget.bytes, 82);
        headers.insert("link", header::HeaderValue::from_static("</a>"));
        budget.forward(StatusCode::EARLY_HINTS, &headers);
        let head = rx.try_recv().unwrap();
        assert_eq!(head.version(), hyper::Version::HTTP_2);
        assert_eq!(head.headers()["link"], "</a>");
        assert_eq!(budget.bytes, 0);
        assert!(rx.try_recv().is_err());
    }
}
