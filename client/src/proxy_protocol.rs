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

#[derive(Clone, Copy)]
enum Transport {
    Stream = 1,
    Datagram = 2,
}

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
        if self == Self::Disabled {
            return None;
        }
        let source_ip = source.ip().to_canonical();
        let dest_ip = dest.ip().to_canonical();
        let v4 = source_ip.is_ipv4() && dest_ip.is_ipv4();
        let family_ip = |ip: IpAddr| match ip {
            IpAddr::V4(ip) if !v4 => IpAddr::V6(ip.to_ipv6_mapped()),
            _ => ip,
        };
        let ips = [family_ip(source_ip), family_ip(dest_ip)];
        if self == Self::V1 {
            if matches!(transport, Transport::Datagram) {
                return Some(b"PROXY UNKNOWN\r\n".to_vec());
            }
            let family = if v4 { "TCP4" } else { "TCP6" };
            let [src, dst] = ips;
            let header = format!("PROXY {family} {src} {dst} {} {}\r\n", source.port(), dest.port());
            return Some(header.into_bytes());
        }
        let mut header = Vec::with_capacity(if v4 { 28 } else { 52 });
        header.extend_from_slice(b"\r\n\r\n\0\r\nQUIT\n");
        let (family, len) = if v4 { (0x10, 12) } else { (0x20, 36) };
        header.extend_from_slice(&[0x21, family | transport as u8, 0, len]);
        for ip in ips {
            match ip {
                IpAddr::V4(ip) => header.extend_from_slice(&ip.octets()),
                IpAddr::V6(ip) => header.extend_from_slice(&ip.octets()),
            }
        }
        header.extend_from_slice(&source.port().to_be_bytes());
        header.extend_from_slice(&dest.port().to_be_bytes());
        Some(header)
    }
}
