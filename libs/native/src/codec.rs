//! Native work frames. Each header is kind:u8, encoded:u32be, plain:u32be.
//! FIN closes one direction. RESET terminates a reliable byte stream.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use portable_atomic::AtomicU64;
use rfrp_proxy::bandwidth::Limiter;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use zstd::bulk::{Compressor, Decompressor};

pub(crate) mod datagram;
mod compression;
mod reset;
#[cfg(test)]
mod stream_reset;
mod tcp;
pub(crate) use reset::{failure, Failure as RelayFailure, ResetReason, RESET_TIMEOUT};
pub(crate) use tcp::TcpEndpoint;
use reset::{Failure, WritePhase};
pub(crate) use compression::Encoder;
#[doc(hidden)]
pub mod budget;
pub use datagram::DatagramStats;

const RAW: u8 = 0;
const ZSTD: u8 = 1;
const FIN: u8 = 2;
const RESET: u8 = 3;
pub(crate) const HEADER_LEN: usize = 9;
const BLOCK_LIMIT: usize = 64 * 1024;
const HTTP_READ_BUFFER: usize = 16 * 1024;
pub(crate) const MIN_COMPRESS: usize = 1024;

// One budget per process, independent of how many mappings or sessions
// share it. Cache entries are created only when first used.
struct CodecPool {
    capacity: usize,
    permits: Semaphore,
}

static POOL: OnceLock<CodecPool> = OnceLock::new();

fn worker_count() -> usize {
    tokio::runtime::Handle::try_current()
        .map(|handle| handle.metrics().num_workers())
        .unwrap_or_else(|_| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

fn capacity_for(workers: usize, requested: Option<i64>) -> usize {
    match requested {
        None => workers * 8,
        Some(value) => value.clamp((workers * 2) as i64, (workers * 16) as i64) as usize,
    }
}

impl CodecPool {
    fn new(capacity: usize) -> Self {
        Self { capacity, permits: Semaphore::new(capacity) }
    }
}

/// Set the process budget once, before launching any standalone sessions.
pub fn configure(runtime: &tokio::runtime::Runtime, requested: Option<i64>) -> Result<()> {
    let workers = runtime.metrics().num_workers();
    let capacity = capacity_for(workers, requested);
    ensure!(POOL.set(CodecPool::new(capacity)).is_ok(), "the process codec pool is already initialized");
    if let Some(value) = requested.filter(|&v| v != capacity as i64) {
        eprintln!("Warning: --codec-capacity requested {value}, using {capacity} (range {}-{} for {workers} Tokio workers). Use --codec-capacity auto to follow the worker count.",
            workers * 2, workers * 16);
    }
    Ok(())
}

// Embedded hosts and the low-level relay API use their own runtime.
fn pool() -> &'static CodecPool {
    POOL.get_or_init(|| CodecPool::new(capacity_for(worker_count(), None)))
}

/// Effective limit shared by all native sessions in this process.
pub fn active_capacity() -> usize {
    pool().capacity
}

// A slow socket may keep a block in flight, but never a worker, codec or lock.
// Caches are process-wide and never wait for a block to be returned.
struct Cache<T>(Mutex<Vec<T>>);

impl<T> Cache<T> {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn take(&self) -> Option<T> {
        self.0.lock().unwrap().pop()
    }

    fn put(&self, item: T) {
        let mut items = self.0.lock().unwrap();
        if items.len() < pool().capacity {
            items.push(item);
        }
    }
}

static ENCODERS: Cache<Compressor<'static>> = Cache::new();
static DECODERS: Cache<Decompressor<'static>> = Cache::new();
static OUTPUTS: Cache<Vec<u8>> = Cache::new();

fn recycle(mut output: Vec<u8>) {
    output.clear();
    OUTPUTS.put(output);
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    #[default]
    Auto,
    On,
    Off,
}

impl Compression {
    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct RelayStats {
    pub sent_plain: u64,
    pub sent_framed: u64,
    pub received_plain: u64,
    pub received_framed: u64,
}

/// One writer per direction publishes cumulative counts. Readers never take a
/// registry lock in the relay. Individual fields may advance during a query.
#[derive(Default)]
pub struct RelayProgress {
    multiplex: Option<bool>,
    http_peer: Option<crate::ingress::HttpPeer>,
    compression: Option<Compression>,
    private_direct: AtomicU8,
    sent_plain: AtomicU64,
    received_plain: AtomicU64,
    sent_framed: AtomicU64,
    received_framed: AtomicU64,
}

#[derive(Clone, Copy)]
struct Direction<'a> {
    plain: &'a AtomicU64,
    framed: &'a AtomicU64,
}

impl RelayProgress {
    /// Capture the policy at admission, independently of subsequent reloads.
    pub fn with_compression(compression: Compression) -> Self {
        Self { compression: Some(compression), ..Self::default() }
    }

    pub(crate) fn with_transport(compression: Compression, multiplex: bool, http_peer: Option<crate::ingress::HttpPeer>) -> Self {
        Self { multiplex: Some(multiplex), http_peer, ..Self::with_compression(compression) }
    }

    pub fn multiplex(&self) -> Option<bool> { self.multiplex }

    pub fn shared_http(&self) -> bool { self.http_peer.is_some() }

    /// The current request owns the peer only while it borrows the HTTP work stream.
    pub fn http_peer(&self) -> Option<std::net::SocketAddr> {
        *self.http_peer.as_ref()?.lock().unwrap()
    }

    pub fn compression(&self) -> Option<Compression> {
        self.compression
    }

    /// Pending until the private path is committed.
    pub fn private_direct(&self) -> Option<bool> {
        match self.private_direct.load(Ordering::Relaxed) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub fn set_private_direct(&self, direct: bool) {
        self.private_direct.store(if direct { 2 } else { 1 }, Ordering::Relaxed);
    }

    fn outbound(&self) -> Direction<'_> {
        Direction { plain: &self.sent_plain, framed: &self.sent_framed }
    }

    fn inbound(&self) -> Direction<'_> {
        Direction { plain: &self.received_plain, framed: &self.received_framed }
    }

    pub fn sent(&self, bytes: u64) {
        self.sent_plain.store(bytes, Ordering::Relaxed);
    }

    pub fn received(&self, bytes: u64) {
        self.received_plain.store(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> RelayStats {
        RelayStats {
            sent_plain: self.sent_plain.load(Ordering::Relaxed),
            received_plain: self.received_plain.load(Ordering::Relaxed),
            sent_framed: self.sent_framed.load(Ordering::Relaxed),
            received_framed: self.received_framed.load(Ordering::Relaxed),
        }
    }
}

fn header(kind: u8, encoded: usize, plain: usize) -> [u8; HEADER_LEN] {
    let mut bytes = [0; HEADER_LEN];
    bytes[0] = kind;
    bytes[1..5].copy_from_slice(&(encoded as u32).to_be_bytes());
    bytes[5..9].copy_from_slice(&(plain as u32).to_be_bytes());
    bytes
}

/// Append one complete, uncompressed frame without changing packet boundaries.
pub(crate) fn append_raw_frame(batch: &mut Vec<u8>, packet: &[u8]) {
    batch.extend_from_slice(&header(RAW, packet.len(), packet.len()));
    batch.extend_from_slice(packet);
}

fn encode_block(input: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut codec = match ENCODERS.take() {
        Some(codec) => codec,
        None => Compressor::new(1)?,
    };
    let mut output = OUTPUTS.take().unwrap_or_default();
    output.reserve_exact(zstd::zstd_safe::compress_bound(input.len()));
    codec.compress_to_buffer(input, &mut output)?;
    ENCODERS.put(codec);
    if compression::worth_sending(input.len(), output.len()) {
        Ok(Some(output))
    } else {
        recycle(output);
        Ok(None)
    }
}

// Require one self-contained zstd frame with a declared content size. A single
// segment uses the frame content size as its window, so both allocations are bounded.
fn decode_block(encoded: &[u8], plain_len: usize) -> Result<Vec<u8>> {
    ensure!(
        encoded.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            && encoded.get(4).is_some_and(|flags| flags & 0x20 != 0),
        "expected single-segment zstd frame"
    );
    ensure!(
        zstd::zstd_safe::get_frame_content_size(encoded).ok() == Some(Some(plain_len as u64)),
        "incorrect zstd frame content size"
    );
    ensure!(
        zstd::zstd_safe::find_frame_compressed_size(encoded).ok() == Some(encoded.len()),
        "truncated or concatenated zstd frame"
    );
    let mut codec = match DECODERS.take() {
        Some(codec) => codec,
        None => Decompressor::new()?,
    };
    let mut plain = OUTPUTS.take().unwrap_or_default();
    plain.reserve_exact(plain_len);
    plain.resize(plain_len, 0);
    let written = codec.decompress_to_buffer(encoded, plain.as_mut_slice())?;
    ensure!(written == plain_len, "wrong decoded length");
    DECODERS.put(codec);
    Ok(plain)
}

async fn decompress(buf: &mut Vec<u8>, plain_len: usize) -> Result<()> {
    let permit = pool().permits.acquire().await?;
    let encoded = std::mem::take(buf);
    *buf = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let output = decode_block(&encoded, plain_len)?;
        recycle(encoded);
        Ok::<_, anyhow::Error>(output)
    }).await??;
    Ok(())
}

