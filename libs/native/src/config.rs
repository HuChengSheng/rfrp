//! Configuration is local to each peer. Paths are relative to the TOML file.
use std::collections::HashSet;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use tokio_rustls::rustls::pki_types::ServerName;

pub use crate::codec::Compression;
pub(crate) mod env;
pub(crate) mod reload;
pub(crate) mod store;
pub use store::{StoreEdit, StoreEntry};
pub use crate::private::Path as AccessPath;
mod source;
mod ssh;
pub use ssh::{SshConfig, SshGrant};
use crate::scram::Verifier;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    #[default]
    Required,
    Off,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TlsFiles {
    pub(crate) mode: Option<String>,
    #[serde(default)] pub(crate) use_system_ca: bool,
    #[serde(default)] pub cert_file: PathBuf,
    #[serde(default)] pub key_file: PathBuf,
    #[serde(default)] pub ca_file: PathBuf,
}

impl TlsFiles {
    fn resolve(&mut self, file: &Path) -> Result<()> {
        if self.mode.is_some() || self.use_system_ca {
            return Err(invalid(if self.mode.is_some() { "tls.mode" } else { "tls.use_system_ca" },
                "standalone mTLS needs tls.cert_file, tls.key_file and tls.ca_file. Remove mode and use_system_ca or configure an account under [auth]"));
        }
        let parent = file.parent().unwrap_or_else(|| Path::new("."));
        for (field, path) in [("tls.cert_file", &mut self.cert_file),
                              ("tls.key_file", &mut self.key_file), ("tls.ca_file", &mut self.ca_file)] {
            if path.as_os_str().is_empty() {
                return Err(invalid(field, "set a nonempty PEM file path. Standalone mTLS requires cert_file, key_file and ca_file under [tls]"));
            }
            *path = parent.join(&*path);
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Tcp,
    Quic,
    #[serde(alias = "ws")]
    WebSocket,
    Wss,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Quic => "quic",
            Self::WebSocket => "websocket",
            Self::Wss => "wss",
        }
    }

    pub(crate) fn websocket(self) -> bool {
        matches!(self, Self::WebSocket | Self::Wss)
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(untagged, expecting = "an integer from 0 to 16, or \"auto\" on the client")]
pub enum PoolCount {
    Fixed(usize),
    Automatic(AutoPool),
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum AutoPool {
    #[serde(rename = "auto")]
    Auto,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Transport {
    pub(crate) udp: crate::codec::datagram::Settings,
    /// Only a client may set a default for the links it initiates.
    pub compression: Option<Compression>,
    pub encryption: Encryption,
    pub pool_count: Option<PoolCount>,
    multiplex: Option<bool>,
    pub protocol: Protocol,
    websocket_path: Option<String>,
    pub(crate) source_ip: Option<IpAddr>,
    pub(crate) dial_timeout_ms: Option<u64>,
    #[serde(deserialize_with = "env::optional")]
    pub(crate) dns_server: Option<String>,
    pub(crate) proxy_from_env: Option<bool>,
    #[serde(deserialize_with = "crate::dial::proxies")]
    pub(crate) proxy: Vec<crate::dial::Proxy>,
}

pub(crate) const MAX_POOL_COUNT: usize = 16;

impl Transport {
    pub(crate) fn path(&self) -> &str {
        self.websocket_path.as_deref().unwrap_or("/rfrp")
    }

    pub(crate) fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.dial_timeout_ms.unwrap_or(10_000))
    }

    fn validate_dial(&self, client: bool) -> Result<()> {
        if !client && matches!(self.pool_count, Some(PoolCount::Automatic(_))) {
            return Err(invalid("transport.pool_count", "set the gateway ceiling to an integer from 0 to 16. Only clients accept auto"));
        }
        for (present, key) in [
            (self.source_ip.is_some(), "source_ip"),
            (self.dial_timeout_ms.is_some(), "dial_timeout_ms"),
            (self.dns_server.is_some(), "dns_server"),
            (self.proxy_from_env.is_some(), "proxy_from_env"),
            (!self.proxy.is_empty(), "proxy"),
        ] {
            if !client && present {
                return Err(invalid(format!("transport.{key}"), "set this outbound option only in rfrpc.toml"));
            }
        }
        if self.dial_timeout_ms.is_some_and(|v| !(100..=120_000).contains(&v)) {
            return Err(invalid("transport.dial_timeout_ms", "choose a dial timeout from 100 to 120000 milliseconds"));
        }
        if self.source_ip.is_some_and(|ip| ip.is_unspecified() || ip.is_multicast()) {
            return Err(invalid("transport.source_ip", "use a unicast IP assigned to this host or omit source_ip"));
        }
        if let Some(raw) = &self.dns_server {
            crate::dial::dns_endpoint(raw)?;
        }
        if self.protocol == Protocol::Quic && !self.proxy.is_empty() {
            return Err(invalid("transport.proxy", "HTTP CONNECT and SOCKS5 carry TCP streams. Use tcp, websocket or wss, or remove the proxy for QUIC"));
        }
        Ok(())
    }

    /// Gateways accept both transports by default. Clients opt in so a
    /// legacy connection never sees an unsupported login field.
    pub fn allows_multiplex(&self) -> bool {
        self.encryption == Encryption::Required && self.multiplex.unwrap_or(true)
    }

    pub(crate) fn multiplex(&self) -> bool {
        self.protocol == Protocol::Quic || self.multiplex.unwrap_or(false)
    }

    pub fn pool_limit(&self) -> usize {
        self.fixed_pool().unwrap_or(4)
    }

    fn fixed_pool(&self) -> Option<usize> {
        match self.pool_count {
            Some(PoolCount::Fixed(n)) => Some(n),
            _ => None,
        }
    }

