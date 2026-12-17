//! FRP v0.72.0 v1 JSON and encrypted control messages.
//!
//! Give the reader half to a dedicated task. If an operation fails or is
//! cancelled mid-frame, drop the session: byte offsets or cipher state can
//! already have advanced.
use aes::Aes128;
use anyhow::{ensure, Context, Result};
use cfb_mode::{cipher::KeyIvInit, BufDecryptor, BufEncryptor};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use rand::{rngs::OsRng, RngCore};
use serde_json::Value;
use subtle::ConstantTimeEq;

// golib v0.8.2 msg/json.NewMsgCtl's incoming length limit.
pub(crate) const FRAME_LIMIT: usize = 10_240;

pub fn token_key(token: impl AsRef<[u8]>, timestamp: i64) -> String {
    let mut hash = md5::Context::new();
    hash.consume(token.as_ref());
    hash.consume(timestamp.to_string());
    format!("{:x}", hash.finalize())
}

pub fn verify_token(token: impl AsRef<[u8]>, timestamp: i64, supplied: &str) -> bool {
    token_key(token, timestamp)
        .as_bytes()
        .ct_eq(supplied.as_bytes())
        .into()
}

/// Signature fields for Login, or for Ping/NewWorkConn when selected by the client.
pub fn sign_token_message(body: &mut Value, token: &[u8]) -> Result<()> {
    let timestamp = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?;
    body["timestamp"] = timestamp.into();
    body["privilege_key"] = token_key(token, timestamp).into();
    Ok(())
}

pub fn authenticated_message(body: &Value, token: &[u8]) -> bool {
    match (body["timestamp"].as_i64(), body["privilege_key"].as_str()) {
        (Some(timestamp), Some(key)) => verify_token(token, timestamp, key),
        _ => false,
    }
}

/// Encode a v1 frame, enforcing the same size limit used by the peer.
pub fn frame(kind: u8, message: Value) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(&message)?;
    ensure!(json.len() <= FRAME_LIMIT, "v1 frame exceeds peer limit");
    let mut data = Vec::with_capacity(9 + json.len());
    data.push(kind);
    data.extend_from_slice(&(json.len() as u64).to_be_bytes());
    data.extend_from_slice(&json);
    Ok(data)
}

async fn read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    mut cipher: Option<&mut BufDecryptor<Aes128>>,
) -> Result<(u8, Value)> {
    let mut header = [0; 9];
    stream
        .read_exact(&mut header)
        .await
        .context("reading v1 header")?;
    if let Some(c) = cipher.as_deref_mut() {
        c.decrypt(&mut header);
    }
    let len = u64::from_be_bytes(header[1..].try_into()?);
    ensure!(len <= FRAME_LIMIT as u64, "v1 frame exceeds limit: {len}");
    let mut body = vec![0; len as usize];
    stream
        .read_exact(&mut body)
        .await
        .context("reading v1 body")?;
    if let Some(c) = cipher {
        c.decrypt(&mut body);
    }
    Ok((header[0], serde_json::from_slice(&body)?))
}

pub async fn receive(stream: &mut (impl AsyncRead + Unpin)) -> Result<(u8, Value)> {
    read_frame(stream, None).await
}

/// golib crypto.Encode/Decode applied independently to each NatHoleSid datagram.
pub fn encode_nat_sid(body: Value, key: &[u8; 16]) -> Result<Vec<u8>> {
    let mut data = frame(b'5', body)?;
    ensure!(data.len() + 16 <= 1024, "oversized NatHoleSid");
    let mut iv = [0u8; 16];
    OsRng.fill_bytes(&mut iv);
    BufEncryptor::<Aes128>::new(key.into(), (&iv).into()).encrypt(&mut data);
    let mut packet = iv.to_vec();
    packet.extend_from_slice(&data);
    Ok(packet)
}

pub fn decode_nat_sid(packet: &mut [u8], key: &[u8; 16]) -> Result<Value> {
    ensure!((25..=1024).contains(&packet.len()), "invalid NatHoleSid length");
    let (iv, data) = packet.split_at_mut(16);
    let iv: &[u8; 16] = (&*iv).try_into()?;
    BufDecryptor::<Aes128>::new(key.into(), iv.into()).decrypt(data);
    ensure!(data[0] == b'5' && u64::from_be_bytes(data[1..9].try_into()?) == (data.len() - 9) as u64,
        "invalid NatHoleSid frame");
    Ok(serde_json::from_slice(&data[9..])?)
}

