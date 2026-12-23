use super::{Endpoints, IpAddr, SocketAddr, UdpSocket};
use nix::{
    libc,
    sys::socket::{
        self, setsockopt, sockopt, ControlMessage, ControlMessageOwned, MsgFlags, SockaddrStorage,
    },
};
use std::{
    io::{self, IoSlice, IoSliceMut},
    os::fd::AsRawFd,
};

pub(super) struct PacketInfo;

// recvmsg requires storage aligned for a cmsghdr even on strict-alignment targets.
#[repr(align(8))]
struct Control([u8; 128]);

impl PacketInfo {
    pub(super) fn enable(socket: &UdpSocket, ip: IpAddr) -> io::Result<Self> {
        match ip {
            IpAddr::V4(_) => {
                #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
                setsockopt(socket, sockopt::Ipv4RecvDstAddr, &true)?;
                #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
                setsockopt(socket, sockopt::Ipv4PacketInfo, &true)?;
            }
            IpAddr::V6(_) => {
                setsockopt(socket, sockopt::Ipv6RecvPacketInfo, &true)?;
            }
        }
        Ok(Self)
    }

    pub(super) fn recv(&self, socket: &UdpSocket, buf: &mut [u8]) -> io::Result<super::Packet> {
        let mut control = Control([0; 128]);
        let mut iov = [IoSliceMut::new(buf)];
        let msg = socket::recvmsg::<SockaddrStorage>(
            socket.as_raw_fd(),
            &mut iov,
            Some(&mut control.0),
            MsgFlags::MSG_DONTWAIT,
        )?;
        if msg
            .flags
            .intersects(MsgFlags::MSG_TRUNC | MsgFlags::MSG_CTRUNC)
        {
            return Ok(None);
        }
        let Some(addr) = msg.address else {
            return Ok(None);
        };
        let Some(remote) = addr
            .as_sockaddr_in()
            .map(|v| SocketAddr::from(*v))
            .or_else(|| addr.as_sockaddr_in6().map(|v| SocketAddr::from(*v)))
        else {
            return Ok(None);
        };
        for cmsg in msg.cmsgs()? {
            let (ip, index) = match cmsg {
                #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
                ControlMessageOwned::Ipv4PacketInfo(info) => {
                    // Directed broadcasts have a different preferred unicast reply address.
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    if info.ipi_addr.s_addr != info.ipi_spec_dst.s_addr {
                        return Ok(None);
                    }
                    (IpAddr::from(info.ipi_addr.s_addr.to_ne_bytes()), 0)
                }
                #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
                ControlMessageOwned::Ipv4RecvDstAddr(ip) => {
                    (IpAddr::from(ip.s_addr.to_ne_bytes()), 0)
                }
                ControlMessageOwned::Ipv6PacketInfo(info) => {
                    // Android uses a signed interface index.
                    #[cfg(target_os = "android")]
                    let Ok(index) = u32::try_from(info.ipi6_ifindex) else {
                        return Ok(None);
                    };
                    #[cfg(not(target_os = "android"))]
                    let index = info.ipi6_ifindex;
                    (IpAddr::from(info.ipi6_addr.s6_addr), index)
                }
                // nix returns IPV6_PKTINFO as an unknown message on OpenBSD.
                #[cfg(target_os = "openbsd")]
                ControlMessageOwned::Unknown(info)
                    if info.cmsg_header.cmsg_level == libc::IPPROTO_IPV6
                        && info.cmsg_header.cmsg_type == libc::IPV6_PKTINFO
                        && info.data_bytes.len() == std::mem::size_of::<libc::in6_pktinfo>() =>
                {
                    let mut address = [0; 16];
                    address.copy_from_slice(&info.data_bytes[..16]);
                    let mut index = [0; 4];
                    index.copy_from_slice(&info.data_bytes[16..20]);
                    (IpAddr::from(address), u32::from_ne_bytes(index))
                }
                _ => continue,
            };
            return Ok(Some((msg.bytes, remote, ip, index)));
        }
        Ok(None)
    }

