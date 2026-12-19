//! Outbound tunnel routing. Resolve only the first hop here. Each proxy
//! request names only the next host and port. Plain HTTP and SOCKS5
//! credentials need a trusted link to the corresponding proxy.
mod environment;
use crate::config::{credential_path, host, invalid, ClientConfig, Field, Protocol};
use crate::diagnostics::Failure;
use anyhow::{ensure, Context, Result};
use rfrp_http::{connect, websocket::BoxedIo};
use rfrp_proxy::candidates;
use serde::{Deserialize, Deserializer};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::{rustls::pki_types::ServerName, TlsConnector};
use zeroize::Zeroizing;

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Http,
    Https,
    Socks5,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proxy {
    #[serde(rename = "type")]
    kind: Kind,
    address: String,
    user: Option<String>,
    password_file: Option<PathBuf>,
    ca_file: Option<PathBuf>,
}

pub(crate) fn proxies<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Proxy>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Route {
        One(Proxy),
        Chain(Vec<Proxy>),
    }
    match Route::deserialize(d).map_err(|_| serde::de::Error::custom(
        "transport.proxy expects a table or list of tables with type = 'http', 'https' or 'socks5', address = 'host:port', optional user, password_file and ca_file"
    ))? {
        Route::One(p) => Ok(vec![p]),
        Route::Chain(list) if (1..=4).contains(&list.len()) => Ok(list),
        Route::Chain(_) => Err(serde::de::Error::custom("transport.proxy requires 1 to 4 hops")),
    }
}

fn endpoint(address: &str) -> Result<(&str, u16)> {
    let name = host(address)?;
    ensure!(
        name.parse::<IpAddr>().is_ok()
            || tokio_rustls::rustls::pki_types::DnsName::try_from(name).is_ok(),
        "expected a DNS name or IP address and port without a scheme, credentials or path"
    );
    let port = address.rsplit_once(':').context("missing port")?.1;
    ensure!(
        port.bytes().all(|b| b.is_ascii_digit()),
        "expected a numeric port"
    );
    Ok((name, port.parse()?))
}

pub(crate) fn dns_endpoint(raw: &str) -> Result<SocketAddr> {
    let address = raw
        .parse::<SocketAddr>()
        .or_else(|_| raw.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 53)));
    address.ok().filter(|addr| {
        let ip = addr.ip().to_canonical();
        addr.port() != 0 && !ip.is_unspecified() && !ip.is_multicast()
            && !matches!(ip, IpAddr::V4(v) if v.is_broadcast()) && !raw.contains('%')
    }).ok_or_else(|| invalid("transport.dns_server",
        "use a unicast DNS server IP and an optional port, e.g. 192.168.1.1, 127.0.0.1:5353 or [::1]:5353"))
}

struct Hop {
    kind: Kind,
    address: String,
    user: Option<String>,
    password: Option<Zeroizing<Vec<u8>>>,
    tls: Option<(TlsConnector, ServerName<'static>)>,
}

fn valid_user(kind: Kind, user: &str) -> bool {
    (1..=255).contains(&user.len())
        && !user.chars().any(char::is_control)
        && (kind == Kind::Socks5 || !user.contains(':'))
}

fn valid_password(bytes: &[u8]) -> bool {
    (1..=255).contains(&bytes.len()) && !bytes.iter().any(u8::is_ascii_control)
}

fn proxy_tls(name: &str, ca: Option<&Path>) -> Result<(TlsConnector, ServerName<'static>)> {
    let config = crate::tls::https_backend(ca)?;
    Ok((
        TlsConnector::from(Arc::new(config)),
        ServerName::try_from(name.to_owned())?,
    ))
}

// The effective route is frozen at startup. No proxy environment lookup
// on reconnect, stream assignment, reload or Store edit.
#[derive(Default)]
pub(crate) struct Plan {
    dns: Option<rfrp_proxy::dns::Resolver>,
    hops: Vec<Hop>,
    source: Source,
}

#[derive(Default)]
enum Source {
    #[default]
    Unprepared,
    Direct,
    Explicit,
    Environment,
    Bypass,
}

impl Plan {
    pub(crate) fn proxied(&self) -> bool {
        !self.hops.is_empty()
    }
    pub(crate) fn hops(&self) -> usize {
        self.hops.len()
    }
    pub(crate) fn source(&self) -> &'static str {
        match self.source {
            Source::Unprepared => "unprepared",
            Source::Direct => "direct",
            Source::Explicit => "explicit",
            Source::Environment => "environment",
            Source::Bypass => "bypass",
        }
    }

