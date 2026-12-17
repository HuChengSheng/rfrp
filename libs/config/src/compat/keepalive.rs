use serde::Deserialize;
use socket2::{SockRef, TcpKeepalive as SocketKeepalive};
use std::{io, time::Duration};

/// frp TCP keepalive for a physical gateway connection. Zero selects the
/// upstream default. A negative value disables probing on this endpoint.
#[derive(Clone, Copy, Deserialize)]
#[serde(from = "Option<i64>")]
pub struct TcpKeepalive(i64);

impl Default for TcpKeepalive {
    fn default() -> Self {
        Self(7200)
    }
}

impl From<Option<i64>> for TcpKeepalive {
    fn from(value: Option<i64>) -> Self {
        match value {
            None | Some(0) => Self::default(),
            Some(seconds) => Self(seconds),
        }
    }
}

impl TcpKeepalive {
    pub fn validate(self) -> anyhow::Result<()> {
        // Linux bounds TCP_KEEPIDLE. Windows expresses idle time in DWORD
        // milliseconds. socket2 uses signed int seconds on other Unix systems.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let maximum = 32767;
        #[cfg(windows)]
        let maximum = i64::from(u32::MAX) / 1000;
        #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
        let maximum = i64::from(i32::MAX);
        anyhow::ensure!(self.0 <= maximum, "TCP keepalive idle time exceeds the platform limit of {maximum}s");
        Ok(())
    }

    pub fn seconds(self) -> i64 {
        self.0
    }

    pub fn apply(self, socket: SockRef<'_>) -> io::Result<()> {
        if self.0 < 0 {
            return socket.set_keepalive(false);
        }
        let options = SocketKeepalive::new().with_time(Duration::from_secs(self.0 as u64));
        // These are Go net's default interval and count when only Idle is set.
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple",
                  target_os = "freebsd", target_os = "netbsd", target_os = "dragonfly", windows))]
        let options = options.with_interval(Duration::from_secs(15)).with_retries(9);
        socket.set_tcp_keepalive(&options)
    }
}
