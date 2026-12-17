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
        ensure!(self.mode.is_none() && !self.use_system_ca, "file mode requires native token authentication");
        let parent = file.parent().unwrap_or_else(|| Path::new("."));
        for path in [&mut self.cert_file, &mut self.key_file, &mut self.ca_file] {
            ensure!(!path.as_os_str().is_empty(), "TLS paths cannot be empty");
            *path = parent.join(&*path);
        }
        Ok(())
    }
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Transport {
    pub compression: Compression,
    pub encryption: Encryption,
    pub pool_count: Option<usize>,
    protocol: Option<String>,
}

pub(crate) const MAX_POOL_COUNT: usize = 16;

impl Transport {
    pub fn pool_limit(&self) -> usize {
        self.pool_count.unwrap_or(4)
    }

    fn validate(&self, tls: &mut Option<TlsFiles>, config: &Path, token_server: Option<bool>) -> Result<()> {
        ensure!(self.pool_count.unwrap_or_default() <= MAX_POOL_COUNT,
            "transport.pool_count must be in 0..={MAX_POOL_COUNT}");
        if let Some(server) = token_server {
            ensure!(self.encryption == Encryption::Required, "token requires TLS 1.3");
            if let Some(files) = tls {
                ensure!(files.mode.as_deref() == Some("file"), "token TLS requires explicit tls.mode = 'file'");
                let cert = !files.cert_file.as_os_str().is_empty();
                let key = !files.key_file.as_os_str().is_empty();
                let ca = !files.ca_file.as_os_str().is_empty();
                ensure!(if server { cert && key && !ca && !files.use_system_ca } else {
                    !cert && !key && (ca != files.use_system_ca)
                }, "token TLS requires gateway cert_file + key_file or client ca_file / use_system_ca");
                for p in [&mut files.cert_file, &mut files.key_file, &mut files.ca_file] {
                    if !p.as_os_str().is_empty() { *p = credential_path(config, p)?; }
                }
            }
        } else {
            match (self.encryption, tls.as_mut()) {
                (Encryption::Required, Some(files)) => files.resolve(config)?,
                (Encryption::Off, None) => {}
                (Encryption::Required, None) => bail!("native TLS requires a [tls] section"),
                (Encryption::Off, Some(_)) => {
                    bail!("remove TLS settings for an explicitly plaintext listener")
                }
            }
        }
        ensure!(
            self.protocol.as_deref().unwrap_or("tcp") == "tcp",
            "this native release supports transport.protocol = 'tcp'"
        );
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
    pub(crate) fn shared(ports: std::sync::Arc<crate::token::Ports>) -> Self {
        Self { name: "shared".into(), fingerprint: None, previous_fingerprint: None,
            previous_der: None, renewal_der: None, verifier_file: None, verifier: None,
            ports: Vec::new(), token_ports: Some(ports) }
    }
    pub(crate) fn allows(&self, port: u16) -> bool {
        self.token_ports.as_ref().map_or_else(|| self.ports.binary_search(&port).is_ok(), |p| p.allows(port))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub auth: Option<crate::token::Auth>,
    pub log: Option<crate::diagnostics::Settings>,
    #[serde(skip)]
    pub logger: crate::diagnostics::Logger,
    schema_version: Option<u32>,
    mode: Option<String>,
    #[serde(default = "default_listener")]
    pub listen: SocketAddr,
    #[serde(default = "default_proxy_bind")]
    pub proxy_bind: IpAddr,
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
    ensure!(
        version.unwrap_or(1) == 1,
        "unsupported native schema_version (expected 1)"
    );
    ensure!(mode.unwrap_or("native") == "native", "expected native mode");
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.chars().all(|c| !c.is_control())
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = zeroize::Zeroizing::new(rfrp_config::discovery::read(path)?);
    rfrp_config::discovery::decode(path, &text)
}

impl ServerConfig {
    pub(crate) fn same_server(&self, other: &Self) -> bool {
        self.listen == other.listen
            && self.auth == other.auth
            && self.log == other.log
            && self.proxy_bind == other.proxy_bind
            && self.transport == other.transport
            && self.tls == other.tls
            && self.gateway_ca_file == other.gateway_ca_file
            && self.auto_reload_tls == other.auto_reload_tls
            && self.accept_backend_reports == other.accept_backend_reports
            && self.disconnect_on_device_expiry == other.disconnect_on_device_expiry
            && self.web == other.web
            && self.schema_version.unwrap_or(1) == other.schema_version.unwrap_or(1)
            && self.mode.as_deref().unwrap_or("native") == other.mode.as_deref().unwrap_or("native")
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        let mut c: Self = rfrp_config::discovery::decode(path, text)?;
        c.validate(path)?;
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut c: Self = read(path)?;
        if let Some(auth) = &c.auth { auth.check_config(path)?; }
        c.validate(path)?;
        Ok(c)
    }

    fn validate(&mut self, path: &Path) -> Result<()> {
        check_native(self.schema_version, self.mode.as_deref())?;
        self.transport.validate(&mut self.tls, path, self.auth.as_ref().map(|_| true))?;
        if self.web.as_ref().is_some_and(|w| !w.enabled) { self.web = None; }
        if let Some(auth) = &mut self.auth {
            ensure!(self.grants.is_empty() && !self.auto_reload_tls && !self.disconnect_on_device_expiry
                && self.gateway_ca_file.is_none(), "token cannot be combined with device grants or mTLS rotation");
            auth.load(path, Some([self.listen.port(), self.web.as_ref().map_or(0, |w| w.listen.port())]))?;
        }
        if let Some(file) = &mut self.gateway_ca_file {
            ensure!(self.tls.is_some(), "gateway_ca_file requires native TLS");
            *file = credential_path(path, file)?;
        }
        ensure!(!self.disconnect_on_device_expiry || self.tls.is_some(),
                "disconnect_on_device_expiry requires native TLS");
        ensure!(!self.auto_reload_tls || self.tls.is_some(), "auto_reload_tls requires native TLS");
        ensure!(!self.accept_backend_reports || self.tls.is_some(), "accept_backend_reports requires native TLS");
        if let Some(web) = &mut self.web {
            ensure!(web.listen.port() != 0, "web.listen needs a nonzero port");
            crate::web_auth::session_lifetime(web.session_minutes)?;
            if let Some(hash) = &web.password_hash {
                ensure!(!web.user.trim().is_empty() && web.password.is_empty() && web.viewer.is_none(),
                    "password_hash requires a user, no password and no viewer");
                crate::web_auth::validate_hash(hash)?;
            }
            ensure!(self.auth.is_none() || (!web.user.trim().is_empty() && (!web.password.is_empty() || web.password_hash.is_some())),
                "native token dashboard requires administrator credentials");
            if let Some(viewer) = &web.viewer {
                viewer.validate(&web.user, &web.password)?;
            }
            if self.accept_backend_reports && (!web.user.is_empty() || !web.password.is_empty()) {
                ensure!(!web.user.trim().is_empty() && (!web.password.trim().is_empty() || web.password_hash.is_some()),
                        "native backend reports require both web.user and web.password for authenticated Web access");
            }
            for file in [&mut web.cert_file, &mut web.key_file].into_iter().flatten() {
                *file = credential_path(path, file)?;
            }
        }
        let mut certs = HashSet::new();
        let mut names = HashSet::new();
        for grant in &mut self.grants {
            ensure!(
                valid_name(&grant.name) && names.insert(&grant.name),
                "invalid or duplicate grant name"
            );
            match (self.transport.encryption, &mut grant.fingerprint, &grant.verifier_file) {
                (Encryption::Required, Some(fp), None) => {
                    ensure!(fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit()),
                            "grant fingerprint must contain 64 SHA-256 hexadecimal digits");
                    fp.make_ascii_lowercase();
                    ensure!(certs.insert(fp.clone()), "duplicate certificate fingerprint");
                }
                (Encryption::Off, None, Some(file)) => {
                    ensure!(crate::scram::valid_name(&grant.name), "invalid SCRAM username in grant");
                    grant.verifier = Some(read_verifier(&credential_path(path, file)?)?);
                }
                _ => bail!("grant requires a certificate fingerprint for TLS or a verifier_file for plaintext SCRAM"),
            }
            match (&mut grant.previous_fingerprint, &grant.previous_der, &grant.renewal_der, &grant.fingerprint) {
                (Some(prev), Some(previous), Some(encoded), Some(active)) => {
                    prev.make_ascii_lowercase();
                    ensure!(prev.len() == 64 && prev.bytes().all(|b| b.is_ascii_hexdigit())
                        && certs.insert(prev.clone()), "invalid or duplicate previous device fingerprint");
                    crate::renewal::check_delivery(previous, prev, encoded, active, &grant.name,
                        &self.tls.as_ref().context("renewal requires native TLS")?.ca_file)?;
                }
                (None, None, None, _) => {}
                _ => bail!("certificate delivery requires previous_fingerprint, previous_der, renewal_der and native TLS"),
            }
            ensure!(
                !grant.ports.is_empty() && !grant.ports.contains(&0),
                "grant requires nonzero TCP ports"
            );
            grant.ports.sort_unstable();
            grant.ports.dedup();
        }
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

fn credential_path(config: &Path, file: &Path) -> Result<PathBuf> {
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
    fs::File::open(path)?.take(4097).read_to_end(&mut bytes)?;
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

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    #[serde(default)]
    pub report_backend: bool,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(alias = "listen", deserialize_with = "service_port")]
    pub port: u16,
    #[serde(default)]
    pub target: String,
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
    pub compression: Option<Compression>,
    #[serde(default)]
    pub compressible: bool,
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum ServicePlugin {
    #[serde(rename = "static_file")]
    StaticFile {
        root: PathBuf,
        #[serde(default)] strip_prefix: String,
        #[serde(default)] user: String,
        #[serde(default)] password: String,
        #[serde(default)] list_directory: bool,
    },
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
struct ForwardConfig {
    ca_file: Option<PathBuf>,
    user: String,
    password: String,
    allow_targets: Vec<std::net::SocketAddr>,
    max_connections: Option<usize>,
}

#[derive(Clone)]
pub(crate) enum LocalHandler {
    Static(std::sync::Arc<rfrp_http::StaticFiles>),
    Http(std::sync::Arc<rfrp_http::ForwardProxy>),
    Socks(std::sync::Arc<rfrp_proxy::Socks5>),
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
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

impl Service {
    pub(crate) fn same_compression(&self, other: &Self) -> bool {
        self.compression == other.compression && self.compressible == other.compressible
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
            ServicePlugin::StaticFile { .. } => "static_file",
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

    fn prepare_bridge(&mut self, path: &Path) -> Result<()> {
        if let Some(ServicePlugin::StaticFile { root, strip_prefix, user, password, list_directory }) = &self.plugin {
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
        host(&self.target).context("invalid service target")?;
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
                credential_path(path, cert)?, credential_path(path, key)?, plugin.enable_http2.unwrap_or(true),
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
            rfrp_http::ForwardedHeaders::Remove, plugin.backend_http2,
        )?)))
    }
}

fn service_port<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Number(u16),
        Listen(String),
    }
    match Port::deserialize(d)? {
        Port::Number(p) => Ok(p),
        Port::Listen(s) => s
            .strip_prefix(':')
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| serde::de::Error::custom("expected a port or ':PORT'")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    pub auth: Option<crate::token::Auth>,
    pub client_id: Option<String>,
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
    #[serde(default)]
    pub dynamic_pool: bool,
    #[serde(default)]
    pub dynamic_pool_limit: bool,
    #[serde(default)]
    pub dynamic_compression: bool,
    #[serde(default)]
    pub dynamic_plugins: bool,
    #[serde(default)]
    pub dynamic_ports: bool,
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
    pub transport: Transport,
}

// Parse host:port without resolving it. IPv6 literals must be bracketed.
fn host(endpoint: &str) -> Result<&str> {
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
            && !host.contains(':')
            && !host.chars().any(char::is_whitespace)
            && port.parse::<u16>().is_ok_and(|p| p != 0),
        "invalid host:port endpoint"
    );
    Ok(host)
}

fn default_local_status() -> bool { true }

impl ClientConfig {
    /// Only the original TOML is accepted. New plugin dependencies require
    /// separate startup authorization. Never reread device credentials here.
    pub(crate) fn target_changes(&self, file: &Path, canonical: &Path, active: &[std::sync::Arc<Service>])
        -> Result<(Compression, usize, Vec<std::sync::Arc<Service>>)> {
        use std::io::Read;
        const LIMIT: u64 = 4 * 1024 * 1024;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let source = options.open(canonical)
            .map_err(|err| rfrp_config::discovery::read_error(canonical, err))?;
        ensure!(source.metadata()?.is_file(), "expected a regular configuration file");
        let mut raw = zeroize::Zeroizing::new(String::new());
        source.take(LIMIT + 1).read_to_string(&mut raw)?;
        ensure!(raw.len() as u64 <= LIMIT, "target reload configuration exceeds 4 MiB");
        let mut next: Self = rfrp_config::discovery::decode(file, &raw)?;
        check_native(next.schema_version, next.mode.as_deref())?;
        if let Some(next_auth) = &mut next.auth {
            next_auth.check_config(file)?;
            next_auth.load(file, None)?;
        }
        ensure!(self.auth == next.auth && self.client_id == next.client_id, "restart required for token or identity changes");
        next.transport.validate(&mut next.tls, file, next.auth.as_ref().map(|_| false))?;
        if (next.tls.is_some() || next.auth.is_some()) && next.server_name.is_empty() {
            next.server_name = host(&next.server)?.to_owned();
        }
        let credentials = match (&self.scram, &next.scram) {
            (None, None) => true,
            (Some(a), Some(b)) => a.username == b.username && a.password_file == b.password_file,
            _ => false,
        };
        // Only the two independently authorized policies may change in a
        // batch. Identity, encryption and all permission flags stay pinned.
        let compression = next.transport.compression;
        let pool_count = next.transport.pool_count.unwrap_or(1);
        if self.dynamic_pool {
            next.transport.pool_count = self.transport.pool_count;
        }
        if self.dynamic_services {
            next.transport.compression = self.transport.compression;
        }
        ensure!(self.local_reload && next.local_reload && self.local_status && next.local_status
            && self.log == next.log
            && next.server == self.server && next.server_name == self.server_name && next.tls == self.tls
            && credentials && next.transport == self.transport && next.dynamic_ports == self.dynamic_ports
            && next.auto_renew_device == self.auto_renew_device
            && next.reload_ca_on_reconnect == self.reload_ca_on_reconnect
            && next.dynamic_services == self.dynamic_services
            && next.dynamic_pool == self.dynamic_pool
            && next.dynamic_pool_limit == self.dynamic_pool_limit
            && next.dynamic_compression == self.dynamic_compression
            && next.dynamic_plugins == self.dynamic_plugins
            && (self.dynamic_services || next.services.len() == active.len())
            && next.services.len() <= 64, "only service changes are allowed");
        let mut changes = Vec::with_capacity(next.services.len());
        let mut names = HashSet::new();
        let mut ports = HashSet::new();
        for (i, mut b) in next.services.into_iter().enumerate() {
            ensure!(valid_name(&b.name) && names.insert(b.name.clone()) && b.port != 0 && ports.insert(b.port)
                    && b.kind.as_deref().unwrap_or("tcp") == "tcp", "invalid service definition");
            if !self.dynamic_services {
                ensure!(active[i].name == b.name && active[i].port == b.port, "registration changed");
            }
            let current = active.iter().find(|a| a.name == b.name);
            let template = current.map(|s| s.as_ref()).or_else(||
                self.services.iter().find(|s| !self.dynamic_plugins && s.name == b.name));
            if let Some(a) = template {
                ensure!(a.kind == b.kind && (self.dynamic_plugins || a.plugin == b.plugin) && a.report_backend == b.report_backend
                    && (self.dynamic_services || a.same_compression(&b)),
                    "service definition changed");
            }
            ensure!(!b.report_backend || (self.tls.is_some() && b.plugin.is_none()),
                    "report_backend requires native TLS and a direct TCP target");
            ensure!(!b.target.chars().any(char::is_control), "invalid service target");
            if self.dynamic_plugins {
                b.prepare_bridge(file)?;
                if let Some(a) = current.filter(|a| a.same_plugin(&b)) {
                    if a.target == b.target && a.port == b.port && a.same_compression(&b) {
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
                ensure!(b.plugin.is_none() && (!b.report_backend || self.tls.is_some()), "invalid new service");
            }
            if b.handler.is_some() {
                ensure!(b.target.is_empty(), "this plugin does not use a target");
            } else {
                host(&b.target)?;
            }
            if let Some(a) = current.filter(|a| a.target == b.target && a.port == b.port && a.same_compression(&b)) {
                changes.push(a.clone());
            } else {
                b.bridge = b.bridge_for(&b.target)?;
                changes.push(std::sync::Arc::new(b));
            }
        }
        Ok((compression, pool_count, changes))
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
        let mut c: Self = rfrp_config::discovery::decode(path, text)?;
        c.validate(path)?;
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut c: Self = read(path)?;
        if let Some(auth) = &c.auth { auth.check_config(path)?; }
        c.validate(path)?;
        Ok(c)
    }

    fn validate(&mut self, path: &Path) -> Result<()> {
        check_native(self.schema_version, self.mode.as_deref())?;
        ensure!(!self.local_reload || self.local_status, "local_reload requires local_status");
        ensure!(!self.dynamic_services || self.local_reload, "dynamic_services requires local_reload");
        ensure!(!self.dynamic_pool || self.local_reload, "dynamic_pool requires local_reload");
        ensure!(!self.dynamic_plugins || self.local_reload, "dynamic_plugins requires local_reload");
        self.transport.validate(&mut self.tls, path, self.auth.as_ref().map(|_| false))?;
        if let Some(auth) = &mut self.auth {
            ensure!(self.scram.is_none() && !self.auto_renew_device && !self.reload_ca_on_reconnect,
                "token mode requires TLS and does not use device certificate settings");
            ensure!(self.client_id.as_deref().is_some_and(crate::scram::valid_name), "missing or invalid client_id");
            auth.load(path, None)?;
        } else {
            ensure!(self.client_id.is_none(), "client_id requires auth.method = 'token'");
        }
        let server_host = host(&self.server).context("invalid gateway address")?;
        ensure!(!self.reload_ca_on_reconnect || self.tls.is_some(), "reload_ca_on_reconnect requires native TLS");
        ensure!(!self.auto_renew_device || self.tls.is_some(), "auto_renew_device requires native TLS");
        match (self.transport.encryption, self.scram.as_mut()) {
            (Encryption::Required, None) => {
                if self.server_name.is_empty() {
                    self.server_name = server_host.to_owned();
                }
                ServerName::try_from(self.server_name.as_str())
                    .context("invalid gateway TLS server_name")?;
            }
            (Encryption::Off, Some(creds)) => {
                ensure!(
                    self.server_name.is_empty(),
                    "TLS server_name does not apply to plaintext"
                );
                ensure!(
                    crate::scram::valid_name(&creds.username),
                    "invalid SCRAM username"
                );
                let bytes = read_credential(&credential_path(path, &creds.password_file)?)?;
                let text = std::str::from_utf8(&bytes)?.trim_end_matches(['\r', '\n']);
                ensure!(
                    (32..=512).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic()),
                    "SCRAM password requires 32-512 printable non-space ASCII characters"
                );
                creds.password = text.to_owned();
            }
            _ => bail!(
                "plaintext requires [scram]; encrypted mode requires certificate credentials only"
            ),
        }
        let mut names = HashSet::new();
        let mut ports = HashSet::new();
        for service in &mut self.services {
            ensure!(
                service.kind.as_deref().unwrap_or("tcp") == "tcp",
                "only TCP services are supported"
            );
            ensure!(
                valid_name(&service.name) && names.insert(service.name.clone()),
                "invalid or duplicate service name"
            );
            ensure!(
                service.port != 0 && ports.insert(service.port),
                "service ports must be nonzero and unique"
            );
            ensure!(!service.report_backend || (self.tls.is_some() && service.plugin.is_none()),
                    "report_backend requires native TLS and a direct TCP target");
            service.prepare_bridge(path)?;
            ensure!(!service.target_per_request() || self.local_reload, "target_per_request requires local_reload");
            if self.dynamic_plugins { service.plugin_stop = Some(tokio::sync::watch::channel(false).0); }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TLS: &str = "[tls]\ncert_file='cert.pem'\nkey_file='key.pem'\nca_file='ca.pem'\n";
    #[test]
    fn native_defaults_and_relative_paths() {
        let mut c: ClientConfig = toml::from_str(&format!("server='[::1]:7443'\n{TLS}[[services]]\nname='web'\nlisten=':6000'\ntarget='localhost:3000'")).unwrap();
        c.validate(Path::new("etc/agent.toml")).unwrap();
        assert_eq!(c.server_name, "::1");
        assert_eq!(c.services[0].port, 6000);
        assert_eq!(c.transport.compression, Compression::Auto);
        assert!(!c.services[0].compressible);
        assert_eq!(c.tls.unwrap().key_file, Path::new("etc/key.pem"));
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
