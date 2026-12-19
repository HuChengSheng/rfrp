use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub enum Version {
    #[default]
    #[serde(rename = "")]
    Disabled,
    #[serde(rename = "v1")]
    V1,
    #[serde(rename = "v2")]
    V2,
}

use rfrp_proxy::header::{Transport, Version as Header};

#[derive(Deserialize)]
struct WorkAddresses<'a> {
    src_addr: Option<&'a str>,
    src_port: Option<u16>,
    dst_addr: Option<&'a str>,
    dst_port: Option<u16>,
}

// frps supplies numeric socket addresses. An IPv6 interface scope is local to
// the gateway and has no representation in a PROXY header.
fn parse_ip(host: &str) -> Result<IpAddr> {
    if let Some((ip, _scope)) = host.split_once('%') {
        let ip = ip.parse().context("invalid scoped IPv6 address")?;
        return Ok(IpAddr::V6(ip));
    }
    Ok(host.parse().context("invalid IP address in StartWorkConn")?)
}

impl Version {
    pub fn stream_header(self, start: &Value) -> Result<Option<Vec<u8>>> {
        if self == Self::Disabled {
            return Ok(None);
        }
        let addresses = WorkAddresses::deserialize(start).context("invalid StartWorkConn addresses")?;
        let Some(host) = addresses.src_addr.filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let source_port = addresses.src_port.unwrap_or(0);
        if source_port == 0 {
            return Ok(None);
        }
        let dest = addresses.dst_addr.filter(|s| !s.is_empty()).unwrap_or("127.0.0.1");
        let source = SocketAddr::new(parse_ip(host)?, source_port);
        let dest = SocketAddr::new(parse_ip(dest)?, addresses.dst_port.unwrap_or(0));
        Ok(self.encode(Transport::Stream, source, dest))
    }

    pub fn datagram_header(self, source: SocketAddr, dest: SocketAddr) -> Option<Vec<u8>> {
        self.encode(Transport::Datagram, source, dest)
    }

    fn encode(self, transport: Transport, source: SocketAddr, dest: SocketAddr) -> Option<Vec<u8>> {
        let version = match self {
            Self::Disabled => return None,
            Self::V1 => Header::V1,
            Self::V2 => Header::V2,
        };
        Some(version.encode(transport, source, dest))
    }
}
