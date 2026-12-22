//! Termination of a single native byte stream. Never close a shared carrier here.
use super::{header, HEADER_LEN, RESET};
use anyhow::{bail, Context, Result};
use std::{fmt, io, time::Duration};
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(super) const SIZE: usize = HEADER_LEN + 1;
pub(crate) const RESET_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum ResetReason {
    PeerReset = 0,
    Timeout = 1,
    Cancelled = 2,
    IoError = 3,
    BackendConnect = 4,
    BackendTimeout = 5,
}

impl TryFrom<u8> for ResetReason {
    type Error = anyhow::Error;
    fn try_from(code: u8) -> Result<Self> {
        Ok(match code {
            0 => Self::PeerReset,
            1 => Self::Timeout,
            2 => Self::Cancelled,
            3 => Self::IoError,
            4 => Self::BackendConnect,
            5 => Self::BackendTimeout,
            _ => bail!("invalid work reset reason"),
        })
    }
}

impl ResetReason {
    pub(super) fn bytes(self) -> [u8; SIZE] {
        let mut bytes = [0; SIZE];
        bytes[..HEADER_LEN].copy_from_slice(&header(RESET, 1, 1));
        bytes[HEADER_LEN] = self as u8;
        bytes
    }

    pub(crate) async fn send(self, wire: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        tokio::time::timeout(RESET_TIMEOUT, async {
            wire.write_all(&self.bytes()).await?;
            wire.flush().await?;
            // A Yamux flush alone does not enqueue a stream FIN. Close the
            // sending half in order, without discarding the queued RESET.
            wire.shutdown().await
        })
        .await
        .context(Failure::ResetSend)?
        .context(Failure::ResetSend)
    }
}

// Only the local application socket can originate a peer reset. An EOF or
// reset on the tunnel itself is never evidence of a visitor/backend reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Local(ResetReason),
    Remote(ResetReason),
    ResetSend,
    PolicyAbort,
    Abort,
    Interrupted,
    Truncated,
    InvalidFrame,
    TlsClose,
    Tunnel,
}

impl Failure {
    pub(crate) fn event(self) -> Option<&'static str> {
        match self.reason()? {
            ResetReason::PeerReset => Some("work_reset"),
            ResetReason::Cancelled => Some("work_cancelled"),
            _ => None,
        }
    }

    pub(crate) fn code(self, gateway: bool) -> &'static str {
        match self {
            Self::Local(ResetReason::PeerReset) if gateway => "visitor_connection_reset",
            Self::Local(ResetReason::PeerReset) => "backend_connection_reset",
            Self::Remote(ResetReason::PeerReset) => "remote_peer_reset",
            Self::Remote(ResetReason::Cancelled) => "remote_cancelled",
            Self::Local(ResetReason::Cancelled) => "policy_closed",
            Self::Remote(ResetReason::Timeout) => "remote_timeout",
            Self::Local(ResetReason::Timeout) => "local_timeout",
            Self::Remote(ResetReason::IoError) => "remote_io_error",
            Self::Local(ResetReason::IoError) => "local_io_error",
            Self::Local(ResetReason::BackendConnect) | Self::Remote(ResetReason::BackendConnect) => "backend_connect",
            Self::Local(ResetReason::BackendTimeout) | Self::Remote(ResetReason::BackendTimeout) => "backend_connect_timeout",
            Self::ResetSend => "reset_send_failed",
            Self::PolicyAbort => "policy_closed",
            Self::Abort => "local_abort_failed",
            Self::Interrupted => "work_stream_interrupted",
            Self::Truncated => "truncated_frame",
            Self::InvalidFrame => "invalid_work_frame",
            Self::TlsClose => "visitor_tls_close_failed",
            Self::Tunnel => "tunnel_io_error",
        }
    }

    pub(crate) fn reason(self) -> Option<ResetReason> {
        match self {
            Self::Remote(reason) | Self::Local(reason) => Some(reason),
            Self::PolicyAbort => Some(ResetReason::Cancelled),
            _ => None,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(ResetReason::PeerReset) => f.write_str("local connection reset by peer"),
            Self::Interrupted => f.write_str("expected work frame or FIN"),
            _ => f.write_str(self.code(false)),
        }
    }
}

pub(super) fn local(err: io::Error) -> anyhow::Error {
    let reason = match err.kind() {
        io::ErrorKind::ConnectionReset => ResetReason::PeerReset,
        io::ErrorKind::TimedOut => ResetReason::Timeout,
        _ => ResetReason::IoError,
    };
    anyhow::Error::new(err).context(Failure::Local(reason))
}

pub(crate) fn failure(error: &anyhow::Error) -> Option<Failure> {
    error.downcast_ref::<Failure>().copied()
}

#[derive(Default, PartialEq)]
pub(super) enum WritePhase {
    #[default]
    Boundary,
    Writing,
    Finished,
}
