//! A client instance owns its resolver, including in --config-dir mode.
use anyhow::{ensure, Context, Result};
use hickory_resolver::{
    config::{LookupIpStrategy, NameServerConfig, ResolverConfig},
    net::runtime::TokioRuntimeProvider,
    TokioResolver,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::net::{lookup_host, TcpStream};

#[derive(Clone, Default, Deserialize)]
#[serde(try_from = "Option<String>")]
pub struct Resolver {
    endpoint: Option<SocketAddr>,
    client: Option<Arc<TokioResolver>>,
}

impl TryFrom<Option<String>> for Resolver {
    type Error = anyhow::Error;

    fn try_from(value: Option<String>) -> Result<Self> {
        let Some(raw) = value.filter(|s| !s.is_empty()) else {
            return Ok(Self::default());
        };
        let endpoint = raw.parse::<SocketAddr>()
            .or_else(|_| raw.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 53)))
            .context("dnsServer requires an IP address with an optional port")?;
        ensure!(endpoint.port() != 0 && !endpoint.ip().is_unspecified(), "invalid dnsServer address");
        let mut server = NameServerConfig::udp_and_tcp(endpoint.ip());
        for connection in &mut server.connections {
            connection.port = endpoint.port();
        }
        let config = ResolverConfig::from_parts(None, Vec::new(), vec![server]);
        let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
        let options = builder.options_mut();
        options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
        options.timeout = Duration::from_secs(3);
        options.attempts = 2;
        // Reconnects and backend recovery should see the current DNS answers.
        options.cache_size = 0;
        Ok(Self { endpoint: Some(endpoint), client: Some(Arc::new(builder.build()?)) })
    }
}

impl Resolver {
    pub(crate) fn same_server(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
    }

    pub(crate) fn custom(&self) -> bool { self.endpoint.is_some() }

    pub fn bridge_dns(&self) -> Option<Arc<dyn rfrp_proxy::Resolver>> {
        self.client.as_ref().map(|_| Arc::new(self.clone()) as Arc<dyn rfrp_proxy::Resolver>)
    }

    pub async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        // Keep interface-scoped IPv6 literals on the OS address parser.
        let scoped = host.split_once('%').is_some_and(|(ip, _)| ip.parse::<std::net::Ipv6Addr>().is_ok());
        let Some(resolver) = self.client.as_ref().filter(|_| !scoped) else {
            return Ok(lookup_host((host, port)).await?.collect());
        };
        let answer = resolver.lookup_ip(host).await.map_err(io::Error::other)?;
        Ok(answer.iter().map(|ip| SocketAddr::new(ip, port)).collect())
    }

    pub async fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        crate::dial::connect_tcp(self.lookup(host, port).await?).await
    }

    pub fn http(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if self.custom() {
            builder.dns_resolver(Arc::new(self.clone()))
        } else {
            builder
        }
    }
}

impl rfrp_proxy::Resolver for Resolver {
    fn lookup<'a>(&'a self, host: &'a str, port: u16)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        Box::pin(Resolver::lookup(self, host, port))
    }
}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.clone();
        Box::pin(async move {
            let addresses = resolver.lookup(name.as_str(), 0).await?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}