    fn validate(&mut self, tls: &mut Option<TlsFiles>, config: &Path, auth: Option<(&crate::token::Auth, bool)>) -> Result<()> {
        self.udp.validate()?;
        if let Some((account, server)) = auth.filter(|(a, _)| a.has_oidc()) {
            if self.encryption != Encryption::Required {
                return Err(invalid("transport.encryption", "OIDC requires TLS 1.3. Remove encryption = 'off' or set it to 'required'"));
            }
            if tls.is_none() {
                return Err(invalid(account.method_field("oidc"), if server {
                    "OIDC requires [tls] on the gateway. Set cert_file and key_file to the gateway certificate and private key"
                } else {
                    "OIDC requires [tls] to verify the gateway. Set ca_file or use_system_ca = true on the client"
                }));
            }
            if self.multiplex == Some(false) {
                return Err(invalid("transport.multiplex", "OIDC requires a single authenticated tunnel. Remove multiplex = false"));
            }
            self.multiplex = Some(true);
        }
        if self.protocol.websocket() && self.encryption == Encryption::Off {
            return Err(invalid("transport.encryption", "native WebSocket requires TLS 1.3. Remove encryption = 'off' or use protocol = 'tcp' with separate SCRAM credentials"));
        }
        if let Some(path) = &self.websocket_path {
            if !self.protocol.websocket() || !path.starts_with('/') || path.len() > 512
                || path.contains("//") || path.split('/').any(|part| matches!(part, "." | ".."))
                || !path.bytes().all(|c| c.is_ascii_alphanumeric() || b"/-._~".contains(&c)) {
                return Err(invalid("transport.websocket_path", "for websocket or wss use a literal path such as /rfrp without a query, fragment or dot segments"));
            }
        }
        if self.protocol == Protocol::Quic {
            if self.encryption != Encryption::Required {
                return Err(invalid("transport.encryption", "QUIC requires TLS 1.3. Remove encryption = 'off' or use protocol = 'tcp' for plaintext SCRAM"));
            }
            if self.multiplex == Some(false) {
                return Err(invalid("transport.multiplex", "QUIC provides independent streams. Remove multiplex = false or use protocol = 'tcp'"));
            }
        }
        if self.multiplex() && self.encryption == Encryption::Off {
            return Err(invalid("transport.multiplex", "multiplexing requires an authenticated TLS 1.3 tunnel. Enable encryption or set multiplex = false for separate SCRAM connections"));
        }
        if self.fixed_pool().unwrap_or_default() > MAX_POOL_COUNT {
            return Err(invalid("transport.pool_count", "choose an integer from 0 to 16 for the standby connection count"));
        }
        if let Some((account, server)) = auth {
            if self.encryption != Encryption::Required {
                return Err(invalid("transport.encryption", "[auth] requires TLS 1.3. Remove encryption or set it to 'required'. For intentional plaintext, replace [auth] with separate SCRAM credentials on both peers"));
            }
            if account.has_mtls() && tls.is_none() {
                return Err(invalid(account.method_field("mtls"), if server {
                    "mTLS accounts require [tls] on the gateway. Set cert_file and key_file for the gateway and ca_file for the trusted client CA"
                } else {
                    "mTLS requires [tls] with ca_file or use_system_ca = true to verify the gateway. Put the client cert_file and key_file under [auth]"
                }));
            }
            if let Some(files) = tls {
                if files.mode.as_deref().is_some_and(|mode| mode != "file") {
                    return Err(invalid("tls.mode", "use mode = 'file' for configured certificates, or omit mode. Only Token authentication supports automatic TLS without [tls]"));
                }
                let cert = !files.cert_file.as_os_str().is_empty();
                let key = !files.key_file.as_os_str().is_empty();
                let ca = !files.ca_file.as_os_str().is_empty();
                if server {
                    if files.use_system_ca {
                        return Err(invalid("tls.use_system_ca", "use_system_ca is client-only. For mTLS accounts set tls.ca_file to the trusted client CA on the gateway"));
                    }
                    if !cert || !key {
                        return Err(invalid(if cert { "tls.key_file" } else { "tls.cert_file" },
                            "set both tls.cert_file and tls.key_file for the gateway certificate and private key"));
                    }
                    if account.has_mtls() && !ca {
                        return Err(invalid("tls.ca_file", "set tls.ca_file to the trusted client CA for mTLS accounts"));
                    }
                } else if cert || key {
                    return Err(invalid(if cert { "tls.cert_file" } else { "tls.key_file" },
                        "remove cert_file and key_file from [tls] on the client. For method = 'mtls', put the client certificate and key under [auth]"));
                } else if ca == files.use_system_ca {
                    return Err(invalid(if ca { "tls.use_system_ca" } else { "tls.ca_file" },
                        "set exactly one of tls.ca_file or tls.use_system_ca = true to verify the gateway"));
                }
                for p in [&mut files.cert_file, &mut files.key_file, &mut files.ca_file] {
                    if !p.as_os_str().is_empty() { *p = credential_path(config, p)?; }
                }
                if !server && account.method() == "mtls" {
                    let (cert, key) = account.client_certificate(config)?;
                    files.cert_file = cert;
                    files.key_file = key;
                }
            }
        } else {
            match (self.encryption, tls.as_mut()) {
                (Encryption::Required, Some(files)) => files.resolve(config)?,
                (Encryption::Off, None) => {}
                (Encryption::Required, None) => return Err(invalid("auth", "missing credentials. For automatic TLS set auth.method = 'token' and auth.token or auth.token_file. For standalone mutual TLS configure [tls]")),
                (Encryption::Off, Some(_)) => {
                    return Err(invalid("transport.encryption", "encryption = 'off' conflicts with [tls]. Keep TLS by removing encryption, or use separate SCRAM credentials on both peers without [tls]"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub name: String,
    pub fingerprint: Option<String>,
    pub previous_fingerprint: Option<String>,
    pub previous_der: Option<String>,
    pub renewal_der: Option<String>,
    verifier_file: Option<PathBuf>,
    #[serde(skip)]
    pub verifier: Option<Verifier>,
    pub ports: Vec<u16>,
    #[serde(skip)]
    pub(crate) token_ports: Option<std::sync::Arc<crate::token::Ports>>,
}

impl Grant {
    fn validate<'a>(&'a mut self, index: usize, path: &Path, encryption: Encryption, tls: Option<&TlsFiles>,
        names: &mut HashSet<&'a str>, certs: &mut HashSet<String>) -> Result<()> {
        let at = |field: &str| format!("grants[{index}].{field}");
        if self.name.starts_with("ssh:") {
            return Err(invalid(at("name"), "choose a grant name without the ssh: prefix reserved for SSH users"));
        }
        if !valid_name(&self.name) || !names.insert(&self.name) {
            return Err(invalid(at("name"), "invalid or duplicate grant name. Choose a unique name of 1–128 bytes without control characters"));
        }
        match (encryption, &mut self.fingerprint, &self.verifier_file) {
            (Encryption::Required, Some(fp), None) => {
                if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid(at("fingerprint"), "grant fingerprint must contain 64 SHA-256 hexadecimal digits without colons"));
                }
                fp.make_ascii_lowercase();
                if !certs.insert(fp.clone()) {
                    return Err(invalid(at("fingerprint"), "duplicate certificate fingerprint. Use a distinct device certificate for each grant"));
                }
            }
            (Encryption::Off, None, Some(file)) => {
                if !crate::scram::valid_name(&self.name) {
                    return Err(invalid(at("name"), "invalid SCRAM username in grant. Use 1–64 ASCII letters, digits, '.', '_' or '-'"));
                }
                self.verifier = Some(credential_path(path, file).and_then(|file| read_verifier(&file))
                    .with_context(|| Field(at("verifier_file")))?);
            }
            (Encryption::Required, _, verifier) => return Err(invalid(
                at(if verifier.is_some() { "verifier_file" } else { "fingerprint" }),
                "a TLS grant requires fingerprint. Remove verifier_file, which applies only to plaintext SCRAM")),
            (Encryption::Off, fp, _) => return Err(invalid(
                at(if fp.is_some() { "fingerprint" } else { "verifier_file" }),
                "a plaintext SCRAM grant requires verifier_file. Remove fingerprint or enable TLS on both peers")),
        }
        match (&mut self.previous_fingerprint, &self.previous_der, &self.renewal_der, &self.fingerprint) {
            (Some(prev), Some(previous), Some(encoded), Some(active)) => {
                prev.make_ascii_lowercase();
                if prev.len() != 64 || !prev.bytes().all(|b| b.is_ascii_hexdigit()) || !certs.insert(prev.clone()) {
                    return Err(invalid(at("previous_fingerprint"), "invalid or duplicate previous device fingerprint. Use the original certificate's 64-digit SHA-256 fingerprint"));
                }
                crate::renewal::check_delivery(previous, prev, encoded, active, &self.name,
                    &tls.context("renewal requires native TLS")?.ca_file)
                    .with_context(|| Field(at("renewal_der")))?;
            }
            (None, None, None, _) => {}
            _ => return Err(invalid(at(if self.previous_fingerprint.is_some() { "previous_fingerprint" }
                else if self.previous_der.is_some() { "previous_der" } else { "renewal_der" }),
                "certificate delivery requires previous_fingerprint, previous_der, renewal_der and native TLS")),
        }
        if self.ports.contains(&0) {
            return Err(invalid(at("ports"), "grant requires nonzero service ports. Set port = 0 only on a client service that requests automatic allocation"));
        }
        self.ports.sort_unstable();
        self.ports.dedup();
        Ok(())
    }

    pub(crate) fn shared(ports: std::sync::Arc<crate::token::Ports>) -> Self {
        Self { name: "shared".into(), fingerprint: None, previous_fingerprint: None,
            previous_der: None, renewal_der: None, verifier_file: None, verifier: None,
            ports: Vec::new(), token_ports: Some(ports) }
    }
    pub(crate) fn allows(&self, port: u16) -> bool {
        self.allowed_ports().binary_search(&port).is_ok()
    }
    pub(crate) fn allowed_ports(&self) -> &[u16] {
        self.token_ports.as_deref().unwrap_or(&self.ports)
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    pub session_minutes: Option<u32>,
    #[serde(default = "default_local_status")] pub enabled: bool,
    pub password_hash: Option<String>,
    pub listen: SocketAddr,
    #[serde(default)] pub user: String,
    #[serde(default)] pub password: String,
    pub viewer: Option<crate::web_auth::Viewer>,
    pub cert_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_metrics_listener")]
    pub listen: SocketAddr,
}

fn default_metrics_listener() -> SocketAddr {
    (std::net::Ipv4Addr::LOCALHOST, 9090).into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    includes: Vec<PathBuf>,
    pub auth: Option<crate::token::Auth>,
    pub ssh: Option<SshConfig>,
    pub log: Option<crate::diagnostics::Settings>,
    #[serde(skip)]
    pub logger: crate::diagnostics::Logger,
    schema_version: Option<u32>,
    mode: Option<String>,
    #[serde(default = "default_listener", deserialize_with = "env::address")]
    pub listen: SocketAddr,
    #[serde(default = "default_proxy_bind", deserialize_with = "env::address")]
    pub proxy_bind: IpAddr,
    /// Only the gateway operator assigns public hosts to clients.
    #[serde(default)]
    pub(crate) routes: Vec<crate::ingress::Rule>,
    #[serde(default)]
    pub(crate) private_services: Vec<crate::private::Rule>,
    pub direct_ports: Option<[u16; 2]>,
    #[serde(default)]
    port_limits: Vec<crate::bandwidth::PortLimit>,
    #[serde(skip)]
    pub(crate) port_buckets: std::collections::HashMap<u16, rfrp_proxy::bandwidth::Limiter>,
    pub tls: Option<TlsFiles>,
    /// Optional independent issuer bundle for preflighting gateway renewals.
    pub gateway_ca_file: Option<PathBuf>,
    /// Only accept a later-expiring gateway leaf under unchanged trust.
    #[serde(default)]
    pub auto_reload_tls: bool,
    #[serde(default)]
    pub accept_backend_reports: bool,
    #[serde(default)]
    pub disconnect_on_device_expiry: bool,
    pub web: Option<WebConfig>,
    pub metrics: Option<MetricsConfig>,
    #[serde(default)]
    pub grants: Vec<Grant>,
    #[serde(default)]
    pub transport: Transport,
}

fn default_proxy_bind() -> IpAddr {
    std::net::Ipv4Addr::UNSPECIFIED.into()
}

fn default_listener() -> SocketAddr {
    SocketAddr::new(default_proxy_bind(), 7443)
}

fn check_native(version: Option<u32>, mode: Option<&str>) -> Result<()> {
    if version.unwrap_or(1) != 1 {
        return Err(invalid("schema_version", "unsupported native schema_version. Set schema_version = 1 or omit it"));
    }
    if mode.unwrap_or("native") != "native" {
        return Err(invalid("mode", "expected native mode. Set mode = 'native' or use --mode frp with an frp configuration"));
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.chars().all(|c| !c.is_control())
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = zeroize::Zeroizing::new(rfrp_config::discovery::read(path)?);
    rfrp_config::discovery::decode(path, &text)
}

// Field names come from the schema. Keep the original input alive only during
// validation, so positions refer to the exact file that was parsed.
#[derive(Debug)]
pub(crate) struct Field(pub(crate) String);

impl std::fmt::Display for Field {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

// Only explicit, static instructions can cross the reload IPC boundary.
// An arbitrary error chain may contain paths, credentials or target URLs.
#[derive(Debug)]
pub(crate) struct Hint(pub(crate) &'static str);

impl std::fmt::Display for Hint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.0) }
}

impl std::error::Error for Hint {}

/// Only validated schema paths and static instructions may reach reload clients.
pub(crate) fn invalid(field: impl Into<String>, help: &'static str) -> anyhow::Error {
    anyhow::Error::new(Hint(help)).context(Field(field.into()))
}

#[derive(Debug)]
pub(crate) struct InvalidChange(String);

impl std::fmt::Display for InvalidChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for InvalidChange {}

pub(crate) use reload::client_error as reload_error;

impl ServerConfig {
    /// Zero represents an unused listener and is never a public service port.
    pub(crate) fn listener_ports(&self) -> [u16; 3] {
        [
            self.listen.port(),
            self.web.as_ref().map_or(0, |w| w.listen.port()),
            self.metrics.as_ref().map_or(0, |m| m.listen.port()),
        ]
    }

    pub fn bandwidth_limits(&self) -> std::collections::BTreeMap<u16, u64> {
        self.port_buckets.iter().map(|(port,bucket)| (*port,bucket.bytes_per_second())).collect()
    }

    pub fn port_limiter(&self, port: u16) -> Option<rfrp_proxy::bandwidth::Limiter> {
        self.port_buckets.get(&port).cloned()
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        source::parse(path, text, |c: &mut Self| {
            c.validate(path)?;
            if let Some(auth) = &c.auth { auth.check_startup()?; }
            Ok(())
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_policy(path, Default::default())
    }

    pub fn load_with_policy(path: &Path, exec: rfrp_config::compat::ExecPolicy) -> Result<Self> {
        Self::load_gateway(path, exec, |cfg| {
            if let Some(auth) = &cfg.auth { auth.check_startup()?; }
            Ok(())
        })
    }

    // Keep the source snapshot until validation and scope checks have finished.
    // A live revocation may intentionally remove the final account.
    pub(crate) fn load_gateway(path: &Path, exec: rfrp_config::compat::ExecPolicy,
        check: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        source::load(path, |c: &mut Self| {
            if let Some(auth) = &mut c.auth { auth.exec = exec; }
            c.validate(path)?;
            if let Some(auth) = &c.auth { auth.check_config(path)?; }
            check(c)
        })
    }

    fn validate(&mut self, path: &Path) -> Result<()> {
        check_native(self.schema_version, self.mode.as_deref())?;
        if self.transport.compression.is_some() {
            return Err(anyhow::Error::new(Hint("remove compression from rfrps and set it on rfrpc under [transport] or [[services]]"))
                .context(Field("transport.compression".into())));
        }
        if self.auth.is_some() && !self.grants.is_empty() {
            return Err(invalid("grants[0]", "use [auth.users] or standalone [[grants]], never both. Remove [[grants]] to use account credentials"));
        }
        self.transport.validate(&mut self.tls, path, self.auth.as_ref().map(|a| (a,true)))?;
        self.transport.validate_dial(false)?;
        if self.web.as_ref().is_some_and(|w| !w.enabled) { self.web = None; }
        if self.metrics.as_ref().is_some_and(|m| !m.enabled) { self.metrics = None; }
        let listeners = self.listener_ports();
        if let Some(metrics) = &self.metrics {
            if !metrics.listen.ip().is_loopback() || metrics.listen.port() == 0 {
                return Err(invalid("metrics.listen",
                    "anonymous metrics require a loopback IP and a nonzero port, e.g. 127.0.0.1:9090 or [::1]:9090"));
            }
            if listeners[..2].contains(&metrics.listen.port()) {
                return Err(invalid("metrics.listen", "choose a metrics port separate from the control and dashboard ports"));
            }
        }
        if let Some(auth) = &mut self.auth {
            let client_ca = self.tls.as_ref().map(|tls| tls.ca_file.as_path()).filter(|p| !p.as_os_str().is_empty());
            if self.auto_reload_tls && client_ca.is_none() && self.gateway_ca_file.is_none() {
                return Err(invalid("auto_reload_tls", "set gateway_ca_file or tls.ca_file to verify automatically renewed gateway certificates. For in-memory Token certificates omit auto_reload_tls"));
            }
            if self.disconnect_on_device_expiry && client_ca.is_none() {
                return Err(invalid("disconnect_on_device_expiry", "disconnect_on_device_expiry requires a client CA. Set tls.ca_file for mTLS accounts or disable this option"));
            }
            auth.load(path, Some(&listeners))?;
            auth.check_deliveries(client_ca)?;
        }
        crate::ingress::validate(self, path)?;
        if let Some(ssh) = &mut self.ssh {
            let reserved = listeners.into_iter().filter(|p| *p != 0).chain(self.direct_ports.into_iter().flatten())
                .chain(self.routes.iter().map(|r| r.port)).collect();
            ssh.prepare(path, self.proxy_bind, reserved)?;
            ssh.routes(&self.routes,&self.private_services)?;
        }
        self.port_buckets = crate::bandwidth::port_buckets(&self.port_limits, &listeners)?;
        if let Some(file) = &mut self.gateway_ca_file {
            if self.tls.is_none() {
                return Err(invalid("gateway_ca_file", "gateway_ca_file requires a configured gateway certificate. Set tls.cert_file and tls.key_file or remove gateway_ca_file"));
            }
            *file = credential_path(path, file).context(Field("gateway_ca_file".into()))?;
        }
        if self.disconnect_on_device_expiry && self.tls.is_none() {
            return Err(invalid("disconnect_on_device_expiry", "disconnect_on_device_expiry requires native TLS. Disable it for plaintext SCRAM"));
        }
        if self.auto_reload_tls && self.tls.is_none() {
            return Err(invalid("auto_reload_tls", "auto_reload_tls requires native TLS. Disable it for plaintext SCRAM"));
        }
        if self.accept_backend_reports && (self.auth.is_some() || self.tls.is_none()) {
            return Err(invalid("accept_backend_reports", "accept_backend_reports requires mutual TLS device grants. Disable it for token, OIDC or plaintext sessions"));
        }
        if let Some(web) = &mut self.web {
            if web.listen.port() == 0 {
                return Err(invalid("web.listen", "use a nonzero dashboard port, e.g. 127.0.0.1:7500"));
            }
            if web.cert_file.is_some() != web.key_file.is_some() {
                return Err(invalid(if web.cert_file.is_some() { "web.cert_file" } else { "web.key_file" },
                    "set both web.cert_file and web.key_file for HTTPS or remove both for loopback HTTP"));
            }
            if !web.listen.ip().is_loopback() && (web.cert_file.is_none() || web.user.is_empty()
                || (web.password.is_empty() && web.password_hash.is_none())) {
                return Err(invalid("web.listen", "non-loopback dashboard requires TLS and management credentials. Use 127.0.0.1:7500 or set web.cert_file, web.key_file, web.user and web.password or web.password_hash"));
            }
            crate::web_auth::session_lifetime(web.session_minutes)
                .map_err(|_| invalid("web.session_minutes", "set web.session_minutes to a value from 1 to 10080 minutes"))?;
            if let Some(hash) = &web.password_hash {
                if !web.password.is_empty() {
                    return Err(invalid("web.password", "web.password conflicts with web.password_hash. Keep only the password hash"));
                }
                if web.viewer.is_some() {
                    return Err(invalid("web.viewer", "remove [web.viewer] when using web.password_hash"));
                }
                if web.user.trim().is_empty() {
                    return Err(invalid("web.password_hash", "password_hash requires a user. Set web.user to the console login name"));
                }
                crate::web_auth::validate_hash(hash).map_err(|_| invalid("web.password_hash",
                    "use a salted Argon2id v19 hash with memory 19456–65536 KiB, 2–6 iterations and parallelism 1–4"))?;
            }
            if self.auth.is_some() && (web.user.trim().is_empty() || (web.password.is_empty() && web.password_hash.is_none())) {
                return Err(invalid(if web.user.trim().is_empty() { "web.user" } else { "web.password" },
                    "set web.user and web.password or web.password_hash, or disable web.enabled"));
            }
            if let Some(viewer) = &web.viewer {
                viewer.validate(&web.user, &web.password).map_err(|_| invalid("web.viewer",
                    "set nonempty web.viewer.user and web.viewer.password distinct from the main console credentials. Use a username without ':' or control characters"))?;
            }
            if self.accept_backend_reports
                && (!web.user.is_empty() || !web.password.is_empty())
                && (web.user.trim().is_empty() || (web.password.trim().is_empty() && web.password_hash.is_none()))
            {
                return Err(invalid("accept_backend_reports", "native backend reports require both web.user and web.password or web.password_hash for authenticated Web access"));
            }
            for (field, file) in [("web.cert_file", &mut web.cert_file), ("web.key_file", &mut web.key_file)] {
                if let Some(file) = file {
                    *file = credential_path(path, file).with_context(|| Field(field.into()))?;
                }
            }
        }
        let mut certs = HashSet::new();
        let mut names = HashSet::new();
        for (index, grant) in self.grants.iter_mut().enumerate() {
            if self.metrics.as_ref().is_some_and(|m| grant.ports.contains(&m.listen.port())) {
                return Err(invalid(format!("grants[{index}].ports"),
                    "remove the monitoring port from the grant or change metrics.listen"));
            }
            grant.validate(index, path, self.transport.encryption, self.tls.as_ref(), &mut names, &mut certs)?;
        }
        crate::private::validate_server(self)?;
        Ok(())
    }

    pub fn grant(&self, identity: &str) -> Option<&Grant> {
        self.grants
            .iter()
            .find(|g| match self.transport.encryption {
                Encryption::Required => g.fingerprint.as_deref() == Some(identity),
                Encryption::Off => g.name == identity,
            })
    }
}

pub(crate) fn credential_path(config: &Path, file: &Path) -> Result<PathBuf> {
    ensure!(
        !file.as_os_str().is_empty(),
        "credential path cannot be empty"
    );
    Ok(config.parent().unwrap_or_else(|| Path::new(".")).join(file))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierFile {
    salt: String,
    iterations: u32,
    stored_key: String,
    server_key: String,
}

fn read_credential(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path).map_err(|e| rfrp_config::discovery::read_error(path, e))?
        .take(4097).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "credential file too long");
    Ok(bytes)
}

fn read_verifier(file: &Path) -> Result<Verifier> {
    let doc: VerifierFile = serde_json::from_slice(&read_credential(file)?)
        .map_err(|_| anyhow::anyhow!("invalid SCRAM verifier JSON"))?;
    let decode = |s: &str| {
        STANDARD
            .decode(s)
            .map_err(|_| anyhow::anyhow!("invalid base64 in verifier"))
    };
    let key = |s: &str| -> Result<[u8; 32]> {
        decode(s)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid SCRAM key length"))
    };
    let verifier = Verifier {
        iterations: doc.iterations,
        salt: decode(&doc.salt)?,
        stored_key: key(&doc.stored_key)?,
        server_key: key(&doc.server_key)?,
    };
    verifier.validate()?;
    Ok(verifier)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScramCredentials {
    pub username: String,
    password_file: PathBuf,
    #[serde(skip)]
    pub password: String,
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    #[serde(deserialize_with = "env::scalar")]
    pub name: String,
    // Expanded once, before validation, reload previews or network registration.
    count: Option<u16>,
    pub(crate) peer: Option<IpAddr>,
    #[serde(default)]
    pub(crate) direct: bool,
    pub(crate) proxy_protocol: Option<ProxyProtocol>,
    bandwidth_limit: Option<crate::bandwidth::Rate>,
    #[serde(skip)]
    pub(crate) limiter: Option<rfrp_proxy::bandwidth::Limiter>,
    #[serde(default)]
    pub report_backend: bool,
    #[serde(rename = "type", default)]
    pub(crate) kind: ServiceKind,
    #[serde(default, alias = "listen", deserialize_with = "service_port")]
    // None is private. Only an explicit Some(0) requests a public listener.
    pub port: Option<u16>,
    #[serde(default, deserialize_with = "env::scalar")]
    pub target: String,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    ca_file: Option<PathBuf>,
    files: Option<FileConfig>,
    forward: Option<ForwardService>,
    http: Option<BridgeConfig>,
    #[serde(skip)]
    pub(crate) https_input: Option<HttpsInput>,
    plugin: Option<ServicePlugin>,
    #[serde(skip)]
    pub(crate) bridge: Option<std::sync::Arc<rfrp_http::Bridge>>,
    #[serde(skip)]
    bridge_tls: Option<std::sync::Arc<tokio_rustls::rustls::ClientConfig>>,
    #[serde(skip)]
    backend_ca: Option<[u8;32]>,
    #[serde(skip)]
    pub(crate) plugin_stop: Option<tokio::sync::watch::Sender<bool>>,
    #[serde(skip)]
    pub(crate) request_route: Option<std::sync::Arc<()>>,
    #[serde(skip)]
    pub(crate) handler: Option<LocalHandler>,
    #[serde(skip)]
    pub(crate) visitor: Option<std::sync::Arc<crate::visitor_tls::VisitorIdentity>>,
    pub multiplex: Option<bool>,
    #[serde(skip)]
    pub(crate) http_epoch: Option<u64>,
    pub compression: Option<Compression>,
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum ServicePlugin {
    #[serde(rename = "unix_domain_socket")]
    Unix { path: PathBuf },
    Tls2Raw { cert_file: PathBuf, key_file: PathBuf },
    #[serde(rename = "static_file")]
    StaticFile(FileConfig),
    Http2Http(BridgeConfig),
    Http2Https(BridgeConfig),
    Https2Http(BridgeConfig),
    Https2Https(BridgeConfig),
    #[serde(rename = "http_proxy")]
    HttpProxy(ForwardConfig),
    Socks5(ForwardConfig),
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    root: PathBuf,
    #[serde(default)] strip_prefix: String,
    #[serde(default)] user: String,
    #[serde(default)] password: String,
    #[serde(default)] list_directory: bool,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "protocol", rename_all = "lowercase", deny_unknown_fields)]
enum ForwardService {
    Http(ForwardConfig),
    Socks5(ForwardConfig),
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ForwardConfig {
    ca_file: Option<PathBuf>,
    user: String,
    password: String,
    allow_targets: Vec<std::net::SocketAddr>,
    max_connections: Option<usize>,
}

#[derive(Clone)]
pub(crate) enum LocalHandler {
    #[cfg(unix)]
    Unix(rfrp_proxy::unix::Endpoint),
    Static(std::sync::Arc<rfrp_http::StaticFiles>),
    Http(std::sync::Arc<rfrp_http::ForwardProxy>),
    Socks(std::sync::Arc<rfrp_proxy::Socks5>),
}

#[derive(Clone, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct BridgeConfig {
    #[serde(default)]
    target_per_request: bool,
    ca_file: Option<PathBuf>,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    enable_http2: Option<bool>,
    #[serde(default)]
    backend_http2: bool,
    #[serde(default)]
    host_header_rewrite: String,
    #[serde(default)]
    request_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all="lowercase")]
pub(crate) enum ProxyProtocol { V1, V2 }

impl ProxyProtocol {
    pub(crate) fn header(self, datagram:bool,source:SocketAddr,destination:SocketAddr)->Vec<u8> {
        use rfrp_proxy::header::{Transport,Version};
        let version=match self { Self::V1=>Version::V1,Self::V2=>Version::V2 };
        version.encode(if datagram {Transport::Datagram}else{Transport::Stream},source,destination)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    #[default]
    Tcp,
    Udp,
    Http,
    Https,
    Tcpmux,
    Ptcp,
    Pudp,
    Vnet,
}

impl ServiceKind {
    pub(crate) fn is_tcp(&self) -> bool { *self == Self::Tcp }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp", Self::Udp => "udp",
            Self::Http => "http", Self::Https => "https", Self::Tcpmux => "tcpmux",
            Self::Ptcp => "ptcp", Self::Pudp => "pudp", Self::Vnet => "vnet",
        }
    }

    pub(crate) fn routed(self) -> bool { matches!(self, Self::Http | Self::Https | Self::Tcpmux) }
    pub(crate) fn private(self) -> bool { matches!(self, Self::Ptcp | Self::Pudp | Self::Vnet) }
    pub(crate) fn supports_direct(self) -> bool { matches!(self, Self::Ptcp | Self::Vnet) }
    pub(crate) fn shared(self) -> bool { self.routed() || self.private() }
    pub(crate) fn automatic(self, port: u16) -> bool {
        port == 0 && matches!(self, Self::Tcp | Self::Udp)
    }
}

/// The payload expected *inside* a native work connection. A bare
/// host:port passes the payload through unchanged in either mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HttpsInput {
    Http,
    Tls,
}

/// Per-candidate validation shared by startup, file reloads and Store edits.
/// Preparing credentials and opening a backend remain separate operations.
#[derive(Default)]
struct ServiceChecks {
    names: HashSet<String>,
    ports: HashSet<(ServiceKind, u16)>,
}

impl ServiceChecks {
    fn validate(&mut self, service: &mut Service, index: usize, encryption: Encryption, mutual_tls: bool,
                existing: Option<&Service>) -> Result<&'static str> {
        let field = |key: &str| Field(format!("services[{index}].{key}"));
        if !valid_name(&service.name) || !self.names.insert(service.name.clone()) {
            return Err(anyhow::Error::new(Hint("use a unique service name of 1–128 bytes without control characters"))
                .context(field("name")));
        }
        service.check_port(&mut self.ports).with_context(|| field("port"))?;
        let setting = if service.peer.is_some() && service.kind != ServiceKind::Vnet { "peer" }
            else if service.plugin.is_some() { "plugin" }
            else if service.files.is_some() { "files" }
            else if service.forward.is_some() { "forward" }
            else if service.http.is_some() { "http" }
            else if service.ca_file.is_some() { "ca_file" }
            else if service.cert_file.is_some() { "cert_file" }
            else if service.key_file.is_some() { "key_file" }
            else { "target" };
        service.prepare_limit(existing).with_context(|| field("bandwidth_limit"))?;
        service.resolve_target().with_context(|| field(setting))?;
        service.check_source(encryption).with_context(|| field("proxy_protocol"))?;
        service.check_protocol(mutual_tls)
            .with_context(|| field(if service.report_backend { "report_backend" } else { "type" }))?;
        Ok(setting)
    }
}

impl Service {
    fn check_port(&self, fixed: &mut HashSet<(ServiceKind, u16)>) -> Result<()> {
        if self.kind.private() {
            ensure!(self.port.is_none(), Hint("remove port and listen. Private services have no gateway listener"));
            return Ok(());
        }
        let port = self.port.context(Hint("set port to the gateway port. Only TCP and UDP may request automatic assignment with port = 0"))?;
        ensure!(port != 0 || self.kind.automatic(port), Hint("set port to the nonzero gateway listener configured under [[routes]]"));
        ensure!(self.kind.shared() || port == 0 || fixed.insert((self.kind, port)),
            Hint("use a unique gateway port within each protocol or set port = 0 to request a free port"));
        Ok(())
    }

    fn check_source(&mut self, encryption:Encryption)->Result<()> {
        let Some(protocol)=self.proxy_protocol else {return Ok(())};
        ensure!(encryption==Encryption::Required, Hint("proxy_protocol requires an authenticated TLS tunnel. Remove proxy_protocol or enable TLS"));
        match self.kind {
            ServiceKind::Udp => ensure!(protocol==ProxyProtocol::V2, Hint("UDP requires proxy_protocol = 'v2' to carry a source address")),
            ServiceKind::Tcp | ServiceKind::Tcpmux | ServiceKind::Https => {
                ensure!(matches!(self.plugin, None | Some(ServicePlugin::Unix{..} | ServicePlugin::Tls2Raw{..})),
                    Hint("proxy_protocol requires a direct TCP target, Unix socket or raw TLS termination"));
                if self.kind==ServiceKind::Https {
                    ensure!(self.https_input != Some(HttpsInput::Http), Hint("proxy_protocol on HTTPS requires SNI passthrough with a bare host:port target"));
                    self.https_input=Some(HttpsInput::Tls);
                }
            }
            ServiceKind::Http => bail!(Hint("HTTP routes already set X-Forwarded-For. Remove proxy_protocol")),
            ServiceKind::Ptcp | ServiceKind::Pudp | ServiceKind::Vnet => bail!(Hint("private access identifies a device instead of a public socket. Remove proxy_protocol")),
        }
        Ok(())
    }

    // A gateway can probe only the client's configured destination. A
    // built-in handler without a dial target cannot prove TCP reachability.
    pub(crate) async fn check_tcp(&self) -> bool {
        match &self.handler {
            #[cfg(unix)]
            Some(LocalHandler::Unix(endpoint)) => endpoint.connect().await.is_ok(),
            Some(_) => false,
            None => tokio::net::TcpStream::connect(&self.target).await.is_ok(),
        }
    }

    fn prepare_limit(&mut self, existing: Option<&Self>) -> Result<()> {
        let next = self.bandwidth_limit.as_ref().map(|rate| rate.build()).transpose()?;
        if let Some(active) = existing {
            ensure!(active.bandwidth_bytes() == next.as_ref().map(|limit|limit.bytes_per_second()),
                crate::bandwidth::RestartRequired);
            self.limiter.clone_from(&active.limiter);
        } else {
            self.limiter = next;
        }
        Ok(())
    }

    pub(crate) fn bandwidth_bytes(&self) -> Option<u64> {
        self.limiter.as_ref().map(|limit|limit.bytes_per_second())
    }

    // Resolve only the local destination. The control/work transport policy
    // is deliberately not available here.
    fn resolve_target(&mut self) -> Result<()> {
        if self.kind == ServiceKind::Vnet {
            ensure!(self.target.is_empty() && self.plugin.is_none() && self.http.is_none() &&
                self.files.is_none() && self.forward.is_none() && self.cert_file.is_none() &&
                self.key_file.is_none() && self.ca_file.is_none(),
                Hint("vnet uses peer and [vnet]. Remove target, plugin, HTTP and certificate settings"));
            return Ok(());
        }
        ensure!(self.peer.is_none(), Hint("peer is only valid for vnet services"));
        let cert = self.cert_file.take();
        let key = self.key_file.take();
        let ca = self.ca_file.take();
        let http = self.http.take();
        let scheme = self.target.split_once("://");
        let unix = self.target.strip_prefix("unix:");
        if self.kind == ServiceKind::Tcpmux || self.kind == ServiceKind::Ptcp {
            ensure!(scheme.is_none() && cert.is_none() && key.is_none() && ca.is_none(),
                Hint("tcpmux and private TCP connect to a fixed host:port or unix:/path"));
        }
        let direct = scheme.is_some() || unix.is_some() || cert.is_some() || key.is_some() || ca.is_some();
        if self.files.is_some() || self.forward.is_some() {
            ensure!(self.files.is_none() || self.forward.is_none(), Hint("choose either [services.files] or [services.forward]"));
            ensure!(self.target.is_empty() && !direct && http.is_none() && self.plugin.is_none(),
                Hint("file serving and forward proxies use their own settings. Remove target, certificate and bridge settings"));
            self.plugin = self.files.take().map(ServicePlugin::StaticFile)
                .or_else(|| self.forward.take().map(|f| match f {
                    ForwardService::Http(opts) => ServicePlugin::HttpProxy(opts),
                    ForwardService::Socks5(opts) => ServicePlugin::Socks5(opts),
                }));
        }
        ensure!(http.is_none() || (scheme.is_some() && unix.is_none()),
            Hint("[services.http] requires an http://host:port or https://host:port target"));
        if direct {
            ensure!(self.plugin.is_none(), Hint("choose direct target settings or [services.plugin], not both"));
            ensure!(!matches!(self.kind,ServiceKind::Udp | ServiceKind::Pudp), Hint("UDP requires a host:port target without a scheme or certificates"));
            ensure!(cert.is_some() == key.is_some(), Hint("set both cert_file and key_file to terminate visitor TLS on the client"));
            ensure!(cert.is_none() || self.kind != ServiceKind::Http,
                Hint("type = 'http' receives HTTP. For a secure origin use target = 'https://host:port' and optionally ca_file"));
            if let Some(path) = unix {
                ensure!(!path.is_empty() && cert.is_none() && ca.is_none(),
                    Hint("a Unix socket requires target = 'unix:/path/to/socket' without certificate options"));
                self.plugin = Some(ServicePlugin::Unix { path: path.into() });
                self.target.clear();
            } else if let Some((protocol, address)) = scheme {
                ensure!(matches!(protocol, "http" | "https") && !address.contains(['/', '?', '#', '@', '\\'])
                    && !address.chars().any(char::is_control)
                    && host(address).is_ok(), Hint("use http://host:port or https://host:port without credentials, a path or a query"));
                let secure = protocol == "https";
                ensure!(secure || ca.is_none(), Hint("ca_file verifies an HTTPS origin. Use https://host:port or remove ca_file"));
                let terminate = cert.is_some();
                let bridge = http.is_some();
                let mut options = http.unwrap_or_default();
                ensure!(options.ca_file.is_none() && options.cert_file.is_none() && options.key_file.is_none(),
                    Hint("place ca_file, cert_file and key_file directly under [[services]], before [services.http]"));
                options.ca_file = ca;
                options.cert_file = cert;
                options.key_file = key;
                self.target = address.to_owned();
                self.plugin = match (terminate, secure) {
                    (true, true) => Some(ServicePlugin::Https2Https(options)),
                    (true, false) => Some(ServicePlugin::Https2Http(options)),
                    (false, true) => Some(ServicePlugin::Http2Https(options)),
                    (false, false) if bridge => Some(ServicePlugin::Http2Http(options)),
                    // Preserve the streaming fast path for an HTTP origin.
                    (false, false) => None,
                };
                if self.kind == ServiceKind::Https && !terminate {
                    self.https_input = Some(HttpsInput::Http);
                }
            } else {
                ensure!(ca.is_none(), Hint("ca_file requires target = 'https://host:port'"));
                if let (Some(cert_file), Some(key_file)) = (cert, key) {
                    self.plugin = Some(ServicePlugin::Tls2Raw { cert_file, key_file });
                }
            }
        }
        if self.kind == ServiceKind::Https {
            self.https_input = match self.plugin {
                Some(ServicePlugin::Https2Http(_) | ServicePlugin::Https2Https(_) |
                    ServicePlugin::Tls2Raw { .. }) => Some(HttpsInput::Tls),
                Some(ServicePlugin::Http2Http(_) | ServicePlugin::Http2Https(_) |
                    ServicePlugin::StaticFile(_)) => Some(HttpsInput::Http),
                _ => self.https_input,
            };
        }
        Ok(())
    }

    fn check_protocol(&self, mutual_tls: bool) -> Result<()> {
        match self.kind {
            ServiceKind::Udp | ServiceKind::Pudp => ensure!(self.plugin.is_none(), Hint("UDP requires a direct host:port target")),
            ServiceKind::Tcpmux | ServiceKind::Ptcp => ensure!(matches!(self.plugin, None | Some(ServicePlugin::Unix { .. })),
                Hint("tcpmux and private TCP require a fixed host:port or unix:/path target")),
            ServiceKind::Http => ensure!(matches!(self.plugin, None | Some(
                ServicePlugin::Http2Http(_) | ServicePlugin::Http2Https(_) |
                ServicePlugin::StaticFile(_) | ServicePlugin::Unix { .. }
            )), Hint("HTTP routes require an HTTP backend, HTTP bridge, static files or a Unix socket")),
            ServiceKind::Https => ensure!(!matches!(self.plugin, Some(
                ServicePlugin::Socks5(_) | ServicePlugin::HttpProxy(_)
            )), Hint("HTTPS routes cannot serve a forward proxy. Use type = 'tcp' for a dedicated forward proxy port")),
            ServiceKind::Tcp | ServiceKind::Vnet => {}
        }
        ensure!(!self.report_backend || (mutual_tls && matches!(self.kind, ServiceKind::Tcp | ServiceKind::Udp) && self.plugin.is_none()),
                Hint("report_backend requires mutual TLS device grants and a direct TCP or UDP target"));
        Ok(())
    }

    fn can_share_http(&self) -> bool {
        matches!(self.kind, ServiceKind::Http | ServiceKind::Https)
            && self.https_input != Some(HttpsInput::Tls)
            && self.handler.is_none() && self.visitor.is_none()
    }

    pub(crate) fn same_compression(&self, other: &Self) -> bool {
        self.compression == other.compression
    }

    // Never serialize plugin values into status or onto the control connection.
    // This temporary buffer is only used for the local keyed preview.
    pub(crate) fn sign_plugin(&self, mac: &mut hmac::Hmac<sha2::Sha256>) -> Result<()> {
        use hmac::Mac;
        let data = zeroize::Zeroizing::new(serde_json::to_vec(&self.plugin)?);
        mac.update(&(data.len() as u64).to_be_bytes());
        mac.update(&data);
        if let Some(id) = self.backend_ca { mac.update(&id); }
        if let Some(identity) = &self.visitor { mac.update(&identity.digest()); }
        Ok(())
    }

    pub(crate) fn same_plugin(&self, other: &Self) -> bool {
        self.plugin == other.plugin && self.backend_ca == other.backend_ca
            && self.visitor.as_ref().map(|v| v.digest()) == other.visitor.as_ref().map(|v| v.digest())
    }

    pub(crate) fn shares_policy(&self, other: &Self) -> bool {
        match (&self.plugin_stop, &other.plugin_stop) {
            (Some(a), Some(b)) => a.same_channel(b),
            (None, None) => true,
            _ => false,
        }
    }

    pub(crate) fn release_plugin(&mut self) {
        self.bridge = None;
        self.handler = None;
        self.visitor = None;
        self.bridge_tls = None;
        self.plugin_stop = None;
        self.request_route = None;
        self.plugin = None;
    }

    pub fn plugin_name(&self) -> Option<&'static str> {
        Some(match self.plugin.as_ref()? {
            ServicePlugin::Unix { .. } => "unix_domain_socket",
            ServicePlugin::Tls2Raw { .. } => "tls2raw",
            ServicePlugin::StaticFile(_) => "static_file",
            ServicePlugin::Http2Http(_) => "http2http",
            ServicePlugin::Http2Https(_) => "http2https",
            ServicePlugin::Https2Http(_) => "https2http",
            ServicePlugin::Https2Https(_) => "https2https",
            ServicePlugin::HttpProxy(_) => "http_proxy",
            ServicePlugin::Socks5(_) => "socks5",
        })
    }

    pub fn backend_http2(&self) -> bool {
        self.bridge.as_ref().is_some_and(|b| b.backend_http2())
    }

    pub fn target_per_request(&self) -> bool {
        self.request_route.is_some()
    }

    pub fn backend_trust(&self) -> Option<&'static str> {
        if let Some(ServicePlugin::HttpProxy(plugin)) = &self.plugin {
            return Some(if plugin.ca_file.is_some() { "configured CA for absolute HTTPS URLs (excludes CONNECT)" }
                        else { "system CAs for absolute HTTPS URLs (excludes CONNECT)" });
        }
        let (ServicePlugin::Http2Https(plugin) | ServicePlugin::Https2Https(plugin)) = self.plugin.as_ref()? else { return None };
        Some(if plugin.ca_file.is_some() { "configured CA and target hostname" } else { "system CAs and target hostname" })
    }

    pub(crate) fn forward_custom_ca(&self) -> bool {
        matches!(&self.plugin, Some(ServicePlugin::HttpProxy(opts)) if opts.ca_file.is_some())
    }

    pub fn visitor_fingerprint(&self) -> Option<String> {
        self.visitor.as_ref().map(|v| v.fingerprint())
    }

    fn check_target(&self) -> Result<()> {
        host(&self.target).context(Hint("invalid service target. Use host:port, e.g. 127.0.0.1:8080 or [::1]:8080"))?;
        Ok(())
    }

    fn prepare_bridge(&mut self, path: &Path) -> Result<()> {
        if self.kind == ServiceKind::Vnet { return Ok(()); }
        if let Some(ServicePlugin::Unix { path: socket }) = &self.plugin {
            ensure!(self.target.is_empty() && !socket.as_os_str().is_empty(),
                    "unix_domain_socket requires a path and no target");
            #[cfg(not(unix))]
            bail!("unix_domain_socket requires a Unix client");
            #[cfg(unix)]
            {
                let base = path.parent().unwrap_or(Path::new("."));
                self.handler = Some(LocalHandler::Unix(rfrp_proxy::unix::Endpoint::new(base, socket)?));
                return Ok(());
            }
        }
        if let Some(ServicePlugin::StaticFile(FileConfig { root, strip_prefix, user, password, list_directory })) = &self.plugin {
            ensure!(self.target.is_empty() && !root.as_os_str().is_empty(), "static_file requires root and no target");
            let root = path.parent().unwrap_or(Path::new(".")).join(root);
            self.handler = Some(LocalHandler::Static(std::sync::Arc::new(rfrp_http::StaticFiles::native(
                &root, strip_prefix, user, password, *list_directory)?)));
            return Ok(());
        }
        if let Some(ServicePlugin::HttpProxy(opts) | ServicePlugin::Socks5(opts)) = &self.plugin {
            ensure!(self.target.is_empty(), "use allow_targets for a forward proxy");
            let limit = opts.max_connections.unwrap_or(64);
            self.handler = Some(if matches!(self.plugin, Some(ServicePlugin::Socks5(_))) {
                ensure!(opts.ca_file.is_none(), "ca_file cannot be used with socks5");
                LocalHandler::Socks(std::sync::Arc::new(rfrp_proxy::Socks5::native(
                    &opts.user, &opts.password, &opts.allow_targets, limit)?))
            } else {
                let tls = if let Some(file) = &opts.ca_file {
                    let (tls, digest) = crate::tls::backend_with_identity(Some(&credential_path(path,file)?))?;
                    self.backend_ca = digest;
                    tls
                } else { crate::tls::forward_proxy_trust() };
                LocalHandler::Http(std::sync::Arc::new(rfrp_http::ForwardProxy::native(
                    &opts.user, &opts.password, &opts.allow_targets, limit, tls)?))
            });
            return Ok(());
        }
        self.check_target()?;
        if let Some(ServicePlugin::Tls2Raw {cert_file, key_file}) = &self.plugin {
            self.visitor = Some(std::sync::Arc::new(crate::visitor_tls::VisitorIdentity::load(
                credential_path(path, cert_file)?, credential_path(path, key_file)?, None,
            )?));
            return Ok(());
        }
        let (plugin, encrypt_backend, encrypt_frontend) = match &self.plugin {
            Some(ServicePlugin::Http2Http(settings)) => (settings, false, false),
            Some(ServicePlugin::Http2Https(settings)) => (settings, true, false),
            Some(ServicePlugin::Https2Http(settings)) => (settings, false, true),
            Some(ServicePlugin::Https2Https(settings)) => (settings, true, true),
            _ => return Ok(()),
        };
        if plugin.target_per_request { self.request_route = Some(std::sync::Arc::new(())); }
        let backend_tls = if encrypt_backend {
            let ca = plugin.ca_file.as_ref().map(|file| credential_path(path, file)).transpose()?;
            let (tls, digest) = crate::tls::backend_with_identity(ca.as_deref())?;
            self.backend_ca = digest;
            Some(tls)
        } else {
            ensure!(plugin.ca_file.is_none(), "ca_file requires an HTTPS backend");
            None
        };
        if encrypt_frontend {
            let cert = plugin.cert_file.as_deref().context("visitor cert_file is required")?;
            let key = plugin.key_file.as_deref().context("visitor key_file is required")?;
            self.visitor = Some(std::sync::Arc::new(crate::visitor_tls::VisitorIdentity::load(
                credential_path(path, cert)?, credential_path(path, key)?, Some(plugin.enable_http2.unwrap_or(true)),
            )?));
        } else {
            ensure!(plugin.cert_file.is_none() && plugin.key_file.is_none() && plugin.enable_http2.is_none(),
                    "visitor certificate and ALPN options require an HTTPS listener");
        }
        self.bridge_tls = backend_tls.map(std::sync::Arc::new);
        self.bridge = self.bridge_for(&self.target)?;
        Ok(())
    }

    // Changing the destination must not silently rotate the backend's
    // trust roots, visitor identity or plugin credentials. A new bridge
    // owns a separate pool so it cannot reuse an old origin connection.
    pub(crate) fn bridge_for(&self, target: &str) -> Result<Option<std::sync::Arc<rfrp_http::Bridge>>> {
        let Some(ServicePlugin::Http2Http(plugin) | ServicePlugin::Http2Https(plugin)
                | ServicePlugin::Https2Http(plugin) | ServicePlugin::Https2Https(plugin)) = &self.plugin
            else { return Ok(None) };
        Ok(Some(std::sync::Arc::new(rfrp_http::Bridge::with_backend_http2(
            target, &plugin.host_header_rewrite, plugin.request_headers.clone(), self.bridge_tls.as_deref().cloned(),
            if self.kind.routed() && self.visitor.is_none() {
                rfrp_http::ForwardedHeaders::PreserveXForwarded
            } else {
                rfrp_http::ForwardedHeaders::Remove
            }, plugin.backend_http2,
        )?)))
    }
}

fn service_port<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Number(u16),
        Listen(String),
        Env(env::Reference),
    }
    let port = match Port::deserialize(d)? {
        Port::Number(p) => p,
        Port::Env(reference) => reference.parse()?,
        Port::Listen(s) => s
            .strip_prefix(':')
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| serde::de::Error::custom("expected a port or ':PORT'"))?,
    };
    Ok(Some(port))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    #[serde(default)]
    includes: Vec<PathBuf>,
    #[serde(skip)]
    pub(crate) dial: crate::dial::Plan,
    /// The host can wait for transport close notifications before dropping its runtime.
    #[serde(skip)]
    pub transport_tasks: tokio_util::task::TaskTracker,
    pub auth: Option<crate::token::Auth>,
    #[serde(default, deserialize_with = "env::optional")]
    pub client_id: Option<String>,
    #[serde(skip)]
    generated_instance: bool,
    pub log: Option<crate::diagnostics::Settings>,
    #[serde(skip)]
    pub logger: crate::diagnostics::Logger,
    schema_version: Option<u32>,
    mode: Option<String>,
    #[serde(default = "default_local_status")]
    pub local_status: bool,
    #[serde(default)]
    pub local_reload: bool,
    #[serde(default)]
    pub dynamic_services: bool,
    pub store_file: Option<PathBuf>,
    #[serde(skip)]
    pub(crate) store: Option<std::sync::Arc<store::Snapshot>>,
    #[serde(default)]
    pub dynamic_pool: bool,
    #[serde(default)]
    pub dynamic_pool_limit: bool,
    #[serde(default, alias = "dynamic_backends")]
    pub dynamic_plugins: bool,
    #[serde(default)]
    pub dynamic_ports: bool,
    #[serde(deserialize_with = "env::scalar")]
    pub server: String,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub reload_ca_on_reconnect: bool,
    #[serde(default)]
    pub auto_renew_device: bool,
    pub tls: Option<TlsFiles>,
    pub scram: Option<ScramCredentials>,
    #[serde(default)]
    pub services: Vec<Service>,
    #[serde(default)]
    pub(crate) access: Vec<crate::private::Access>,
    pub(crate) vnet: Option<crate::vnet::Settings>,
    #[serde(default)]
    pub transport: Transport,
}

