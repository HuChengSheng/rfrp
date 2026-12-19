use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use russh::keys::{
    self,
    ssh_key::{private::Ed25519Keypair, LineEnding},
    HashAlg, PrivateKey, PublicKey,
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

pub(super) fn public_identity(key: &PublicKey) -> Value {
    json!({"algorithm": key.algorithm().as_str(), "fingerprint": key.fingerprint(HashAlg::Sha256).to_string()})
}

// Normalize only the two separators. The complete trailing comment is the
// assigned identity. Never skip an options field to find a key further in.
fn parse_entry(line: &str) -> Result<(PublicKey, &str)> {
    let separator = [' ', '\t'];
    let (algorithm, rest) = line.split_once(separator).context("missing SSH key data")?;
    let rest = rest.trim_start_matches(separator);
    let (encoded, comment) = rest.split_once(separator).unwrap_or((rest, ""));
    let entry = PublicKey::from_openssh(&format!("{algorithm} {encoded}"))
        .map_err(|_| anyhow::anyhow!("invalid SSH public key"))?;
    Ok((entry, comment.trim()))
}

pub(super) fn single_key(path: &Path) -> Result<PublicKey> {
    let contents = read(path, 16 * 1024)?;
    let mut lines = contents.lines().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('#'));
    let line = lines.next().context("missing public key")?;
    ensure!(lines.next().is_none(), "expected exactly one plain OpenSSH public key");
    Ok(parse_entry(line)?.0)
}

pub(super) fn host(path:&Path) -> Result<PrivateKey> {
    let text = read(path, 128 * 1024).context("reading SSH host key")?;
    keys::decode_secret_key(&text, None).context("invalid or encrypted SSH host key")
}

pub(super) fn authorized(path: &Path, offered: Option<&PublicKey>) -> Result<Option<String>> {
    let contents = read(path, 1024 * 1024).context("reading SSH authorizedKeysFile")?;
    let mut user = None;
    let mut identities = HashMap::new();
    for (index, raw) in contents.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = index + 1;
        // Never strip options such as restrict or no-port-forwarding.
        let (entry, comment) = parse_entry(line)
            .with_context(|| format!("expected a plain SSH public key and optional user on line {number}"))?;
        // Compare decoded keys, independent of spacing and the identity in
        // the comment. Validate the whole file even when no key was offered.
        if let Some(first) = identities.insert(entry.key_data().clone(), number) {
            anyhow::bail!("duplicate SSH public key on lines {first} and {number}");
        }
        ensure!(
            comment.len() <= 128 && comment.chars().all(super::super::printable),
            "invalid SSH key comment on line {number}"
        );
        if offered.is_some_and(|key| entry.key_data() == key.key_data()) {
            user = Some(comment.to_owned());
        }
    }
    ensure!(!identities.is_empty(), "empty SSH authorizedKeysFile");
    Ok(user)
}

impl Settings {
    pub(crate) fn validate(
        &self,
        auth: &rfrp_config::compat::AuthConfig<frp_auth::ServerSettings>,
    ) -> Result<()> {
        if self.bind_port != 0 && self.authorized().is_none() {
            ensure!(
                auth.method() == "token" && auth.has_startup_token(),
                "sshTunnelGateway requires authorizedKeysFile or a nonempty token"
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

    fn load(&self) -> Result<Option<PrivateKey>> {
        if let Some(path) = self.authorized() {
            authorized(path, None)?;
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

    pub(super) fn host_key(&self) -> Result<PrivateKey> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        let mut seed = Zeroizing::new([0; 32]);
        OsRng.try_fill_bytes(seed.as_mut())?;
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
        let encoded = key.to_openssh(LineEnding::LF)?;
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
