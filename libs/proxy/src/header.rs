//! PROXY address encoding shared by the two frontends. Selection, validation
//! and datagram policy stay with the calling protocol.
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, Copy)]
pub enum Transport {
    Stream = 1,
    Datagram = 2,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V1,
    V2,
}

impl Version {
    pub fn encode(self, transport: Transport, source: SocketAddr, dest: SocketAddr) -> Vec<u8> {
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
                return b"PROXY UNKNOWN\r\n".to_vec();
            }
            let family = if v4 { "TCP4" } else { "TCP6" };
            let [src, dst] = ips;
            let header = format!(
                "PROXY {family} {src} {dst} {} {}\r\n",
                source.port(),
                dest.port()
            );
            return header.into_bytes();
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
        header
    }
}