// Join only one datagram's header and body. Byte streams pass an empty
// scratch slice so their futures don't reserve a packet buffer.
const SMALL_FRAME: usize = HEADER_LEN + 512;

async fn write_frame(
    wire: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    plain: usize,
    block: &[u8],
    scratch: &mut [u8],
) -> std::io::Result<()> {
    let head = header(kind, block.len(), plain);
    if let Some(frame) = scratch.get_mut(..HEADER_LEN + block.len()) {
        frame[..HEADER_LEN].copy_from_slice(&head);
        frame[HEADER_LEN..].copy_from_slice(block);
        wire.write_all(frame).await
    } else {
        wire.write_all(&head).await?;
        wire.write_all(block).await
    }
}

// A datagram is always a single block, including an empty datagram.
pub(crate) async fn write_block(
    wire: &mut (impl AsyncWrite + Unpin),
    buf: Vec<u8>,
    n: usize,
    encoder: &mut Encoder,
) -> Result<(Vec<u8>, usize)> {
    write_data(wire, buf, n, encoder, &mut WritePhase::Boundary, &mut []).await
}

async fn write_data(
    wire: &mut (impl AsyncWrite + Unpin),
    mut buf: Vec<u8>,
    n: usize,
    encoder: &mut Encoder,
    phase: &mut WritePhase,
    scratch: &mut [u8],
) -> Result<(Vec<u8>, usize)> {
    let mut compressed = None;
    if let Some(attempt) = encoder.next_attempt(n) {
        // Under CPU contention send raw blocks and let the decoder make progress.
        if let Ok(permit) = pool().permits.try_acquire() {
            (compressed, buf) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                Ok::<_, anyhow::Error>((encode_block(&buf[..n])?, buf))
            })
            .await??;
            encoder.record(attempt, compressed.is_some());
        }
    }
    let (kind, block) = match &compressed {
        Some(bytes) => (ZSTD, bytes.as_slice()),
        None => (RAW, &buf[..n]),
    };
    let size = HEADER_LEN + block.len();
    *phase = WritePhase::Writing;
    write_frame(wire, kind, n, block, scratch).await?;
    if let Some(output) = compressed {
        recycle(output);
    }
    wire.flush().await?;
    *phase = WritePhase::Boundary;
    Ok((buf, size))
}