// Parse host:port without resolving it. IPv6 literals must be bracketed.
pub(crate) fn host(endpoint: &str) -> Result<&str> {
    if endpoint.starts_with('[') {
        let addr = endpoint
            .parse::<SocketAddr>()
            .context("invalid bracketed endpoint")?;
        ensure!(addr.is_ipv6() && addr.port() != 0, "invalid IPv6 endpoint");
        return Ok(&endpoint[1..endpoint.rfind(']').context("invalid IPv6 endpoint")?]);
    }
    let Some((host, port)) = endpoint.rsplit_once(':') else {
        bail!("expected host:port")
    };
    ensure!(
        !host.is_empty()
            && !host.contains([':', '/', '@', '?', '#', '\\'])
            && !host.chars().any(|c| c.is_whitespace() || c.is_control())
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0),
        "invalid host:port endpoint"
    );
    Ok(host)
}

fn default_local_status() -> bool { true }

type TargetChanges = (Compression, usize, bool, Vec<std::sync::Arc<Service>>, Vec<crate::private::Access>);

impl ClientConfig {
    /// One QUIC connection can drive its streams together. Retain the
    /// multi-worker scheduler if any route may perform compression.
    #[doc(hidden)]
    pub fn prefer_local_quic(&self) -> bool {
        let default = self.transport.compression.unwrap_or_default();
        self.transport.protocol == Protocol::Quic
            && !self.services.is_empty()
            && (self.access.is_empty() || !default.enabled())
            && self.services.iter().all(|s| !s.compression.unwrap_or(default).enabled())
    }

