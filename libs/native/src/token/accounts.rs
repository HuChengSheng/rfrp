//! One credential parser for global access, named accounts and client credentials.
use super::*;
use crate::config::credential_path;
use rfrp_config::compat::{AuthorizedExec, ExecPolicy, ExecSource};
use std::collections::BTreeMap;

// JSON maps can repeat a username even though TOML tables cannot.
pub(super) fn named_users<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Account>, D::Error> {
    struct Users;
    impl<'de> serde::de::Visitor<'de> for Users {
        type Value = BTreeMap<String, Account>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of unique user names")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            use serde::de::Error;
            let mut users = BTreeMap::new();
            while let Some((name, account)) = map.next_entry()? {
                if users.len() == 1024 {
                    return Err(Error::custom("at most 1024 named accounts"));
                }
                if users.insert(name, account).is_some() {
                    return Err(Error::custom("duplicate account under auth.users"));
                }
            }
            Ok(users)
        }
    }
    d.deserialize_map(Users)
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    #[serde(default, deserialize_with = "present")]
    method: Option<String>,
    #[serde(default, deserialize_with = "present")]
    enabled: Option<bool>,
    token: Option<String>,
    token_file: Option<PathBuf>,
    token_env: Option<String>,
    token_command: Option<Vec<String>>,
    subject: Option<String>,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    fingerprint: Option<String>,
    previous_fingerprint: Option<String>,
    previous_der: Option<String>,
    renewal_der: Option<String>,
    #[serde(default, deserialize_with = "present")]
    allow_ports: Option<Vec<String>>,
    #[serde(skip)]
    digest: Option<[u8; 32]>,
    #[serde(skip)]
    policy: Arc<Ports>,
    #[serde(skip)]
    declared: bool,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}

pub(crate) fn fingerprint(value: &str) -> Result<[u8; 32]> {
    let valid =
        value.len() == 64 || (value.len() == 95 && value.split(':').all(|pair| pair.len() == 2));
    let mut bytes = [0; 32];
    ensure!(valid && hex::decode_to_slice(value.replace(':', ""), &mut bytes).is_ok(),
        Hint("expected a SHA-256 client certificate fingerprint (64 hex digits, optionally separated in pairs by colons)"));
    Ok(bytes)
}

fn parse_ranges(items: &[String]) -> Result<Vec<u16>> {
    ensure!(items.len() <= 1024, Hint("too many port ranges. Merge adjacent ranges to use at most 1024 entries"));
    let mut ranges = Vec::with_capacity(items.len());
    for item in items {
        let (low, high) = item.split_once('-').unwrap_or((item, item));
        let (Ok(a), Ok(b)) = (low.parse::<u16>(), high.parse::<u16>()) else {
            anyhow::bail!(Hint("use port strings like '6000' or '6010-6020' within 1–65535"));
        };
        ensure!(
            a != 0 && a <= b,
            Hint("use an ascending port range within 1–65535")
        );
        ranges.push((a, b));
    }
    ranges.sort_unstable();
    let mut ports = Vec::new();
    let mut end = 0;
    for (a, b) in ranges {
        if b > end {
            ports.extend(a.max(end + 1)..=b);
            end = b;
        }
    }
    Ok(ports)
}

impl Account {
    pub(crate) fn method(&self) -> &str {
        self.method.as_deref().unwrap_or("token")
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub(crate) fn secret(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    pub(crate) fn fingerprint(&self) -> Option<[u8; 32]> {
        self.digest
    }

    pub(crate) fn delivery(&self) -> Option<([u8; 32], &str)> {
        Some((
            fingerprint(self.previous_fingerprint.as_ref()?).ok()?,
            self.renewal_der.as_deref()?,
        ))
    }

    pub(super) fn has_delivery(&self) -> bool {
        self.previous_fingerprint.is_some()
            || self.previous_der.is_some()
            || self.renewal_der.is_some()
    }

    pub(super) fn check_delivery(&self, name: Option<&str>, ca: Option<&Path>) -> Result<()> {
        if !self.has_delivery() {
            return Ok(());
        }
        let (old, next) = self
            .delivery()
            .context("provide previous_fingerprint, previous_der and renewal_der together")?;
        crate::renewal::check_delivery(
            self.previous_der
                .as_deref()
                .context("missing previous_der")?,
            &hex::encode(old),
            next,
            &hex::encode(self.digest.context("missing active certificate")?),
            name.context("renewal delivery requires a named account")?,
            ca.context("missing client CA")?,
        )
    }

    pub(crate) fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    pub(crate) fn ports(&self) -> Arc<Ports> {
        self.policy.clone()
    }

    pub(crate) fn inherits(&self) -> bool {
        self.allow_ports.is_none()
    }

    fn token_sources(&self) -> impl Iterator<Item = &'static str> {
        [
            ("token", self.token.is_some()),
            ("token_file", self.token_file.is_some()),
            ("token_env", self.token_env.is_some()),
            ("token_command", self.command()),
        ].into_iter().filter_map(|(field, present)| present.then_some(field))
    }

    pub(super) fn token_source(&self) -> Option<&'static str> {
        // File, environment and command sources populate token on resolution.
        self.token_sources().last()
    }

