//! Own the local TCP socket until the final relay outcome is known.
use super::{Compression, Failure, Limiter, RelayProgress, RelayStats};
use anyhow::{Context, Result};
use socket2::SockRef;
use std::{
    io,
    pin::Pin,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

pub(crate) struct TcpEndpoint {
    socket: TcpStream,
    prefix: io::Cursor<Vec<u8>>,
    armed: bool,
}

impl TcpEndpoint {
    pub(crate) fn new(socket: TcpStream) -> Self {
        Self::prefixed(socket, Vec::new())
    }

    pub(crate) fn prefixed(socket: TcpStream, prefix: Vec<u8>) -> Self {
        Self {
            socket,
            prefix: io::Cursor::new(prefix),
            armed: true,
        }
    }

    fn abort(&mut self) -> io::Result<()> {
        self.armed = false;
        SockRef::from(&self.socket).set_linger(Some(Duration::ZERO))
    }

    pub(crate) fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.abort().context(Failure::Abort)?;
        }
        self.armed = false;
        result
    }

    pub(crate) async fn transfer(
        mut self,
        wire: impl AsyncRead + AsyncWrite + Unpin,
        compression: Compression,
        progress: Option<&RelayProgress>,
        limit: Option<&Limiter>,
        stop: Option<&mut tokio::sync::watch::Receiver<()>>,
    ) -> Result<RelayStats> {
        let result = super::transfer_stream::<{ super::BLOCK_LIMIT }>(
            &mut self,
            wire,
            compression,
            progress,
            limit,
            stop,
        )
        .await;
        self.finish(result)
    }
}

impl Drop for TcpEndpoint {
    fn drop(&mut self) {
        // A cancelled relay cannot await anything. Never synthesize a clean
        // end-of-input on a partially delivered upload when its owner dies.
        if self.armed {
            let _ = self.abort();
        }
    }
}

impl AsyncRead for TcpEndpoint {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            return Pin::new(&mut self.prefix).poll_read(cx, dst);
        }
        Pin::new(&mut self.socket).poll_read(cx, dst)
    }
}

impl AsyncWrite for TcpEndpoint {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        src: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, src)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