    pub(super) fn send(
        &self,
        socket: &UdpSocket,
        buf: &[u8],
        endpoints: Endpoints,
    ) -> io::Result<usize> {
        let addr = SockaddrStorage::from(endpoints.remote);
        let v4;
        #[cfg(not(target_os = "openbsd"))]
        let v6;
        let control = match endpoints.local.ip().to_canonical() {
            IpAddr::V4(ip) => {
                let source = libc::in_addr {
                    s_addr: u32::from_ne_bytes(ip.octets()),
                };
                #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
                {
                    v4 = source;
                    ControlMessage::Ipv4SendSrcAddr(&v4)
                }
                #[cfg(not(any(target_os = "freebsd", target_os = "openbsd")))]
                {
                    // Leave egress selection to the routing table. Pin only the source IP.
                    v4 = libc::in_pktinfo {
                        ipi_ifindex: 0,
                        ipi_spec_dst: source,
                        ipi_addr: libc::in_addr { s_addr: 0 },
                    };
                    ControlMessage::Ipv4PacketInfo(&v4)
                }
            }
            #[cfg(not(target_os = "openbsd"))]
            IpAddr::V6(ip) => {
                v6 = libc::in6_pktinfo {
                    ipi6_addr: libc::in6_addr {
                        s6_addr: ip.octets(),
                    },
                    ipi6_ifindex: match endpoints.local {
                        #[cfg(target_os = "android")]
                        SocketAddr::V6(addr) => i32::try_from(addr.scope_id())
                            .map_err(|_| io::ErrorKind::InvalidInput)?,
                        #[cfg(not(target_os = "android"))]
                        SocketAddr::V6(addr) => addr.scope_id(),
                        _ => 0,
                    },
                };
                ControlMessage::Ipv6PacketInfo(&v6)
            }
            #[cfg(target_os = "openbsd")]
            IpAddr::V6(ip) => return send_openbsd_v6(socket, buf, endpoints, ip),
        };
        Ok(socket::sendmsg(
            socket.as_raw_fd(),
            &[IoSlice::new(buf)],
            &[control],
            MsgFlags::MSG_DONTWAIT,
            Some(&addr),
        )?)
    }
}

// OpenBSD's IPV6_PKTINFO is missing from nix's outgoing ControlMessage.
// Keep this small adapter safe for the bundled SDK as well as the binaries.
#[cfg(target_os = "openbsd")]
fn send_openbsd_v6(
    socket: &UdpSocket,
    buf: &[u8],
    endpoints: Endpoints,
    ip: std::net::Ipv6Addr,
) -> io::Result<usize> {
    use socket2::{MsgHdr, SockAddr, SockRef};
    use std::mem::size_of;

    // OpenBSD aligns both the header and data to sizeof(long) on amd64/arm64.
    const OFFSET: usize = socket::cmsg_space::<()>();
    const SIZE: usize = socket::cmsg_space::<libc::in6_pktinfo>();
    const LEN: u32 = (OFFSET + size_of::<libc::in6_pktinfo>()) as u32;
    let mut control = Control([0; 128]);
    let bytes = &mut control.0[..SIZE];
    bytes[..4].copy_from_slice(&LEN.to_ne_bytes());
    bytes[4..8].copy_from_slice(&libc::IPPROTO_IPV6.to_ne_bytes());
    bytes[8..12].copy_from_slice(&libc::IPV6_PKTINFO.to_ne_bytes());
    bytes[OFFSET..OFFSET + 16].copy_from_slice(&ip.octets());
    if let SocketAddr::V6(v6) = endpoints.local {
        bytes[OFFSET + 16..OFFSET + 20].copy_from_slice(&v6.scope_id().to_ne_bytes());
    }
    let dest = SockAddr::from(endpoints.remote);
    let data = [IoSlice::new(buf)];
    let msg = MsgHdr::new()
        .with_addr(&dest)
        .with_buffers(&data)
        .with_control(bytes);
    SockRef::from(socket).sendmsg(&msg, libc::MSG_DONTWAIT)
}
