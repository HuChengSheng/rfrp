//! Native TCP work frames. Each header is kind:u8, encoded:u32be, plain:u32be.
//! Each direction ends with its own FIN. Compression history ends at each block.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use portable_atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use zstd::bulk::{Compressor, Decompressor};

const RAW: u8 = 0;
const ZSTD: u8 = 1;
const FIN: u8 = 2;
const HEADER_LEN: usize = 9;
const BLOCK_LIMIT: usize = 64 * 1024;
const MIN_COMPRESS: usize = 1024;
const WORKERS: usize = 4;
static CODEC_WORKERS: Semaphore = Semaphore::const_new(WORKERS);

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
        if items.len() < WORKERS {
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

pub fn negotiate(client: Compression, server: Compression, compressible: bool) -> Result<bool> {
    use Compression::{Auto, Off, On};
    match (client, server) {
        (Off, On) | (On, Off) => bail!("conflicting compression policies"),
        (Off, _) | (_, Off) => Ok(false),
        // Only the endpoint configuring the service can classify its contents.
        // A gateway-wide On policy cannot reclassify an unmarked Auto service.
        (Auto, On) if !compressible => {
            bail!("gateway requires compression on an unclassified service")
        }
        (Auto, Auto) | (Auto, On) => Ok(compressible),
        (On, Auto) | (On, On) => Ok(true),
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
    sent_plain: AtomicU64,
    received_plain: AtomicU64,
    sent_framed: AtomicU64,
    received_framed: AtomicU64,
}

impl RelayProgress {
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

fn encode_block(input: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut codec = match ENCODERS.take() {
        Some(codec) => codec,
        None => Compressor::new(1)?,
    };
    let mut output = OUTPUTS.take().unwrap_or_default();
    output.reserve_exact(zstd::zstd_safe::compress_bound(input.len()));
    codec.compress_to_buffer(input, &mut output)?;
    ENCODERS.put(codec);
    if output.len() < input.len() {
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

async fn encode_stream(
    mut local: impl AsyncRead + Unpin,
    mut wire: impl AsyncWrite + Unpin,
    compress: bool,
    progress: Option<&RelayProgress>,
) -> Result<(u64, u64)> {
    let mut buf = vec![0; BLOCK_LIMIT];
    let (mut plain, mut framed) = (0, 0);
    loop {
        let n = local.read(&mut buf).await?;
        if n == 0 {
            wire.write_all(&header(FIN, 0, 0)).await?;
            wire.flush().await?;
            framed += HEADER_LEN as u64;
            if let Some(p) = progress {
                p.sent_framed.store(framed, Ordering::Relaxed);
            }
            return Ok((plain, framed));
        }

        let mut compressed = None;
        if compress && n >= MIN_COMPRESS {
            // Under CPU contention send raw blocks and let the decoder make progress.
            if let Ok(permit) = CODEC_WORKERS.try_acquire() {
                (compressed, buf) = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    Ok::<_, anyhow::Error>((encode_block(&buf[..n])?, buf))
                })
                .await??;
            }
        }
        let (kind, block) = match &compressed {
            Some(bytes) => (ZSTD, bytes.as_slice()),
            None => (RAW, &buf[..n]),
        };
        wire.write_all(&header(kind, block.len(), n)).await?;
        wire.write_all(block).await?;
        plain += n as u64;
        framed += (HEADER_LEN + block.len()) as u64;
        if let Some(p) = progress {
            p.sent(plain);
            p.sent_framed.store(framed, Ordering::Relaxed);
        }
        if let Some(output) = compressed {
            recycle(output);
        }
        wire.flush().await?;
    }
}

async fn decode_stream(
    mut wire: impl AsyncRead + Unpin,
    mut local: impl AsyncWrite + Unpin,
    compress: bool,
    progress: Option<&RelayProgress>,
) -> Result<(u64, u64)> {
    let (mut plain, mut framed) = (0, 0);
    let mut buf = Vec::new();
    loop {
        let mut bytes = [0; HEADER_LEN];
        wire.read_exact(&mut bytes)
            .await
            .context("expected work frame or FIN")?;
        let kind = bytes[0];
        let encoded_len = u32::from_be_bytes(bytes[1..5].try_into()?) as usize;
        let plain_len = u32::from_be_bytes(bytes[5..9].try_into()?) as usize;
        if kind == FIN {
            ensure!(encoded_len == 0 && plain_len == 0, "invalid FIN");
            local.shutdown().await?;
            framed += HEADER_LEN as u64;
            if let Some(p) = progress {
                p.received_framed.store(framed, Ordering::Relaxed);
            }
            return Ok((plain, framed));
        }

        ensure!(
            (1..=BLOCK_LIMIT).contains(&encoded_len) && (1..=BLOCK_LIMIT).contains(&plain_len),
            "invalid work frame length"
        );
        match kind {
            RAW => ensure!(encoded_len == plain_len, "invalid raw length"),
            ZSTD => ensure!(
                compress && encoded_len < plain_len,
                "invalid compressed work frame"
            ),
            _ => bail!("unknown work frame kind"),
        }
        buf.resize(encoded_len, 0);
        wire.read_exact(&mut buf).await?;
        if kind == RAW {
            local.write_all(&buf).await?;
        } else {
            let permit = CODEC_WORKERS.acquire().await?;
            let (output, reusable) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                Ok::<_, anyhow::Error>((decode_block(&buf, plain_len)?, buf))
            })
            .await??;
            local.write_all(&output).await?;
            recycle(output);
            buf = reusable;
        }
        plain += plain_len as u64;
        framed += (encoded_len + HEADER_LEN) as u64;
        if let Some(p) = progress {
            p.received(plain);
            p.received_framed.store(framed, Ordering::Relaxed);
        }
    }
}

pub async fn relay<L, W>(local: L, wire: W, zstd_enabled: bool) -> Result<RelayStats>
where
    L: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    relay_with_progress(local, wire, zstd_enabled, None).await
}

