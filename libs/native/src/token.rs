//! Native connection secrets. Only the CLI persists a key, never TLS material.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::{Zeroize, Zeroizing};

pub fn generate() -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(bytes.as_mut())
        .context("OS randomness unavailable")?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_slice())))
}

pub fn validate(value: &str) -> Result<()> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    ensure!(
        value.len() == 43
            && URL_SAFE_NO_PAD.decode_slice(value, bytes.as_mut()).ok() == Some(32)
            && !bytes.iter().all(|&b| b == bytes[0]),
        "expected a 43-character Connection Key generated from 32 random bytes"
    );
    Ok(())
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    method: String,
    token: Option<String>,
    token_file: Option<PathBuf>,
    allow_ports: Option<Vec<String>>,
    #[serde(skip)]
    policy: Option<Arc<Ports>>,
}

impl Drop for Auth {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Ports {
    ranges: Vec<(u16, u16)>,
    reserved: [u16; 2],
}

impl Ports {
    pub(crate) fn allows(&self, port: u16) -> bool {
        !self.reserved.contains(&port) && self.ranges.iter().any(|&(a, b)| (a..=b).contains(&port))
    }
}

impl Auth {
    pub(crate) fn load(&mut self, path: &Path, reserved: Option<[u16; 2]>) -> Result<()> {
        ensure!(self.method == "token", "native auth.method must be token");
        ensure!(
            self.token.is_some() != self.token_file.is_some(),
            "set exactly one of auth.token or auth.token_file"
        );
        if let Some(file) = &self.token_file {
            let file = path.parent().unwrap_or(Path::new(".")).join(file);
            check_secret_file(&file)?;
            let data = crate::tls::identity_pem(&file)?;
            ensure!(data.len() <= 45, "invalid Connection Key file");
            self.token = Some(
                std::str::from_utf8(&data)?
                    .trim_end_matches(['\n', '\r'])
                    .to_owned(),
            );
        }
        validate(self.secret())?;
        if let Some(reserved) = reserved {
            let mut ranges = Vec::new();
            let default = vec!["1024-65535".to_owned()];
            let items = self.allow_ports.as_ref().unwrap_or(&default);
            ensure!(items.len() <= 1024, "too many port ranges");
            for item in items {
                let (a, b) = item.split_once('-').unwrap_or((item, item));
                let (a, b) = (a.parse::<u16>()?, b.parse::<u16>()?);
                ensure!(a != 0 && a <= b, "invalid allowed port range");
                ranges.push((a, b));
            }
            self.policy = Some(Arc::new(Ports { ranges, reserved }));
        } else {
            ensure!(
                self.allow_ports.is_none(),
                "allow_ports is a gateway setting"
            );
        }
        Ok(())
    }
    pub(crate) fn check_config(&self, path: &Path) -> Result<()> {
        if self.token_file.is_none() { check_secret_file(path)?; }
        Ok(())
    }
    pub(crate) fn secret(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }
    pub(crate) fn policy(&self) -> Result<Arc<Ports>> {
        self.policy
            .clone()
            .context("gateway port policy not initialized")
    }
}

fn check_secret_file(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && !meta.is_symlink(), "expected a regular secret file");
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.mode() & 0o077 == 0, "Connection Key is readable by others: restrict {} to mode 0600", path.display());
    }
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        ensure!(meta.file_attributes() & 0x400 == 0, "secret reparse point rejected");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn connection_key_format_and_entropy_source() {
        let first = generate().unwrap();
        assert_eq!(first.len(), 43);
        validate(&first).unwrap();
        assert_ne!(*first, *generate().unwrap());
        for weak in [
            "abc",
            &"A".repeat(43),
            &"A".repeat(42),
            &"A".repeat(44),
            &"!".repeat(43),
        ] {
            assert!(validate(weak).is_err());
        }
    }
}
