use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;


#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tls {
    pub cert_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub use_system_ca: bool,
    pub trusted_ca_file: Option<PathBuf>,
    pub server_name: Option<String>,
    enable: Option<bool>,
    #[serde(rename = "disableCustomTLSFirstByte")]
    pub disable_custom_tls_first_byte: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Transport {
    #[serde(default)]
    pub quic: frp_wire::quic::Options,
    #[serde(default)]
    pub tls: Tls,
    protocol: Option<String>,
    wire_protocol: Option<String>,
    #[serde(rename = "proxyURL")]
    proxy_url: Option<String>,
    #[serde(skip)]
    pub gateway_proxy: Option<crate::dial::Proxy>,
    pub tcp_mux: Option<bool>,
    #[serde(default)]
    pub tcp_mux_keepalive_interval: rfrp_config::compat::TcpMuxKeepalive,
    pub pool_count: Option<u16>,
    #[serde(default)]
    pub dial_server_timeout: i64,
    #[serde(default)]
    pub dial_server_keepalive: rfrp_config::compat::TcpKeepalive,
    #[serde(default, rename = "connectServerLocalIP")]
    pub connect_server_local_ip: String,
    #[serde(default)]
    pub heartbeat_interval: i64,
    #[serde(default)]
    pub heartbeat_timeout: i64,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HeaderOperations {
    pub set: BTreeMap<String, String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct LoadBalancer {
    pub group: String,
    pub group_key: String,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ProxyTransport {
    pub use_encryption: bool,
    pub use_compression: bool,
    pub bandwidth_limit: rfrp_config::compat::BandwidthLimit,
    pub bandwidth_limit_mode: rfrp_config::compat::BandwidthLimitMode,
    pub proxy_protocol_version: crate::proxy_protocol::Version,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Proxy {
    pub rfrp_peer_timeout: Option<u32>,
    #[serde(default)]
    pub(crate) rfrp_datagram_limits: crate::udp::Limits,
    #[serde(skip)]
    pub from_store: bool,
    pub name: String,
    pub nat_traversal: Option<NatTraversal>,
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub allow_users: Vec<String>,
    #[serde(rename = "plugin")]
    plugin_settings: Option<crate::plugin::Settings>,
    #[serde(skip)]
    pub plugin: Option<crate::plugin::Plugin>,
    pub annotations: Option<BTreeMap<String, String>>,
    pub metadatas: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub transport: ProxyTransport,
    #[serde(default)]
    pub load_balancer: LoadBalancer,
    #[serde(default)]
    health_check: crate::health::Settings,
    #[serde(skip)]
    pub probe: Option<crate::health::Probe>,
    // Source selection happens before deserializing runtime settings.
    #[serde(rename = "enabled")]
    _enabled: Option<bool>,
    #[serde(rename = "type")]
    pub kind: String,
    pub multiplexer: Option<String>,
    #[serde(default)]
    pub custom_domains: Vec<String>,
    #[serde(default)]
    pub subdomain: String,
    #[serde(default)]
    pub locations: Vec<String>,
    #[serde(default)]
    pub http_user: String,
    #[serde(default)]
    pub http_password: String,
    #[serde(default, rename = "routeByHTTPUser")]
    pub route_user: String,
    #[serde(default)]
    pub host_header_rewrite: String,
    #[serde(default)]
    pub request_headers: HeaderOperations,
    #[serde(default)]
    pub response_headers: HeaderOperations,
    #[serde(rename = "localIP")]
    pub local_ip: Option<String>,
    #[serde(default)]
    pub local_port: u16,
    #[serde(default)]
    pub remote_port: u16,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct VisitorTransport {
    pub use_encryption: bool,
    pub use_compression: bool,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct NatTraversal {
    pub disable_assisted_addrs: bool,
    pub rfrp_peer_endpoint: Option<std::net::SocketAddrV4>,
    pub rfrp_learn_peer_port: bool,
    pub rfrp_peer_challenge: bool,
    pub rfrp_multi_listen: bool,
    pub rfrp_stun_third: Option<std::net::SocketAddrV4>,
}

#[test]
fn xtcp_third_server_requires_an_exclusive_policy_and_secret() {
    let mut cfg = NatTraversal::default();
    let secret = "test-secret-of-16-bytes";
    for addr in ["192.0.2.1:0", "224.0.0.1:3478", "169.254.1.1:3478", "0.0.0.0:3478"] {
        cfg.rfrp_stun_third = Some(addr.parse().unwrap());
        assert!(cfg.validate(secret).is_err());
    }
    cfg.rfrp_stun_third = Some("192.0.2.1:3480".parse().unwrap());
    assert!(cfg.validate(secret).is_ok());
    assert!(cfg.validate("short").is_err());
    assert!(NatTraversal { rfrp_multi_listen: true, ..cfg.clone() }.validate(secret).is_err());
    assert!(NatTraversal { rfrp_learn_peer_port: true, ..cfg.clone() }.validate(secret).is_err());
    assert!(NatTraversal { rfrp_peer_challenge: true, ..cfg.clone() }.validate(secret).is_err());
    assert!(NatTraversal { rfrp_peer_endpoint: cfg.rfrp_stun_third, ..cfg }.validate(secret).is_err());
}

impl NatTraversal {
    fn validate(&self, secret: &str) -> Result<()> {
        if let Some(third) = self.rfrp_stun_third {
            ensure!(crate::nathole::usable(third) && !third.ip().is_link_local(),
                    "rfrpStunThird must be a unicast IPv4 endpoint with a nonzero port");
            ensure!(self.rfrp_peer_endpoint.is_none() && !self.rfrp_learn_peer_port
                    && !self.rfrp_multi_listen && !self.rfrp_peer_challenge,
                    "rfrpStunThird conflicts with other XTCP peer policies");
            ensure!(secret.len() >= 16, "rfrpStunThird requires at least 16 bytes of XTCP secretKey");
        }
        if self.rfrp_peer_challenge {
            ensure!(self.rfrp_peer_endpoint.is_none() && !self.rfrp_learn_peer_port && !self.rfrp_multi_listen,
                    "rfrpPeerChallenge conflicts with other XTCP peer policies");
            ensure!(secret.len() >= 16, "rfrpPeerChallenge requires at least 16 bytes of XTCP secretKey");
        }
        if self.rfrp_multi_listen {
            ensure!(self.rfrp_peer_endpoint.is_none() && !self.rfrp_learn_peer_port,
                    "rfrpMultiListen conflicts with fixed endpoints and port learning");
            ensure!(secret.len() >= 16, "rfrpMultiListen requires at least 16 bytes of XTCP secretKey");
        }
        if self.rfrp_learn_peer_port {
            ensure!(self.rfrp_peer_endpoint.is_none(),
                    "rfrpLearnPeerPort cannot be combined with rfrpPeerEndpoint");
            ensure!(secret.len() >= 16, "rfrpLearnPeerPort requires at least 16 bytes of XTCP secretKey");
        }
        if let Some(peer) = self.rfrp_peer_endpoint {
            ensure!(crate::nathole::usable(peer) && !peer.ip().is_link_local(),
                    "rfrpPeerEndpoint must be a unicast IPv4 endpoint with a nonzero port");
            ensure!(!secret.is_empty(), "rfrpPeerEndpoint requires a nonempty XTCP secretKey");
        }
        Ok(())
    }
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Visitor {
    // Official Store JSON writes "plugin": null for visitors without a plugin.
    #[serde(default, rename = "plugin")]
    pub plugin: Option<crate::vnet::VisitorPlugin>,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub nat_traversal: Option<NatTraversal>,
    pub protocol: String,
    pub fallback_to: String,
    pub fallback_timeout_ms: u64,
    pub rfrp_fast_fallback: bool,
    pub rfrp_adaptive_fallback: bool,
    pub rfrp_server_first: bool,
    pub rfrp_relay_only: bool,
    pub rfrp_max_sources: Option<usize>,
    pub rfrp_peer_timeout: Option<u32>,
    pub keep_tunnel_open: bool,
    pub min_retry_interval: u32,
    pub max_retries_an_hour: u32,
    #[serde(rename = "enabled")]
    pub(crate) _enabled: Option<bool>,
    pub secret_key: String,
    pub server_user: String,
    pub server_name: String,
    pub bind_addr: String,
    pub bind_port: i32,
    pub transport: VisitorTransport,
}

fn prefixed_name(user: &str, name: &str) -> String {
    if user.is_empty() { name.to_owned() } else { format!("{user}.{name}") }
}

impl Visitor {
    pub fn is_udp(&self) -> bool {
        self.kind == "sudp"
    }

    pub fn target_name(&self, user: &str) -> String {
        prefixed_name(if self.server_user.is_empty() { user } else { &self.server_user }, &self.server_name)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    pub(crate) virtual_link: Option<frp_wire::virtual_link::VirtualConnector>,
    #[serde(skip)]
    pub(crate) stream_transfers: Option<tokio_util::task::TaskTracker>,
    #[serde(skip)]
    pub(crate) kcp_shutdown: tokio_util::task::TaskTracker,
    #[serde(default)]
    pub dns_server: crate::dns::Resolver,
    #[serde(skip)]
    definitions: crate::store::RouteDefinitions,
    #[serde(default)]
    pub virtual_net: crate::vnet::Settings,
    #[serde(default)]
    feature_gates: BTreeMap<String, bool>,
    #[serde(skip)]
    pub controller: Option<std::sync::Arc<crate::vnet::Controller>>,
    #[serde(skip)]
    pub status: crate::status::Status,
    #[serde(default)]
    pub log: rfrp_config::logging::Log,
    #[serde(default)]
    pub store: crate::store::Settings,
    #[serde(skip)]
    pub sources: Option<crate::store::Sources>,
    #[serde(default)]
    pub web_server: crate::web_config::WebServer,
    pub rfrp_local_status: Option<bool>,
    #[serde(default)]
    pub rfrp_report_backends: HashSet<String>,
    #[serde(default)]
    pub metrics_server: rfrp_native::metrics::Config,
    pub nat_hole_stun_server: Option<String>,
    pub rfrp_stun_secondary: Option<String>,
    #[serde(default)]
    pub rfrp_stun_retry: bool,
    pub metadatas: Option<BTreeMap<String, String>>,
    #[serde(default)]
    includes: Vec<String>,
    #[serde(default)]
    start: HashSet<String>,
    #[serde(default = "frp_wire::udp_v1::default_packet_size")]
    pub udp_packet_size: usize,
    pub rfrp_max_sudp_sources_per_client: Option<usize>,
    #[serde(default)]
    pub(crate) rfrp_datagram_limits: crate::udp::Limits,
    #[serde(skip)]
    pub(crate) sudp_metrics: std::sync::Arc<crate::status::datagrams::Totals>,
    pub server_addr: Option<String>,
    pub server_port: Option<u16>,
    #[serde(default, rename = "clientID")]
    pub client_id: String,
    #[serde(default)]
    pub user: String,
    pub login_fail_exit: Option<bool>,
    #[serde(default)]
    pub auth: rfrp_config::compat::AuthConfig<frp_auth::ClientSettings>,
    #[serde(skip)]
    pub oidc: Option<frp_auth::Client>,
    #[serde(default)]
    pub transport: Transport,
    #[serde(default, rename = "proxies")]
    entries: Vec<serde_json::Value>,
    #[serde(default, rename = "visitors")]
    visitor_entries: Vec<serde_json::Value>,
    #[serde(skip)]
    pub proxies: BTreeMap<String, Proxy>,
    #[serde(skip)]
    pub visitors: BTreeMap<String, Visitor>,
}

#[derive(Default)]
pub struct Routes {
    pub(crate) plugin_dns: crate::dns::Resolver,
    pub(crate) dns_revision: u64,
    pub(crate) stun: Arc<crate::nathole::Settings>,
    /// Only a terminal withdrawal may retain visitor streams. Reloading an
    /// empty configuration still stops removed visitors immediately.
    pub(crate) draining: bool,
    pub(crate) definitions: std::sync::Arc<crate::store::RouteDefinitions>,
    pub revision: u64,
    pub proxies: BTreeMap<String, std::sync::Arc<Proxy>>,
    pub visitors: BTreeMap<String, Visitor>,
}

impl Config {
    pub fn take_routes(&mut self) -> Routes {
        Routes {
            plugin_dns: self.dns_server.clone(),
            dns_revision: 1,
            stun: Arc::new(self.stun()),
            draining: false,
            definitions: std::sync::Arc::new(std::mem::take(&mut self.definitions)),
            revision: 1,
            proxies: std::mem::take(&mut self.proxies).into_iter()
                .map(|(name, proxy)| (name, std::sync::Arc::new(proxy))).collect(),
            visitors: std::mem::take(&mut self.visitors),
        }
    }
    pub fn wire_format(&self) -> frp_wire::session::Format {
        if self.transport.wire_protocol.as_deref() == Some("v2") {
            frp_wire::session::Format::V2Binary
        } else { frp_wire::session::Format::V1 }
    }
    pub fn protocol(&self) -> &str {
        self.transport.protocol.as_deref().filter(|p| !p.is_empty()).unwrap_or("tcp")
    }

    pub fn tunnel_tls(&self) -> bool {
        matches!(self.protocol(), "wss" | "quic") || self.transport.tls.enable.unwrap_or(true)
    }
    pub(crate) fn stun(&self) -> crate::nathole::Settings {
        crate::nathole::Settings {
            stun: self.nat_hole_stun_server.clone().unwrap_or_default(),
            secondary: self.rfrp_stun_secondary.clone(),
            dns: self.dns_server.clone(),
            retry: self.rfrp_stun_retry,
        }
    }
    pub fn tls_server_name(&self) -> Result<tokio_rustls::rustls::pki_types::ServerName<'static>> {
        let name = self
            .transport
            .tls
            .server_name
            .as_deref()
            .or(self.server_addr.as_deref())
            .unwrap_or("0.0.0.0");
        tokio_rustls::rustls::pki_types::ServerName::try_from(name.to_owned())
            .context("invalid frps TLS server name")
    }
    #[cfg(feature = "standalone")]
    pub fn load(path: &Path, options: rfrp_config::compat::ConfigOptions) -> Result<Self> {
        Self::load_checked(path, options, None)
    }

    #[cfg(feature = "standalone")]
    pub(crate) fn load_checked(path: &Path, options: rfrp_config::compat::ConfigOptions,
                               mut audit: Option<&mut rfrp_config::compat::UpstreamCheck>) -> Result<Self> {
        let c: Self = rfrp_config::compat::read_root_checked(path, rfrp_config::compat::Role::Client,
                                                             options.strict, audit.as_deref_mut())?;
        c.complete_from(path, options, None, None, audit)
    }

    #[cfg(feature = "standalone")]
    pub fn load_from(path: &Path, options: rfrp_config::compat::ConfigOptions,
                     current: Option<&crate::store::Sources>, previous: &Routes, reload_dns: bool) -> Result<Self> {
        let mut c: Self = rfrp_config::compat::read_root(path, rfrp_config::compat::Role::Client, options.strict)?;
        // Never change a live resolver on a normal, frpc-compatible route reload.
        if !reload_dns || c.dns_server.same_server(&previous.plugin_dns) {
            c.dns_server = previous.plugin_dns.clone();
        }
        c.complete_from(path, options, current, Some(previous), None)
    }

    pub fn complete(self, path: &Path, options: rfrp_config::compat::ConfigOptions) -> Result<Self> {
        self.complete_from(path, options, None, None, None)
    }

    fn complete_from(mut self, path: &Path, options: rfrp_config::compat::ConfigOptions,
                     current: Option<&crate::store::Sources>, previous: Option<&Routes>,
                     mut audit: Option<&mut rfrp_config::compat::UpstreamCheck>) -> Result<Self> {
        let c = &mut self;
        // Match frpc's Complete step for explicit zero/empty values before
        // dial, TLS and route preparation. A proxy remotePort of 0 is
        // intentional and must be left to the gateway's port allocator.
        if c.server_addr.as_deref() == Some("") { c.server_addr = None; }
        if c.server_port == Some(0) { c.server_port = None; }
        if c.transport.tls.server_name.as_deref() == Some("") { c.transport.tls.server_name = None; }
        if c.transport.pool_count == Some(0) { c.transport.pool_count = Some(1); }
        if c.udp_packet_size == 0 { c.udp_packet_size = frp_wire::udp_v1::default_packet_size(); }
        let mut sources = crate::store::Sources::open(&c.store, path, current, &c.user, &c.start, c.wire_format(),
                                                       audit.as_deref_mut())?;
        sources.virtual_net = c.virtual_net.address;
        sources.plugin_dns = c.dns_server.clone();
        // Reload changes route definitions; the management listener is the one opened at startup.
        sources.details_enabled = c.web_server.enabled() || previous.is_some();
        sources.add_file(path, std::mem::take(&mut c.entries), std::mem::take(&mut c.visitor_entries))?;
        for pattern in std::mem::take(&mut c.includes) {
            for file in rfrp_config::compat::include_files(&pattern)? {
                // frpc imports definitions only. The root owns session settings
                // and the include list, even when a fragment contains its own.
                let fragment: Self = rfrp_config::compat::read_include_checked(&file, options.strict, audit.as_deref_mut())?;
                sources.add_file(&file, fragment.entries, fragment.visitor_entries)?;
            }
        }
        c.transport.tcp_mux_keepalive_interval.validate()?;
        if c.transport.tcp_mux == Some(false) {
            if c.transport.heartbeat_interval == 0 { c.transport.heartbeat_interval = 30; }
            if c.transport.heartbeat_timeout == 0 { c.transport.heartbeat_timeout = 90; }
        }
        c.validate_common()?;
        if c.protocol() != "quic" {
            c.transport.gateway_proxy = crate::dial::Proxy::resolve(c.transport.proxy_url.take())?;
        }
        if previous.is_some() && sources.path.is_some() {
            sources.check_shadowed_files(previous)?;
        }
        let prepared = sources.prepare(previous)?;
        c.definitions = prepared.definitions;
        c.proxies = prepared.proxies;
        c.visitors = prepared.visitors;
        if sources.path.is_some() { c.sources = Some(sources); }
        if previous.is_some() {
            // Reload publishes Routes only. The running session retains
            // its startup token for work connections and reconnects.
            c.auth.validate_source(options.exec)?;
        } else {
            c.auth.resolve(options.exec)?;
        }
        let source = c.auth.oidc.as_ref().map(|cfg| cfg.external_source(options.exec)).transpose()?.flatten();
        if c.auth.method() == "oidc" {
            c.oidc = Some(match source {
                Some(source) => source,
                None => frp_auth::Client::from_credentials(c.auth.oidc.as_ref().context("missing OIDC config")?)?,
            });
        }
        crate::session::check_config_frames(c)?;
        Ok(self)
    }

    fn validate_common(&self) -> Result<()> {
        let c = self;
        c.stun().validate_pair()?;
        c.rfrp_datagram_limits.validate()?;
        ensure!(c.rfrp_max_sudp_sources_per_client.is_none_or(|n|
                (1..=crate::status::datagrams::SESSION_MAX).contains(&n)),
                "rfrpMaxSudpSourcesPerClient must be between 1 and 16384");
        ensure!(c.rfrp_local_status != Some(true) || !c.web_server.enabled(),
                "rfrpLocalStatus=true requires webServer.port to be disabled");
        if !c.rfrp_report_backends.is_empty() {
            ensure!(c.rfrp_report_backends.iter().all(|name| !name.is_empty() && name.len() <= 512),
                    "rfrpReportBackends requires exact nonempty local proxy names");
            ensure!(c.tunnel_tls() && (c.transport.tls.trusted_ca_file.is_some() || c.transport.tls.use_system_ca),
                    "rfrpReportBackends requires TLS with trustedCaFile or useSystemCa");
        }
        ensure!(c.feature_gates.keys().all(|k| k == "VirtualNet"), "unsupported client feature gate");
        if let Some(net) = c.virtual_net.address {
            ensure!(c.feature_gates.get("VirtualNet") == Some(&true), "virtualNet.address requires featureGates.VirtualNet");
            ensure!(cfg!(any(target_os = "linux", target_os = "macos")), "VirtualNet requires Linux or macOS");
            ensure!(!net.addr().is_unspecified() && !net.addr().is_multicast() && !net.addr().is_loopback(), "invalid VirtualNet interface address");
        }
        c.web_server.validate()?;
        c.metrics_server.validate(c.web_server.bind_host(), c.web_server.port)?;
        c.transport.quic.transport()?;
        c.transport.dial_server_keepalive.validate().context("invalid transport.dialServerKeepalive")?;
        crate::dial::source_host(&c.transport.connect_server_local_ip)?;
        ensure!(c.transport.heartbeat_interval <= i64::MAX / 1_000_000_000
                && c.transport.heartbeat_timeout <= i64::MAX / 1_000_000_000,
                "heartbeatInterval or heartbeatTimeout exceeds the supported duration");
        ensure!(
            c.transport.heartbeat_timeout <= 0
                || c.transport.heartbeat_timeout >= c.transport.heartbeat_interval,
            "heartbeatTimeout must be at least heartbeatInterval when both are enabled"
        );
        ensure!(
            matches!(c.protocol(), "tcp" | "websocket" | "wss" | "quic" | "kcp"),
            "supported transport.protocol: tcp, websocket, wss, quic, kcp"
        );
        ensure!(
            matches!(c.transport.wire_protocol.as_deref(), None | Some("" | "v1" | "v2")),
            "supported transport.wireProtocol: v1, v2"
        );
        let max_pool = frp_wire::session::capacity::MAX_PREWARM;
        ensure!(usize::from(c.transport.pool_count.unwrap_or(1)) <= max_pool,
                "transport.poolCount exceeds {max_pool}");
        ensure!(
            (1..=c.wire_format().udp_limit()).contains(&c.udp_packet_size),
            "udpPacketSize outside supported {} range (1..={})", c.wire_format().version(), c.wire_format().udp_limit()
        );
        Ok(())
    }

}

#[derive(Default)]
pub(crate) struct PreparedRoutes {
    pub(crate) plugin_dns: crate::dns::Resolver,
    pub(crate) definitions: crate::store::RouteDefinitions,
    pub proxies: BTreeMap<String, Proxy>,
    pub visitors: BTreeMap<String, Visitor>,
}

impl PreparedRoutes {
    pub(crate) fn validate_virtual_net(&self, network: Option<ipnet::IpNet>) -> Result<()> {
        if self.proxies.values().any(|p| matches!(p.plugin, Some(crate::plugin::Plugin::VirtualNet))) {
            ensure!(network.is_some(), "virtual_net requires virtualNet.address and featureGates.VirtualNet");
        }
        let mut peers = HashSet::new();
        for v in self.visitors.values() {
            if let Some(crate::vnet::VisitorPlugin::VirtualNet { destination }) = v.plugin {
                ensure!(!v.is_udp(), "virtual_net requires a stream visitor");
                ensure!(network.is_some_and(|net| crate::vnet::peer_allowed(net, destination)),
                        "VirtualNet destinationIP must be a different unicast host on the configured virtual subnet");
                ensure!(peers.insert(destination), "duplicate VirtualNet destinationIP");
            }
        }
        Ok(())
    }
    pub(crate) fn merge(
        &mut self,
        entries: impl IntoIterator<Item=Proxy>,
        path: &Path,
        user: &str,
        previous: Option<&Routes>,
    ) -> Result<()> {
        for mut proxy in entries {
            if proxy.local_ip.as_deref() == Some("") { proxy.local_ip = None; }
            ensure!(
                matches!(proxy.kind.as_str(), "tcp" | "udp" | "http" | "https" | "stcp" | "sudp" | "tcpmux" | "xtcp"),
                "unsupported proxy type in {}",
                path.display()
            );
            proxy
                .validate()
                .with_context(|| format!("proxy {} in {}", proxy.name, path.display()))?;
            let name = prefixed_name(user, &proxy.name);
            let prior = previous.and_then(|r| r.proxies.get(&name)).and_then(|p| p.plugin.as_ref());
            proxy.plugin = proxy.plugin_settings.take()
                .map(|settings| settings.prepare(&proxy.kind, prior, &self.plugin_dns))
                .transpose()
                .with_context(|| format!("plugin for proxy {} in {}", proxy.name, path.display()))?;
            proxy.probe = proxy
                .health_check
                .prepare(
                    proxy.local_ip.as_deref().unwrap_or("127.0.0.1"),
                    proxy.local_port,
                )
                .with_context(|| {
                    format!("healthCheck for proxy {} in {}", proxy.name, path.display())
                })?;
            self.proxies.insert(name, proxy);
        }
        Ok(())
    }

    pub(crate) fn merge_visitors(&mut self, entries: impl IntoIterator<Item=Visitor>, path: &Path) -> Result<()> {
        for mut visitor in entries {
            ensure!(matches!(visitor.kind.as_str(), "stcp" | "sudp" | "xtcp"), "unsupported visitor type in {}", path.display());
            ensure!(!visitor.name.is_empty(), "visitor name is required in {}", path.display());
            ensure!(!visitor.server_name.is_empty(), "visitor {} requires serverName", visitor.name);
            if visitor.kind == "xtcp" {
                if let Some(nat) = &visitor.nat_traversal { nat.validate(&visitor.secret_key)?; }
                ensure!(matches!(visitor.protocol.as_str(), "" | "quic" | "kcp"), "XTCP visitor protocol must be quic or kcp");
                ensure!(!visitor.rfrp_fast_fallback || !visitor.fallback_to.is_empty(),
                        "rfrpFastFallback requires an XTCP or STCP fallbackTo on visitor {}", visitor.name);
                ensure!(!visitor.rfrp_adaptive_fallback || !visitor.fallback_to.is_empty(),
                        "rfrpAdaptiveFallback requires an XTCP or STCP fallbackTo on visitor {}", visitor.name);
                ensure!(!visitor.rfrp_server_first || (!visitor.fallback_to.is_empty() && visitor.plugin.is_none()),
                        "rfrpServerFirst requires an XTCP visitor with fallbackTo and no plugin: {}", visitor.name);
                ensure!(!visitor.rfrp_relay_only || !visitor.fallback_to.is_empty(),
                        "rfrpRelayOnly requires an STCP fallbackTo on visitor {}", visitor.name);
                ensure!(visitor.rfrp_peer_timeout.is_none_or(|s| (4..=60).contains(&s)),
                        "rfrpPeerTimeout must be between 4 and 60 seconds on visitor {}", visitor.name);
                if visitor.fallback_timeout_ms == 0 { visitor.fallback_timeout_ms = 1000; }
                if visitor.min_retry_interval == 0 { visitor.min_retry_interval = 90; }
                if visitor.max_retries_an_hour == 0 { visitor.max_retries_an_hour = 8; }
            } else {
                ensure!(!visitor.rfrp_relay_only && !visitor.rfrp_server_first && !visitor.rfrp_adaptive_fallback
                    && !visitor.rfrp_fast_fallback
                    && visitor.protocol.is_empty() && visitor.nat_traversal.is_none() && visitor.fallback_to.is_empty()
                    && visitor.fallback_timeout_ms == 0 && !visitor.keep_tunnel_open && visitor.min_retry_interval == 0
                    && visitor.max_retries_an_hour == 0 && visitor.rfrp_peer_timeout.is_none(),
                    "NAT and tunnel options require an XTCP visitor");
            }
            let listens = (1..=i32::from(u16::MAX)).contains(&visitor.bind_port);
            ensure!(visitor.rfrp_max_sources.is_none_or(|n| visitor.is_udp()
                    && (1..=crate::status::datagrams::MAX_PEERS).contains(&n)),
                    "rfrpMaxSources requires a sudp visitor and a limit between 1 and 128");
            if visitor.is_udp() {
                ensure!(listens, "sudp visitor {} needs a bindPort in 1..65535", visitor.name);
            } else {
                ensure!(listens || visitor.bind_port < 0,
                    "{} visitor {} needs a bindPort in 1..65535 or a negative value", visitor.kind, visitor.name);
            }
            if visitor.bind_addr.is_empty() {
                visitor.bind_addr = "127.0.0.1".into();
            }
            self.visitors.insert(visitor.name.clone(), visitor);
        }
        Ok(())
    }
}

/// Build the fallback graph from the effective (file + Store) configuration.
/// Each node has at most one successor. Walk iteratively, including visitors
/// without TCP listeners, and construct shared destinations before their users.
pub(crate) fn visitor_order(visitors: &BTreeMap<String, Visitor>) -> Result<Vec<&str>> {
    let mut done = HashSet::new();
    let mut order = Vec::with_capacity(visitors.len());
    let mut pending = Vec::new();
    let mut visiting = HashSet::new();
    for first in visitors.values() {
        let mut current = first;
        while !done.contains(current.name.as_str()) {
            ensure!(visiting.insert(current.name.as_str()), "XTCP fallbackTo cycle at {}", current.name);
            pending.push(current.name.as_str());
            if current.rfrp_relay_only {
                ensure!(visitors.get(&current.fallback_to).is_some_and(|next| next.kind == "stcp"),
                        "rfrpRelayOnly requires an enabled STCP visitor as fallbackTo on {}", current.name);
            }
            if current.fallback_to.is_empty() { break; }
            current = visitors.get(&current.fallback_to)
                .filter(|v| matches!(v.kind.as_str(), "xtcp" | "stcp"))
                .with_context(|| format!("XTCP fallbackTo must name an enabled XTCP or STCP visitor: {}",
                                         current.fallback_to))?;
        }
        while let Some(name) = pending.pop() {
            visiting.remove(name);
            done.insert(name);
            order.push(name);
        }
    }
    Ok(order)
}

impl Proxy {
    fn validate(&self) -> Result<()> {
        let proxy = self;
        proxy.rfrp_datagram_limits.validate()?;
        ensure!(proxy.rfrp_datagram_limits == Default::default() || matches!(proxy.kind.as_str(), "udp" | "sudp"),
                "rfrpDatagramLimits requires a UDP or SUDP provider");
        let private = matches!(proxy.kind.as_str(), "stcp" | "sudp" | "xtcp");
        ensure!(proxy.nat_traversal.is_none() || proxy.kind == "xtcp", "natTraversal requires type=xtcp");
        ensure!(proxy.rfrp_peer_timeout.is_none_or(|s| proxy.kind == "xtcp" && (4..=60).contains(&s)),
                "rfrpPeerTimeout requires type=xtcp and a timeout between 4 and 60 seconds");
        if let Some(nat) = &proxy.nat_traversal { nat.validate(&proxy.secret_key)?; }
        ensure!(private || (proxy.secret_key.is_empty() && proxy.allow_users.is_empty()),
            "secretKey and allowUsers require type=stcp, sudp or xtcp");
        ensure!(!private || proxy.remote_port == 0, "{} has no remotePort", proxy.kind);
        if let Some(annotations) = &proxy.annotations {
            rfrp_config::compat::validate_annotations(annotations)?;
        }
        ensure!(
            proxy.load_balancer.group.is_empty() || matches!(proxy.kind.as_str(), "tcp" | "http" | "https" | "tcpmux"),
            "this release supports TCP, HTTP, HTTPS and TCPMUX load-balancing groups"
        );
        if proxy.kind == "tcpmux" {
            ensure!(proxy.multiplexer.as_deref() == Some("httpconnect"),
                "type=tcpmux requires multiplexer=httpconnect");
        } else {
            ensure!(proxy.multiplexer.is_none(), "multiplexer requires type=tcpmux");
        }
        ensure!(matches!(proxy.kind.as_str(), "http" | "tcpmux") ||
            (proxy.http_user.is_empty() && proxy.http_password.is_empty() && proxy.route_user.is_empty()),
            "HTTP credentials and routeByHTTPUser require type=http or tcpmux");
        if proxy.kind != "http" {
            ensure!(
                proxy.host_header_rewrite.is_empty()
                    && proxy.request_headers.set.is_empty()
                    && proxy.response_headers.set.is_empty(),
                "HTTP header policies require type=http"
            );
        }
        ensure!(
            proxy.locations.is_empty() || proxy.kind == "http",
            "locations requires an HTTP proxy"
        );
        match proxy.kind.as_str() {
            "tcp" | "udp" | "stcp" | "sudp" | "xtcp" => ensure!(
                proxy.custom_domains.is_empty() && proxy.subdomain.is_empty(),
                "customDomains and subdomain require type=http, https or tcpmux"
            ),
            "http" | "https" | "tcpmux" => ensure!(
                proxy.remote_port == 0
                    && (!proxy.subdomain.is_empty() || !proxy.custom_domains.is_empty()),
                "type={} requires subdomain or customDomains and uses a shared gateway port", proxy.kind
            ),
            _ => anyhow::bail!("unsupported proxy type {}", proxy.kind),
        }
        ensure!(!proxy.name.is_empty(), "proxy needs a name");
        if proxy.plugin_settings.is_none() {
            ensure!(proxy.local_port != 0, "proxy needs a nonzero localPort");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcpmux_requires_httpconnect_and_a_registered_domain() {
        for (kind, fields, valid) in [
            ("tcpmux", "multiplexer='httpconnect'\nsubdomain='app'\nhttpUser='reader'\nhttpPassword='pw'\nrouteByHTTPUser='reader'\nloadBalancer.group='pool'", true),
            ("tcpmux", "customDomains=['app.example']", false),
            ("tcpmux", "multiplexer='unknown'\nsubdomain='app'", false),
            ("tcpmux", "multiplexer='httpconnect'", false),
            ("tcpmux", "multiplexer='httpconnect'\nsubdomain='app'\nremotePort=8443", false),
            ("tcpmux", "multiplexer='httpconnect'\nsubdomain='app'\nlocations=['/']", false),
            ("tcpmux", "multiplexer='httpconnect'\nsubdomain='app'\nhostHeaderRewrite='app'", false),
            ("tcp", "multiplexer='httpconnect'", false),
        ] {
            let proxy: Proxy = toml::from_str(&format!("name='demo'\ntype='{kind}'\nlocalPort=9000\n{fields}")).unwrap();
            assert_eq!(proxy.validate().is_ok(), valid, "{kind}: {fields}");
        }
    }

    #[test]
    fn sudp_visitor_bind_port_and_target_identity() {
        for (port, allowed) in [(-1, false), (0, false), (1, true), (65535, true), (65536, false)] {
            let mut config = PreparedRoutes::default();
            let visitor: Visitor = toml::from_str(&format!(
                "type='sudp'\nname='local'\nserverName='app'\nserverUser='owner'\nbindPort={port}"
            )).unwrap();
            let result = config.merge_visitors(vec![visitor], Path::new("frpc.toml"));
            assert_eq!(result.is_ok(), allowed);
            if allowed {
                let entry = &config.visitors["local"];
                assert!(entry.is_udp());
                assert_eq!(entry.bind_addr, "127.0.0.1");
                assert_eq!(entry.target_name("reader"), "owner.app");
            }
        }
    }

    #[test]
    fn sudp_provider_requires_a_udp_backend_and_has_no_public_mapping() {
        for (suffix, valid) in [
            ("localPort=5353\nsecretKey='test'\nallowUsers=['reader']", true),
            ("localPort=5353\nremotePort=8000", false),
            ("localPort=0", false),
            ("plugin.type='unix_domain_socket'\nplugin.unixPath='app.sock'", false),
        ] {
            let proxy: Proxy = toml::from_str(&format!("type='sudp'\nname='app'\n{suffix}")).unwrap();
            let mut config = PreparedRoutes::default();
            let result = config.merge(vec![proxy], Path::new("frpc.toml"), "", None);
            assert_eq!(result.is_ok(), valid, "{suffix}");
        }
    }

    #[test]
    fn strict_settings_and_user_prefix() {
        let input = "user='alice'\ntransport.tls.disableCustomTLSFirstByte=true\n[[proxies]]\nname='test'\ntype='tcp'\nlocalPort=80";
        let mut cfg: Config = toml::from_str(input).unwrap();
        let entries = std::mem::take(&mut cfg.entries);
        let mut prepared = PreparedRoutes::default();
        prepared.merge(entries.into_iter().map(|value| serde_json::from_value(value).unwrap()), Path::new("test.toml"), &cfg.user, None)
            .unwrap();
        assert!(prepared.proxies.contains_key("alice.test"));
        assert!(toml::from_str::<Config>("transport.tls.trustedCaFiles='oops'").is_err());
        assert!(toml::from_str::<Config>("transport.wireProtocol='v3'")
            .unwrap()
            .validate_common()
            .is_err());
    }
}
