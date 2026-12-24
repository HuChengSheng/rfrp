//! Per-lane I/O for a single authorized virtual route.
use super::{accepts, Lane, Network, BATCH, MTU, READ_AHEAD};
use crate::codec::{read_block, write_block, Compression, Encoder, RelayStats};
use anyhow::{ensure, Context, Result};
use rfrp_proxy::bandwidth::Limiter;
use std::{net::IpAddr, sync::atomic::Ordering, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc,
    time::timeout,
};

pub(super) struct Link<'a> {
    pub(super) net: &'a Network,
    pub(super) peer: IpAddr,
    pub(super) compression: Compression,
    pub(super) limit: Option<&'a Limiter>,
}

impl Link<'_> {
    fn allowed(&self, len: usize) -> bool {
        if self.limit.is_some_and(|bucket| !bucket.try_packet(len)) {
            self.net.stats.discard();
            return false;
        }
        true
    }

    // Classification precedes batching. Never wait for another packet to fill a batch.
    fn collect(
        &self,
        batch: &mut Vec<u8>,
        first: Vec<u8>,
        rx: &mut mpsc::Receiver<Vec<u8>>,
    ) -> usize {
        batch.clear();
        batch.reserve_exact(BATCH * (MTU + crate::codec::HEADER_LEN));
        let mut plain = 0;
        let ready = std::iter::from_fn(|| rx.try_recv().ok());
        for packet in std::iter::once(first).chain(ready).take(BATCH) {
            if self.allowed(packet.len()) {
                crate::codec::append_raw_frame(batch, &packet);
                plain += packet.len();
            }
        }
        plain
    }

    pub(super) async fn run(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        rx: &mut mpsc::Receiver<Vec<u8>>,
        lane: Lane,
        stats: &mut RelayStats,
    ) -> Result<()> {
        let (reader, mut writer) = tokio::io::split(stream);
        // Nonempty reads bypass a one-byte BufReader on the unbatched paths.
        let mut reader =
            BufReader::with_capacity(if lane == Lane::Main { READ_AHEAD } else { 1 }, reader);
        let outgoing = async {
            let mut encoder = Encoder::new(self.compression);
            let mut batch = Vec::new();
            while let Some(packet) = rx.recv().await {
                let (n, size) = if lane == Lane::Main && self.compression == Compression::Off {
                    let n = self.collect(&mut batch, packet, rx);
                    if n == 0 {
                        continue;
                    }
                    timeout(Duration::from_secs(10), async {
                        writer.write_all(&batch).await?;
                        writer.flush().await
                    })
                    .await??;
                    (n, batch.len())
                } else {
                    let n = packet.len();
                    if !self.allowed(n) {
                        continue;
                    }
                    let (_, size) = timeout(
                        Duration::from_secs(10),
                        write_block(&mut writer, packet, n, &mut encoder),
                    )
                    .await??;
                    (n, size)
                };
                stats.sent_plain += n as u64;
                stats.sent_framed += size as u64;
                self.net.stats.sent.fetch_add(n as u64, Ordering::Relaxed);
            }
            Ok::<_, anyhow::Error>(())
        };
        let incoming = async {
            let mut packet = Vec::with_capacity(MTU);
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            let mut batch = crate::tun::linux::Batch::default();
            while let Some(size) = read_block(
                &mut reader,
                &mut packet,
                self.compression.enabled(),
                20..=MTU,
            )
            .await?
            {
                let accepted = accepts(&packet, self.peer, self.net.local)
                    && lane.accepts(&packet)
                    && self.limit.is_none_or(|b| b.try_packet(packet.len()));
                if !accepted {
                    self.net.stats.discard();
                }
                #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
                if let Some(dev) = self.net.device.offload().filter(|_| lane == Lane::Main) {
                    let more = accepted && crate::codec::buffered_raw_packet(reader.buffer(), MTU);
                    if more || batch.len() != 0 {
                        if accepted {
                            batch.push(&packet, size);
                        }
                        if more && batch.len() < BATCH {
                            continue;
                        }
                        let (plain, framed) = batch.submit(dev).await?;
                        stats.received_plain += plain as u64;
                        stats.received_framed += framed as u64;
                        self.net
                            .stats
                            .received
                            .fetch_add(plain as u64, Ordering::Relaxed);
                        continue;
                    }
                }
                if !accepted {
                    continue;
                }
                let written = self
                    .net
                    .device
                    .send(&packet)
                    .await
                    .context("write vnet TUN")?;
                ensure!(written == packet.len(), "short virtual packet write");
                stats.received_plain += written as u64;
                stats.received_framed += size as u64;
                self.net
                    .stats
                    .received
                    .fetch_add(written as u64, Ordering::Relaxed);
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! { result = outgoing => result, result = incoming => result }
    }
}
