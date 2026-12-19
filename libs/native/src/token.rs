//! Native connection secrets. Only the CLI persists a key, never TLS material.
use crate::config::{invalid, Field, Hint};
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

pub const MAX_KEY_BYTES: usize = 512;

/// SCRAM authenticates the exact string. Never decode or normalize a supplied key.
pub fn validate(value: &str) -> Result<()> {
    ensure!(value.len() <= MAX_KEY_BYTES && value.chars().count() >= 16,
        Hint("Connection Key requires at least 16 characters and at most 512 bytes. Generate one with openssl rand -base64 32"));
    ensure!(
        value.trim() == value && !value.chars().any(char::is_control),
        Hint("Connection Key cannot contain control characters or start or end with whitespace")
    );
    let bytes = value.as_bytes();
    let repeated = (1..=bytes.len() / 2)
        .any(|n| bytes.len().is_multiple_of(n) && bytes[n..] == bytes[..bytes.len() - n]);
    ensure!(!repeated && !value.chars().all(char::is_numeric),
        Hint("Connection Key cannot be all digits or a repeated pattern. Generate one with openssl rand -base64 32"));
    Ok(())
}

mod accounts;
pub(crate) use accounts::Account;
pub(crate) type Ports = [u16];

// An explicitly null selector must never select global access implicitly.
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
    #[serde(default, deserialize_with = "accounts::named_users")]
    users: std::collections::BTreeMap<String, Account>,
    pub(crate) oidc: Option<crate::oidc::Settings>,
    #[serde(skip)]
    pub(crate) exec: rfrp_config::compat::ExecPolicy,
    #[serde(flatten)]
    root: Account,
    #[serde(skip)]
    loaded_file: Option<PathBuf>,
    #[serde(skip)]
    pub(crate) warnings: Vec<(String, String)>,
}