pub async fn send(stream: &mut (impl AsyncWrite + Unpin), kind: u8, body: Value) -> Result<()> {
    stream.write_all(&frame(kind, body)?).await?;
    stream.flush().await?;
    Ok(())
}

pub struct ControlReader<R> {
    stream: R,
    key: [u8; 16],
    decryptor: Option<BufDecryptor<Aes128>>,
}

pub struct ControlWriter<W> {
    stream: W,
    key: [u8; 16],
    encryptor: Option<BufEncryptor<Aes128>>,
}

/// Start encrypted framing after LoginResp. Each direction sends its own IV.
pub fn stream_key(token: &[u8]) -> [u8; 16] {
    let mut key = [0; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(token, b"frp", 64, &mut key);
    key
}

pub fn control<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    token: impl AsRef<[u8]>,
) -> (ControlReader<ReadHalf<S>>, ControlWriter<WriteHalf<S>>) {
    control_with_key(stream, stream_key(token.as_ref()))
}

pub fn control_with_key<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    key: [u8; 16],
) -> (ControlReader<ReadHalf<S>>, ControlWriter<WriteHalf<S>>) {
    let (read, write) = stream.split();
    (
        ControlReader {
            stream: read,
            key,
            decryptor: None,
        },
        ControlWriter {
            stream: write,
            key,
            encryptor: None,
        },
    )
}

impl<R: AsyncRead + Unpin> ControlReader<R> {
    pub async fn receive(&mut self) -> Result<(u8, Value)> {
        if self.decryptor.is_none() {
            let mut iv = [0; 16];
            self.stream
                .read_exact(&mut iv)
                .await
                .context("reading v1 control IV")?;
            self.decryptor = Some(BufDecryptor::new((&self.key).into(), (&iv).into()));
        }
        read_frame(&mut self.stream, self.decryptor.as_mut()).await
    }
}

impl<W: AsyncWrite + Unpin> ControlWriter<W> {
    pub async fn send(&mut self, kind: u8, message: Value) -> Result<()> {
        let mut data = frame(kind, message)?;
        let encryptor = match &mut self.encryptor {
            Some(cipher) => cipher,
            slot @ None => {
                let mut iv = [0; 16];
                OsRng
                    .try_fill_bytes(&mut iv)
                    .context("generating control IV")?;
                self.stream.write_all(&iv).await?;
                slot.insert(BufEncryptor::new((&self.key).into(), (&iv).into()))
            }
        };
        encryptor.encrypt(&mut data);
        self.stream.write_all(&data).await?;
        self.stream.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{executor::block_on, io::Cursor};
    use serde_json::json;

    #[test]
    fn token_digest_matches_golib_decimal_timestamp() {
        assert!(verify_token("", 0, "cfcd208495d565ef66e7dff9f98764da"));
        assert!(!verify_token("", 1, "cfcd208495d565ef66e7dff9f98764da"));
    }

    #[test]
    fn rejects_oversized_and_short_headers() {
        block_on(async {
            let mut buf = vec![b'o'];
            buf.extend_from_slice(&((FRAME_LIMIT + 1) as u64).to_be_bytes());
            let err = receive(&mut Cursor::new(buf)).await.unwrap_err();
            assert!(err.to_string().contains("exceeds limit"));
            assert!(receive(&mut Cursor::new([b'o'])).await.is_err());
        });
    }

    #[test]
    fn consecutive_frames_share_one_iv_and_preserve_stream_position() {
        block_on(async {
            let mut output = ControlWriter {
                stream: Cursor::new(Vec::new()),
                key: [3; 16],
                encryptor: None,
            };
            output.send(b'p', json!({"proxy_name":"a"})).await.unwrap();
            output.send(b'h', json!({})).await.unwrap();
            let mut input = ControlReader {
                stream: Cursor::new(output.stream.into_inner()),
                key: [3; 16],
                decryptor: None,
            };
            assert_eq!(
                input.receive().await.unwrap(),
                (b'p', json!({"proxy_name":"a"}))
            );
            assert_eq!(input.receive().await.unwrap(), (b'h', json!({})));
        })
    }
}