    pub(crate) fn auto_pool(&self) -> bool {
        self.transport.fixed_pool().is_none()
    }

    pub(crate) fn client_pool(&self) -> usize {
        let independent = if self.services.is_empty() { !self.transport.multiplex() } else {
            self.services.iter().any(|s| !s.multiplex.unwrap_or(self.transport.multiplex()))
        };
        self.transport.fixed_pool().unwrap_or(usize::from(independent))
    }

    // Validate the candidate before comparing it with the running client.
    // Do not open a connection or execute a credential helper during a preview.
    fn validate_connection(&mut self, path: &Path) -> Result<()> {
        if self.scram.is_some() && self.auth.is_some() {
            return Err(invalid("scram", "[auth] requires TLS and cannot be combined with [scram]. Remove [scram] to use account authentication"));
        }
        if self.scram.is_some() && self.transport.encryption == Encryption::Required {
            return Err(invalid("scram", "remove [scram] for TLS. Plaintext requires explicit transport.encryption = 'off' on both peers"));
        }
        self.transport.validate(&mut self.tls, path, self.auth.as_ref().map(|a| (a,false)))?;
        self.transport.validate_dial(true)?;
        for (index, service) in self.services.iter().enumerate() {
            let problem = match service.multiplex {
                Some(true) if self.transport.encryption == Encryption::Off =>
                    "multiplexing requires TLS 1.3. Enable encryption or remove the service override",
                Some(false) if self.transport.protocol == Protocol::Quic =>
                    "QUIC requires multiplexed streams. Remove this override or use TCP",
                Some(false) if self.auth.as_ref().is_some_and(|a| a.has_oidc()) =>
                    "OIDC requires one authenticated tunnel. Remove multiplex = false",
                _ => continue,
            };
            return Err(invalid(format!("services[{index}].multiplex"), problem));
        }
        let server_host = host(&self.server)
            .map_err(|_| invalid("server", "use host:port, e.g. gateway.example.com:7443 or [::1]:7443"))?;
        if self.transport.encryption == Encryption::Required {
            let explicit = !self.server_name.is_empty();
            if !explicit {
                self.server_name = server_host.to_owned();
            }
            ServerName::try_from(self.server_name.as_str())
                .map_err(|_| invalid(if explicit { "server_name" } else { "server" },
                    "invalid gateway TLS server_name. Use the certificate DNS name or IP without a scheme or port"))?;
        } else if !self.server_name.is_empty() {
            return Err(invalid("server_name", "TLS server_name does not apply to plaintext. Remove it for SCRAM or enable TLS"));
        }
        Ok(())
    }