impl Auth {
    pub fn method(&self) -> &str {
        if self.root.declared() {
            self.root.method()
        } else {
            "users"
        }
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub(crate) fn is_oidc(&self) -> bool {
        self.root.method() == "oidc"
    }

    pub(crate) fn method_field(&self, method: &str) -> String {
        if self.root.method() == method {
            return "auth.method".into();
        }
        self.users.iter().find(|(name, a)| {
            crate::scram::valid_name(name) && a.method() == method
        }).map_or_else(|| "auth.oidc".into(), |(name, _)| format!("auth.users.{name}.method"))
    }

    pub fn has_users(&self) -> bool {
        !self.users.is_empty()
    }

    pub(crate) fn check_startup(&self) -> Result<()> {
        if !self.root.declared() && !self.has_users() {
            return Err(invalid("auth", "configure credentials for global access or add a named [auth.users.NAME] account. To intentionally refuse all logins, set enabled = false in [auth]"));
        }
        Ok(())
    }

    pub fn has_oidc(&self) -> bool {
        self.oidc.is_some() || self.is_oidc() || self.users.values().any(|a| a.method() == "oidc")
    }

    pub fn has_mtls(&self) -> bool {
        self.root.method() == "mtls" || self.users.values().any(|a| a.method() == "mtls")
    }

    pub fn uses_helper(&self) -> bool {
        self.root.command() || self.users.values().any(Account::command)
    }

    pub(crate) fn accounts(&self) -> impl Iterator<Item = (Option<&str>, &Account)> {
        self.root
            .declared()
            .then_some((None, &self.root))
            .into_iter()
            .chain(
                self.users
                    .iter()
                    .map(|(id, account)| (Some(id.as_str()), account)),
            )
    }

    pub(crate) fn reads_token_file(&self) -> bool {
        self.loaded_file.is_some()
    }

    #[cfg(feature = "identity-cli")]
    pub(crate) fn certificate_grant(mut self, path: &Path) -> Result<(String, [u8; 32], Vec<u16>)> {
        ensure!(
            self.name.is_none()
                && !self.root.declared()
                && self.root.inherits()
                && self.oidc.is_none()
                && self.users.len() == 1,
            "expected one named mTLS account with explicit allow_ports"
        );
        let (name, mut user) = self.users.pop_first().unwrap();
        ensure!(
            crate::scram::valid_name(&name)
                && user.method() == "mtls"
                && user.enabled()
                && !user.inherits()
                && !user.has_delivery(),
            "supply one active mTLS account with explicit allow_ports and no pending renewal"
        );
        user.prepare("auth.users", path, self.exec, true)?;
        let ports = user.gateway_ports(&[])?;
        Ok((
            name,
            user.fingerprint()
                .context("missing certificate fingerprint")?,
            ports.to_vec(),
        ))
    }

    pub(crate) fn session_secret(&self) -> Result<Zeroizing<String>> {
        match &self.loaded_file {
            Some(path) => read_token(path),
            None => Ok(Zeroizing::new(self.root.secret().to_owned())),
        }
    }

    pub(crate) fn client_certificate(&self, config: &Path) -> Result<(PathBuf, PathBuf)> {
        self.root.client_certificate(config)
    }

    pub(crate) fn check_client_reload(&self, mut candidate: Self, path: &Path) -> Result<()> {
        use crate::config::reload::restart;
        if self.name != candidate.name { return Err(restart("auth.name")); }
        if self.root.method() != candidate.root.method() { return Err(restart("auth.method")); }
        if let Some(field) = self.root.changed_source(&candidate.root) {
            return Err(restart(field));
        }
        candidate.exec = self.exec;
        candidate.load(path, None)?;
        candidate.check_config(path)?;
        self.reuse_helper(&mut candidate)?;
        if let Some(field) = self.gateway_change(&candidate) { return Err(restart(field)); }
        if *self != candidate {
            return Err(restart(match candidate.root.token_source() {
                Some(key) => format!("auth.{key}"),
                None => "auth".into(),
            }));
        }
        Ok(())
    }

    // Never execute a candidate command during a preview or a hot reload.
    pub(crate) fn reuse_helper(&self, candidate: &mut Self) -> Result<()> {
        candidate.root.reuse_command(Some(&self.root))
            .map_err(|_| crate::config::reload::restart("auth.token_command"))?;
        for (id, account) in &mut candidate.users {
            account.reuse_command(self.users.get(id))
                .map_err(|_| crate::config::reload::restart(format!("auth.users.{id}.token_command")))?;
        }
        candidate.check_unique()
    }

    pub(crate) fn discard_secrets(&mut self) {
        self.root.discard();
        for account in self.users.values_mut() {
            account.discard();
        }
    }

    pub(crate) fn gateway_change(&self, other: &Self) -> Option<&'static str> {
        if self.exec != other.exec { return Some("auth.token_command"); }
        match (&self.oidc, &other.oidc) {
            (Some(old), Some(new)) if old != new => Some(old.changed_field(new)),
            (None, Some(_)) | (Some(_), None) => Some("auth.oidc"),
            _ => None,
        }
    }

    pub async fn load_startup_token(&mut self) -> Result<()> {
        self.load_startup_token_until(std::future::pending()).await
    }

    pub async fn load_startup_token_until(
        &mut self,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        let mut stop = std::pin::pin!(stop);
        self.root
            .resolve_command(self.exec, stop.as_mut())
            .await
            .context(Field("auth.token_command".into()))?;
        for (name, account) in &mut self.users {
            if account.command() {
                account
                    .resolve_command(self.exec, stop.as_mut())
                    .await
                    .with_context(|| Field(format!("auth.users.{name}.token_command")))?;
            }
        }
        self.check_unique()
    }

    pub(crate) fn check_deliveries(&self, ca: Option<&Path>) -> Result<()> {
        for (name, account) in self.accounts() {
            if account.enabled() {
                account.check_delivery(name, ca).with_context(|| {
                    Field(name.map_or_else(|| "auth".to_owned(), |id| format!("auth.users.{id}")))
                })?;
            }
        }
        Ok(())
    }

    fn check_unique(&self) -> Result<()> {
        let mut keys = std::collections::HashSet::new();
        let mut certs = std::collections::HashSet::new();
        let mut subjects = std::collections::HashSet::new();
        for (name, a) in self.accounts() {
            if !a.enabled() {
                continue;
            }
            let field = match a.method() {
                "token" if !a.secret().is_empty() && !keys.insert(a.secret()) => a.token_source(),
                "mtls" if a.fingerprint().is_some_and(|v| !certs.insert(v)) => a.certificate_source(),
                "mtls" if a.delivery().is_some_and(|(old, _)| !certs.insert(old)) => Some("previous_fingerprint"),
                "oidc" if a.subject().is_some_and(|v| !subjects.insert(v)) => Some("subject"),
                _ => None,
            };
            if let Some(field) = field {
                let path = name
                    .map(|n| format!("auth.users.{n}"))
                    .unwrap_or_else(|| "auth".into());
                return Err(invalid(format!("{path}.{field}"),
                    "duplicate credential. Give each account its own Token, certificate or OIDC subject"));
            }
        }
        Ok(())
    }

