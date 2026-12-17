//! The kernel owns the connected subnet route. Each authenticated work stream
//! owns an exact peer route inside that subnet for the lifetime of the stream.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use anyhow::Context;
use anyhow::{ensure, Result};
use ipnet::IpNet;
use serde::Deserialize;
use std::{collections::HashMap, net::IpAddr, sync::{Arc, Mutex}};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt}, sync::mpsc};

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings { pub address: Option<IpNet> }

#[derive(Clone, Deserialize, PartialEq)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum VisitorPlugin {
    #[serde(rename = "virtual_net")]
    VirtualNet { #[serde(rename = "destinationIP")] destination: IpAddr },
}

pub fn peer_allowed(net: IpNet, peer: IpAddr) -> bool {
    net.contains(&peer) && peer != net.addr() && !peer.is_unspecified() && !peer.is_multicast() &&
        !peer.is_loopback() && !matches!((net,peer), (IpNet::V4(n), IpAddr::V4(ip)) if n.prefix_len() < 31 && (ip == n.broadcast() || ip == n.network()))
}

type Queue = mpsc::Sender<Vec<u8>>;
#[derive(Default)]
struct Table(Mutex<HashMap<IpAddr, Queue>>);

struct Lease<'a> { table: &'a Table, peer: IpAddr, sender: Queue }

impl Table {
    fn claim(&self, peer: IpAddr, sender: &Queue, replace: bool) -> Result<Lease<'_>> {
        let mut entries = self.0.lock().unwrap();
        ensure!(replace || entries.get(&peer).is_none_or(Queue::is_closed), "VirtualNet peer already has a live route");
        entries.insert(peer, sender.clone());
        Ok(Lease { table: self, peer, sender: sender.clone() })
    }
}

impl Lease<'_> {
    fn owns(&self) -> bool {
        self.table.0.lock().unwrap().get(&self.peer).is_some_and(|q| q.same_channel(&self.sender))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut routes = self.table.0.lock().unwrap();
        if routes.get(&self.peer).is_some_and(|q| q.same_channel(&self.sender)) { routes.remove(&self.peer); }
    }
}

pub struct Controller {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    device: tun_rs::AsyncDevice,
    network: IpNet,
    routes: Table,
}

impl Controller {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn open(network: IpNet) -> Result<Arc<Self>> {
        let builder = tun_rs::DeviceBuilder::new().mtu(1420);
        let builder = match network {
            IpNet::V4(n) => builder.ipv4(n.addr(), n.prefix_len(), None),
            IpNet::V6(n) => builder.ipv6(n.addr(), n.prefix_len()),
        };
        let device = builder.build_async().context("create VirtualNet TUN interface (requires TUN access and network administration privileges)")?;
        Ok(Arc::new(Self { device, network, routes: Table::default() }))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn open(_: IpNet) -> Result<Arc<Self>> { anyhow::bail!("VirtualNet requires Linux or macOS") }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub async fn pump(&self) -> Result<()> {
        let mut buf = [0; 65536];
        loop {
            let n = self.device.recv(&mut buf).await.context("reading VirtualNet TUN")?;
            ensure!(n > 0, "VirtualNet TUN closed");
            let Some((src, dst)) = endpoints(&buf[..n]) else { continue };
            if src != self.network.addr() { continue; }
            if let Some(q) = self.routes.0.lock().unwrap().get(&dst) {
                // Backpressure from a stalled peer must not block other routes.
                let _ = q.try_send(buf[..n].to_vec());
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub async fn pump(&self) -> Result<()> { anyhow::bail!("VirtualNet TUN unavailable") }

    pub async fn bridge(&self, work: impl AsyncRead + AsyncWrite + Unpin, peer: Option<IpAddr>) -> Result<()> {
        let (send, mut outgoing) = mpsc::channel::<Vec<u8>>(32);
        let mut lease = peer.map(|ip| self.routes.claim(ip, &send, true)).transpose()?;
        let (mut reader, mut writer) = tokio::io::split(work);
        let incoming = async {
            let mut packet = Vec::new();
            loop {
                let size = reader.read_u32_le().await? as usize;
                // Ordinary IP packets fit in 65535 bytes plus the IPv6 header.
                ensure!((1..=65575).contains(&size), "invalid VirtualNet packet length");
                packet.resize(size, 0);
                reader.read_exact(&mut packet).await?;
                let Some((src, dst)) = endpoints(&packet) else { continue };
                if dst != self.network.addr() || !peer_allowed(self.network, src) { continue; }
                if let Some(r) = &lease {
                    ensure!(r.owns(), "VirtualNet route superseded");
                    if src != r.peer { continue; }
                } else { lease = Some(self.routes.claim(src, &send, false)?); }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                ensure!(self.device.send(&packet).await? == size, "short VirtualNet TUN write");
            }
            #[allow(unreachable_code)] Ok::<(), anyhow::Error>(())
        };
        let forward = async {
            while let Some(packet) = outgoing.recv().await {
                writer.write_u32_le(packet.len() as u32).await?;
                writer.write_all(&packet).await?;
                writer.flush().await?;
            }
            Ok(())
        };
        tokio::select! { result = incoming => result, result = forward => result }
    }
}

fn endpoints(p: &[u8]) -> Option<(IpAddr, IpAddr)> {
    match p.first()? >> 4 {
        4 if p.len() >= 20 => {
            let header = usize::from(p[0] & 15) * 4;
            if header < 20 || header > p.len() || usize::from(u16::from_be_bytes([p[2],p[3]])) != p.len() { return None; }
            Some((IpAddr::from(<[u8;4]>::try_from(&p[12..16]).ok()?), IpAddr::from(<[u8;4]>::try_from(&p[16..20]).ok()?)))
        }
        6 if p.len() >= 40 && usize::from(u16::from_be_bytes([p[4],p[5]])) + 40 == p.len() =>
            Some((IpAddr::from(<[u8;16]>::try_from(&p[8..24]).ok()?), IpAddr::from(<[u8;16]>::try_from(&p[24..40]).ok()?))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_lease_cannot_remove_or_overwrite_replacement() {
        let table = Table::default();
        let ip = "10.0.0.2".parse().unwrap();
        let (first, _reader1) = mpsc::channel(1);
        let (second, _reader2) = mpsc::channel(1);
        let old = table.claim(ip, &first, false).unwrap();
        assert!(table.claim(ip, &second, false).is_err());
        let new = table.claim(ip, &second, true).unwrap();
        assert!(!old.owns());
        drop(old);
        assert!(new.owns());
        drop(new);
        assert!(table.0.lock().unwrap().is_empty());
    }

    #[test]
    fn peer_must_be_a_different_host_on_the_virtual_subnet() {
        let net = "10.0.0.1/24".parse().unwrap();
        for host in ["10.0.0.0","10.0.0.1","10.0.0.255","10.0.1.9","::1"] {
            assert!(!peer_allowed(net, host.parse().unwrap()));
        }
        assert!(peer_allowed(net, "10.0.0.2".parse().unwrap()));
    }
}