    pub(super) fn certificate_source(&self) -> Option<&'static str> {
        [
            ("cert_file", self.cert_file.is_some()),
            ("key_file", self.key_file.is_some()),
            ("fingerprint", self.fingerprint.is_some()),
            ("previous_fingerprint", self.previous_fingerprint.is_some()),
            ("previous_der", self.previous_der.is_some()),
            ("renewal_der", self.renewal_der.is_some()),
        ].into_iter().find_map(|(field, present)| present.then_some(field))
    }

    pub(super) fn declared(&self) -> bool {
        self.declared
            || self.enabled.is_some()
            || self.method.is_some()
            || self.token_source().is_some()
            || self.certificate_source().is_some()
            || self.subject.is_some()
    }

    pub(super) fn changed_source(&self, other: &Self) -> Option<&'static str> {
        [
            ("auth.token_env", self.token_env != other.token_env),
            ("auth.token_command", self.token_command != other.token_command),
            ("auth.token_file", self.token_file != other.token_file),
            ("auth.cert_file", self.cert_file != other.cert_file),
            ("auth.key_file", self.key_file != other.key_file),
        ].into_iter().find_map(|(field, changed)| changed.then_some(field))
    }

    pub(super) fn command(&self) -> bool {
        self.token_command.is_some()
    }

    pub(super) fn inline(&self) -> bool {
        self.token.is_some()
            && self.token_file.is_none()
            && self.token_env.is_none()
            && !self.command()
    }

    pub(super) fn file(&self, path: &Path) -> Option<PathBuf> {
        self.token_file.as_ref().map(|name| key_path(path, name))
    }

    pub(super) fn discard(&mut self) {
        // Command values are pinned at startup for comparisons during preview.
        if !self.command() {
            self.token.zeroize();
            self.token = None;
        }
    }

    pub(super) fn gateway_ports(&mut self, reserved: &[u16]) -> Result<Arc<Ports>> {
        let mut ports = match &self.allow_ports {
            Some(items) => parse_ranges(items).context(Field("auth.allow_ports".into()))?,
            None => (1024..=65535).collect(),
        };
        ports.retain(|p| !reserved.contains(p));
        self.policy = ports.into();
        Ok(self.ports())
    }

    pub(super) fn limit_ports(
        &mut self,
        global: &Arc<Ports>,
        reserved: &[u16],
    ) -> Result<Option<String>> {
        let Some(items) = &self.allow_ports else {
            self.policy = global.clone();
            return Ok(None);
        };
        let mut ports = parse_ranges(items)?;
        let mut ignored = Vec::new();
        ports.retain(|p| {
            if reserved.contains(p) {
                return false;
            }
            if global.binary_search(p).is_ok() {
                return true;
            }
            ignored.push(*p);
            false
        });
        self.policy = if ports.as_slice() == &**global {
            global.clone()
        } else {
            ports.into()
        };
        Ok((!ignored.is_empty()).then(|| {
            format!(
                "outside auth.allow_ports, ignored {:?}. Effective public ports: {:?}",
                port_ranges(&ignored),
                port_ranges(&self.policy)
            )
        }))
    }

    pub(super) fn client_certificate(&self, config: &Path) -> Result<(PathBuf, PathBuf)> {
        if self.fingerprint.is_some() || self.has_delivery() {
            let field = if self.fingerprint.is_some() { "auth.fingerprint" }
                else if self.previous_fingerprint.is_some() { "auth.previous_fingerprint" }
                else if self.previous_der.is_some() { "auth.previous_der" }
                else { "auth.renewal_der" };
            return Err(invalid(field, "fingerprints and certificate delivery fields are gateway-only. Use both auth.cert_file and auth.key_file on the client"));
        }
        let resolve = |file: &Option<PathBuf>, name: &str| {
            file.as_ref()
                .context(Hint("mTLS requires both auth.cert_file and auth.key_file on the client"))
                .and_then(|p| credential_path(config, p))
                .with_context(|| Field(format!("auth.{name}")))
        };
        Ok((
            resolve(&self.cert_file, "cert_file")?,
            resolve(&self.key_file, "key_file")?,
        ))
    }

    fn helper(&self, exec: ExecPolicy) -> Result<AuthorizedExec> {
        ExecSource::from_argv(
            self.token_command
                .as_deref()
                .context("missing token_command")?,
        )?
        .authorize(exec)
    }

    pub(super) async fn resolve_command(
        &mut self,
        exec: ExecPolicy,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        if self.enabled() && self.command() {
            let bytes = Zeroizing::new(
                self.helper(exec)?
                    .read_until(stop)
                    .await
                    .context("read token_command")?,
            );
            let key =
                std::str::from_utf8(&bytes).context("token_command must output one UTF-8 key")?;
            validate(key).context("invalid token_command output")?;
            self.token = Some(key.to_owned());
        }
        Ok(())
    }

    pub(super) fn reuse_command(&mut self, current: Option<&Self>) -> Result<()> {
        if self.command() && self.enabled() {
            let old = current
                .filter(|a| a.enabled() && a.token_command == self.token_command)
                .context(
                    "restart to change token_command. Credential commands never run during reload",
                )?;
            ensure!(!old.secret().is_empty(), "restart to resolve token_command");
            self.token.clone_from(&old.token);
        }
        Ok(())
    }

    pub(super) fn prepare(
        &mut self,
        prefix: &str,
        path: &Path,
        exec: ExecPolicy,
        server: bool,
    ) -> Result<()> {
        self.declared = true;
        let at = |key: &str| Field(format!("{prefix}.{key}"));
        if !server && (self.enabled.is_some() || self.allow_ports.is_some()) {
            let key = if self.enabled.is_some() { "enabled" } else { "allow_ports" };
            return Err(invalid(at(key).0, "enabled and allow_ports are gateway settings. Remove this field from the client"));
        }
        if server && self.key_file.is_some() {
            return Err(invalid(at("key_file").0, "never deploy a client's private key on the gateway. Set only cert_file or fingerprint"));
        }
        if !matches!(self.method(), "token" | "mtls" | "oidc") {
            return Err(invalid(at("method").0, "use method = 'token', 'mtls' or 'oidc'"));
        }
        if !self.enabled() {
            self.token.zeroize();
            return Ok(());
        }
        match self.method() {
            "token" => {
                if let Some(field) = self.certificate_source().or(self.subject.as_ref().map(|_| "subject")) {
                    return Err(invalid(at(field).0, "token authentication accepts only a Token source. Use method = 'mtls' for certificates or 'oidc' for a subject"));
                }
                let Some(source) = self.token_source() else {
                    return Err(invalid(prefix, "set exactly one of token, token_file, token_env or token_command in this account"));
                };
                if let Some(conflict) = self.token_sources().nth(1) {
                    return Err(invalid(at(conflict).0, "set exactly one of token, token_file, token_env or token_command in this account"));
                }
                if let Some(var) = &self.token_env {
                    let key = crate::config::env::read(var)
                        .map_err(anyhow::Error::msg)
                        .context(at("token_env"))?;
                    self.token = Some(key);
                }
                if let Some(file) = self.file(path) {
                    self.token = Some(std::mem::take(
                        &mut *read_token(&file).context(at("token_file"))?,
                    ));
                }
                if self.command() {
                    self.helper(exec).context(at("token_command"))?;
                } else {
                    validate(self.secret()).context(at(source))?;
                }
            }
            "mtls" => {
                if let Some(field) = self.token_source().or(self.subject.as_ref().map(|_| "subject")) {
                    return Err(invalid(at(field).0, "mTLS cannot use a Token or OIDC subject. Remove the conflicting credential or change method"));
                }
                if server {
                    self.digest = Some(match (&self.cert_file, &self.fingerprint) {
                        (Some(file), None) => {
                            crate::tls::account_fingerprint(&credential_path(path, file).context(at("cert_file"))?)
                                .context(at("cert_file"))?
                        }
                        (None, Some(value)) => fingerprint(value).context(at("fingerprint"))?,
                        _ => {
                            let key = if self.fingerprint.is_some() { "fingerprint" } else { "method" };
                            return Err(invalid(at(key).0, "set exactly one of cert_file or fingerprint for this mTLS account"))
                        }
                    });
                } else {
                    self.client_certificate(path)?;
                }
            }
            "oidc" => {
                if let Some(field) = self.token_source().or(self.certificate_source()) {
                    return Err(invalid(at(field).0, "OIDC cannot be combined with Token or certificate credentials. Remove this field and configure [auth.oidc]"));
                }
                if server {
                    if !self
                        .subject
                        .as_ref()
                        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 512)
                    {
                        return Err(invalid(at("subject").0, "specify the exact OIDC subject for this account, using 1–512 bytes"));
                    }
                } else if self.subject.is_some() {
                    return Err(invalid(at("subject").0, "subject belongs on the gateway. Choose a named account on the client with auth.name"));
                }
            }
            _ => unreachable!("method checked before loading credentials"),
        }
        Ok(())
    }
}