    pub(crate) fn load(&mut self, path: &Path, reserved: Option<&[u16]>) -> Result<()> {
        if let Some(name) = &self.name {
            if reserved.is_some() {
                return Err(invalid("auth.name", "auth.name is client-only. Define a named account under [auth.users.NAME] on the gateway"));
            }
            if !crate::scram::valid_name(name) {
                return Err(invalid("auth.name", "use 1–64 ASCII letters, digits, '.', '_' or '-'. Omit auth.name to request global access"));
            }
        }
        if reserved.is_none() && !self.users.is_empty() {
            return Err(invalid("auth.users", "[auth.users] belongs on the gateway. Select a client account with auth.name"));
        }
        if let Some(oidc) = &mut self.oidc {
            if reserved.is_none() && self.root.method() != "oidc" {
                return Err(invalid("auth.oidc", "client [auth.oidc] requires method = 'oidc' under [auth]. Remove [auth.oidc] for Token or mTLS"));
            }
            oidc.prepare(path, reserved.is_some(), self.exec)?;
        } else if self.has_oidc() {
            return Err(invalid(self.method_field("oidc"), if reserved.is_some() {
                "set [auth.oidc] with issuer and audience on the gateway"
            } else {
                "set [auth.oidc] with token_file, token_command or client credentials on the client"
            }));
        }
        if let Some(reserved) = reserved {
            let global = self.root.gateway_ports(reserved)?;
            if self.root.declared() {
                self.root.prepare("auth", path, self.exec, true)?;
            }
            for (name, account) in &mut self.users {
                if !crate::scram::valid_name(name) {
                    return Err(anyhow::anyhow!(
                        "usernames require 1–64 ASCII letters, digits, '.', '_' or '-'"
                    )
                    .context(Field("auth.users".into())));
                }
                let prefix = format!("auth.users.{name}");
                account.prepare(&prefix, path, self.exec, true)?;
                let field = format!("{prefix}.allow_ports");
                if let Some(message) = account
                    .limit_ports(&global, reserved)
                    .with_context(|| Field(field.clone()))?
                {
                    if self.warnings.len() < 32 {
                        self.warnings.push((field, message));
                    } else if self.warnings.len() == 32 {
                        self.warnings.push(("auth.users".to_owned(), "additional port warnings omitted. Check each user's allow_ports against auth.allow_ports".to_owned()));
                    }
                }
            }
        } else {
            self.root.prepare("auth", path, self.exec, false)?;
            self.loaded_file = self.root.file(path);
            // A file-backed credential is pinned by the live channel. Reconnects
            // re-read it. A changed value at the same path is not a config edit.
            if self.loaded_file.is_some() {
                self.root.discard();
            }
        }
        self.check_unique()
    }

    pub(crate) fn policy(&self) -> Result<Arc<Ports>> {
        Ok(self.root.ports())
    }

    pub(crate) fn check_config(&self, path: &Path) -> Result<()> {
        if self.root.inline() || self.users.values().any(Account::inline) {
            check_secret_file(path, &file_metadata(path)?)?;
        }
        Ok(())
    }

    pub(crate) fn warnings(&self) -> &[(String, String)] {
        &self.warnings
    }

    #[cfg(unix)]
    pub fn warn_permissions(&self, config: &Path) {
        use std::os::unix::fs::MetadataExt;
        let mut checked = std::collections::HashSet::new();
        for account in std::iter::once(&self.root).chain(self.users.values()) {
            let Some(path) = account
                .file(config)
                .or_else(|| account.inline().then(|| config.to_owned()))
            else {
                continue;
            };
            if checked.insert(path.clone())
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.mode() & 0o026 != 0)
            {
                eprintln!("Warning: {path:?} contains a Connection Key and allows public reads or shared writes. Restrict access to the service user or a trusted group.");
            }
        }
        if !checked.contains(config)
            && std::fs::symlink_metadata(config).is_ok_and(|m| m.mode() & 0o022 != 0)
        {
            eprintln!("Warning: {config:?} permits shared writes. Other users may alter the configuration.");
        }
    }
}

