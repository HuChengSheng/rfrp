use crate::{Frame, MAX_FRAME_PAYLOAD};
use aes_gcm::{
    aead::{AeadInPlace, KeyInit},
    Aes256Gcm,
};
use anyhow::{ensure, Context, Result};
use chacha20poly1305::XChaCha20Poly1305;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use hkdf::Hkdf;
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;

#[derive(Clone, Copy)]
pub(super) enum Algorithm {
    Aes,
    ChaCha,
}
impl Algorithm {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Aes => "aes-256-gcm",
            Self::ChaCha => "xchacha20-poly1305",
        }
    }
    pub(super) fn preferred() -> [&'static str; 2] {
        [Self::Aes.name(), Self::ChaCha.name()]
    }
    pub(super) fn parse(name: &str) -> Option<Self> {
        [Self::Aes, Self::ChaCha]
            .into_iter()
            .find(|alg| alg.name() == name)
    }
}

enum Cipher {
    Aes(Box<Aes256Gcm>),
    ChaCha(XChaCha20Poly1305),
}
pub(super) struct Direction {
    cipher: Cipher,
    initial: Vec<u8>,
    nonce: Vec<u8>,
    records: u64,
}
impl Direction {
    pub(super) fn new(
        algorithm: Algorithm,
        secret: &[u8],
        transcript: &[u8; 32],
        direction: &str,
    ) -> Result<Self> {
        let info = format!("frp wire v2 control aead {} {direction}", algorithm.name());
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(Some(transcript), secret)
            .expand(info.as_bytes(), &mut key)
            .map_err(|_| anyhow::anyhow!("invalid HKDF output size"))?;
        let (cipher, size) = match algorithm {
            Algorithm::Aes => (Cipher::Aes(Box::new(Aes256Gcm::new((&key).into()))), 12),
            Algorithm::ChaCha => (Cipher::ChaCha(XChaCha20Poly1305::new((&key).into())), 24),
        };
        Ok(Self {
            cipher,
            initial: vec![0; size],
            nonce: vec![0; size],
            records: 0,
        })
    }
    fn crypt(&mut self, data: &mut Vec<u8>, header: [u8; 4], encrypt: bool) -> Result<()> {
        ensure!(
            !matches!(self.cipher, Cipher::Aes(_)) || self.records < 1u64 << 32,
            "AEAD key usage limit"
        );
        let mut aad = [0u8; 28];
        let n = self.initial.len();
        aad[..n].copy_from_slice(&self.initial);
        aad[n..n + 4].copy_from_slice(&header);
        let aad = &aad[..n + 4];
        match (&self.cipher, encrypt) {
            (Cipher::Aes(c), true) => c.encrypt_in_place(self.nonce.as_slice().into(), aad, data),
            (Cipher::Aes(c), false) => c.decrypt_in_place(self.nonce.as_slice().into(), aad, data),
            (Cipher::ChaCha(c), true) => {
                c.encrypt_in_place(self.nonce.as_slice().into(), aad, data)
            }
            (Cipher::ChaCha(c), false) => {
                c.decrypt_in_place(self.nonce.as_slice().into(), aad, data)
            }
        }
        .map_err(|_| anyhow::anyhow!("invalid AEAD record"))?;
        for byte in self.nonce.iter_mut().rev() {
            *byte = byte.wrapping_add(1);
            if *byte != 0 {
                self.records = self.records.checked_add(1).context("AEAD record limit")?;
                return Ok(());
            }
        }
        anyhow::bail!("AEAD nonce exhausted")
    }
}

