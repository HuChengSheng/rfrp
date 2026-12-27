use anyhow::{ensure, Context, Result};
use rfssh::{
    identity::{KeyPair, PublicIdentity},
    ServerAuth,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Settings {
    pub(crate) bind_port: u16,
    private_key_file: PathBuf,
    auto_gen_private_key_path: PathBuf,
    authorized_keys_file: PathBuf,
}

fn read(path: &Path, limit: u64) -> Result<Zeroizing<String>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "SSH key path must be a regular file");
    ensure!(metadata.len() <= limit, "SSH key file too large");
    let mut text = Zeroizing::new(String::with_capacity(metadata.len() as usize));
    file.take(limit + 1).read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= limit, "SSH key file too large");
    Ok(text)
}

pub(super) fn public_identity(key: &PublicIdentity) -> Value {
    json!({"algorithm": key.algorithm(), "fingerprint": key.fingerprint()})
}

pub(super) fn client_identity(algorithm: &str, fingerprint: &str) -> Value {
    // rfssh verifies SHA-2 for RSA but does not expose which digest was used.
    // ssh-rsa identifies the key format, never a SHA-1 login signature.
    let signature = if algorithm == "ssh-rsa" {
        "rsa-sha2"
    } else {
        algorithm
    };
    json!({"algorithm": algorithm, "fingerprint": fingerprint, "signature": signature})
}

// Normalize only the two separators. The complete trailing comment is the
// assigned identity. Never skip an options field to find a key further in.
fn parse_entry(line: &str) -> Result<(PublicIdentity, &str)> {
    let separator = [' ', '\t'];
    let (algorithm, rest) = line.split_once(separator).context("missing SSH key data")?;
    let rest = rest.trim_start_matches(separator);
    let (encoded, comment) = rest.split_once(separator).unwrap_or((rest, ""));
    let entry = PublicIdentity::parse(format!("{algorithm} {encoded}").as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid SSH public key"))?;
    Ok((entry, comment.trim()))
}

pub(super) fn single_key(path: &Path) -> Result<PublicIdentity> {
    let contents = read(path, 16 * 1024)?;
    let mut lines = contents
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'));
    let line = lines.next().context("missing public key")?;
    ensure!(
        lines.next().is_none(),
        "expected exactly one plain OpenSSH public key"
    );
    Ok(parse_entry(line)?.0)
}

pub(super) fn host(path: &Path) -> Result<KeyPair> {
    let text = read(path, 128 * 1024).context("reading SSH host key")?;
    KeyPair::parse(text.as_bytes(), None).context("invalid or encrypted SSH host key")
}

pub(super) struct Entry {
    line: usize,
    pub user: String,
    pub algorithm: String,
}

pub(super) fn authorized(path: &Path) -> Result<(ServerAuth, HashMap<String, Entry>)> {
    let contents = read(path, 1024 * 1024).context("reading SSH authorizedKeysFile")?;
    let mut auth = ServerAuth::default();
    let mut identities = HashMap::new();
    for (index, raw) in contents.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = index + 1;
        // Never strip options such as restrict or no-port-forwarding.
        let (entry, comment) = parse_entry(line).with_context(|| {
            format!("expected a plain SSH public key and optional user on line {number}")
        })?;
        ensure!(
            comment.len() <= 128 && comment.chars().all(super::super::printable),
            "invalid SSH key comment on line {number}"
        );
        let identity = Entry {
            line: number,
            user: comment.to_owned(),
            algorithm: entry.algorithm(),
        };
        if let Some(first) = identities.insert(entry.fingerprint(), identity) {
            anyhow::bail!(
                "duplicate SSH public key on lines {} and {number}",
                first.line
            );
        }
        // v0 selects the frp SSH command protocol. The verified key's comment
        // determines the proxy owner, independently of the SSH login name.
        auth = auth.authorize("v0", entry);
    }
    ensure!(!identities.is_empty(), "empty SSH authorizedKeysFile");
    Ok((auth, identities))
}

impl Settings {
    pub(crate) fn validate(
        &self,
        auth: &rfrp_config::compat::AuthConfig<frp_auth::ServerSettings>,
    ) -> Result<()> {
        if self.bind_port != 0 && self.authorized().is_none() {
            ensure!(
                auth.method() == "token" && auth.has_startup_token(),
                "sshTunnelGateway requires sshTunnelGateway.authorizedKeysFile or a nonempty frp token for SSH password login"
            );
            // rfssh bounds the SSH password field independently of frp's
            // larger token files. Key-only gateways never send this token.
            ensure!(
                auth.token.len() <= 4096,
                "frp token exceeds the SSH password limit of 4096 bytes. Configure sshTunnelGateway.authorizedKeysFile or use a shorter token"
            );
        }
        Ok(())
    }

    pub(crate) fn summary(&self) -> Value {
        json!({"bindPort": self.bind_port, "authorizedKeys": self.authorized().is_some()})
    }

    pub(super) fn authorized(&self) -> Option<&Path> {
        (!self.authorized_keys_file.as_os_str().is_empty()).then_some(&self.authorized_keys_file)
    }

    fn path(&self) -> (&Path, bool) {
        if !self.private_key_file.as_os_str().is_empty() {
            (&self.private_key_file, false)
        } else if !self.auto_gen_private_key_path.as_os_str().is_empty() {
            (&self.auto_gen_private_key_path, true)
        } else {
            (Path::new(".autogen_ssh_key"), true)
        }
    }

    fn load(&self) -> Result<Option<KeyPair>> {
        if let Some(path) = self.authorized() {
            authorized(path)?;
        }
        let (path, auto) = self.path();
        if auto && !path.try_exists()? {
            return Ok(None);
        }
        host(path).map(Some)
    }

    pub(crate) fn verify_files(&self) -> Result<()> {
        if self.bind_port != 0 {
            self.load()?;
        }
        Ok(())
    }

    pub(super) fn host_key(&self) -> Result<KeyPair> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        let key = KeyPair::generate_ed25519()?;
        let encoded = key.to_openssh(None)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(self.path().0)
            .context("creating SSH host key")?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_password_limit_only_applies_to_token_logins() {
        let mut auth = rfrp_config::compat::AuthConfig::default();
        let mut settings = Settings {
            bind_port: 6022,
            ..Default::default()
        };
        assert!(settings.validate(&auth).is_err());
        auth.token = vec![b'x'; 4096];
        assert!(settings.validate(&auth).is_ok());
        auth.token.push(b'y');
        assert!(settings.validate(&auth).is_err());
        settings.authorized_keys_file = "authorized_keys".into();
        assert!(settings.validate(&auth).is_ok());
    }
}
