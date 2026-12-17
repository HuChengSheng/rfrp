//! TCP dial settings for the physical frp gateway connection.
mod proxy;
mod candidates;
pub use proxy::Proxy;
use frp_wire::websocket::BoxedIo;
use crate::config::Config;
use anyhow::{ensure, Context, Result};
use std::{net::{IpAddr, Ipv6Addr, SocketAddr}, time::Duration};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::DnsName;

pub fn source_host(value: &str) -> Result<Option<&str>> {
    if value.is_empty() {
        return Ok(None);
    }
    let host = if value.starts_with('[') {
        value.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            .context("invalid transport.connectServerLocalIP: unmatched brackets")?
    } else {
        value
    };
    let valid = if let Some((ip, zone)) = host.split_once('%') {
        ip.parse::<Ipv6Addr>().is_ok() && !zone.is_empty()
            && !zone.contains(['%', '[', ']', ':', '\0'])
    } else {
        host.parse::<IpAddr>().is_ok() || (host == value && DnsName::try_from(host).is_ok())
    };
    ensure!(valid, "invalid transport.connectServerLocalIP: expected a local IP or hostname");
    Ok(Some(host))
}

// Classify IPv4-mapped literals like IPv4, keeping scoped IPv6 addresses intact.
fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => SocketAddr::new(ip.into(), addr.port()),
        IpAddr::V6(_) => addr,
    }
}

async fn connect_bound(remote: SocketAddr, local: SocketAddr) -> Result<TcpStream> {
    let socket = if remote.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    if !local.ip().is_unspecified() {
        socket.bind(local).with_context(|| format!("bind transport.connectServerLocalIP {local}"))?;
    }
    socket.connect(remote).await.with_context(|| format!("connect to frps at {remote}"))
}

