//! A client instance owns its resolver, including in --config-dir mode.
use anyhow::{ensure, Context, Result};
use rfrp_proxy::dns::Resolver as CustomResolver;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::net::{lookup_host, TcpStream};

#[derive(Clone, Default, Deserialize)]
#[serde(try_from = "Option<String>")]
pub struct Resolver {
    endpoint: Option<SocketAddr>,
    client: Option<CustomResolver>,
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
        Ok(Self { endpoint: Some(endpoint), client: Some(CustomResolver::with_system_hosts(endpoint)?) })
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
        // Keep interface-scoped IPv6 literals on the OS address parser.
        let scoped = host.split_once('%').is_some_and(|(ip, _)| ip.parse::<std::net::Ipv6Addr>().is_ok());
        let Some(resolver) = self.client.as_ref().filter(|_| !scoped) else {
            if let Ok(ip) = host.parse::<IpAddr>() {
                return Ok(vec![SocketAddr::new(ip, port)]);
            }
            return Ok(lookup_host((host, port)).await?.collect());
        };
        resolver.lookup(host, port).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frp_dns_server_accepts_literal_endpoints_and_preserves_defaults() {
        for raw in [None, Some("")] {
            assert!(!Resolver::try_from(raw.map(str::to_owned)).unwrap().custom());
        }
        for raw in ["127.0.0.1", "::1", "[::1]:5353"] {
            let resolver = Resolver::try_from(Some(raw.to_owned())).unwrap();
            assert!(resolver.same_server(&resolver.clone()));
            assert!(resolver.bridge_dns().is_some());
            assert_eq!(resolver.endpoint.unwrap().port(), if raw.ends_with("5353") { 5353 } else { 53 });
        }
        for invalid in ["dns.test", "[::]:53", "0.0.0.0", "127.0.0.1:0"] {
            assert!(Resolver::try_from(Some(invalid.into())).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn scoped_ipv6_uses_the_os_address_parser() {
        let resolver = Resolver::try_from(Some("127.0.0.1:1".into())).unwrap();
        let addresses = resolver.lookup("fe80::42%1", 80).await.unwrap();
        assert_eq!(addresses, ["[fe80::42%1]:80".parse::<SocketAddr>().unwrap()]);
    }
}