async fn encode_stream<const BUFFER: usize>(
    mut local: impl AsyncRead + Unpin,
    mut wire: impl AsyncWrite + Unpin,
    compression: Compression,
    progress: Option<Direction<'_>>,
    limit: Option<&Limiter>,
    phase: &mut WritePhase,
) -> Result<(u64, u64)> {
    // Keep the send buffer fixed for the stream. A rate limit can reduce
    // its size without changing the maximum frame accepted from the peer.
    let mut buf = vec![0; limit.map_or(BUFFER, |bucket| BUFFER.min(bucket.quantum()))];
    let mut encoder = Encoder::new(compression);
    let (mut plain, mut framed) = (0, 0);
    loop {
        let n = local.read(&mut buf).await.map_err(reset::local)?;
        if n == 0 {
            *phase = WritePhase::Writing;
            wire.write_all(&header(FIN, 0, 0)).await.context(Failure::Tunnel)?;
            wire.flush().await.context(Failure::Tunnel)?;
            *phase = WritePhase::Finished;
            framed += HEADER_LEN as u64;
            if let Some(p) = progress {
                p.framed.store(framed, Ordering::Relaxed);
            }
            return Ok((plain, framed));
        }

        if let Some(bucket) = limit { bucket.acquire(n).await; }
        let size;
        (buf, size) = write_data(&mut wire, buf, n, &mut encoder, phase, &mut []).await.context(Failure::Tunnel)?;
        plain += n as u64;
        framed += size as u64;
        if let Some(p) = progress {
            p.plain.store(plain, Ordering::Relaxed);
            p.framed.store(framed, Ordering::Relaxed);
        }
    }
}

fn frame_lengths(
    bytes: &[u8; HEADER_LEN],
    compress: bool,
    sizes: std::ops::RangeInclusive<usize>,
) -> Result<Option<(usize, usize)>> {
    let kind = bytes[0];
    let encoded_len = u32::from_be_bytes(bytes[1..5].try_into()?) as usize;
    let plain_len = u32::from_be_bytes(bytes[5..9].try_into()?) as usize;
    if kind == FIN {
        ensure!(encoded_len == 0 && plain_len == 0, "invalid FIN");
        return Ok(None);
    }
    ensure!(sizes.contains(&encoded_len) && sizes.contains(&plain_len), "invalid work frame length");
    match kind {
        RAW => ensure!(encoded_len == plain_len, "invalid raw length"),
        ZSTD => ensure!(compress && encoded_len > 0 && encoded_len < plain_len, "invalid compressed work frame"),
        _ => bail!("unknown work frame kind"),
    }
    Ok(Some((encoded_len, plain_len)))
}

/// Peek only at a complete, valid raw packet. Let read_block handle all other
/// headers, including FIN, reset, compression, fragmentation and malformed input.
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub(crate) fn buffered_raw_packet(data: &[u8], mtu: usize) -> bool {
    let Some(head) = data.first_chunk::<HEADER_LEN>() else { return false };
    matches!(frame_lengths(head, false, 20..=mtu), Ok(Some((len, _))) if data.len() >= HEADER_LEN + len)
}

enum Frame {
    Data(u8, usize),
    Fin,
    Reset(ResetReason),
}

// Read the whole header in one call on the fast path. EOF between frames
// and an interrupted header are distinct from an explicit remote reset.
pub(crate) async fn before_backend(first: u8, wire: &mut (impl AsyncRead + Unpin)) -> Result<u8> {
    if first != RESET {
        ensure!(matches!(first, RAW | ZSTD | FIN), Failure::InvalidFrame);
        return Ok(first);
    }
    let mut rest = [0; HEADER_LEN];
    wire.read_exact(&mut rest).await.context(Failure::Truncated)?;
    ensure!(rest[..HEADER_LEN-1] == header(RESET, 1, 1)[1..], Failure::InvalidFrame);
    let reason = ResetReason::try_from(rest[HEADER_LEN-1]).context(Failure::InvalidFrame)?;
    Err(anyhow::Error::msg(Failure::Remote(reason)))
}

async fn read_frame(
    wire: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    compress: bool,
    sizes: std::ops::RangeInclusive<usize>,
) -> Result<Frame> {
    let mut bytes = [0; HEADER_LEN];
    let n = wire.read(&mut bytes).await.context(Failure::Interrupted)?;
    if n == 0 {
        return Err(anyhow::Error::msg(Failure::Interrupted));
    }
    if n < HEADER_LEN {
        wire.read_exact(&mut bytes[n..]).await.context(Failure::Truncated)?;
    }
    if bytes[0] == RESET {
        if bytes != header(RESET, 1, 1) {
            return Err(anyhow::Error::msg(Failure::InvalidFrame));
        }
        let reason = wire.read_u8().await.context(Failure::Truncated)?;
        return Ok(Frame::Reset(reason.try_into().context(Failure::InvalidFrame)?));
    }
    let Some((encoded_len,plain_len)) = frame_lengths(&bytes, compress, sizes).context(Failure::InvalidFrame)? else {
        return Ok(Frame::Fin);
    };
    buf.resize(encoded_len, 0);
    wire.read_exact(buf).await.context(Failure::Truncated)?;
    Ok(Frame::Data(bytes[0], plain_len))
}

pub(crate) async fn read_block(
    wire: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    compress: bool,
    sizes: std::ops::RangeInclusive<usize>,
) -> Result<Option<usize>> {
    let (kind, plain_len) = match read_frame(wire, buf, compress, sizes).await? {
        Frame::Data(kind, len) => (kind, len),
        Frame::Fin => return Ok(None),
        Frame::Reset(_) => bail!("unexpected RESET on packet channel"),
    };
    let encoded_len = buf.len();
    if kind == ZSTD {
        decompress(buf, plain_len).await?;
    }
    Ok(Some(encoded_len + HEADER_LEN))
}