    // Check file entries before merging the Store so the error points to the right source.
    fn check_entry_counts(&self) -> Result<()> {
        let max = crate::session::MAX_SERVICES;
        if self.services.len() > max {
            return Err(anyhow::Error::new(Hint("a native session allows at most 64 mappings. Split the services across clients with different identities"))
                .context(Field(format!("services[{max}]"))));
        }
        if self.access.len() > max {
            return Err(anyhow::Error::new(Hint("a native session allows at most 64 access listeners. Split the listeners across clients with different identities"))
                .context(Field(format!("access[{max}]"))));
        }
        Ok(())
    }

    /// Merge the selected root and its declared fragments with the reviewed Store snapshot.
    /// Plugin dependencies still require separate authorization at startup.
    pub(crate) fn target_changes(&self, file: &Path, canonical: &Path, active: &[std::sync::Arc<Service>],
        store: Option<&store::Snapshot>) -> Result<TargetChanges> {
        source::reload(file, canonical, |next| self.prepare_changes(next, file, active, store))
    }

    fn prepare_changes(&self, mut next: Self, file: &Path, active: &[std::sync::Arc<Service>],
        store: Option<&store::Snapshot>) -> Result<TargetChanges> {
        check_native(next.schema_version, next.mode.as_deref())?;
        if self.store_file != next.store_file { return Err(reload::restart("store_file")); }
        next.check_entry_counts()?;
        if let Some(store) = store {
            store.append(&mut next).context(Field("store_file".into()))?;
        }
        let vnet = |a: &&crate::private::Access| a.protocol == crate::private::Protocol::Vnet;
        if self.vnet != next.vnet {
            return Err(anyhow::Error::new(crate::vnet::RestartRequired).context(Field("vnet".into())));
        }
        if !self.access.iter().filter(vnet).eq(next.access.iter().filter(vnet)) {
            return Err(anyhow::Error::new(crate::vnet::RestartRequired).context(Field("access".into())));
        }
        if self.vnet.is_some() {
            let routes = |services:&[Service]| services.iter().filter(|s|s.kind==ServiceKind::Vnet)
                .map(|s|(s.name.clone(),s.peer)).collect::<std::collections::BTreeMap<_,_>>();
            if routes(&self.services) != routes(&next.services) {
                return Err(anyhow::Error::new(crate::vnet::RestartRequired).context(Field("services".into())));
            }
        }
        crate::vnet::validate(&next)?;
        next.validate_connection(file)?;
        match (&self.auth, next.auth.take()) {
            (Some(active), Some(candidate)) => active.check_client_reload(candidate, file)?,
            (None, None) => {}
            _ => return Err(reload::restart("auth")),
        }
        let configured_id = if self.generated_instance { None } else { self.client_id.as_ref() };
        if configured_id != next.client_id.as_ref() { return Err(reload::restart("client_id")); }
        match (&self.scram, &next.scram) {
            (Some(a), Some(b)) if a.username != b.username => return Err(reload::restart("scram.username")),
            (Some(a), Some(b)) if a.password_file != b.password_file => return Err(reload::restart("scram.password_file")),
            (Some(_), None) | (None, Some(_)) => return Err(reload::restart("scram")),
            _ => {}
        }
        // Identity, encryption and all permission flags stay pinned.
        let compression = next.transport.compression.unwrap_or_default();
        let pool_count = next.client_pool();
        let auto_pool = next.auto_pool();
        if self.dynamic_pool {
            next.transport.pool_count = self.transport.pool_count;
        }
        if self.dynamic_services || compression == self.transport.compression.unwrap_or_default() {
            next.transport.compression = self.transport.compression;
        }
        for (field, unchanged) in [
            ("local_reload", self.local_reload && next.local_reload),
            ("local_status", self.local_status && next.local_status),
            ("server", self.server == next.server),
            ("server_name", self.server_name == next.server_name),
            ("dynamic_ports", self.dynamic_ports == next.dynamic_ports),
            ("auto_renew_device", self.auto_renew_device == next.auto_renew_device),
            ("reload_ca_on_reconnect", self.reload_ca_on_reconnect == next.reload_ca_on_reconnect),
            ("dynamic_services", self.dynamic_services == next.dynamic_services),
            ("dynamic_pool", self.dynamic_pool == next.dynamic_pool),
            ("dynamic_pool_limit", self.dynamic_pool_limit == next.dynamic_pool_limit),
            ("dynamic_backends", self.dynamic_plugins == next.dynamic_plugins),
        ] {
            if !unchanged {
                return Err(reload::restart(field));
            }
        }
        if self.transport.fixed_pool() != next.transport.fixed_pool() {
            return Err(invalid("transport.pool_count", "dynamic_pool is disabled. Restore pool_count or restart rfrpc with dynamic_pool = true to enable online changes"));
        }
        if self.transport.compression != next.transport.compression {
            return Err(invalid("transport.compression", "dynamic_services is disabled. Restore compression or restart rfrpc with dynamic_services = true to enable online changes"));
        }
        if let Some(field) = reload::client_startup_change(self, &next) {
            return Err(reload::restart(field));
        }
        if !self.dynamic_services && (next.access != self.access || next.services.len() != active.len()) {
            return Err(invalid(if next.access != self.access { "access" } else { "services" },
                "restart rfrpc with dynamic_services = true to add or remove services or change access listeners"));
        }
        crate::private::validate_access(self, &next.access)?;
        let mut changes = Vec::with_capacity(next.services.len());
        let mut checks = ServiceChecks::default();
        let file_services = next.services.len() - store.map_or(0, store::Snapshot::service_count);
        for (i, mut b) in next.services.into_iter().enumerate() {
            let field = |key: &str| Field(format!("services[{i}].{key}"));
            if b.kind.private() { crate::private::check_identity(self)?; }
            if b.direct {
                crate::private::check_direct(self, b.kind.supports_direct()).with_context(|| field("direct"))?;
            }
            let current = active.iter().find(|a| a.name == b.name);
            let setting = checks.validate(&mut b, i, self.transport.encryption, self.auth.is_none() && self.tls.is_some(),
                current.map(|s| s.as_ref()))?;
            if !self.dynamic_services && (active[i].name != b.name || active[i].port != b.port) {
                return Err(anyhow::Error::new(Hint("start rfrpc with dynamic_services = true to change service names, order or ports"))
                    .context(field(if active[i].name != b.name { "name" } else { "port" })));
            }
            let template = current.map(|s| s.as_ref()).or_else(||
                self.services.iter().find(|s| i < file_services && !self.dynamic_plugins && s.name == b.name));
            if let Some(a) = template {
                if a.peer != b.peer {
                    return Err(anyhow::Error::new(crate::vnet::RestartRequired).context(field("peer")));
                }
                for (key, unchanged) in [
                    ("type", a.kind == b.kind),
                    ("direct", a.direct == b.direct),
                    ("proxy_protocol", a.proxy_protocol == b.proxy_protocol),
                    ("report_backend", a.report_backend == b.report_backend),
                ] {
                    if !unchanged {
                        return Err(reload::restart(field(key).0));
                    }
                }
                if a.https_input != b.https_input {
                    return Err(invalid(field(setting).0, "restart rfrpc to change where visitor TLS terminates"));
                }
                if !self.dynamic_plugins && a.plugin != b.plugin {
                    return Err(invalid(field(setting).0, "restart rfrpc with dynamic_backends = true to change backend settings"));
                }
                if !self.dynamic_services && a.multiplex != b.multiplex {
                    return Err(invalid(field("multiplex").0, "restart rfrpc with dynamic_services = true to change the service transport"));
                }
                if !self.dynamic_services && !a.same_compression(&b) {
                    return Err(invalid(field("compression").0, "restart rfrpc with dynamic_services = true to change service compression"));
                }
            }
            if self.dynamic_plugins {
                b.prepare_bridge(file).with_context(|| field(setting))?;
                if let Some(a) = current.filter(|a| a.same_plugin(&b)) {
                    if a.target == b.target && a.port == b.port && a.multiplex == b.multiplex && a.same_compression(&b) {
                        changes.push(a.clone());
                        continue;
                    }
                    b.plugin_stop = a.plugin_stop.clone();
                    if a.port == b.port { b.request_route = a.request_route.clone(); }
                    b.visitor = a.visitor.clone();
                    b.handler = a.handler.clone();
                } else {
                    b.plugin_stop = Some(tokio::sync::watch::channel(false).0);
                }
                changes.push(std::sync::Arc::new(b));
                continue;
            }
            if let Some(a) = template {
                b.visitor = a.visitor.clone();
                b.handler = a.handler.clone();
                b.bridge_tls = a.bridge_tls.clone();
                b.backend_ca = a.backend_ca;
                if a.target_per_request() {
                    b.request_route = if current.is_some() && a.port == b.port {
                        a.request_route.clone()
                    } else { Some(std::sync::Arc::new(())) };
                }
            } else {
                if b.plugin.is_some() {
                    return Err(invalid(field(setting).0, "restart rfrpc with dynamic_backends = true to add a built-in backend"));
                }
            }
            if b.handler.is_some() || b.kind == ServiceKind::Vnet {
                ensure!(b.target.is_empty(), "this plugin does not use a target");
            } else {
                b.check_target().with_context(|| field("target"))?;
            }
            if let Some(a) = current.filter(|a| a.target == b.target && a.port == b.port && a.multiplex == b.multiplex && a.same_compression(&b)) {
                changes.push(a.clone());
            } else {
                b.bridge = b.bridge_for(&b.target).with_context(|| field(setting))?;
                changes.push(std::sync::Arc::new(b));
            }
        }
        if self.dynamic_services {
            for service in &mut changes {
                let Some(next) = std::sync::Arc::get_mut(service) else { continue };
                if next.can_share_http() {
                    let epoch = active.iter().find(|s| s.name == next.name)
                        .and_then(|s| s.http_epoch).unwrap_or_default();
                    next.http_epoch = Some(epoch.checked_add(1).context("HTTP service revision exhausted")?);
                }
            }
        }
        Ok((compression, pool_count, auto_pool, changes, next.access))
    }

