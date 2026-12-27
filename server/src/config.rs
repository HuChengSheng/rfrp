use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_rustls::{rustls, TlsAcceptor};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::server::WebPkiClientVerifier;

// Preserve the old aggregate registration bound (256 sessions x 64 proxies).
pub(crate) const MAX_GATEWAY_PROXIES: usize = 16_384;

fn default_proxy_limit() -> usize { MAX_GATEWAY_PROXIES }

fn session_limit<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(input).map(Some)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Tls {
    force: Option<bool>,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    trusted_ca_file: Option<PathBuf>,
    use_system_ca: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct Transport {
    quic: frp_wire::quic::Options,
    tcp_mux: Option<bool>,
    tcp_mux_keepalive_interval: rfrp_config::compat::TcpMuxKeepalive,
    tcp_keepalive: rfrp_config::compat::TcpKeepalive,
    max_pool_count: i64,
    heartbeat_timeout: i64,
    tls: Tls,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub ssh_tunnel_gateway: crate::session::ssh::Settings,
    #[serde(default)]
    pub http_plugins: crate::plugins::Plugins,
    #[serde(default)]
    pub web_server: crate::web_config::WebServer,
    #[serde(default)]
    pub metrics_server: rfrp_native::metrics::Config,
    #[serde(default)]
    pub enable_prometheus: bool,
    #[serde(default)]
    pub log: rfrp_config::logging::Log,
    #[serde(default)]
    pub quic_bind_port: u16,
    #[serde(default)]
    pub kcp_bind_port: u16,
    detailed_errors_to_client: Option<bool>,
    #[serde(default = "frp_wire::udp_v1::default_packet_size")]
    pub udp_packet_size: usize,
    #[serde(default = "crate::udp::default_limit")]
    pub rfrp_max_udp_sources_per_proxy: usize,
    #[serde(default, deserialize_with = "session_limit")]
    pub rfrp_max_udp_sources_per_client: Option<usize>,
    #[serde(default, rename = "vhostHTTPPort")]
    pub http_port: u16,
    #[serde(default, rename = "custom404Page")]
    pub custom_404_page: PathBuf,
    #[serde(default, rename = "vhostHTTPTimeout")]
    http_timeout_seconds: i64,
    #[serde(default, rename = "vhostHTTPSPort")]
    pub https_port: u16,
    #[serde(default, rename = "tcpmuxHTTPConnectPort")]
    pub tcpmux_port: u16,
    #[serde(default)]
    pub tcpmux_passthrough: bool,
    #[serde(default)]
    pub sub_domain_host: String,
    #[serde(default)]
    pub allow_ports: crate::ports::PortPolicy,
    #[serde(default)]
    pub max_ports_per_client: i64,
    #[serde(default = "default_proxy_limit")]
    pub rfrp_max_proxies: usize,
    #[serde(default)]
    pub rfrp_accept_backend_reports: bool,
    #[serde(default, rename = "rfrpH2WebSocket")]
    pub rfrp_h2_websocket: bool,
    #[serde(default, rename = "rfrpVhostTLS")]
    pub vhost_tls: Option<crate::vhost::termination::Settings>,
    #[serde(default, rename = "rfrpGatewayCAFile")]
    gateway_ca_file: Option<PathBuf>,
    #[serde(default, deserialize_with = "session_limit")]
    rfrp_max_proxies_per_client: Option<usize>,
    #[serde(default)]
    pub user_conn_timeout: i64,
    #[serde(default)]
    nathole_analysis_data_reserve_hours: i64,
    #[serde(default = "any_ip", deserialize_with = "bind_ip")]
    pub bind_addr: IpAddr,
    #[serde(default = "default_port")]
    pub bind_port: u16,
    #[serde(default, deserialize_with = "optional_ip")]
    pub proxy_bind_addr: Option<IpAddr>,
    #[serde(default)]
    pub auth: rfrp_config::compat::AuthConfig<frp_auth::ServerSettings>,
    #[serde(skip)]
    pub oidc: Option<frp_auth::Verifier>,
    #[serde(default)]
    transport: Transport,
}

fn any_ip() -> IpAddr {
    Ipv4Addr::UNSPECIFIED.into()
}
fn optional_ip<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<IpAddr>, D::Error> {
    Option::<String>::deserialize(input)?.filter(|s| !s.is_empty())
        .map(|s| s.parse().map_err(serde::de::Error::custom)).transpose()
}
fn bind_ip<'de, D: serde::Deserializer<'de>>(input: D) -> Result<IpAddr, D::Error> {
    let value = String::deserialize(input)?;
    if value.is_empty() { Ok(any_ip()) } else { value.parse().map_err(serde::de::Error::custom) }
}
fn default_port() -> u16 {
    7000
}

impl Config {
    pub fn load(path: &Path, options: rfrp_config::compat::ConfigOptions) -> Result<Self> {
        Self::load_checked(path, options, None)
    }

    pub(crate) fn load_checked(path: &Path, options: rfrp_config::compat::ConfigOptions,
                               audit: Option<&mut rfrp_config::compat::UpstreamCheck>) -> Result<Self> {
        let cfg: Self = rfrp_config::compat::read_root_checked(path, rfrp_config::compat::Role::Server,
                                                             options.strict, audit)?;
        cfg.complete(options)
    }

    pub(crate) fn complete(self, options: rfrp_config::compat::ConfigOptions) -> Result<Self> {
        let mut cfg = self;
        if cfg.bind_port == 0 { cfg.bind_port = default_port(); }
        if cfg.udp_packet_size == 0 { cfg.udp_packet_size = frp_wire::udp_v1::default_packet_size(); }
        cfg.web_server.validate()?;
        cfg.metrics_server.validate(cfg.web_server.host(), cfg.web_server.port)?;
        cfg.quic().transport()?;
        cfg.transport.tcp_keepalive.validate().context("invalid transport.tcpKeepalive")?;
        cfg.transport.tcp_mux_keepalive_interval.validate()?;
        ensure!((1..=MAX_GATEWAY_PROXIES).contains(&cfg.rfrp_max_proxies),
            "rfrpMaxProxies must be between 1 and {MAX_GATEWAY_PROXIES}");
        ensure!((1..=cfg.rfrp_max_proxies).contains(&cfg.proxy_limit_per_client()),
            "rfrpMaxProxiesPerClient must be between 1 and rfrpMaxProxies");
        ensure!(cfg.transport.max_pool_count >= 0, "transport.maxPoolCount must be non-negative");
        if cfg.transport.max_pool_count == 0 {
            cfg.transport.max_pool_count = 5;
        }
        if cfg.user_conn_timeout == 0 {
            cfg.user_conn_timeout = 10;
        }
        ensure!(cfg.user_conn_timeout <= i64::MAX / 1_000_000_000,
            "userConnTimeout exceeds the supported duration in seconds");
        // frps v0.72.0 converts the configured hours to signed nanoseconds.
        const MAX_HOURS: i64 = i64::MAX / 3_600_000_000_000;
        ensure!((0..=MAX_HOURS).contains(&cfg.nathole_analysis_data_reserve_hours),
            "natholeAnalysisDataReserveHours must be between 0 and {MAX_HOURS}");
        if cfg.nathole_analysis_data_reserve_hours == 0 {
            cfg.nathole_analysis_data_reserve_hours = 7 * 24;
        }
        if !cfg.sub_domain_host.is_empty() {
            cfg.sub_domain_host = crate::vhost::domain(&cfg.sub_domain_host)
                .context("invalid subDomainHost")?;
        }
        ensure!((1..=frp_wire::MAX_UDP_PAYLOAD).contains(&cfg.udp_packet_size), "udpPacketSize outside supported range (1..=65507)");
        ensure!((1..=crate::udp::default_limit()).contains(&cfg.rfrp_max_udp_sources_per_proxy),
                "rfrpMaxUdpSourcesPerProxy must be between 1 and 128");
        ensure!(cfg.rfrp_max_udp_sources_per_client.is_none_or(|n|
                (1..=MAX_GATEWAY_PROXIES * crate::udp::default_limit()).contains(&n)),
                "rfrpMaxUdpSourcesPerClient must be between 1 and 2097152");
        cfg.auth.resolve(options.exec)?;
        if cfg.vhost_tls.is_some() {
            ensure!(cfg.tls_required(), "rfrpVhostTLS requires enforced transport TLS");
            ensure!(cfg.auth.method() == "oidc" || cfg.auth.has_startup_token(),
                    "rfrpVhostTLS requires a nonempty token or OIDC");
        }
        if let Some(settings) = &mut cfg.vhost_tls {
            ensure!(cfg.http_port == 0, "rfrpVhostTLS requires vhostHTTPPort to be disabled");
            ensure!(![cfg.bind_port, cfg.https_port, cfg.tcpmux_port, cfg.web_server.port,
                      cfg.metrics_server.port, cfg.ssh_tunnel_gateway.bind_port].contains(&settings.port),
                    "rfrpVhostTLS requires a dedicated TCP port");
            settings.prepare().context("rfrpVhostTLS")?;
        }
        ensure!(!cfg.rfrp_h2_websocket || cfg.http_mapping_port() != 0,
                "rfrpH2WebSocket requires vhostHTTPPort or rfrpVhostTLS");
        if cfg.rfrp_accept_backend_reports {
            ensure!(cfg.tls_required(), "rfrpAcceptBackendReports requires enforced TLS");
            ensure!(cfg.auth.method() == "oidc" || cfg.auth.has_startup_token(),
                    "rfrpAcceptBackendReports requires a nonempty token or OIDC");
        }
        cfg.ssh_tunnel_gateway.validate(&cfg.auth)?;
        if cfg.auth.method() == "oidc" {
            cfg.oidc = Some(frp_auth::Verifier::new(cfg.auth.oidc.as_ref().context("missing OIDC config")?)?);
        }
        ensure!(!cfg.transport.tls.use_system_ca, "transport.tls.useSystemCa is only supported in frpc transport.tls");
        Ok(cfg)
    }

    pub fn proxy_ip(&self) -> IpAddr {
        self.proxy_bind_addr.unwrap_or(self.bind_addr)
    }

    pub(crate) fn http_mapping_port(&self) -> u16 {
        self.vhost_tls.as_ref().map_or(self.http_port, |settings| settings.port)
    }

    pub(crate) async fn load_startup_token(&mut self) -> Result<()> {
        self.auth.load_startup_token().await?;
        self.ssh_tunnel_gateway.validate(&self.auth)?;
        if self.auth.method() != "oidc" && self.auth.token.is_empty() {
            ensure!(self.vhost_tls.is_none(), "rfrpVhostTLS requires a nonempty token or OIDC");
            ensure!(!self.rfrp_accept_backend_reports, "rfrpAcceptBackendReports requires a nonempty token or OIDC");
        }
        Ok(())
    }

    pub(crate) fn proxy_limit_per_client(&self) -> usize {
        self.rfrp_max_proxies_per_client.unwrap_or(self.rfrp_max_proxies)
    }

    pub(crate) fn port_slots(&self) -> Option<Arc<tokio::sync::Semaphore>> {
        // Even i64::MAX is legal upstream. Bound the semaphore on 32-bit targets too.
        (self.max_ports_per_client > 0).then(|| {
            let n = self.max_ports_per_client.min(MAX_GATEWAY_PROXIES as i64);
            Arc::new(tokio::sync::Semaphore::new(n as usize))
        })
    }

    pub(crate) fn quota_info(&self) -> serde_json::Value {
        serde_json::json!({
            "mode": "frp",
            "maxPortsPerClient": self.max_ports_per_client,
            "rfrpMaxProxies": self.rfrp_max_proxies,
            "rfrpMaxProxiesPerClient": self.proxy_limit_per_client(),
            "rfrpMaxUdpSourcesPerProxy": self.rfrp_max_udp_sources_per_proxy,
            "rfrpMaxUdpSourcesPerClient": self.rfrp_max_udp_sources_per_client,
        })
    }

    pub fn nathole_retention_hours(&self) -> u64 {
        self.nathole_analysis_data_reserve_hours as u64
    }

    pub fn nathole_retention(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.nathole_retention_hours() * 3600)
    }

    pub fn tcp_mux(&self) -> bool {
        self.transport.tcp_mux.unwrap_or(true)
    }

    pub fn tcp_mux_keepalive_interval(&self) -> std::time::Duration {
        self.transport.tcp_mux_keepalive_interval.interval()
    }

    pub fn quic(&self) -> frp_wire::quic::Options { self.transport.quic }

    pub fn max_pool_count(&self) -> i64 {
        self.transport.max_pool_count
    }

    pub fn tcp_keepalive(&self) -> rfrp_config::compat::TcpKeepalive {
        self.transport.tcp_keepalive
    }

    pub fn detailed_errors_to_client(&self) -> bool {
        self.detailed_errors_to_client.unwrap_or(true)
    }

    pub fn http_header_timeout(&self) -> std::time::Duration {
        let seconds = if self.http_timeout_seconds > 0 {
            self.http_timeout_seconds as u64
        } else {
            60
        };
        std::time::Duration::from_secs(seconds)
    }

    pub fn heartbeat_timeout(&self) -> Option<std::time::Duration> {
        let seconds = match self.transport.heartbeat_timeout {
            0 if !self.tcp_mux() => 90,
            value => value,
        };
        (seconds > 0).then(|| std::time::Duration::from_secs(seconds as u64))
    }

    pub fn requires_client_certificate(&self) -> bool {
        self.transport.tls.trusted_ca_file.is_some()
    }

    pub fn tls_required(&self) -> bool {
        self.transport.tls.force.unwrap_or(true) || self.requires_client_certificate()
    }

    pub fn acceptor(&self) -> Result<(TlsAcceptor, rfrp_native::tls::Certificate,
                                     Option<Arc<crate::tls_rotation::Rotation>>)> {
        let tls = &self.transport.tls;
        let builder = rustls::ServerConfig::builder();
        let mut client_ca_count = 0;
        let builder = match &tls.trusted_ca_file {
            Some(path) => {
                let roots = rfrp_native::tls::trust_roots(path).context("loading transport.tls.trustedCaFile")?;
                client_ca_count = roots.len();
                builder.with_client_cert_verifier(WebPkiClientVerifier::builder(Arc::new(roots)).build()?)
            }
            None => builder.with_no_client_auth(),
        };
        if let Some(issuer) = &self.gateway_ca_file {
            let (Some(cert), Some(key)) = (&tls.cert_file, &tls.key_file) else {
                bail!("rfrpGatewayCAFile requires transport.tls.certFile and keyFile");
            };
            let rotation = crate::tls_rotation::Rotation::new(
                issuer, cert, key, client_ca_count, self.log.clone())?;
            let active = rotation.certificate();
            let mut config = builder.with_cert_resolver(rotation.clone());
            // Every new handshake must see the active certificate, even if
            // a client kept a session ticket from before the reload.
            config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
            config.send_tls13_tickets = 0;
            return Ok((TlsAcceptor::from(Arc::new(config)), active, Some(rotation)));
        }
        let (certs, key) = match (&tls.cert_file, &tls.key_file) {
            (Some(cert), Some(key)) => (
                rfrp_native::tls::certificates(cert)?,
                rfrp_native::tls::private_key(key)?,
            ),
            (None, None) => {
                let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
                let key = PrivatePkcs8KeyDer::from(pair.key_pair.serialize_der()).into();
                (vec![pair.cert.der().clone()], key)
            }
            _ => bail!("configure both transport.tls.certFile and keyFile"),
        };
        let active = rfrp_native::tls::Certificate::from_chain(&certs, tls.cert_file.is_none())?;
        let config = builder.with_single_cert(certs, key)?;
        Ok((TlsAcceptor::from(Arc::new(config)), active, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rfrp_config::compat::ConfigOptions;
    use std::{fs, io::Write};

    fn load(input: &str, extension: &str) -> Result<Config> {
        let path = std::env::temp_dir().join(format!("xtcp-{}.{extension}", rand::random::<u64>()));
        let mut file = fs::File::create_new(&path)?;
        file.write_all(input.as_bytes())?;
        drop(file);
        let cfg = Config::load(&path, ConfigOptions { strict: true, exec: Default::default() });
        fs::remove_file(path)?;
        cfg
    }

    #[test]
    fn xtcp_retention_loads_defaults_and_explicit_hours() {
        for (extension, input, hours) in [
            ("toml", "bindPort = 7000", 168),
            ("json", r#"{"natholeAnalysisDataReserveHours":0}"#, 168),
            ("toml", "natholeAnalysisDataReserveHours = 2562047", 2_562_047),
            ("ini", "[common]\nnat_hole_analysis_data_reserve_hours = 0", 168),
            ("ini", "[common]\nnat_hole_analysis_data_reserve_hours = 2", 2),
        ] {
            let cfg = load(input, extension).unwrap();
            assert_eq!(cfg.nathole_retention_hours(), hours);
            assert_eq!(cfg.nathole_retention().as_secs(), hours * 3600);
        }
    }

    #[test]
    fn xtcp_retention_rejects_negative_or_overflowing_hours() {
        for hours in [-1, 2_562_048, i64::MAX] {
            for (extension, key) in [
                ("toml", "natholeAnalysisDataReserveHours"),
                ("ini", "[common]\nnat_hole_analysis_data_reserve_hours"),
            ] {
                let error = load(&format!("{key} = {hours}"), extension).err().unwrap();
                assert!(error.to_string().contains("natholeAnalysisDataReserveHours"));
            }
        }
    }
}