    pub(crate) fn prepare(path: &Path, cfg: &ClientConfig) -> Result<Self> {
        let transport = &cfg.transport;
        let (host, port) = endpoint(&cfg.server).context(Field("server".into()))?;
        let dns = transport
            .dns_server
            .as_deref()
            .map(|raw| {
                rfrp_proxy::dns::Resolver::new(dns_endpoint(raw)?).map_err(|_| {
                    invalid(
                        "transport.dns_server",
                        "cannot initialize this DNS server. Check its IP address and port",
                    )
                })
            })
            .transpose()?;
        let mut plan = Self {
            dns,
            source: Source::Direct,
            hops: Vec::with_capacity(transport.proxy.len()),
        };
        if !transport.proxy.is_empty() {
            plan.source = Source::Explicit;
        } else if transport.proxy_from_env.unwrap_or_default() {
            let (source, hop) =
                environment::select(host, port, transport.protocol, transport.encryption)?;
            if hop.is_some() && transport.protocol == Protocol::Quic {
                return Err(invalid("transport.proxy_from_env", "QUIC cannot use an environment TCP proxy. Use tcp, websocket or wss, or explicitly exclude the gateway in NO_PROXY"));
            }
            plan.source = source;
            plan.hops.extend(hop);
        }
        for (index, proxy) in transport.proxy.iter().enumerate() {
            let field = |key: &str| Field(format!("transport.proxy[{index}].{key}"));
            let (name, _) = endpoint(&proxy.address).with_context(|| field("address"))?;
            let password = match (&proxy.user, &proxy.password_file) {
                (None, None) => None,
                (Some(user), Some(file)) => {
                    if !valid_user(proxy.kind, user) {
                        return Err(anyhow::anyhow!("use a nonempty proxy user up to 255 bytes without control characters or a colon in HTTP credentials")
                            .context(field("user")));
                    }
                    let file =
                        credential_path(path, file).with_context(|| field("password_file"))?;
                    let mut bytes = crate::token::read_secret(&file, "proxy password")
                        .with_context(|| field("password_file"))?;
                    if bytes.last() == Some(&b'\n') {
                        bytes.pop();
                        if bytes.last() == Some(&b'\r') {
                            bytes.pop();
                        }
                    }
                    if !valid_password(&bytes) {
                        return Err(anyhow::anyhow!(
                            "use one line of 1 to 255 bytes, without control characters"
                        )
                        .context(field("password_file")));
                    }
                    Some(bytes)
                }
                _ => {
                    return Err(
                        anyhow::anyhow!("set user and password_file together or omit both")
                            .context(field(if proxy.user.is_some() {
                                "user"
                            } else {
                                "password_file"
                            })),
                    )
                }
            };
            let tls = if proxy.kind == Kind::Https {
                let ca = proxy
                    .ca_file
                    .as_ref()
                    .map(|file| credential_path(path, file))
                    .transpose()
                    .with_context(|| field("ca_file"))?;
                Some(proxy_tls(name, ca.as_deref()).with_context(|| field("ca_file"))?)
            } else {
                if proxy.ca_file.is_some() {
                    return Err(anyhow::anyhow!("ca_file applies only to an HTTPS proxy")
                        .context(field("ca_file")));
                }
                None
            };
            plan.hops.push(Hop {
                kind: proxy.kind,
                address: proxy.address.clone(),
                user: proxy.user.clone(),
                password,
                tls,
            });
        }
        Ok(plan)
    }

    pub(crate) async fn tunnel(&self, socket: TcpStream, cfg: &ClientConfig) -> Result<BoxedIo> {
        ensure!(self.proxied(), "missing prepared proxy route");
        let from_env = matches!(self.source, Source::Environment);
        let mut io: BoxedIo = Box::new(socket);
        for (index, hop) in self.hops.iter().enumerate() {
            let target = self.hops.get(index + 1).map_or(&cfg.server, |p| &p.address);
            let (name, port) = endpoint(target)?;
            let auth = hop
                .user
                .as_ref()
                .zip(hop.password.as_ref())
                .map(|(u, p)| (u.as_bytes(), p.as_slice()));
            if let Some((connector, server_name)) = &hop.tls {
                let tls = connector
                    .connect(server_name.clone(), io)
                    .await
                    .map_err(|_| {
                        Failure::new(
                            "proxy_tls",
                            if from_env { "HTTPS handshake failed. Check the proxy hostname in the environment and the system CA bundle" }
                            else { "HTTPS handshake failed. Check proxy hostname and ca_file" },
                        )
                        .proxy(index)
                    })?;
                io = Box::new(tls);
            }
            match hop.kind {
                Kind::Socks5 => rfrp_proxy::socks_client::connect(&mut io, name, port, auth, false)
                    .await
                    .map_err(|error| {
                        use rfrp_proxy::socks_client::Refused;
                        match error.downcast_ref::<Refused>() {
                            Some(Refused::Authentication) => Failure::new("proxy_authentication",
                                if from_env { "SOCKS5 authentication rejected. Check credentials in the proxy environment variable" }
                                else { "SOCKS5 authentication rejected. Check user and password_file" }),
                            Some(Refused::Method) => Failure::new("proxy_method",
                                "SOCKS5 method negotiation rejected. Check the proxy type and authentication settings"),
                            Some(Refused::Connect(status)) => Failure::new("proxy_connect",
                                "SOCKS5 CONNECT refused. Check the next hop and proxy forwarding rules").proxy_response((*status).into()),
                            None => Failure::new("proxy_handshake", "SOCKS5 failed. Check the proxy type and network path"),
                        }.proxy(index)
                    })?,
                Kind::Http | Kind::Https => {
                    let credentials = auth.map(|(u, p)| connect::basic(u, p)).transpose()?;
                    io = connect::tunnel(io, name, port, "rfrpc", credentials, None)
                        .await
                        .map_err(|error| {
                            match error.downcast_ref::<connect::Refused>() {
                                Some(connect::Refused(407)) => Failure::new("proxy_authentication",
                                    if from_env { "HTTP proxy authentication required. Check credentials in the proxy environment variable" }
                                    else { "HTTP proxy authentication required. Check user and password_file" }).proxy_response(407),
                                Some(connect::Refused(status)) => Failure::new("proxy_connect",
                                    "HTTP proxy CONNECT refused. Check the next hop and proxy forwarding rules").proxy_response(*status),
                                None => Failure::new("proxy_handshake", "HTTP CONNECT failed. Check the proxy type and network path"),
                            }.proxy(index)
                        })?;
                }
            }
        }
        Ok(io)
    }
}

