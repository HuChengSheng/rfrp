//! Linux-only, native TUN framing. Legacy VirtualNet continues to open a plain device.
use super::{Device, MTU};
use anyhow::{ensure, Context, Result};
use ipnet::IpNet;
use nix::libc;
use std::io::{self, IoSlice};
use tun_rs::{AsyncDevice, DeviceBuilder, GROTable, VIRTIO_NET_HDR_LEN as PREFIX};

fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
    )
}

pub(super) fn open(net: IpNet) -> Result<Device> {
    match Device::build(net, DeviceBuilder::new().offload(true)) {
        Err(error) if error.downcast_ref::<io::Error>().is_some_and(unsupported) => {
            Device::open(net).with_context(|| {
                format!("TUN offload unavailable ({error:#}), plain TUN retry failed")
            })
        }
        other => other,
    }
}

impl Device {
    pub(crate) fn offload(&self) -> Option<&AsyncDevice> {
        self.inner.tcp_gso().then_some(&self.inner)
    }
}

pub(super) async fn send_one(device: &AsyncDevice, packet: &[u8]) -> Result<usize> {
    let head = [0u8; PREFIX];
    let bufs = [IoSlice::new(&head), IoSlice::new(packet)];
    let n = device.send_vectored(&bufs).await?;
    ensure!(n == PREFIX + packet.len(), "short virtual packet write");
    Ok(packet.len())
}

// Allocated only once a main lane actually has adjacent packets to merge.
#[derive(Default)]
pub(crate) struct Batch {
    gro: Option<GROTable>,
    packets: Vec<Vec<u8>>,
    used: usize,
    plain: usize,
    framed: usize,
}

impl Batch {
    pub(crate) fn push(&mut self, packet: &[u8], framed: usize) {
        if self.used == self.packets.len() {
            // Leave space for coalescing at the head of a run.
            let capacity = if self.used == 0 {
                24 * 1024
            } else {
                PREFIX + MTU
            };
            self.packets.push(Vec::with_capacity(capacity));
        }
        let buf = &mut self.packets[self.used];
        buf.clear();
        buf.resize(PREFIX, 0);
        buf.extend_from_slice(packet);
        self.used += 1;
        self.plain += packet.len();
        self.framed += framed;
    }

    pub(crate) fn len(&self) -> usize {
        self.used
    }

    pub(crate) async fn submit(&mut self, device: &AsyncDevice) -> Result<(usize, usize)> {
        // Linux TUN accepts a whole record or returns an error. GRO rewrites
        // headers, so the kernel byte count differs from IP payload accounting.
        // Never replay the batch on error: earlier records may already be sent.
        let used = std::mem::take(&mut self.used);
        let plain = std::mem::take(&mut self.plain);
        let framed = std::mem::take(&mut self.framed);
        let count = device
            .send_multiple(
                self.gro.get_or_insert_with(GROTable::new),
                &mut self.packets[..used],
                PREFIX,
            )
            .await
            .context("write VNET TUN batch")?;
        ensure!(count >= PREFIX + 20, "short virtual batch write");
        Ok((plain, framed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permission_and_configuration_errors_are_not_capability_fallbacks() {
        for code in [libc::EACCES, libc::EPERM, libc::ENODEV, libc::EADDRINUSE] {
            assert!(!unsupported(&io::Error::from_raw_os_error(code)));
        }
        assert!(unsupported(&io::Error::from_raw_os_error(libc::EOPNOTSUPP)));
    }
}
