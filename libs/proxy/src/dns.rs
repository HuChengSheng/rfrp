//! Per-instance DNS. Constructing the resolver does not require a Tokio
//! runtime. Only lookups perform network I/O.
use anyhow::{ensure, Result};
use hickory_resolver::{
    config::{LookupIpStrategy, NameServerConfig, ResolveHosts, ResolverConfig},
    net::runtime::TokioRuntimeProvider,
    TokioResolver,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

#[derive(Clone)]
pub struct Resolver(Arc<TokioResolver>);

impl Resolver {
    /// Resolve names through the configured server, without consulting the
    /// machine's hosts file, search domains or fallback nameservers.
    pub fn new(endpoint: SocketAddr) -> Result<Self> {
        ensure!(
            !matches!(endpoint, SocketAddr::V6(v6) if v6.scope_id() != 0),
            "the DNS server address cannot include an IPv6 scope ID"
        );
        Self::build(endpoint, ResolveHosts::Never)
    }

    /// Retain the hosts-file precedence of the frp-compatible client.
    pub fn with_system_hosts(endpoint: SocketAddr) -> Result<Self> {
        Self::build(endpoint, ResolveHosts::Auto)
    }

    fn build(endpoint: SocketAddr, hosts: ResolveHosts) -> Result<Self> {
        ensure!(
            endpoint.port() != 0 && !endpoint.ip().is_unspecified(),
            "DNS server requires a specific IP address and a nonzero port"
        );
        let mut server = NameServerConfig::udp_and_tcp(endpoint.ip());
        for connection in &mut server.connections {
            connection.port = endpoint.port();
        }
        let config = ResolverConfig::from_parts(None, Vec::new(), vec![server]);
        let mut builder =
            TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
        let options = builder.options_mut();
        options.use_hosts_file = hosts;
        options.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
        options.timeout = Duration::from_secs(3);
        options.attempts = 2;
        // Reconnects and backend recovery should see the current DNS answers.
        options.cache_size = 0;
        Ok(Self(Arc::new(builder.build()?)))
    }

    pub async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let answer = self.0.lookup_ip(host).await.map_err(io::Error::other)?;
        Ok(answer.iter().map(|ip| SocketAddr::new(ip, port)).collect())
    }
}

impl super::Resolver for Resolver {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>
    {
        Box::pin(self.lookup(host, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::proto::{
        op::{Message, MessageType, ResponseCode},
        rr::{RData, Record, RecordType},
    };
    use tokio::{net::UdpSocket, time::timeout};

    #[test]
    fn construction_and_validation_need_no_runtime() {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let endpoint = "127.0.0.1:5353".parse().unwrap();
        let native = Resolver::new(endpoint).unwrap();
        let frp = Resolver::with_system_hosts(endpoint).unwrap();
        assert_eq!(native.0.options().use_hosts_file, ResolveHosts::Never);
        assert_eq!(frp.0.options().use_hosts_file, ResolveHosts::Auto);
        for invalid in ["0.0.0.0:53", "[::]:53", "127.0.0.1:0", "[fe80::1%2]:53"] {
            assert!(Resolver::new(invalid.parse().unwrap()).is_err());
        }
    }

    #[tokio::test]
    async fn literals_bypass_the_server_and_names_use_only_the_selected_endpoint() -> Result<()> {
        let server = UdpSocket::bind("127.0.0.1:0").await?;
        let resolver = Resolver::new(server.local_addr()?)?;
        for host in ["192.0.2.8", "2001:db8::8"] {
            assert_eq!(
                resolver.lookup(host, 0).await?,
                [SocketAddr::new(host.parse()?, 0)]
            );
        }
        async fn respond(server: UdpSocket) -> Result<()> {
            let mut buf = [0u8; 2048];
            loop {
                let (n, peer) = server.recv_from(&mut buf).await?;
                let mut reply = Message::from_vec(&buf[..n])?;
                reply.metadata.message_type = MessageType::Response;
                reply.metadata.recursion_available = true;
                let query = &reply.queries[0];
                match query.name.to_ascii().as_str() {
                    "gateway.test." => {
                        let ip = match query.query_type {
                            RecordType::A => RData::A("192.0.2.55".parse()?),
                            RecordType::AAAA => RData::AAAA("2001:db8::55".parse()?),
                            other => panic!("unexpected lookup {other}"),
                        };
                        reply.add_answer(Record::from_rdata(query.name.clone(), 60, ip));
                    }
                    "missing.test." => reply.metadata.response_code = ResponseCode::NXDomain,
                    other => panic!("unexpected name {other}"),
                }
                server.send_to(&reply.to_vec()?, peer).await?;
            }
        }
        let lookup = async {
            let mut addresses = resolver.clone().lookup("gateway.test", 443).await?;
            addresses.sort();
            assert_eq!(
                addresses,
                [
                    "192.0.2.55:443".parse::<SocketAddr>()?,
                    "[2001:db8::55]:443".parse()?
                ]
            );
            assert!(resolver.lookup("missing.test", 444).await.is_err());
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = respond(server) => result,
            result = timeout(Duration::from_secs(3), lookup) => result?,
        }
    }
}
