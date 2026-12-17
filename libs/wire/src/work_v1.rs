//! v0.72.0 work payload, after StartWorkConn: Snappy framed bytes inside
//! the optional golib AES-128-CFB stream. Each direction has its own IV.
use aes::Aes128;
use cfb_mode::{cipher::KeyIvInit, BufDecryptor, BufEncryptor};
use futures::{
    future::Either,
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    ready,
};
use rand::{rngs::OsRng, RngCore};
use snap::raw::{decompress_len, max_compress_len, Decoder, Encoder};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

const BLOCK: usize = 65536;
/// Bound each TCP relay direction to a default yamux payload.
pub const TCP_COPY_BUFFER: usize = 16 * 1024;

/// Both peers size buffers relative to the application socket.
#[derive(Clone, Copy)]
pub struct RelayBuffers {
    pub to_tunnel: usize,
    pub from_tunnel: usize,
}

impl RelayBuffers {
    pub const DEFAULT: Self = Self { to_tunnel: TCP_COPY_BUFFER, from_tunnel: TCP_COPY_BUFFER };

    pub fn tcp(compressed: bool, encrypted: bool, tcp_tls_mux: bool) -> Self {
        if compressed {
            Self { to_tunnel: BLOCK, from_tunnel: BLOCK }
        } else if tcp_tls_mux && !encrypted {
            Self { to_tunnel: crate::mux_keepalive::TCP_PAYLOAD, ..Self::DEFAULT }
        } else {
            Self::DEFAULT
        }
    }
}
const IDENTIFIER: &[u8] = b"\xff\x06\x00\x00sNaPpY";

pub trait WorkIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> WorkIo for T {}
pub type WorkStream<S> = Either<S, Box<dyn WorkIo>>;

/// frpc meters the wire bytes below encryption and compression.
pub fn wrap_client<S: WorkIo + 'static>(
    stream: S,
    compression: bool,
    key: Option<[u8; 16]>,
    limiter: Option<&crate::bandwidth::Limiter>,
) -> WorkStream<S> {
    match limiter {
        None => wrap(stream, compression, key),
        Some(limiter) => Either::Right(Box::new(wrap(
            crate::bandwidth::Limited::new(stream, limiter),
            compression,
            key,
        ))),
    }
}

/// frps meters plaintext bytes above the work-stream codecs.
pub fn wrap_server<S: WorkIo + 'static>(
    stream: S,
    compression: bool,
    key: Option<[u8; 16]>,
    limiter: Option<&crate::bandwidth::Limiter>,
) -> WorkStream<S> {
    let stream = wrap(stream, compression, key);
    match limiter {
        None => stream,
        Some(limiter) => Either::Right(Box::new(crate::bandwidth::Limited::new(stream, limiter))),
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn checksum(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
        .rotate_right(15)
        .wrapping_add(0xa282ead8)
}

pub fn wrap<S: WorkIo + 'static>(
    stream: S,
    compression: bool,
    key: Option<[u8; 16]>,
) -> WorkStream<S> {
    if !compression && key.is_none() {
        return Either::Left(stream);
    }
    let (read, write) = stream.split();
    let read = Reader {
        read,
        key,
        iv: [0; 16],
        iv_read: 0,
        cipher: None,
    };
    let reader = if compression {
        Either::Right(SnappyInput {
            read,
            identified: false,
            header: [0; 4],
            filled: 0,
            encoded: Vec::new(),
            decoded: Vec::new(),
            ready: 0..0,
            ended: false,
        })
    } else {
        Either::Left(read)
    };
    Either::Right(Box::new(Filtered {
        reader,
        write,
        key,
        cipher: None,
        encoder: compression.then(Encoder::new),
        identified: false,
        output: Vec::new(),
        end: 0,
        offset: 0,
    }))
}

struct Reader<R> {
    read: R,
    key: Option<[u8; 16]>,
    iv: [u8; 16],
    iv_read: usize,
    cipher: Option<BufDecryptor<Aes128>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Reader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        if let Some(key) = this.key {
            while this.iv_read < this.iv.len() {
                let n =
                    ready!(Pin::new(&mut this.read).poll_read(cx, &mut this.iv[this.iv_read..]))?;
                if n == 0 {
                    return Poll::Ready(if this.iv_read == 0 {
                        Ok(0)
                    } else {
                        Err(io::ErrorKind::UnexpectedEof.into())
                    });
                }
                this.iv_read += n;
            }
            this.cipher = Some(BufDecryptor::new((&key).into(), (&this.iv).into()));
            this.key = None;
        }
        let n = ready!(Pin::new(&mut this.read).poll_read(cx, buf))?;
        if let Some(cipher) = &mut this.cipher {
            cipher.decrypt(&mut buf[..n]);
        }
        Poll::Ready(Ok(n))
    }
}