pub(crate) fn port_ranges(ports: &[u16]) -> Vec<String> {
    let mut ranges = Vec::new();
    let mut iter = ports.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while end < u16::MAX && iter.peek() == Some(&(end + 1)) {
            end = iter.next().unwrap();
        }
        ranges.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    ranges
}

fn key_path(config: &Path, file: &Path) -> PathBuf {
    config.parent().unwrap_or(Path::new(".")).join(file)
}

fn read_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    read_secret(path, "Connection Key")
}

fn read_token(path: &Path) -> Result<Zeroizing<String>> {
    let data = read_key(path)?;
    let value = std::str::from_utf8(&data)
        .context(Hint("token_file must contain a UTF-8 key on one line"))?
        .trim_end_matches(['\r', '\n']);
    validate(value)?;
    Ok(Zeroizing::new(value.to_owned()))
}

pub(crate) fn read_secret(path: &Path, label: &str) -> Result<Zeroizing<Vec<u8>>> {
    use std::io::Read;
    const LIMIT: u64 = MAX_KEY_BYTES as u64 + 2; // optional CRLF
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
    let file = options
        .open(path)
        .map_err(|err| rfrp_config::discovery::read_error(path, err))?;
    check_secret_file(path, &file.metadata()?)?;
    let mut data = Zeroizing::new(Vec::new());
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= LIMIT,
        "{label} file exceeds 512 bytes plus an optional line ending"
    );
    Ok(data)
}

fn file_metadata(path: &Path) -> Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path).map_err(|err| rfrp_config::discovery::read_error(path, err))
}

