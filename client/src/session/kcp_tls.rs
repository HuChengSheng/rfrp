//! Independent KCP connections have no transport FIN. On cancellation,
//! preserve the TLS writer long enough to send close_notify to the peer.
use std::{io, pin::Pin, task::{Context, Poll}, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::task::TaskTracker;

pub(super) struct ClosingStream<S: AsyncWrite + Unpin + Send + 'static> {
    io: Option<S>,
    tasks: TaskTracker,
    closed: bool,
    peer_finished: bool,
}

impl<S: AsyncWrite + Unpin + Send + 'static> ClosingStream<S> {
    pub(super) fn new(io: S, tasks: TaskTracker) -> Self {
        Self { io: Some(io), tasks, closed: false, peer_finished: false }
    }

    fn stream(&mut self) -> Pin<&mut S> {
        Pin::new(self.io.as_mut().expect("stream present until drop"))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncRead for ClosingStream<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let remaining = buf.remaining();
        let result = self.stream().poll_read(cx, buf);
        // The peer can already have removed the KCP association on TLS EOF.
        // Do not synthesize another TLS record on Drop. Explicit writes and
        // shutdown after a read half-close must still reach the transport.
        if remaining > 0 && result.is_ready() && buf.remaining() == remaining {
            self.peer_finished = true;
        }
        result
    }
}

impl<S: AsyncWrite + Unpin + Send + 'static> AsyncWrite for ClosingStream<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.stream().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = self.stream().poll_shutdown(cx);
        if result.is_ready() { self.closed = true; }
        result
    }
}

impl<S: AsyncWrite + Unpin + Send + 'static> Drop for ClosingStream<S> {
    fn drop(&mut self) {
        if self.closed || self.peer_finished { return; }
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let Some(mut io) = self.io.take() else { return };
        // The underlying KCP pump is already tracked, so there is no empty
        // interval between cancellation of a transfer and spawning this task.
        self.tasks.spawn_on(async move {
            let _ = tokio::time::timeout(Duration::from_millis(500), io.shutdown()).await;
        }, &handle);
    }
}