/// Relay private traffic with independent policies on each leg. Measure
/// framed bytes on the provider leg, after the destination accepts the frame.
pub(crate) async fn forward_frames(
    visitor: impl AsyncRead + AsyncWrite + Unpin,
    provider: impl AsyncRead + AsyncWrite + Unpin,
    visitor_mode: Compression,
    provider_mode: Compression,
    udp: bool,
    progress: &RelayProgress,
) -> Result<RelayStats> {
    async fn copy(
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
        input: Compression,
        output: Compression,
        to_provider: bool,
        udp: bool,
        progress: Direction<'_>,
    ) -> Result<()> {
        let sizes = if udp { 0..=datagram::MAX_PAYLOAD } else { 1..=BLOCK_LIMIT };
        // Both ends already agreed on the frame types. A RAW block from
        // On has already had a chance to compress, so Auto can forward it.
        let try_raw = matches!((input, output),
            (Compression::Off, Compression::Auto | Compression::On) |
            (Compression::Auto, Compression::On));
        let mut encoder = Encoder::new(output);
        let mut buf = Vec::new();
        let mut scratch = if udp { vec![0; SMALL_FRAME] } else { Vec::new() };
        loop {
            let (kind, logical) = match read_frame(&mut from, &mut buf, input.enabled(), sizes.clone()).await? {
                Frame::Data(kind, len) => (kind, len),
                Frame::Fin => {
                    to.write_all(&header(FIN, 0, 0)).await?;
                    to.flush().await?;
                    progress.framed.fetch_add(HEADER_LEN as u64, Ordering::Relaxed);
                    return Ok(());
                }
                Frame::Reset(reason) => {
                    ensure!(!udp, "unexpected RESET on datagram relay");
                    reason.send(&mut to).await?;
                    progress.framed.fetch_add(reset::SIZE as u64, Ordering::Relaxed);
                    return Err(anyhow::Error::msg(Failure::Remote(reason)));
                }
            };
            let received = HEADER_LEN + buf.len();
            let written;
            if kind == RAW && try_raw {
                (buf, written) = write_data(&mut to, buf, logical, &mut encoder,
                    &mut WritePhase::Boundary, &mut scratch).await?;
            } else {
                let mut tag = kind;
                if kind == ZSTD && !output.enabled() {
                    decompress(&mut buf, logical).await?;
                    tag = RAW;
                } else if kind == ZSTD && output == Compression::Auto {
                    encoder.reset();
                }
                write_frame(&mut to, tag, logical, &buf, &mut scratch).await?;
                to.flush().await?;
                written = HEADER_LEN + buf.len();
            }
            let framed = if to_provider { written } else { received };
            progress.plain.fetch_add(logical as u64, Ordering::Relaxed);
            progress.framed.fetch_add(framed as u64, Ordering::Relaxed);
        }
    }
    let (vr,vw)=tokio::io::split(visitor);
    let (pr,pw)=tokio::io::split(provider);
    let outgoing = copy(vr, pw, visitor_mode, provider_mode, true, udp, progress.outbound());
    let incoming = copy(pr, vw, provider_mode, visitor_mode, false, udp, progress.inbound());
    if udp {
        // Datagram associations are retired together. Either endpoint may
        // send FIN after idle expiry, and does not wait for a second FIN.
        tokio::select! { result=outgoing => result?, result=incoming => result? }
    } else {
        tokio::try_join!(outgoing,incoming)?;
    }
    Ok(progress.snapshot())
}

async fn decode_stream(
    mut wire: impl AsyncRead + Unpin,
    mut local: impl AsyncWrite + Unpin,
    compress: bool,
    progress: Option<Direction<'_>>,
    limit: Option<&Limiter>,
) -> Result<(u64, u64)> {
    let (mut plain, mut framed) = (0, 0);
    let mut buf = Vec::new();
    loop {
        let size = match read_frame(&mut wire, &mut buf, compress, 1..=BLOCK_LIMIT).await? {
            Frame::Data(kind, len) => {
                let size = HEADER_LEN + buf.len();
                if kind == ZSTD {
                    decompress(&mut buf, len).await.context(Failure::InvalidFrame)?;
                }
                size
            }
            Frame::Fin => {
                local.shutdown().await.map_err(reset::local)?;
                framed += HEADER_LEN as u64;
                if let Some(p) = progress {
                    p.framed.store(framed, Ordering::Relaxed);
                }
                return Ok((plain, framed));
            }
            Frame::Reset(reason) => {
                if let Some(p) = progress {
                    p.framed.store(framed + reset::SIZE as u64, Ordering::Relaxed);
                }
                return Err(anyhow::Error::msg(Failure::Remote(reason)));
            }
        };
        if let Some(bucket) = limit {
            // A compressed or very large block must not bypass the local cap.
            for chunk in buf.chunks(bucket.quantum()) {
                bucket.acquire(chunk.len()).await;
                local.write_all(chunk).await.map_err(reset::local)?;
                plain += chunk.len() as u64;
                if let Some(p) = progress { p.plain.store(plain, Ordering::Relaxed); }
            }
        } else {
            local.write_all(&buf).await.map_err(reset::local)?;
            plain += buf.len() as u64;
        }
        framed += size as u64;
        if let Some(p) = progress {
            p.plain.store(plain, Ordering::Relaxed);
            p.framed.store(framed, Ordering::Relaxed);
        }
    }
}

pub async fn relay<L, W>(local: L, wire: W, zstd_enabled: bool) -> Result<RelayStats>
where
    L: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    let mode = if zstd_enabled { Compression::On } else { Compression::Off };
    transfer(local, wire, mode, None, None).await
}

// Account only successful writes. Tokio preserves each direction's EOF
// independently, including the SSH channel's extended half-close lifetime.
pub async fn relay_tcp(
    public: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    work: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    progress: &RelayProgress,
    to_tunnel: usize, from_tunnel: usize,
) -> Result<()> {
    use tokio_util::io::InspectWriter;
    let (mut up, mut down) = (0u64, 0u64);
    let mut work = InspectWriter::new(work, |bytes: &[u8]| {
        up = up.saturating_add(bytes.len() as u64);
        progress.sent(up);
    });
    let mut public = InspectWriter::new(public, |bytes: &[u8]| {
        down = down.saturating_add(bytes.len() as u64);
        progress.received(down);
    });
    tokio::io::copy_bidirectional_with_sizes(&mut public, &mut work, to_tunnel, from_tunnel).await?;
    Ok(())
}

pub(crate) async fn raw_provider(
    provider: impl AsyncRead + AsyncWrite + Unpin,
    visitor: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: &RelayProgress,
) -> Result<()> {
    // The visitor speaks the native codec. Count decoded requests as uploads
    // and encoded replies as downloads, including FIN in each frame total.
    let (read, write) = tokio::io::split(provider);
    let (input, output) = tokio::io::split(visitor);
    let mut phase = WritePhase::Boundary;
    tokio::try_join!(
        encode_stream::<BLOCK_LIMIT>(read, output, compression, Some(progress.inbound()), None, &mut phase),
        decode_stream(input, write, compression.enabled(), Some(progress.outbound()), None),
    )?;
    Ok(())
}