struct SnappyInput<R> {
    read: R,
    identified: bool,
    header: [u8; 4],
    // Byte offset in header + body, retained across Pending and cancelled reads.
    filled: usize,
    encoded: Vec<u8>,
    decoded: Vec<u8>,
    // Only publish this range after the entire chunk has passed its checksum.
    ready: std::ops::Range<usize>,
    ended: bool,
}

// Retain initialized storage between chunks. A small increase near the frame
// limit must not double the memory reserved for each active connection.
fn grow(buf: &mut Vec<u8>, needed: usize, limit: usize) {
    if buf.len() < needed {
        let size = needed.max(buf.len() * 2).min(limit);
        buf.reserve_exact(size - buf.len());
        buf.resize(size, 0);
    }
}

impl<R: AsyncRead + Unpin> SnappyInput<R> {
    fn poll_chunk(&mut self, cx: &mut Context<'_>, dst: &mut [u8]) -> Poll<io::Result<usize>> {
        while self.filled < self.header.len() {
            let n = ready!(Pin::new(&mut self.read).poll_read(cx, &mut self.header[self.filled..]))?;
            if n == 0 {
                if self.filled != 0 {
                    return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                }
                self.ended = true;
                return Poll::Ready(Ok(0));
            }
            self.filled += n;
        }
        let [kind, a, b, c] = self.header;
        let size = u32::from_le_bytes([a, b, c, 0]) as usize;
        if !self.identified && kind != 0xff {
            return Poll::Ready(Err(invalid("missing Snappy stream identifier")));
        }
        let limit = 4 + max_compress_len(BLOCK);
        if size > limit || (kind == 1 && size > 4 + BLOCK) {
            return Poll::Ready(Err(invalid("oversized Snappy chunk")));
        }
        grow(&mut self.encoded, size, limit);
        while self.filled < 4 + size {
            let rest = &mut self.encoded[self.filled - 4..size];
            let n = ready!(Pin::new(&mut self.read).poll_read(cx, rest))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            self.filled += n;
        }
        self.filled = 0;
        Poll::Ready(self.validate(kind, size, dst))
    }