pub struct Reader<R> {
    io: R,
    direction: Direction,
    plain: Vec<u8>,
    offset: usize,
    usable: bool,
}
impl<R: AsyncRead + Unpin> Reader<R> {
    pub(super) fn new(io: R, direction: Direction) -> Self {
        Self {
            io,
            direction,
            plain: Vec::new(),
            offset: 0,
            usable: true,
        }
    }
    async fn exact(&mut self, mut dst: &mut [u8]) -> Result<()> {
        while !dst.is_empty() {
            if self.offset == self.plain.len() {
                let d = &mut self.direction;
                if d.records == 0 {
                    self.io.read_exact(&mut d.initial).await?;
                    d.nonce.copy_from_slice(&d.initial);
                }
                let mut header = [0; 4];
                self.io.read_exact(&mut header).await?;
                let n = u32::from_be_bytes(header) as usize;
                ensure!(
                    (16..=MAX_FRAME_PAYLOAD + 16).contains(&n),
                    "invalid AEAD record size"
                );
                self.plain.resize(n, 0);
                self.io.read_exact(&mut self.plain).await?;
                d.crypt(&mut self.plain, header, false)?;
                self.offset = 0;
                continue;
            }
            let n = dst.len().min(self.plain.len() - self.offset);
            dst[..n].copy_from_slice(&self.plain[self.offset..self.offset + n]);
            self.offset += n;
            dst = &mut dst[n..];
        }
        Ok(())
    }
    pub(super) async fn frame(&mut self) -> Result<Frame> {
        ensure!(self.usable, "closed AEAD reader");
        // A failed or cancelled read may already have consumed part of a record.
        self.usable = false;
        let mut header = [0; 8];
        self.exact(&mut header).await?;
        let (kind, n) = Frame::header_fields(header)?;
        let mut payload = vec![0; n];
        self.exact(&mut payload).await?;
        self.usable = true;
        Ok(Frame { kind, payload })
    }
}

pub struct Writer<W> {
    io: W,
    direction: Direction,
    usable: bool,
}
impl<W: AsyncWrite + Unpin> Writer<W> {
    pub(super) fn new(io: W, direction: Direction) -> Self {
        Self {
            io,
            direction,
            usable: true,
        }
    }
    pub(super) async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(self.usable, "closed AEAD writer");
        self.usable = false;
        let d = &mut self.direction;
        if d.records == 0 {
            OsRng.fill_bytes(&mut d.initial);
            d.nonce.copy_from_slice(&d.initial);
            self.io.write_all(&d.initial).await?;
        }
        for chunk in bytes.chunks(MAX_FRAME_PAYLOAD) {
            let header = ((chunk.len() + 16) as u32).to_be_bytes();
            let mut record = chunk.to_vec();
            d.crypt(&mut record, header, true)?;
            self.io.write_all(&header).await?;
            self.io.write_all(&record).await?;
        }
        self.io.flush().await?;
        self.usable = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::Cursor;

    #[tokio::test]
    async fn record_boundaries_are_independent_of_message_boundaries() {
        for alg in [Algorithm::Aes, Algorithm::ChaCha] {
            let key = || Direction::new(alg, b"sample", &[8; 32], "client-to-server").unwrap();
            let frame = Frame {
                kind: crate::MESSAGE,
                payload: vec![0x68; MAX_FRAME_PAYLOAD],
            };
            let mut serialized = Vec::new();
            frame.write(&mut serialized).unwrap();
            let mut writer = Writer::new(Cursor::new(Vec::new()), key());
            writer.write(&serialized[..3]).await.unwrap();
            let mut tail = serialized[3..].to_vec();
            tail.extend_from_slice(&serialized);
            writer.write(&tail).await.unwrap();
            let bytes = writer.io.into_inner();
            let mut reader = Reader::new(Cursor::new(&bytes), key());
            assert_eq!(reader.frame().await.unwrap(), frame);
            assert_eq!(reader.frame().await.unwrap(), frame);
            let mut damaged = bytes;
            let last = damaged.len() - 1;
            damaged[last] ^= 1;
            let mut reader = Reader::new(Cursor::new(&damaged), key());
            assert_eq!(reader.frame().await.unwrap(), frame);
            assert!(reader.frame().await.is_err());
            assert!(reader
                .frame()
                .await
                .unwrap_err()
                .to_string()
                .contains("closed AEAD reader"));
        }
    }
}
