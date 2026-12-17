//! frp v0.72.0 QUIC settings and binding to an existing UDP socket.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio::net::UdpSocket;

#[cfg(windows)]
mod windows_udp;
pub const ALPN: &[u8] = b"frp";

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Options {
    keepalive_period: i64,
    max_idle_timeout: u64,
    max_incoming_streams: i64,
}

impl Options {
    pub fn idle(&self) -> Duration {
        Duration::from_secs(if self.max_idle_timeout == 0 {
            30
        } else {
            self.max_idle_timeout
        })
    }

    pub fn keepalive(&self) -> Option<Duration> {
        let seconds = if self.keepalive_period == 0 {
            10
        } else {
            self.keepalive_period
        };
        (seconds > 0).then(|| Duration::from_secs(seconds as u64))
    }

    pub fn streams(&self) -> u64 {
        if self.max_incoming_streams == 0 {
            100_000
        } else {
            self.max_incoming_streams.max(0) as u64
        }
    }

    pub fn transport(&self) -> Result<Arc<quinn::TransportConfig>> {
        ensure!(
            self.streams() <= 1 << 60,
            "transport.quic.maxIncomingStreams exceeds QUIC limit"
        );
        let mut config = quinn::TransportConfig::default();
        config.max_idle_timeout(Some(
            self.idle()
                .try_into()
                .context("invalid transport.quic.maxIdleTimeout")?,
        ));
        config.keep_alive_interval(self.keepalive());
        config.max_concurrent_bidi_streams(self.streams().try_into()?);
        config.max_concurrent_uni_streams(0u32.into());
        Ok(Arc::new(config))
    }
}

pub fn endpoint(udp: UdpSocket, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    let runtime = Arc::new(quinn::TokioRuntime);
    #[cfg(windows)]
    let socket = windows_udp::wrap(udp, &runtime)?;
    #[cfg(not(windows))]
    let socket = quinn::Runtime::wrap_udp_socket(&*runtime, udp.into_std()?)?;
    Ok(quinn::Endpoint::new_with_abstract_socket(
        Default::default(),
        server,
        socket,
        runtime,
    )?)
}