pub(crate) async fn transfer(
    local: impl AsyncRead + AsyncWrite + Unpin,
    wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: Option<&RelayProgress>,
    limit: Option<&Limiter>,
) -> Result<RelayStats> {
    transfer_stream::<BLOCK_LIMIT>(local, wire, compression, progress, limit, None).await
}

pub(crate) async fn transfer_http(
    local: impl AsyncRead + AsyncWrite + Unpin,
    wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: Option<&RelayProgress>,
    limit: Option<&Limiter>,
) -> Result<RelayStats> {
    transfer_stream::<HTTP_READ_BUFFER>(local, wire, compression, progress, limit, None).await
}

async fn transfer_stream<const BUFFER: usize>(
    local: impl AsyncRead + AsyncWrite + Unpin,
    wire: impl AsyncRead + AsyncWrite + Unpin,
    compression: Compression,
    progress: Option<&RelayProgress>,
    limit: Option<&Limiter>,
    stop: Option<&mut tokio::sync::watch::Receiver<()>>,
) -> Result<RelayStats> {
    let (local_read, local_write) = tokio::io::split(local);
    let (mut wire_read, mut wire_write) = tokio::io::split(wire);
    let mut phase = WritePhase::Boundary;
    let relay = async {
        let send = encode_stream::<BUFFER>(local_read, &mut wire_write, compression,
            progress.map(RelayProgress::outbound), limit, &mut phase);
        let receive = decode_stream(&mut wire_read, local_write, compression.enabled(),
            progress.map(RelayProgress::inbound), limit);
        tokio::pin!(send);
        let received = {
            tokio::pin!(receive);
            tokio::select! {
                sent = &mut send => return Ok::<_, anyhow::Error>((sent?, receive.await?)),
                received = &mut receive => received?,
            }
        };
        // FIN only ends application data in one direction. A native sender
        // retains the work transport for the reverse flow. If it disappears
        // while the local peer is silent, release this flow immediately.
        let mut extra = [0];
        let sent = tokio::select! {
            biased;
            sent = &mut send => sent?,
            tail = wire_read.read(&mut extra) => {
                return Err(anyhow::Error::msg(match tail {
                    Ok(1..) => Failure::InvalidFrame,
                    _ => Failure::Interrupted,
                }));
            }
        };
        Ok((sent, received))
    };
    let result = match stop {
        Some(stop) => tokio::select! {
            biased;
            _ = stop.changed() => Err(anyhow::Error::msg(Failure::Local(ResetReason::Cancelled))),
            result = relay => result,
        },
        None => relay.await,
    };
    let ((sent_plain, sent_framed), (received_plain, received_framed)) = match result {
        Ok(totals) => totals,
        Err(err) => {
            let Some(Failure::Local(reason)) = failure(&err) else { return Err(err) };
            if reason == ResetReason::Cancelled {
                // Revocation must not wait for a write or retry partial data.
                use futures::FutureExt;
                if phase == WritePhase::Boundary && matches!(reason.send(&mut wire_write).now_or_never(), Some(Ok(()))) {
                    if let Some(p) = progress { p.sent_framed.fetch_add(reset::SIZE as u64, Ordering::Relaxed); }
                    return Err(err);
                }
                return Err(anyhow::Error::msg(Failure::PolicyAbort));
            }
            if phase != WritePhase::Boundary {
                return Err(err.context(Failure::ResetSend));
            }
            reason.send(&mut wire_write).await?;
            if let Some(p) = progress {
                p.sent_framed.fetch_add(reset::SIZE as u64, Ordering::Relaxed);
            }
            return Err(err);
        }
    };
    Ok(RelayStats {
        sent_plain,
        sent_framed,
        received_plain,
        received_framed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[derive(Default)]
    struct FrameWriter {
        bytes: Vec<u8>,
        writes: usize,
        flushes: usize,
        fail_at: Option<usize>,
        fail_flush: bool,
    }

    impl AsyncWrite for FrameWriter {
        fn poll_write(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, bytes: &[u8])
            -> std::task::Poll<std::io::Result<usize>> {
            let room = self.fail_at.unwrap_or(usize::MAX) - self.bytes.len();
            if room == 0 {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            }
            let n = room.min(bytes.len());
            self.bytes.extend_from_slice(&bytes[..n]);
            self.writes += 1;
            std::task::Poll::Ready(Ok(n))
        }

        fn poll_flush(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>)
            -> std::task::Poll<std::io::Result<()>> {
            self.flushes += 1;
            if self.fail_flush {
                return std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>)
            -> std::task::Poll<std::io::Result<()>> {
            unreachable!()
        }
    }

    #[tokio::test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    async fn raw_batch_lookahead_stops_at_a_partial_or_control_frame() {
        let mut frame = Vec::new();
        append_raw_frame(&mut frame, &[0; 40]);
        for n in 0..frame.len() {
            assert!(!buffered_raw_packet(&frame[..n], 1420));
        }
        assert!(buffered_raw_packet(&frame, 1420));
        assert!(!buffered_raw_packet(&frame, 39));
        for kind in [ZSTD, FIN, RESET, 255] {
            frame[0] = kind;
            assert!(!buffered_raw_packet(&frame, 1420));
        }
        let mut writer = FrameWriter { fail_at: Some(51), ..Default::default() };
        frame[0] = RAW;
        append_raw_frame(&mut frame, &[1; 20]);
        assert!(writer.write_all(&frame).await.is_err());
        assert_eq!(writer.bytes, frame[..51]);
    }

    #[tokio::test]
    async fn batched_raw_frames_keep_independent_packet_boundaries() -> Result<()> {
        let mut batch = Vec::new();
        for n in [20, 1420, 40] {
            append_raw_frame(&mut batch, &vec![n as u8; n]);
        }
        let mut input = batch.as_slice();
        let mut packet = Vec::new();
        for n in [20, 1420, 40] {
            assert_eq!(read_block(&mut input, &mut packet, false, 20..=1420).await?, Some(n + HEADER_LEN));
            assert_eq!(packet, vec![n as u8; n]);
        }
        assert!(input.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn small_packet_write_preserves_header_payload_and_boundary() -> Result<()> {
        let mut scratch = [0; SMALL_FRAME];
        for len in [0, 1, 511, 512, 513, 1023, 1024, 1200, datagram::MAX_PAYLOAD] {
            let mut writer = FrameWriter::default();
            let mut phase = WritePhase::Boundary;
            let (buf, size) = write_data(&mut writer, vec![17; len], len,
                &mut Encoder::new(Compression::Off), &mut phase, &mut scratch).await?;
            assert_eq!(writer.bytes[..HEADER_LEN], header(RAW, len, len));
            assert_eq!(writer.bytes[HEADER_LEN..], buf);
            assert_eq!(size, HEADER_LEN + len);
            assert_eq!(writer.writes, if len <= 512 { 1 } else { 2 });
            assert_eq!(writer.flushes, 1);
            assert!(phase == WritePhase::Boundary);
        }
        let mut writer = FrameWriter::default();
        write_frame(&mut writer, ZSTD, 2048, &[9; 70], &mut scratch).await?;
        assert_eq!(writer.writes, 1);
        assert_eq!(writer.bytes[..HEADER_LEN], header(ZSTD, 70, 2048));
        Ok(())
    }

    #[tokio::test]
    async fn failed_packet_never_restarts_or_completes_a_partial_frame() {
        for limit in [Some(3), Some(15), None] {
            let mut writer = FrameWriter { fail_at: limit, fail_flush: limit.is_none(), ..Default::default() };
            let mut phase = WritePhase::Boundary;
            assert!(write_data(&mut writer, vec![7; 64], 64, &mut Encoder::new(Compression::Off),
                &mut phase, &mut [0; SMALL_FRAME]).await.is_err());
            assert!(phase == WritePhase::Writing);
            assert_eq!(writer.bytes.len(), limit.unwrap_or(HEADER_LEN + 64));
            assert_eq!(writer.writes, 1);
            assert_eq!(writer.flushes, usize::from(limit.is_none()));
        }
    }

    #[tokio::test]
    async fn cancelling_a_backpressured_packet_keeps_the_partial_prefix() -> Result<()> {
        let (mut tx, mut rx) = duplex(4);
        let mut phase = WritePhase::Boundary;
        let mut encoder = Encoder::new(Compression::Off);
        let mut scratch = [0; SMALL_FRAME];
        let mut prefix = [0; 4];
        tokio::select! {
            result = write_data(&mut tx, vec![0; 128], 128, &mut encoder, &mut phase, &mut scratch) =>
                panic!("packet escaped backpressure: {result:?}"),
            read = rx.read_exact(&mut prefix) => { read?; }
        }
        assert_eq!(prefix, header(RAW, 128, 128)[..4]);
        assert!(phase == WritePhase::Writing);
        Ok(())
    }

    #[test]
    fn progress_tracks_admission_policy_and_path_independently() {
        assert_eq!(RelayProgress::default().compression(), None);
        let progress = RelayProgress::with_compression(Compression::On);
        assert_eq!(progress.private_direct(), None);
        progress.set_private_direct(true);
        assert_eq!(progress.private_direct(), Some(true));
        progress.set_private_direct(false);
        assert_eq!(progress.private_direct(), Some(false));
        assert_eq!(progress.compression(), Some(Compression::On));
    }

    #[tokio::test]
    async fn private_relay_raw_provider_counts_each_direction_after_half_close() {
        let (mut app, local) = duplex(256);
        let (visitor, wire) = duplex(256);
        let (provider, mut backend) = duplex(256);
        let progress = RelayProgress::default();
        let exchange = async {
            app.write_all(b"query").await.unwrap();
            app.shutdown().await.unwrap();
            let mut bytes = Vec::new();
            backend.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"query");
            backend.write_all(&[42; 1024]).await.unwrap();
            backend.shutdown().await.unwrap();
            bytes.clear();
            app.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, [42; 1024]);
        };
        let ((), stats, result) = tokio::join!(
            exchange, relay(local, visitor, true), raw_provider(provider, wire, Compression::On, &progress)
        );
        result.unwrap();
        let expected = stats.unwrap();
        let actual = progress.snapshot();
        assert_eq!((actual.sent_plain, actual.received_plain), (5, 1024));
        assert_eq!(actual.sent_framed, expected.sent_framed);
        assert_eq!(actual.received_framed, expected.received_framed);
    }

    #[tokio::test]
    async fn private_relay_preserves_encoded_bytes_and_validates_length_before_forwarding() {
        let (mut a,visitor)=duplex(4096);
        let (provider,mut b)=duplex(4096);
        let payload=vec![0x55;BLOCK_LIMIT];
        let compressed=zstd::bulk::compress(&payload,3).unwrap();
        let mut frame=header(ZSTD,compressed.len(),payload.len()).to_vec();
        frame.extend(compressed);
        frame.extend(header(FIN,0,0));
        a.write_all(&frame).await.unwrap();
        b.write_all(&header(FIN,0,0)).await.unwrap();
        let stats=forward_frames(visitor,provider,Compression::On,Compression::Auto,false,&RelayProgress::default()).await.unwrap();
        let mut received=Vec::new();
        b.read_to_end(&mut received).await.unwrap();
        assert_eq!(received,frame);
        assert_eq!(stats.sent_plain, BLOCK_LIMIT as u64);
        assert_eq!(stats.sent_framed,frame.len() as u64);
        let (mut a,visitor)=duplex(256);
        let (provider,mut b)=duplex(256);
        a.write_all(&header(ZSTD,20,BLOCK_LIMIT)).await.unwrap();
        assert!(forward_frames(visitor,provider,Compression::On,Compression::On,true,&RelayProgress::default()).await.is_err());
        assert_eq!(b.read(&mut [0]).await.unwrap(),0);
    }

    #[tokio::test]
    async fn private_legs_have_independent_policies_and_count_provider_bytes() {
        use Compression::{Auto, Off, On};
        let request = [0x42; 4096];
        let reply = [0x19; 2048];
        for a in [Off, Auto, On] {
            for b in [Off, Auto, On] {
                let (mut client, visitor) = duplex(8192);
                let (provider, mut server) = duplex(8192);
                let progress = RelayProgress::default();
                let send = async {
                    let encoded = if a.enabled() { encode_block(&request).unwrap().unwrap() } else { request.to_vec() };
                    let tag = if a.enabled() { ZSTD } else { RAW };
                    client.write_all(&header(tag, encoded.len(), request.len())).await.unwrap();
                    client.write_all(&encoded).await.unwrap();
                    client.write_all(&header(FIN, 0, 0)).await.unwrap();
                    let mut buf = Vec::new();
                    read_block(&mut client, &mut buf, a.enabled(), 1..=BLOCK_LIMIT).await.unwrap().unwrap();
                    assert_eq!(buf, reply);
                    assert!(read_block(&mut client, &mut buf, a.enabled(), 1..=BLOCK_LIMIT).await.unwrap().is_none());
                };
                let respond = async {
                    let mut buf = Vec::new();
                    let n = read_block(&mut server, &mut buf, b.enabled(), 1..=BLOCK_LIMIT).await.unwrap().unwrap();
                    assert_eq!(buf, request);
                    assert!(read_block(&mut server, &mut buf, b.enabled(), 1..=BLOCK_LIMIT).await.unwrap().is_none());
                    let encoded = if b.enabled() { encode_block(&reply).unwrap().unwrap() } else { reply.to_vec() };
                    let tag = if b.enabled() { ZSTD } else { RAW };
                    server.write_all(&header(tag, encoded.len(), reply.len())).await.unwrap();
                    server.write_all(&encoded).await.unwrap();
                    server.write_all(&header(FIN, 0, 0)).await.unwrap();
                    (n + HEADER_LEN, encoded.len() + 2 * HEADER_LEN)
                };
                let ((), (sent, received), stats) = tokio::join!(
                    send, respond, forward_frames(visitor, provider, a, b, false, &progress)
                );
                let stats = stats.unwrap();
                assert_eq!(stats.sent_plain, request.len() as u64);
                assert_eq!(stats.received_plain, reply.len() as u64);
                assert_eq!(stats.sent_framed, sent as u64);
                assert_eq!(stats.received_framed, received as u64);
            }
        }
    }

    #[tokio::test]
    async fn private_udp_relay_preserves_empty_packet_and_decodes_for_off() -> Result<()> {
        let (mut client, visitor) = duplex(8192);
        let (provider, mut server) = duplex(8192);
        let data = [42; 4096];
        let encoded = encode_block(&data)?.unwrap();
        client.write_all(&header(RAW, 0, 0)).await?;
        client.write_all(&header(ZSTD, encoded.len(), data.len())).await?;
        client.write_all(&encoded).await?;
        client.write_all(&header(FIN, 0, 0)).await?;
        let stats = forward_frames(visitor, provider, Compression::Auto, Compression::Off, true,
                                   &RelayProgress::default()).await?;
        let mut buf = Vec::new();
        assert_eq!(read_block(&mut server, &mut buf, false, 0..=datagram::MAX_PAYLOAD).await?, Some(HEADER_LEN));
        assert!(buf.is_empty());
        assert!(read_block(&mut server, &mut buf, false, 0..=datagram::MAX_PAYLOAD).await?.is_some());
        assert_eq!(buf, data);
        assert!(read_block(&mut server, &mut buf, false, 0..=datagram::MAX_PAYLOAD).await?.is_none());
        assert_eq!(stats.sent_framed, (data.len() + 3 * HEADER_LEN) as u64);
        Ok(())
    }

    #[tokio::test]
    async fn private_relay_rejects_zstd_on_off_input_and_corrupt_conversion() {
        for (a,b) in [(Compression::Off, Compression::On), (Compression::Auto, Compression::Off)] {
            let (mut client, visitor) = duplex(128);
            let (provider, mut server) = duplex(128);
            client.write_all(&header(ZSTD, 3, 4096)).await.unwrap();
            client.write_all(b"bad").await.unwrap();
            client.write_all(&header(FIN, 0, 0)).await.unwrap();
            let progress = RelayProgress::default();
            assert!(forward_frames(visitor, provider, a, b, false, &progress).await.is_err());
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(progress.snapshot().sent_framed, 0);
        }
    }

    #[tokio::test]
    async fn http_reads_stay_at_16_kib_or_below_the_rate_limit() -> Result<()> {
        let limit = Limiter::new(1024 * 1024).unwrap();
        let low = Limiter::new(4096).unwrap();
        for (budget, chunk) in [
            (None, 16 * 1024),
            (Some(&limit), limit.quantum()),
            (Some(&low), low.quantum()),
        ] {
            let input = vec![42; 5 * chunk + 1];
            let mut encoded = Vec::new();
            let totals = encode_stream::<HTTP_READ_BUFFER>(&input[..], &mut encoded, Compression::Off, None, budget, &mut WritePhase::Boundary).await?;
            let mut wire = &encoded[..];
            let mut block = Vec::new();
            for n in [chunk, chunk, chunk, chunk, chunk, 1] {
                assert_eq!(read_block(&mut wire, &mut block, false, 1..=chunk).await?, Some(n + HEADER_LEN));
                assert_eq!(block, vec![42; n]);
            }
            assert_eq!(read_block(&mut wire, &mut block, false, 1..=chunk).await?, None);
            assert!(wire.is_empty());
            assert_eq!(totals, (input.len() as u64, encoded.len() as u64));
        }
        Ok(())
    }

    #[tokio::test]
    async fn http_accepts_full_size_frames_from_a_tcp_peer() -> Result<()> {
        let (mut http, http_local) = duplex(BLOCK_LIMIT * 2);
        let (mut tcp, tcp_local) = duplex(BLOCK_LIMIT * 2);
        let (left, right) = duplex(4096);
        let http_task = tokio::spawn(transfer_http(http_local, left, Compression::Off, None, None));
        let tcp_task = tokio::spawn(transfer(tcp_local, right, Compression::Off, None, None));
        let data: Vec<_> = (0..BLOCK_LIMIT).map(|i| (i / 256) as u8).collect();
        tcp.write_all(&data).await?;
        tcp.shutdown().await?;
        let mut received = Vec::new();
        http.read_to_end(&mut received).await?;
        assert_eq!(received, data);
        http.write_all(&data).await?;
        http.shutdown().await?;
        received.clear();
        tcp.read_to_end(&mut received).await?;
        assert_eq!(received, data);
        let stats = http_task.await??;
        let peer = tcp_task.await??;
        assert_eq!(stats.received_framed, (BLOCK_LIMIT + 2 * HEADER_LEN) as u64);
        assert_eq!(stats.sent_framed, (BLOCK_LIMIT + 5 * HEADER_LEN) as u64);
        assert_eq!(stats.sent_framed, peer.received_framed);
        assert_eq!(stats.received_framed, peer.sent_framed);
        Ok(())
    }

    #[tokio::test]
    async fn request_half_close_allows_response_and_compression() {
        for compress in [true, false] {
            let (mut client, local_a) = duplex(3 * BLOCK_LIMIT);
            let (wire_a, wire_b) = duplex(4096);
            let (local_b, mut service) = duplex(3 * BLOCK_LIMIT);
            let a = tokio::spawn(async move {
                let progress = RelayProgress::default();
                let mode = if compress { Compression::On } else { Compression::Off };
                let stats = transfer(local_a, wire_a, mode, Some(&progress), None).await?;
                let final_bytes = progress.snapshot();
                assert_eq!(stats.sent_plain, final_bytes.sent_plain);
                assert_eq!(stats.received_plain, final_bytes.received_plain);
                assert_eq!(stats.sent_framed, final_bytes.sent_framed);
                assert_eq!(stats.received_framed, final_bytes.received_framed);
                Ok::<_, anyhow::Error>(stats)
            });
            let b = tokio::spawn(relay(local_b, wire_b, compress));
            let input = vec![b'x'; 2 * BLOCK_LIMIT + 15];
            client.write_all(&input).await.unwrap();
            client.shutdown().await.unwrap();
            let mut read = Vec::new();
            service.read_to_end(&mut read).await.unwrap();
            assert_eq!(read, input);
            service.write_all(b"response").await.unwrap();
            service.shutdown().await.unwrap();
            read.clear();
            client.read_to_end(&mut read).await.unwrap();
            assert_eq!(read, b"response");
            let sa = a.await.unwrap().unwrap();
            let sb = b.await.unwrap().unwrap();
            assert_eq!(sa.sent_plain, input.len() as u64);
            assert_eq!(sa.sent_framed, sb.received_framed);
            assert_eq!(sa.received_plain, 8);
            assert_eq!(sb.sent_framed, (8 + 2 * HEADER_LEN) as u64);
            assert_eq!(sa.sent_framed < sa.sent_plain, compress);
        }
    }

    #[tokio::test]
    async fn invalid_headers_and_truncation_are_rejected() {
        for (frame, compress) in [
            (header(RAW, BLOCK_LIMIT + 1, BLOCK_LIMIT + 1), false),
            (header(ZSTD, 1, 10), false),
            (header(RAW, 3, 7), false),
            (header(FIN, 1, 0), false),
            (header(99, 1, 1), false),
            (header(RAW, 0, 0), false),
            (header(RAW, 4, 4), false),
        ] {
            assert!(decode_stream(frame.as_slice(), tokio::io::sink(), compress, None, None)
                .await
                .is_err());
        }
    }

    #[test]
    fn zstd_frames_have_bounded_content_and_window() {
        let raw = vec![0xab; BLOCK_LIMIT];
        let compressed = zstd::bulk::compress(&raw, 1).unwrap();
        assert_eq!(decode_block(&compressed, raw.len()).unwrap(), raw);
        assert!(decode_block(&compressed, 1).is_err());
        let mut joined = compressed.clone();
        joined.extend_from_slice(&compressed);
        assert!(decode_block(&joined, raw.len()).is_err());
        assert!(decode_block(&compressed[..compressed.len() - 1], raw.len()).is_err());
        let mut window = compressed;
        window[4] &= !0x20;
        assert!(decode_block(&window, raw.len()).is_err());
    }

    #[test]
    fn codec_capacity_follows_actual_workers_and_clamps_only_manual_values() {
        for n in [1, 2, 4, 96] {
            assert_eq!(capacity_for(n, None), n * 8);
            for value in [i64::MIN, -1, 0, 1, (n * 2) as i64] {
                assert_eq!(capacity_for(n, Some(value)), n * 2);
            }
            assert_eq!(capacity_for(n, Some((n * 3) as i64)), n * 3);
            assert_eq!(capacity_for(n, Some((n * 16) as i64)), n * 16);
            assert_eq!(capacity_for(n, Some(i64::MAX)), n * 16);
        }
    }

    #[test]
    fn cache_retains_at_most_the_process_capacity() {
        let cache = Cache::new();
        let capacity = pool().capacity;
        for item in 0..capacity * 3 {
            cache.put(item);
        }
        assert_eq!(std::iter::from_fn(|| cache.take()).count(), capacity);
    }

    #[test]
    fn reused_buffers_and_codecs_emit_only_the_current_block() {
        for size in [BLOCK_LIMIT, MIN_COMPRESS, 32768, 2057] {
            let data: Vec<_> = (0..size).map(|i| ((i + size) % 241) as u8).collect();
            let encoded = encode_block(&data).unwrap().unwrap();
            // An independent reader must be able to decode every frame.
            assert_eq!(zstd::bulk::decompress(&encoded, size).unwrap(), data);
            let decoded = decode_block(&encoded, size).unwrap();
            assert_eq!(decoded, data);
            recycle(encoded);
            recycle(decoded);
        }
    }

    #[tokio::test]
    async fn valid_block_then_corruption_does_not_emit_stale_data() {
        let expected = vec![0x5a; BLOCK_LIMIT];
        let valid = zstd::bulk::compress(&expected, 1).unwrap();
        let mut wire = header(ZSTD, valid.len(), expected.len()).to_vec();
        wire.extend_from_slice(&valid);
        let mut bad = zstd::bulk::compress(&[0x2b; MIN_COMPRESS], 1).unwrap();
        // The outer length matches, but the inner zstd frame is truncated.
        bad.pop();
        wire.extend_from_slice(&header(ZSTD, bad.len(), MIN_COMPRESS));
        wire.extend_from_slice(&bad);
        wire.extend_from_slice(&header(FIN, 0, 0));
        let mut output = Vec::new();
        assert!(decode_stream(wire.as_slice(), &mut output, true, None, None)
            .await
            .is_err());
        assert_eq!(output, expected);
    }
}