pub(crate) async fn relay_with_progress<L, W>(
    local: L,
    wire: W,
    zstd_enabled: bool,
    progress: Option<&RelayProgress>,
) -> Result<RelayStats>
where
    L: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    let (local_read, local_write) = tokio::io::split(local);
    let (wire_read, wire_write) = tokio::io::split(wire);
    let ((sent_plain, sent_framed), (received_plain, received_framed)) = tokio::try_join!(
        encode_stream(local_read, wire_write, zstd_enabled, progress),
        decode_stream(wire_read, local_write, zstd_enabled, progress),
    )?;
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

    #[test]
    fn service_controls_data_classification() {
        use Compression::{Auto, Off, On};
        assert!(!negotiate(Auto, Auto, false).unwrap());
        assert!(negotiate(Auto, Auto, true).unwrap());
        assert!(negotiate(On, Auto, false).unwrap());
        assert!(negotiate(Auto, On, false).is_err());
        assert!(negotiate(Off, On, true).is_err());
        assert!(!negotiate(Auto, Off, true).unwrap());
    }

    #[tokio::test]
    async fn request_half_close_allows_response_and_compression() {
        for compress in [true, false] {
            let (mut client, local_a) = duplex(3 * BLOCK_LIMIT);
            let (wire_a, wire_b) = duplex(4096);
            let (local_b, mut service) = duplex(3 * BLOCK_LIMIT);
            let a = tokio::spawn(relay(local_a, wire_a, compress));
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
            assert!(decode_stream(frame.as_slice(), tokio::io::sink(), compress, None)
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
    fn cache_retains_at_most_one_item_per_worker() {
        let cache = Cache::new();
        for item in 0..WORKERS * 3 {
            cache.put(item);
        }
        assert_eq!(std::iter::from_fn(|| cache.take()).count(), WORKERS);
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
        assert!(decode_stream(wire.as_slice(), &mut output, true, None)
            .await
            .is_err());
        assert_eq!(output, expected);
    }
}
