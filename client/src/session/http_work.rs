//! A pooled HTTP/1 upstream in frps can survive a same-route backend change.
//! Add a hop-by-hop close directive to the final response, preserving every
//! body byte, the downstream keep-alive, CONNECT and successful upgrades.
use std::{io, pin::Pin, task::{ready, Context, Poll}};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const CLOSE: &[u8] = b"Connection: close\r\n";

#[derive(Clone, Copy, Default)]
struct ResponseHead {
    prefix: [u8; 12],
    used: usize,
    interim: bool,
    line_length: usize,
    passthrough: bool,
}

impl ResponseHead {
    // Work on a copy until the transport accepts the bytes. Partial writes
    // must never advance the header parser beyond the actual write boundary.
    fn scan(&mut self, bytes: &[u8]) -> Option<usize> {
        if self.passthrough { return None; }
        for (i, &byte) in bytes.iter().enumerate() {
            if byte != b'\n' {
                if !self.interim && self.used < self.prefix.len() {
                    self.prefix[self.used] = byte;
                    self.used += 1;
                }
                if byte != b'\r' { self.line_length = self.line_length.saturating_add(1); }
                continue;
            }
            let empty = self.line_length == 0;
            self.line_length = 0;
            if self.interim {
                if empty {
                    self.interim = false;
                    self.used = 0;
                }
                continue;
            }
            let code = &self.prefix[9..];
            if self.used != 12 || !self.prefix.starts_with(b"HTTP/1.1 ")
                || !code.iter().all(u8::is_ascii_digit) || code == b"101" {
                self.passthrough = true;
                return None;
            }
            if code[0] == b'1' {
                self.interim = true;
                continue;
            }
            self.passthrough = true;
            return Some(i + 1);
        }
        None
    }
}

pub(super) struct SingleResponse<S> {
    io: S,
    // Observe request lines without buffering the message or delaying the
    // first backend byte. Long lines need no storage beyond this prefix.
    line: [u8; 96],
    length: usize,
    first: bool,
    finished: bool,
    response: ResponseHead,
    pending: &'static [u8],
}

impl<S> SingleResponse<S> {
    pub(super) fn new(io: S) -> Self {
        Self { io, line: [0; 96], length: 0, first: true, finished: false,
               response: ResponseHead::default(), pending: &[] }
    }

    fn observe(&mut self, bytes: &[u8]) {
        if self.finished { return; }
        for &byte in bytes {
            if byte != b'\n' {
                if self.length < self.line.len() { self.line[self.length] = byte; }
                self.length = self.length.saturating_add(1);
                continue;
            }
            let length = std::mem::take(&mut self.length);
            let line = &self.line[..length.min(self.line.len())];
            if line == b"\r" || line.is_empty() {
                self.finished = true;
                return;
            }
            // rfrps already sends Connection: close for ordinary requests.
            // Never inject headers into opaque CONNECT responses or tunnels.
            let tunnel = self.first && line.starts_with(b"CONNECT ");
            let close = !self.first && length <= self.line.len() && line.len() >= 11
                && line[..11].eq_ignore_ascii_case(b"connection:")
                && line[11..].split(|&b| b == b',').any(|v| v.trim_ascii().eq_ignore_ascii_case(b"close"));
            self.first = false;
            if tunnel || close {
                self.finished = true;
                self.response.passthrough = true;
                return;
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SingleResponse<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.io).poll_read(cx, buf))?;
        self.observe(&buf.filled()[before..]);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> SingleResponse<S> {
    fn drain_header(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.pending.is_empty() {
            let n = ready!(Pin::new(&mut self.io).poll_write(cx, self.pending))?;
            if n == 0 { return Poll::Ready(Err(io::ErrorKind::WriteZero.into())); }
            self.pending = &self.pending[n..];
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SingleResponse<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        ready!(self.drain_header(cx))?;
        if self.response.passthrough {
            return Pin::new(&mut self.io).poll_write(cx, bytes);
        }
        let mut next = self.response;
        let boundary = next.scan(bytes);
        let size = boundary.unwrap_or(bytes.len());
        let written = ready!(Pin::new(&mut self.io).poll_write(cx, &bytes[..size]))?;
        if written == size {
            self.response = next;
            if boundary.is_some() { self.pending = CLOSE; }
        } else {
            self.response.scan(&bytes[..written]);
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain_header(cx))?;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain_header(cx))?;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    async fn transfer(request: &[u8], reply: &[u8], expected: &[u8]) {
        for cap in [1, 7, 96, 65536] {
            let (mut gateway, stream) = duplex(cap);
            let mut relay = SingleResponse::new(stream);
            let a = async {
                gateway.write_all(request).await.unwrap();
                let mut result = Vec::new();
                gateway.read_to_end(&mut result).await.unwrap();
                assert_eq!(result, expected);
            };
            let b = async {
                let mut received = vec![0; request.len()];
                relay.read_exact(&mut received).await.unwrap();
                assert_eq!(received, request);
                relay.write_all(reply).await.unwrap();
                relay.shutdown().await.unwrap();
            };
            tokio::join!(a, b);
        }
    }

    #[tokio::test]
    async fn partial_writes_preserve_interim_responses_and_binary_bodies() {
        transfer(b"GET / HTTP/1.1\r\nHost: app.test\r\n\r\n",
                 b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: a\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\0\r\n",
                 b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: a\r\n\r\nHTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 3\r\n\r\n\0\r\n").await;
    }

    #[tokio::test]
    async fn opaque_tunnels_upgrades_and_close_requests_remain_byte_exact() {
        let response = b"HTTP/1.1 200 OK\r\n\r\n\0\xff";
        transfer(b"CONNECT a:443 HTTP/1.1\r\nHost: a:443\r\n\r\n", response, response).await;
        transfer(b"GET / HTTP/1.1\r\nCoNnEcTiOn: close\r\n\r\n", response, response).await;
        let upgraded = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: echo\r\n\r\nHTTP/1.1 200 OK\r\n\r\n";
        transfer(b"GET / HTTP/1.1\r\nConnection: upgrade\r\n\r\n", upgraded, upgraded).await;
    }
}
