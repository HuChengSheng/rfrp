//! Only a successful Token login owns a work key. Each new physical connection
//! proves possession over its own TLS exporter and the exact first frame.
use super::*;
use anyhow::{bail, Context};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::RwLock;
use zeroize::Zeroizing;

pub(crate) const METHOD: u8 = 4;
const CONTROL: &[u8] = b"EXPERIMENTAL-rfrp-control-work-1";
const WORK: &[u8] = b"EXPERIMENTAL-rfrp-work-channel-1";
#[derive(Clone)]
pub(super) struct Material(Zeroizing<[u8; 32]>);

impl Material {
    pub(super) fn export(control: bool, export: impl FnOnce(&[u8]) -> Result<[u8;32]>) -> Result<Self> {
        Ok(Self(Zeroizing::new(export(if control { CONTROL } else { WORK })?)))
    }

    fn mac(&self, channel: &Self, instance: &str, run: &str, purpose: u8, frame: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_ref()).expect("32-byte key");
        mac.update(b"rfrp/work/1");
        mac.update(&[METHOD, purpose]);
        mac.update(channel.0.as_ref());
        // The last length prefix is also the on-wire control frame length.
        for part in [instance.as_bytes(), run.as_bytes(), frame] {
            mac.update(&(part.len() as u32).to_be_bytes());
            mac.update(part);
        }
        mac
    }
}

fn purpose(msg: &Message) -> Result<(u8, &str)> {
    Ok(match msg {
        Message::Standby { run, .. } => (1, run),
        Message::Work { run, .. } => (2, run),
        Message::Access { run, .. } => (3, run),
        Message::CheckAccess { run, .. } => (4, run),
        Message::RouteHealth { run, .. } => (5, run),
        _ => bail!("invalid work connection purpose"),
    })
}

pub(super) struct Client {
    key: Material,
    instance: String,
    run: String,
    pin: Option<RwLock<(u64, [u8; 32])>>,
}

impl Client {
    pub(super) fn new(wire: &dyn channel::Channel, cfg: &crate::config::ClientConfig, run: &str) -> Result<Self> {
        let pin = if cfg.tls.is_none() {
            Some(RwLock::new((0, wire.peer_certificate().context("missing gateway certificate")?.fingerprint())))
        } else { None };
        Ok(Self {
            key: wire.binding(true)?,
            instance: cfg.client_id.clone().context("missing client_id")?,
            run: run.to_owned(),
            pin,
        })
    }

    pub(super) fn rotate(&self, revision: u64, fingerprint: [u8; 32]) -> Result<()> {
        let mut pin = self.pin.as_ref().context("unexpected automatic certificate")?.write().unwrap();
        ensure!(revision > pin.0, "stale certificate update");
        *pin = (revision, fingerprint);
        Ok(())
    }

    pub(super) async fn send(&self, wire: &mut channel::Wire, msg: &Message) -> Result<()> {
        if let Some(pin) = &self.pin {
            let leaf = wire.peer_certificate().context("missing work certificate")?;
            ensure!(pin.read().unwrap().1 == leaf.fingerprint(), "work certificate differs from authenticated gateway");
        }
        let (purpose, run) = purpose(msg)?;
        ensure!(run == self.run, "work session changed");
        let binding = wire.binding(false)?;
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(&[METHOD, purpose, self.instance.len() as u8]);
        bytes.extend_from_slice(self.instance.as_bytes());
        let pos = bytes.len();
        bytes.resize(pos+32,0);
        append_control(&mut bytes, msg)?;
        let tag = self.key.mac(&binding, &self.instance, run, purpose, &bytes[pos+36..]).finalize().into_bytes();
        bytes[pos..pos+32].copy_from_slice(&tag);
        write_control(wire, &bytes).await
    }
}

pub(crate) struct Header {
    pub(crate) instance: String,
    purpose: u8,
}

impl Header {
    pub(crate) async fn read(io: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let purpose = io.read_u8().await?;
        let n = io.read_u8().await?;
        ensure!((1..=5).contains(&purpose) && (1..=64).contains(&n), "invalid work header");
        let mut bytes = [0;64];
        let id = &mut bytes[..n as usize];
        io.read_exact(id).await?;
        let instance = std::str::from_utf8(id)?;
        ensure!(crate::scram::valid_name(instance), "invalid work identity");
        Ok(Self { instance: instance.to_owned(), purpose })
    }

    pub(super) async fn verify(&self, wire: &mut channel::Wire, key: &Material, expected: &str) -> Result<Message> {
        let binding = wire.binding(false)?;
        let mut tag = [0;32];
        wire.read_exact(&mut tag).await?;
        let n = wire.read_u32().await?;
        let body = read_body(wire, n as usize).await?;
        key.mac(&binding, &self.instance, expected, self.purpose, &body)
            .verify_slice(&tag).map_err(|_| anyhow::anyhow!("invalid work authorization"))?;
        let msg = serde_json::from_slice(&body)?;
        ensure!(purpose(&msg)? == (self.purpose, expected), "work authorization mismatch");
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn work_proof_is_bound_to_channel_session_and_bytes() {
        let key = Material(Zeroizing::new([1;32]));
        let channel = Material(Zeroizing::new([2;32]));
        let tag = key.mac(&channel, "abc", "def", 2, b"frame").finalize().into_bytes();
        // Independent HMAC-SHA256 vector for the versioned length-prefixed bytes.
        assert_eq!(hex::encode(tag), "275ee11dc67dc18276fb76a8f3aeb0d94620d2fa50fb25161291480f4290e9cb");
        for (binding, id, run, usage, bytes) in [
            (&key, "abc", "def", 2, "frame"),
            (&channel, "ab", "cdef", 2, "frame"),
            (&channel, "abc", "old", 2, "frame"),
            (&channel, "abc", "def", 1, "frame"),
            (&channel, "abc", "def", 2, "other"),
        ] {
            assert!(key.mac(binding,id,run,usage,bytes.as_bytes()).verify_slice(&tag).is_err());
        }
        assert!(purpose(&Message::Ping {}).is_err());
    }

    #[tokio::test]
    async fn work_header_rejects_invalid_purpose_identity_and_truncation() {
        for bytes in [&[0u8, 1, b'a'][..], &[6, 1, b'a'], &[1, 0], &[1, 65], &[1, 2, b'a'], &[1, 1, 255]] {
            assert!(Header::read(&mut &bytes[..]).await.is_err());
        }
    }
}
