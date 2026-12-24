//! Shared TUN device and packet parsing. Each protocol owns its routing policy.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use anyhow::Context;
use anyhow::Result;
use ipnet::IpNet;
use std::net::IpAddr;

pub const MTU: usize = 1420;

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub(crate) mod linux;

pub struct Device {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inner: tun_rs::AsyncDevice,
}

impl Device {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn open(network: IpNet) -> Result<Self> {
        Self::build(network, tun_rs::DeviceBuilder::new())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn build(network: IpNet, builder: tun_rs::DeviceBuilder) -> Result<Self> {
        let builder = builder.mtu(MTU as u16);
        let builder = match network {
            IpNet::V4(n) => builder.ipv4(n.addr(), n.prefix_len(), None),
            IpNet::V6(n) => builder.ipv6(n.addr(), n.prefix_len()),
        };
        let device = builder.build_async().context("create VirtualNet TUN interface (requires TUN access and network administration privileges)")?;
        Ok(Self { inner: device })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn open(_: IpNet) -> Result<Self> {
        anyhow::bail!("VirtualNet requires Linux or macOS")
    }

    pub(crate) fn native(network: IpNet) -> Result<Self> {
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        return linux::open(network);
        #[cfg(not(all(target_os = "linux", not(target_env = "ohos"))))]
        Self::open(network)
    }

    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(self.inner.recv(buf).await?)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = buf;
            anyhow::bail!("VirtualNet TUN unavailable")
        }
    }

    pub async fn send(&self, buf: &[u8]) -> Result<usize> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            if self.inner.tcp_gso() {
                return linux::send_one(&self.inner, buf).await;
            }
            Ok(self.inner.send(buf).await?)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = buf;
            anyhow::bail!("VirtualNet TUN unavailable")
        }
    }
}

pub fn peer_allowed(net: IpNet, peer: IpAddr) -> bool {
    net.contains(&peer)
        && peer != net.addr()
        && !peer.is_unspecified()
        && !peer.is_multicast()
        && !peer.is_loopback()
        && !matches!((net,peer), (IpNet::V4(n), IpAddr::V4(ip)) if n.prefix_len() < 31 && (ip == n.broadcast() || ip == n.network()))
}

pub fn endpoints(p: &[u8]) -> Option<(IpAddr, IpAddr)> {
    match p.first()? >> 4 {
        4 if p.len() >= 20 => {
            let header = usize::from(p[0] & 15) * 4;
            if header < 20
                || header > p.len()
                || usize::from(u16::from_be_bytes([p[2], p[3]])) != p.len()
            {
                return None;
            }
            Some((
                IpAddr::from(<[u8; 4]>::try_from(&p[12..16]).ok()?),
                IpAddr::from(<[u8; 4]>::try_from(&p[16..20]).ok()?),
            ))
        }
        6 if p.len() >= 40 && usize::from(u16::from_be_bytes([p[4], p[5]])) + 40 == p.len() => {
            Some((
                IpAddr::from(<[u8; 16]>::try_from(&p[8..24]).ok()?),
                IpAddr::from(<[u8; 16]>::try_from(&p[24..40]).ok()?),
            ))
        }
        _ => None,
    }
}