fn check_secret_file(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    ensure!(
        meta.is_file(),
        "expected a regular credential file at {path:?}"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "secret reparse point rejected"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_ports_intersect_and_never_create_an_implicit_admin() -> Result<()> {
        let mut auth: Auth = toml::from_str(&format!(
            r#"
            allow_ports = ["6000-9000"]
            [users.office]
            token = "{}"
            allow_ports = ["5000-6001", "6001", "8000"]
            [users.home]
            token = "{}"
            [users.empty]
            token = "{}"
            allow_ports = ["1-100"]
            [users.private]
            token = "{}"
            allow_ports = []
        "#,
            *generate()?,
            *generate()?,
            *generate()?,
            *generate()?
        ))?;
        auth.load(Path::new("rfrps.toml"), Some(&[7443, 7500]))?;
        assert!(auth.accounts().all(|(id, _)| id.is_some()));
        assert_eq!(
            port_ranges(&auth.users["office"].ports()),
            ["6000-6001", "8000"]
        );
        assert_eq!(
            port_ranges(&auth.users["home"].ports()),
            ["6000-7442", "7444-7499", "7501-9000"]
        );
        assert!(Arc::ptr_eq(&auth.users["home"].ports(), &auth.policy()?));
        assert!(auth.users["empty"].ports().is_empty() && auth.users["private"].ports().is_empty());
        assert_eq!(auth.warnings().len(), 2);
        assert!(auth.warnings()[1].1.contains("5000-5999"));
        Ok(())
    }

    #[test]
    fn invalid_or_ambiguous_account_fields_are_rejected() -> Result<()> {
        let key = generate()?;
        for input in [
            r#"{"name":null}"#,
            r#"{"users":{"office":{},"office":{}}}"#,
            r#"{"users":{"office":{"allow_ports":null}}}"#,
            r#"{"users":{"office":{"allow_port":[]}}}"#,
            r#"{"allow_port":[]}"#,
        ] {
            assert!(serde_json::from_str::<Auth>(input).is_err(), "{input}");
        }
        for fields in [
            "method='mtls'\nkey_file='client.key'\nenabled=false".to_owned(),
            "method='bad'\nenabled=false".to_owned(),
            "allow_ports=['0']\nenabled=false".to_owned(),
            "allow_ports=['7000-6000']\nenabled=false".to_owned(),
            format!("token='{}'", *key),
        ] {
            let mut config: Auth =
                toml::from_str(&format!("token='{}'\n[users.lab]\n{fields}", *key))?;
            assert!(config
                .load(Path::new("gateway.toml"), Some(&[7443, 7500]))
                .is_err());
        }
        let mut none: Auth = toml::from_str("allow_ports=[]")?;
        none.load(Path::new("gateway.toml"), Some(&[7443, 7500]))?;
        assert!(none.check_startup().is_err());
        assert_eq!(none.accounts().count(), 0);
        Ok(())
    }

    #[test]
    fn client_selector_is_independent_of_instance_and_cannot_be_empty() -> Result<()> {
        let key = generate()?;
        let make = |name: &str| {
            crate::config::ClientConfig::parse(
                Path::new("agent.toml"),
                &format!(
                    "server='localhost:7443'\nclient_id='office'\n[auth]\ntoken='{}'\n{name}",
                    *key
                ),
            )
        };
        assert_eq!(make("")?.auth.unwrap().name(), None);
        assert_eq!(make("name='home'")?.auth.unwrap().name(), Some("home"));
        for name in ["name=''", "name=' '", "name='user:other'"] {
            assert!(make(name).is_err());
        }
        Ok(())
    }

    #[test]
    fn anonymous_instance_label_is_stable_for_client_reloads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agent.toml");
        for selection in ["", "name='office'"] {
            let input = format!(
                "server='localhost:7443'\nlocal_reload=true\n[auth]\ntoken='{}'\n{selection}",
                *generate()?
            );
            std::fs::write(&path, &input)?;
            let cfg = crate::config::ClientConfig::load(&path)?;
            let id = cfg.client_id.as_deref().unwrap();
            assert!(id.starts_with("client-") && crate::scram::valid_name(id));
            let canonical = path.canonicalize()?;
            cfg.target_changes(&path, &canonical, &[], None)?;
            std::fs::write(&path, format!("client_id='another'\n{input}"))?;
            assert!(cfg.target_changes(&path, &canonical, &[], None).is_err());
        }
        Ok(())
    }

    #[test]
    fn fingerprints_accept_openssl_and_canonical_hex_only() -> Result<()> {
        let value = [0xae; 32];
        assert_eq!(accounts::fingerprint(&"ae".repeat(32))?, value);
        assert_eq!(accounts::fingerprint(&["AE"; 32].join(":"))?, value);
        for input in [
            "AE:".repeat(32),
            "AE".repeat(31),
            "xy".repeat(32),
            format!("SHA256:{}", "AE".repeat(32)),
            ["AE"; 32].join("-"),
        ] {
            assert!(accounts::fingerprint(&input).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn readable_mounts_are_accepted_without_changing_permissions() {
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
                std::fs::write(
                    &config,
                    format!("{role}\n[auth]\nmethod = 'token'\n{field}\n"),
                )
                .unwrap();
                let load = || {
                    if client {
                        ClientConfig::load(&config).map(|_| ())
                    } else {
                        ServerConfig::load(&config).map(|_| ())
                    }
                };
                for mode in [
                    0o400, 0o440, 0o444, 0o600, 0o640, 0o644, 0o660, 0o602, 0o777,
                ] {
                    std::fs::set_permissions(secret, std::fs::Permissions::from_mode(mode))
                        .unwrap();
                    load().unwrap();
                    assert_eq!(
                        std::fs::metadata(secret).unwrap().permissions().mode() & 0o777,
                        mode
                    );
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
        std::fs::write(&key, [b'a'; MAX_KEY_BYTES + 3]).unwrap();
        assert!(read_key(&key).is_err());
    }

    #[test]
    fn overlapping_ranges_do_not_duplicate_candidates_or_include_reserved_ports() {
        let mut auth: Auth = serde_json::from_value(serde_json::json!({
            "method":"token", "token":generate().unwrap().as_str(),
            "allow_ports":["65534-65535", "65535", "1-3", "3-5", "2", "4"]
        }))
        .unwrap();
        auth.load(Path::new("gateway.toml"), Some(&[2, 65534]))
            .unwrap();
        assert_eq!(&*auth.policy().unwrap(), &[1, 3, 4, 5, 65535]);
    }

    #[test]
    fn accepts_standard_base64_and_custom_passphrases_verbatim() {
        for key in [
            "Hc/rlhU4rN+Uqvxvaz9XrFp1+wjBeo269bx1Xdf9q2g=",
            "lan gateway 26$dev",
            "abcdefghijklmnop",
        ] {
            validate(key).unwrap();
        }
        for key in [
            "12345678901234567890",
            "secret12secret12",
            "trailing spaces! ",
            "foo\nbar long enough",
            &"aB3!".repeat(129),
        ] {
            assert!(validate(key).is_err());
        }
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
