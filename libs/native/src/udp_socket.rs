//! Keep the destination of a wildcard UDP request for the lifetime of its replies.
//! One listener owns one bound socket, including when the OS selected the port.
use gateway_core::Bound;
use std::{
    future::poll_fn,
    io,
    net::{IpAddr, SocketAddr},
    task::{ready, Context, Poll},
};
use tokio::{
    io::{Interest, ReadBuf},
    net::UdpSocket,
};

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd"
))]
#[path = "udp_socket/unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "udp_socket/windows.rs"]
mod sys;
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    windows
)))]
#[path = "udp_socket/unsupported.rs"]
mod sys;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Endpoints {
    pub remote: SocketAddr,
    pub local: SocketAddr,
}

type Packet = Option<(usize, SocketAddr, IpAddr, u32)>;

pub(crate) struct PacketSocket {
    bound: Bound<UdpSocket>,
    local: SocketAddr,
    info: Option<sys::PacketInfo>,
}

impl PacketSocket {
    pub(crate) async fn bind(ip: IpAddr, port: u16) -> io::Result<Self> {
        let bound = Bound::udp(ip, port).await?;
        let local = SocketAddr::new(ip, bound.port());
        let info = if ip.is_unspecified() {
            match sys::PacketInfo::enable(bound.socket(), ip) {
                Ok(info) => Some(info),
                Err(error) => {
                    // Keep single-address deployments usable on platforms without packet info.
                    static WARN: std::sync::Once = std::sync::Once::new();
                    WARN.call_once(|| eprintln!(
                        "UDP packet info unavailable for {local} ({error}). Replies may use a different source IP. Bind proxy_bind (mappings) or listen (direct_ports) to a specific local IP."
                    ));
                    None
                }
            }
        } else {
            None
        };
        Ok(Self { bound, local, info })
    }

    fn socket(&self) -> &UdpSocket {
        self.bound.socket()
    }

    pub(crate) fn poll_recv_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.socket().poll_recv_ready(cx)
    }

    pub(crate) async fn writable(&self) -> io::Result<()> {
        self.socket().writable().await
    }

    pub(crate) fn port(&self) -> u16 {
        self.local.port()
    }

    // None means we consumed an unusable datagram. Let the caller account for it
    // within its normal per-poll budget, including malformed ancillary data.
    pub(crate) fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<Option<(usize, Endpoints)>>> {
        let socket = self.socket();
        let Some(info) = &self.info else {
            let mut data = ReadBuf::new(buf);
            let remote = ready!(socket.poll_recv_from(cx, &mut data))?;
            return Poll::Ready(Ok(Some((
                data.filled().len(),
                Endpoints {
                    remote,
                    local: self.local,
                },
            ))));
        };
        loop {
            ready!(socket.poll_recv_ready(cx))?;
            match socket.try_io(Interest::READABLE, || info.recv(socket, buf)) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Poll::Ready(Err(e)),
                Ok(packet) => {
                    return Poll::Ready(Ok(packet.and_then(|(len, remote, ip, index)| {
                        destination(ip, index, self.port())
                            .map(|local| (len, Endpoints { remote, local }))
                    })))
                }
            }
        }
    }

    pub(crate) async fn recv(&self, buf: &mut [u8]) -> io::Result<Option<(usize, Endpoints)>> {
        poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    pub(crate) async fn reply(&self, data: &[u8], endpoints: Endpoints) -> io::Result<usize> {
        let socket = self.socket();
        match &self.info {
            Some(info) => {
                socket
                    .async_io(Interest::WRITABLE, || info.send(socket, data, endpoints))
                    .await
            }
            None => socket.send_to(data, endpoints.remote).await,
        }
    }

    pub(crate) fn try_reply(&self, data: &[u8], endpoints: Endpoints) -> io::Result<usize> {
        let socket = self.socket();
        match &self.info {
            Some(info) => socket.try_io(Interest::WRITABLE, || info.send(socket, data, endpoints)),
            None => socket.try_send_to(data, endpoints.remote),
        }
    }
}

fn destination(ip: IpAddr, index: u32, port: u16) -> Option<SocketAddr> {
    let canonical = ip.to_canonical();
    if canonical.is_unspecified()
        || canonical.is_multicast()
        || matches!(canonical, IpAddr::V4(v4) if v4.is_broadcast())
    {
        return None;
    }
    let mut dest = SocketAddr::new(ip, port);
    if let SocketAddr::V6(v6) = &mut dest {
        if v6.ip().is_unicast_link_local() {
            if index == 0 {
                return None;
            }
            v6.set_scope_id(index);
        }
    }
    Some(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_unicast_destinations_and_scoped_link_local_addresses() {
        for ip in [
            "0.0.0.0",
            "::",
            "255.255.255.255",
            "::ffff:255.255.255.255",
            "224.0.0.1",
            "ff02::1",
        ] {
            assert!(destination(ip.parse().unwrap(), 2, 53).is_none());
        }
        let link = "fe80::10".parse().unwrap();
        assert!(destination(link, 0, 53).is_none());
        assert_eq!(
            destination(link, 8, 53),
            Some("[fe80::10%8]:53".parse().unwrap())
        );
        let global = "2001:db8::10".parse().unwrap();
        assert_eq!(
            destination(global, 8, 53),
            Some(SocketAddr::new(global, 53))
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wildcard_drops_truncated_packets_and_handles_both_ip_families() -> io::Result<()> {
        let listener = PacketSocket::bind("::".parse().unwrap(), 0).await?;
        assert!(listener.info.is_some());
        let dual = !socket2::SockRef::from(listener.socket()).only_v6()?;
        for (bind, target) in [("::1", "::1"), ("127.0.0.1", "127.0.0.2")] {
            if !dual && target == "127.0.0.2" {
                continue;
            }
            let client = UdpSocket::bind(SocketAddr::new(bind.parse().unwrap(), 0)).await?;
            let dest = SocketAddr::new(target.parse().unwrap(), listener.port());
            let mut buf = [0; 8];
            client.send_to(&[0; 9], dest).await?;
            assert!(listener.recv(&mut buf).await?.is_none());
            client.send_to(b"valid", dest).await?;
            let (n, endpoints) = listener.recv(&mut buf).await?.unwrap();
            assert_eq!(&buf[..n], b"valid");
            assert_eq!(endpoints.local.ip().to_canonical(), dest.ip());
            listener.reply(&buf[..n], endpoints).await?;
            let (size, from) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.recv_from(&mut buf),
            )
            .await??;
            assert_eq!((size, from), (n, dest));
        }
        Ok(())
    }
}