    // Return the bytes decoded directly into dst. Zero means metadata,
    // an empty chunk or verified data retained in self.ready.
    fn validate(&mut self, kind: u8, size: usize, dst: &mut [u8]) -> io::Result<usize> {
        let chunk = &self.encoded[..size];
        match kind {
            0xff if chunk == b"sNaPpY" => {
                self.identified = true;
                return Ok(0);
            }
            0xff => return Err(invalid("invalid Snappy identifier")),
            0x80..=0xfe => return Ok(0),
            0 | 1 => {}
            _ => return Err(invalid("unsupported Snappy chunk")),
        }
        let (crc, block) = chunk
            .split_at_checked(4)
            .ok_or_else(|| invalid("short Snappy checksum"))?;
        if kind == 0 {
            let len = decompress_len(block).map_err(|_| invalid("invalid Snappy block length"))?;
            if len > BLOCK {
                return Err(invalid("oversized decoded Snappy block"));
            }
            // Small frames also warm the scratch space for a subsequent
            // short read. Reserve direct decoding for bulk transfers.
            let direct = len > TCP_COPY_BUFFER && len <= dst.len();
            let output = if direct {
                &mut dst[..len]
            } else {
                grow(&mut self.decoded, len, BLOCK);
                &mut self.decoded[..len]
            };
            // No suspension or partial delivery before checksum validation.
            if Decoder::new().decompress(block, output).ok() != Some(len) {
                output.fill(0);
                return Err(invalid("invalid Snappy block"));
            }
            if checksum(output).to_le_bytes() != crc {
                output.fill(0);
                return Err(invalid("Snappy checksum mismatch"));
            }
            if direct { return Ok(len); }
            self.ready = 0..len;
        } else {
            if checksum(block).to_le_bytes() != crc {
                return Err(invalid("Snappy checksum mismatch"));
            }
            self.ready = 4..size;
        }
        Ok(0)
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for SnappyInput<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() || this.ended {
            return Poll::Ready(Ok(0));
        }
        // Limit consecutive metadata/empty chunks per poll on an always-ready source.
        for _ in 0..32 {
            if this.ready.is_empty() {
                match ready!(this.poll_chunk(cx, buf)) {
                    Ok(0) => {}
                    Ok(n) => return Poll::Ready(Ok(n)),
                    Err(err) => {
                        this.ended = true;
                        return Poll::Ready(Err(err));
                    }
                }
                if this.ended {
                    return Poll::Ready(Ok(0));
                }
                if this.ready.is_empty() {
                    continue;
                }
            }
            let source = if this.header[0] == 0 {
                &this.decoded
            } else {
                &this.encoded
            };
            let n = buf.len().min(this.ready.len());
            let start = this.ready.start;
            buf[..n].copy_from_slice(&source[start..start + n]);
            this.ready.start += n;
            return Poll::Ready(Ok(n));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

struct Filtered<R, W> {
    reader: R,
    write: W,
    key: Option<[u8; 16]>,
    cipher: Option<BufEncryptor<Aes128>>,
    encoder: Option<Encoder>,
    identified: bool,
    // Keep initialized storage across chunks. Only offset..end contains
    // pending wire bytes. The tail may still contain a previous frame.
    output: Vec<u8>,
    end: usize,
    offset: usize,
}

impl<R: AsyncRead + Unpin, W: Unpin> AsyncRead for Filtered<R, W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R, W: AsyncWrite + Unpin> Filtered<R, W> {
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.offset < self.end {
            let n = ready!(Pin::new(&mut self.write).poll_write(cx, &self.output[self.offset..self.end]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.offset += n;
        }
        self.end = 0;
        self.offset = 0;
        Poll::Ready(Ok(()))
    }

    fn encode(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(key) = self.key {
            let mut iv = [0; 16];
            OsRng.try_fill_bytes(&mut iv).map_err(io::Error::other)?;
            self.output.resize(iv.len(), 0);
            self.output.copy_from_slice(&iv);
            self.end = iv.len();
            self.cipher = Some(BufEncryptor::new((&key).into(), (&iv).into()));
            self.key = None;
        }
        let start = self.end;
        if let Some(encoder) = &mut self.encoder {
            if !self.identified {
                self.output.extend_from_slice(IDENTIFIER);
                self.end += IDENTIFIER.len();
                self.identified = true;
            }
            let header = self.end;
            let payload = header + 8;
            let max = payload + max_compress_len(data.len());
            grow(&mut self.output, max, 16 + IDENTIFIER.len() + 8 + max_compress_len(BLOCK));
            let encoded = encoder
                .compress(data, &mut self.output[payload..max])
                .map_err(io::Error::other)?;
            let (kind, len) = if encoded < data.len() - data.len() / 8 {
                (0, encoded)
            } else {
                self.output[payload..payload + data.len()].copy_from_slice(data);
                (1, data.len())
            };
            self.end = payload + len;
            self.output[header] = kind;
            self.output[header + 1..header + 4]
                .copy_from_slice(&((len + 4) as u32).to_le_bytes()[..3]);
            self.output[header + 4..payload].copy_from_slice(&checksum(data).to_le_bytes());
        } else {
            self.end = start + data.len();
            grow(&mut self.output, self.end, 16 + BLOCK);
            self.output[start..self.end].copy_from_slice(data);
        }
        if let Some(cipher) = &mut self.cipher {
            cipher.encrypt(&mut self.output[start..self.end]);
        }
        Ok(())
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> AsyncWrite for Filtered<R, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.drain(cx))?;
        let len = buf.len().min(BLOCK);
        if len != 0 {
            self.encode(&buf[..len])?;
            // The caller may now reuse its input. At most one bounded block is
            // retained across partial writes; flush and close drain it first.
            if let Poll::Ready(result) = self.drain(cx) {
                result?;
            }
        }
        Poll::Ready(Ok(len))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain(cx))?;
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.drain(cx))?;
        Pin::new(&mut self.write).poll_close(cx)
    }
}

#[cfg(test)]
mod tests;