    /// Read the local endpoint setting without opening TLS, SCRAM or plugin files.
    pub fn local_status_enabled(path: &Path) -> Result<bool> {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(default = "default_local_status")]
            local_status: bool,
        }
        Ok(read::<Settings>(path)?.local_status)
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        source::parse(path, text, |c: &mut Self| c.validate(path))
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_policy(path, Default::default())
    }

    pub fn load_with_policy(path: &Path, exec: rfrp_config::compat::ExecPolicy) -> Result<Self> {
        let c = source::load(path, |c: &mut Self| {
            if let Some(auth) = &mut c.auth { auth.exec = exec; }
            c.validate(path)
        })?;
        if let Some(auth) = &c.auth { auth.check_config(path)?; }
        Ok(c)
    }

    fn validate(&mut self, path: &Path) -> Result<()> {
        check_native(self.schema_version, self.mode.as_deref())?;
        for (name, enabled, needs, available) in [
            ("local_reload", self.local_reload, "local_status", self.local_status),
            ("dynamic_services", self.dynamic_services, "local_reload", self.local_reload),
            ("store_file", self.store_file.is_some(), "dynamic_services", self.dynamic_services),
            ("dynamic_pool", self.dynamic_pool, "local_reload", self.local_reload),
            ("dynamic_backends", self.dynamic_plugins, "local_reload", self.local_reload),
        ] {
            if enabled && !available {
                return Err(anyhow::anyhow!("{name} requires {needs} = true at the top of the client configuration")
                    .context(Field(name.into())));
            }
        }
        self.check_entry_counts()?;
        if let Some(file) = &self.store_file {
            let store = store::Snapshot::load(path, file).context(Field("store_file".into()))?;
            store.append(self).context(Field("store_file".into()))?;
            self.store = Some(std::sync::Arc::new(store));
        }
        self.validate_connection(path)?;
        if let Some(auth) = &mut self.auth {
            auth.load(path, None)?;
            if self.auto_renew_device && !(auth.method() == "mtls" && auth.name().is_some()
                && self.tls.as_ref().is_some_and(|tls| !tls.ca_file.as_os_str().is_empty())) {
                return Err(invalid("auto_renew_device", "auto_renew_device requires a named mTLS account and a locally trusted enrollment CA in tls.ca_file. Otherwise disable this option"));
            }
            if self.reload_ca_on_reconnect && auth.method() != "mtls" {
                return Err(invalid("reload_ca_on_reconnect", "reload_ca_on_reconnect requires mTLS. Remove it for Token or OIDC authentication"));
            }
            // A process-local label survives reconnects and reloads. Only the
            // account's own credentials can select an authorization policy.
            if self.client_id.is_none() {
                self.generated_instance = true;
                self.client_id = Some(format!("client-{:032x}", rand::random::<u128>()));
            }
            if !self.client_id.as_deref().is_some_and(crate::scram::valid_name) {
                return Err(anyhow::anyhow!("set client_id at the top of the file. Use 1–64 ASCII letters, digits, '.', '_' or '-'")
                    .context(Field("client_id".into())));
            }
        } else if self.client_id.is_some() {
            return Err(invalid("client_id", "client_id requires an account under [auth]. For standalone mTLS or SCRAM remove client_id and use the device grant name"));
        }
        self.dial = crate::dial::Plan::prepare(path, self)?;
        if self.tls.is_none() && (self.reload_ca_on_reconnect || self.auto_renew_device) {
            return Err(invalid(if self.reload_ca_on_reconnect { "reload_ca_on_reconnect" } else { "auto_renew_device" },
                "certificate updates require native TLS. Remove this option for plaintext SCRAM"));
        }
        if self.transport.encryption == Encryption::Off {
            let creds = self.scram.as_mut().ok_or_else(|| invalid("transport.encryption",
                "encryption = 'off' requires [scram] with username and password_file. Generate the matching gateway grant with 'rfrps id scram --help'"))?;
            if !crate::scram::valid_name(&creds.username) {
                return Err(invalid("scram.username", "invalid SCRAM username. Use the gateway grant name, with 1–64 ASCII letters, digits, '.', '_' or '-'"));
            }
            let bytes = credential_path(path, &creds.password_file).and_then(|file| read_credential(&file))
                .context(Field("scram.password_file".into()))?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| invalid("scram.password_file", "use the plain text password file generated by rfrps id scram"))?
                .trim_end_matches(['\r', '\n']);
            if !(32..=512).contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(invalid("scram.password_file", "SCRAM password requires 32-512 printable non-space ASCII characters. Use the password file generated by rfrps id scram"));
            }
            creds.password = text.to_owned();
        }
        let mut checks = ServiceChecks::default();
        for (index, service) in self.services.iter().enumerate().filter(|(_, s)| s.direct) {
            crate::private::check_direct(self, service.kind.supports_direct())
                .with_context(|| Field(format!("services[{index}].direct")))?;
        }
        for (index, service) in self.services.iter_mut().enumerate() {
            let field = |key: &str| Field(format!("services[{index}].{key}"));
            let setting = checks.validate(service, index, self.transport.encryption, self.auth.is_none() && self.tls.is_some(), None)?;
            service.prepare_bridge(path).with_context(|| field(setting))?;
            if (!self.local_reload || self.dynamic_services) && service.can_share_http() {
                service.http_epoch = Some(1);
            }
            if service.target_per_request() && !self.local_reload {
                return Err(invalid(format!("services[{index}].{setting}.target_per_request"),
                    "target_per_request requires local_reload = true at the top of the client configuration"));
            }
            if self.dynamic_plugins { service.plugin_stop = Some(tokio::sync::watch::channel(false).0); }
        }
        crate::vnet::validate(self)?;
        crate::private::validate_client(self)?;
        crate::session::validate_initial_login(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TLS: &str = "[tls]\ncert_file='cert.pem'\nkey_file='key.pem'\nca_file='ca.pem'\n";

    #[test]
    fn credential_conflicts_keep_fields_and_static_guidance_without_secrets() {
        let key = "secret-test-material-4387";
        let file = Path::new("sensitive-parent/gateway.toml");
        let config = format!(
            "[auth]\ntoken='{key}'\n[auth.users.'lab.west']\ntoken='{key}'\n"
        );
        let error = ServerConfig::parse(file, &config).err().expect("duplicate Token");
        let message = reload::gateway_error(error).to_string();
        assert!(message.contains("auth.users.lab.west.token"));
        assert!(message.contains("line 4") && message.contains("duplicate credential"));
        assert!(!message.contains(key) && !message.contains("sensitive-parent"));
    }

    #[test]
    fn oidc_conflicts_redact_endpoints_and_secrets_in_both_diagnostics() {
        let file = Path::new("confidential/client.toml");
        let text = concat!(
            "server='localhost:7443'\n[tls]\nca_file='trust.pem'\n",
            "[auth]\nmethod='oidc'\n[auth.oidc]\n",
            "token_endpoint='https://secret-host.test/issue?token=secret-query'\n",
            "client_id='secret-app'\nclient_secret_file='secret-path'\n",
        );
        let error = ClientConfig::parse(file, text).err().expect("invalid OIDC endpoint");
        let local = format!("{error:#}");
        let ipc = reload_error(error, false).to_string();
        for message in [&local, &ipc] {
            assert!(message.contains("auth.oidc.token_endpoint") && message.contains("line 7"));
            assert!(message.contains("HTTPS") && !message.contains("secret-"));
        }
        assert!(!ipc.contains("confidential"));
    }
    #[test]
    fn codec_capacity_is_only_a_process_option() {
        let text = "[transport]\ncodec_capacity=9\n";
        for error in [
            ClientConfig::parse(Path::new("client.toml"), text).err().unwrap(),
            ServerConfig::parse(Path::new("gateway.toml"), text).err().unwrap(),
        ] {
            let message = format!("{error:#}");
            assert!(message.contains("--codec-capacity") && message.contains("codec_capacity"), "{message}");
        }
    }

    #[test]
    fn http_origin_pool_requires_explicit_bridge_and_tracks_the_target() {
        let site = "name='site'\ntype='http'\nport=18080\ntarget='http://localhost:8080'\n";
        for (settings, enabled) in [("", false), ("[http]\n", true)] {
            let mut service: Service = toml::from_str(&format!("{site}{settings}")).unwrap();
            service.resolve_target().unwrap();
            service.prepare_bridge(Path::new("client.toml")).unwrap();
            assert_eq!(service.bridge.is_some(), enabled);
            if let Some(bridge) = &service.bridge {
                let other = service.bridge_for("localhost:8081").unwrap().unwrap();
                assert!(!std::sync::Arc::ptr_eq(bridge, &other));
            }
        }
    }

    #[test]
    fn automatic_ports_must_be_explicit_and_dedicated() {
        for (kind, field, valid) in [
            ("tcp", "port=0", true), ("udp", "listen=':0'", true),
            ("tcp", "", false), ("udp", "", false),
            ("http", "port=0", false), ("https", "port=0", false),
            ("tcpmux", "port=0", false), ("ptcp", "port=0", false),
            ("pudp", "listen=':0'", false),
        ] {
            let service: Service = toml::from_str(&format!("name='svc'\ntype='{kind}'\n{field}")).unwrap();
            let mut used = HashSet::new();
            assert_eq!(service.check_port(&mut used).is_ok(), valid);
            assert!(used.is_empty());
        }
    }

    #[test]
    fn native_metrics_reserve_the_enabled_port_on_every_policy_path() {
        let path = Path::new("gateway.toml");
        let granted = format!("[auth]\ntoken='{}'\nallow_ports=['9089-9091']\n[auth.users.office]\ntoken='{}'\n",
            crate::token::generate().unwrap().as_str(), crate::token::generate().unwrap().as_str());
        let active = ServerConfig::parse(path, &format!("{granted}[metrics]\nenabled=true")).unwrap();
        let off = ServerConfig::parse(path, &format!("{granted}[metrics]\nlisten='127.0.0.1:9090'")).unwrap();
        assert!(off.metrics.is_none());
        assert_eq!(off.startup_change(&active), Some("metrics.enabled"));
        for (_, user) in active.auth.as_ref().unwrap().accounts() {
            assert_eq!(&*user.ports(), &[9089, 9091]);
        }
        let grants = format!("{TLS}[[grants]]\nname='test'\nfingerprint='{}'\nports=[9090]\n", "ab".repeat(32));
        let err = ServerConfig::parse(path, &format!("{grants}[metrics]\nenabled=true")).err().unwrap();
        assert!(format!("{err:#}").contains("grants[0].ports"));
    }

    #[test]
    fn native_defaults_and_relative_paths() {
        let mut c: ClientConfig = toml::from_str(&format!("server='[::1]:7443'\n{TLS}[[services]]\nname='web'\nlisten=':6000'\ntarget='localhost:3000'")).unwrap();
        c.validate(Path::new("etc/agent.toml")).unwrap();
        assert_eq!(c.server_name, "::1");
        assert_eq!(c.services[0].port, Some(6000));
        assert_eq!(c.transport.compression.unwrap_or_default(), Compression::Auto);
        assert_eq!(c.tls.unwrap().key_file, Path::new("etc/key.pem"));
    }

    #[test]
    fn local_quic_requires_all_routes_to_disable_compression() {
        let mut cfg: ClientConfig = toml::from_str(concat!(
            "server='localhost:7443'\n[transport]\nprotocol='quic'\n",
            "[[services]]\nname='a'\nport=6000\ntarget='localhost:80'\n",
            "[[services]]\nname='b'\nport=6001\ntarget='localhost:81'\n",
        )).unwrap();
        assert!(!cfg.prefer_local_quic());
        cfg.transport.compression = Some(Compression::Off);
        assert!(cfg.prefer_local_quic());
        cfg.services[0].compression = Some(Compression::On);
        assert!(!cfg.prefer_local_quic());
        cfg.services[0].compression = Some(Compression::Off);
        cfg.transport.compression = Some(Compression::Auto);
        assert!(!cfg.prefer_local_quic());
        cfg.services[1].compression = Some(Compression::Off);
        assert!(cfg.prefer_local_quic());
        cfg.access.push(toml::from_str("provider='peer'\nservice='test'\ntype='ptcp'").unwrap());
        assert!(!cfg.prefer_local_quic());
        cfg.transport.compression = Some(Compression::Off);
        assert!(cfg.prefer_local_quic());
        cfg.transport.protocol = Protocol::Tcp;
        assert!(!cfg.prefer_local_quic());
    }

    #[test]
    fn native_backend_selection_is_independent_of_transport() {
        for (kind, target, extra, expected) in [
            ("http", "http://localhost:8080", "", None),
            ("https", "http://localhost:8080", "", None),
            ("https", "localhost:443", "", None),
            ("http", "http://localhost:8080", "[services.http]\nhost_header_rewrite='origin.test'", Some("http2http")),
            ("tcp", "", "[services.forward]\nprotocol='socks5'\nuser='user'\npassword='pass'\nallow_targets=['127.0.0.1:80']", Some("socks5")),
            ("tcp", "", "[services.forward]\nprotocol='http'\nuser='user'\npassword='pass'\nallow_targets=['127.0.0.1:80']", Some("http_proxy")),
        ] {
            let config = format!("server='[::1]:7443'\n{TLS}[[services]]\nname='web'\ntype='{kind}'\nport=6000\ntarget='{target}'\n{extra}");
            let c = ClientConfig::parse(Path::new("client.toml"), &config).unwrap();
            assert_eq!(c.transport.encryption, Encryption::Required);
            assert_eq!(c.services[0].plugin_name(), expected);
        }
    }

    #[test]
    fn reject_ambiguous_grants_and_plaintext() {
        let line = format!(
            "[[grants]]\nname='a'\nfingerprint='{}'\nports=[6000]\n",
            "ab".repeat(32)
        );
        let mut c: ServerConfig = toml::from_str(&format!(
            "{TLS}{line}{}",
            line.replace("name='a'", "name='b'")
        ))
        .unwrap();
        assert!(c.validate(Path::new("gateway.toml")).is_err());
        let mut c: ServerConfig =
            toml::from_str(&format!("{TLS}[transport]\nencryption='off'")).unwrap();
        assert!(c.validate(Path::new("gateway.toml")).is_err());
    }
}
