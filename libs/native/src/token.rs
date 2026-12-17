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
            let file = key_path(path, file);
            let data = read_key(&file)?;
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
        if self.token_file.is_none() {
            check_secret_file(path, &file_metadata(path)?)?;
        }
        Ok(())
    }

    /// Called by the CLI on startup only. Reloads and SDK calls stay silent.
    #[cfg(unix)]
    pub fn warn_if_world_readable(&self, config: &Path) {
        use std::os::unix::fs::MetadataExt;
        let file = self.token_file.as_ref().map(|p| key_path(config, p));
        let path = file.as_deref().unwrap_or(config);
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.mode() & 0o004 != 0) {
            eprintln!(
                "Warning: {path:?} contains a Connection Key and allows read access to other users. Consider restricting access to the service user or a trusted group."
            );
        }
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

fn key_path(config: &Path, file: &Path) -> PathBuf {
    config.parent().unwrap_or(Path::new(".")).join(file)
}

fn read_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    use std::io::Read;
    const LIMIT: u64 = 45; // 43 base64url characters and an optional CRLF
    #[cfg(not(unix))]
    check_secret_file(path, &file_metadata(path)?)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32);
    }
    let file = options.open(path).map_err(|err| rfrp_config::discovery::read_error(path, err))?;
    check_secret_file(path, &file.metadata()?)?;
    let mut data = Zeroizing::new(Vec::new());
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, "invalid Connection Key file");
    Ok(data)
}

fn file_metadata(path: &Path) -> Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path).map_err(|err| rfrp_config::discovery::read_error(path, err))
}

fn check_secret_file(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    ensure!(meta.is_file(), "expected a regular Connection Key file at {path:?}");
    #[cfg(unix)] {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o022 == 0,
            "Connection Key file {path:?} allows group or other users to write. Remove group and other write permissions"
        );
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

    #[cfg(unix)]
    #[test]
    fn shared_read_access_is_allowed_but_shared_write_access_is_not() {
        use crate::config::{ClientConfig, ServerConfig};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let external = dir.path().join("connection.key");
        let key = generate().unwrap();
        std::fs::write(&external, format!("{}\r\n", key.as_str())).unwrap();
        for inline in [true, false] {
            let field = if inline {
                format!("token = '{}'", key.as_str())
            } else {
                "token_file = 'connection.key'".to_owned()
            };
            let secret = if inline { &config } else { &external };
            for client in [true, false] {
                let role = if client {
                    "server = '127.0.0.1:7443'\nclient_id = 'test'"
                } else {
                    "listen = '127.0.0.1:7443'"
                };
                std::fs::write(&config, format!("{role}\n[auth]\nmethod = 'token'\n{field}\n")).unwrap();
                let load = || {
                    if client {
                        ClientConfig::load(&config).map(|_| ())
                    } else {
                        ServerConfig::load(&config).map(|_| ())
                    }
                };
                for mode in [0o400, 0o440, 0o444, 0o600, 0o640, 0o644] {
                    std::fs::set_permissions(secret, std::fs::Permissions::from_mode(mode)).unwrap();
                    load().unwrap();
                    assert_eq!(std::fs::metadata(secret).unwrap().permissions().mode() & 0o777, mode);
                }
                for mode in [0o660, 0o602, 0o777] {
                    std::fs::set_permissions(secret, std::fs::Permissions::from_mode(mode)).unwrap();
                    let error = format!("{:#}", load().unwrap_err());
                    assert!(error.contains("write"));
                    assert!(!error.contains(key.as_str()));
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn key_files_still_reject_symlinks_and_oversized_input() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        let link = dir.path().join("link");
        std::fs::write(&key, generate().unwrap().as_bytes()).unwrap();
        std::os::unix::fs::symlink(&key, &link).unwrap();
        assert!(read_key(&link).is_err());
        std::fs::write(&key, [b'a'; 46]).unwrap();
        assert!(read_key(&key).is_err());
    }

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