pub(crate) async fn addresses(cfg: &ClientConfig) -> Result<Vec<SocketAddr>> {
    // Directly deserializing a ClientConfig skips validation. It must never
    // silently route an explicit proxy or DNS request through OS defaults.
    ensure!(!matches!(cfg.dial.source, Source::Unprepared),
        "load native client settings through ClientConfig::load or ClientConfig::parse before dialing");
    let address = cfg.dial.hops.first().map_or(&cfg.server, |p| &p.address);
    let (name, port) = endpoint(address)?;
    let dns = || {
        if !cfg.dial.proxied() {
            Failure::new(
                "dns_failed",
                if cfg.dial.dns.is_some() {
                    "Cannot resolve the gateway. Check server and transport.dns_server"
                } else {
                    "Cannot resolve the gateway. Check server and the client DNS resolver"
                },
            )
        } else {
            Failure::new(
                "proxy_dns_failed",
                if cfg.dial.dns.is_some() {
                    "Cannot resolve the first proxy. Check its address and transport.dns_server"
                } else {
                    "Cannot resolve the first proxy. Check its address and the client DNS resolver"
                },
            )
            .proxy(0)
        }
    };
    let resolved = match &cfg.dial.dns {
        Some(resolver) => resolver.lookup(name, port).await.map_err(|_| dns())?,
        None => tokio::net::lookup_host((name, port))
            .await
            .map_err(|_| dns())?
            .collect(),
    };
    let mut peers = candidates::ordered(resolved);
    ensure!(!peers.is_empty(), dns());
    if let Some(source) = cfg.transport.source_ip {
        peers.retain(|addr| source.to_canonical().is_ipv4() == addr.is_ipv4());
        ensure!(!peers.is_empty(), Failure::new("source_family",
            "no first-hop address matches transport.source_ip. Use the same IPv4 or IPv6 family"));
    }
    Ok(peers)
}

pub(crate) async fn tcp(cfg: &ClientConfig) -> Result<TcpStream> {
    let source = cfg.transport.source_ip;
    let socket = candidates::race(
        addresses(cfg).await?,
        |peer| async move {
            let Some(ip) = source else {
                return Ok::<_, anyhow::Error>(TcpStream::connect(peer).await?);
            };
            let socket = if peer.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            socket
                .bind(SocketAddr::new(ip.to_canonical(), 0))
                .context(Failure::new("source_bind", "Cannot bind transport.source_ip. Check local interfaces and container network settings"))?;
            Ok(socket.connect(peer).await?)
        },
        || anyhow::anyhow!("no first-hop addresses"),
    )
    .await
    .map_err(|error| Failure::tcp(&error, cfg.dial.proxied()))?;
    socket.set_nodelay(true)?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unprepared_route_cannot_bypass_the_proxy() {
        let raw: ClientConfig = toml::from_str(
            "server='127.0.0.1:7443'\n[transport.proxy]\ntype='http'\naddress='localhost:3128'",
        )
        .unwrap();
        assert!(addresses(&raw).await.is_err());
    }

    #[test]
    fn proxy_addresses_are_authorities_without_credentials() {
        assert_eq!(endpoint("[::1]:8443").unwrap(), ("::1", 8443));
        assert_eq!(
            endpoint("gateway.internal:443").unwrap(),
            ("gateway.internal", 443)
        );
        for address in [
            "user@proxy:443",
            "http://example:8080",
            "proxy:0",
            "a/b:1080",
            "a:80\r\nHost:80",
        ] {
            assert!(endpoint(address).is_err());
        }
    }

    #[test]
    fn explicit_proxy_is_never_interpreted_as_direct() {
        use crate::config::Transport;
        let hop = serde_json::json!({"type":"socks5","address":"127.0.0.1:1080"});
        for n in 0..=5 {
            let parsed =
                serde_json::from_value::<Transport>(serde_json::json!({"proxy":vec![&hop;n]}));
            assert_eq!(parsed.is_ok(), (1..=4).contains(&n));
        }
        for bad in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!({"type":"http","address":"proxy:3128","password":"inline"}),
        ] {
            assert!(serde_json::from_value::<Transport>(serde_json::json!({"proxy":bad})).is_err());
        }
    }
}