pub(crate) async fn connect_tcp(addresses: Vec<SocketAddr>) -> std::io::Result<TcpStream> {
    candidates::race(candidates::ordered(addresses), TcpStream::connect, ||
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no TCP addresses resolved")).await
}

async fn connect(dns: &crate::dns::Resolver, host: &str, port: u16, source: Option<&str>) -> Result<TcpStream> {
    let Some(source) = source else {
        return dns.connect(host, port).await.context("connect to frps");
    };
    let locals: Vec<_> = dns.lookup(source, 0).await
        .with_context(|| format!("resolve transport.connectServerLocalIP {source}"))?
        .into_iter().map(canonical).collect();
    ensure!(!locals.is_empty(), "no addresses for transport.connectServerLocalIP {source}");
    let remotes = candidates::ordered(dns.lookup(host, port).await.context("resolve frps address")?);
    let locals = candidates::ordered(locals);
    let pairs = candidates::pairs(remotes, locals, true);
    let mismatch = format!("no frps address matches transport.connectServerLocalIP {source}");
    candidates::race(pairs, |(local, remote)| connect_bound(remote, local),
        move || anyhow::anyhow!(mismatch)).await
}

pub async fn gateway(config: &Config, dns: &crate::dns::Resolver, progress: Option<frp_wire::kcp::DialProgress>) -> Result<BoxedIo> {
    let seconds = config.transport.dial_server_timeout;
    ensure!(seconds >= 0, "frps TCP connect timeout: transport.dialServerTimeout is negative");
    let limit = Duration::from_secs(if seconds == 0 { 10 } else { seconds as u64 });
    let host = config.server_addr.as_deref().unwrap_or("0.0.0.0");
    let port = config.server_port.unwrap_or(7000);
    let proxy = config.transport.gateway_proxy.as_ref();
    let (endpoint, endpoint_port) = proxy.map_or((host, port), |p| (p.host.as_str(), p.port));
    let kcp = config.protocol() == "kcp";
    let dial = async {
        let socket: BoxedIo = if kcp {
            Box::new(kcp_gateway(config, dns, endpoint, endpoint_port, progress).await?)
        } else {
            let source = source_host(&config.transport.connect_server_local_ip)?;
            let tcp = connect(dns, endpoint, endpoint_port, source).await?;
            config.transport.dial_server_keepalive.apply((&tcp).into()).context("apply transport.dialServerKeepalive")?;
            tcp.set_nodelay(true)?;
            Box::new(tcp)
        };
        match proxy {
            Some(proxy) => proxy.tunnel(socket, host, port).await,
            None => Ok(socket),
        }
    };
    let message = if kcp { "KCP gateway dial timed out" } else { "frps TCP connect timeout" };
    timeout(limit, dial).await.context(message)?
}

async fn udp_candidates(config: &Config, dns: &crate::dns::Resolver, host: &str, port: u16) -> Result<candidates::Pairs> {
    let locals = match source_host(&config.transport.connect_server_local_ip)? {
        Some(source) => dns.lookup(source, 0).await?.into_iter().map(canonical).collect(),
        None => vec!["0.0.0.0:0".parse()?, "[::]:0".parse()?],
    };
    let locals = candidates::ordered(locals);
    let peers = candidates::ordered(dns.lookup(host, port).await?);
    Ok(candidates::pairs(peers, locals, false))
}

async fn kcp_gateway(config: &Config, dns: &crate::dns::Resolver, host: &str, port: u16,
                     progress: Option<frp_wire::kcp::DialProgress>) -> Result<frp_wire::kcp::ByteStream> {
    let mut last_error = None;
    for (local, peer) in udp_candidates(config, dns, host, port).await? {
        let attempt = async {
            let udp = tokio::net::UdpSocket::bind(local).await?;
            let log = config.log.clone();
            let independent = config.transport.tcp_mux == Some(false);
            let profile = if independent {
                frp_wire::kcp::Profile::IndependentDial
            } else {
                frp_wire::kcp::Profile::Dial
            };
            if !independent || !config.tunnel_tls() {
                return frp_wire::kcp::connect_with_reporter(udp, peer, rand::random(), profile,
                    move |error| log.warn(format_args!("KCP stream ended: {error:#}"))).await;
            }
            let shutdown = config.kcp_shutdown.clone();
            let (stream, pump) = frp_wire::kcp::connect_driver_with_progress(
                udp, peer, rand::random(), profile, move || shutdown.is_closed(), progress.clone(),
            ).await?;
            config.kcp_shutdown.spawn(async move {
                if let Err(error) = pump.await {
                    log.warn(format_args!("KCP stream ended: {error:#}"));
                }
            });
            Ok::<_, anyhow::Error>(stream)
        };
        match attempt.await {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no matching KCP gateway address")))
}

pub async fn quic_gateway(config: &Config, dns: &crate::dns::Resolver, tls: &tokio_rustls::TlsConnector) -> Result<quinn::Connection> {
    use frp_wire::quic;
    let host = config.server_addr.as_deref().unwrap_or("0.0.0.0");
    let server_name = config.transport.tls.server_name.as_deref().filter(|s| !s.is_empty()).unwrap_or(host).to_owned();
    let mut crypto = (**tls.config()).clone();
    crypto.alpn_protocols = vec![quic::ALPN.to_vec()];
    let mut client = quinn::ClientConfig::new(std::sync::Arc::new(quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?));
    client.transport_config(config.transport.quic.transport()?);
    let seconds = config.transport.dial_server_timeout;
    ensure!(seconds >= 0, "transport.dialServerTimeout must be non-negative");
    let limit = Duration::from_secs(if seconds == 0 { 10 } else { seconds as u64 });
    timeout(limit, async {
        let candidates = udp_candidates(config, dns, host, config.server_port.unwrap_or(7000)).await?;
        candidates::race(candidates, move |(local, peer)| {
            let client = client.clone();
            let server_name = server_name.clone();
            async move {
                let socket = tokio::net::UdpSocket::bind(local).await?;
                let endpoint = quic::endpoint(socket, None)?;
                Ok::<_, anyhow::Error>(endpoint.connect_with(client, peer, &server_name)?.await?)
            }
        }, || anyhow::anyhow!("no matching QUIC gateway address")).await
    }).await.context("frps QUIC connect timeout")?
}
