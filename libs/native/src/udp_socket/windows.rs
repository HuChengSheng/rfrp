//! Winsock packet information for a nonblocking, already bound Tokio socket.
use super::{io, Endpoints, IpAddr, Packet, UdpSocket};
use socket2::{SockAddr, SockRef};
use std::{
    mem::{size_of, size_of_val},
    os::windows::io::AsRawSocket,
    ptr,
};
use windows_sys::Win32::Networking::WinSock as ws;

pub(super) struct PacketInfo(ws::LPFN_WSARECVMSG);

fn check(result: i32) -> io::Result<()> {
    if result == ws::SOCKET_ERROR {
        // SAFETY: Read the thread's error immediately after the failed call.
        Err(io::Error::from_raw_os_error(unsafe {
            ws::WSAGetLastError()
        }))
    } else {
        Ok(())
    }
}

impl PacketInfo {
    pub(super) fn enable(socket: &UdpSocket, ip: IpAddr) -> io::Result<Self> {
        let handle = socket.as_raw_socket() as ws::SOCKET;
        let id = ws::WSAID_WSARECVMSG;
        let mut recv: ws::LPFN_WSARECVMSG = None;
        let mut size = 0;
        // SAFETY: The output has the extension's function pointer type. The
        // request is synchronous and the provider belongs to this socket.
        unsafe {
            check(ws::WSAIoctl(
                handle,
                ws::SIO_GET_EXTENSION_FUNCTION_POINTER,
                ptr::from_ref(&id).cast(),
                size_of_val(&id) as u32,
                ptr::from_mut(&mut recv).cast(),
                size_of_val(&recv) as u32,
                &mut size,
                ptr::null_mut(),
                None,
            ))?;
        }
        if size as usize != size_of_val(&recv) || recv.is_none() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let enable = |level, option| {
            let on = 1u32;
            // SAFETY: Both packet info options take one DWORD by value.
            unsafe {
                check(ws::setsockopt(
                    handle,
                    level,
                    option,
                    ptr::from_ref(&on).cast(),
                    size_of_val(&on) as i32,
                ))
            }
        };
        if ip.is_ipv4() || !SockRef::from(socket).only_v6()? {
            enable(ws::IPPROTO_IP, ws::IP_PKTINFO)?;
        }
        if ip.is_ipv6() {
            enable(ws::IPPROTO_IPV6, ws::IPV6_PKTINFO)?;
        }
        Ok(Self(recv))
    }

    pub(super) fn recv(&self, socket: &UdpSocket, data: &mut [u8]) -> io::Result<Packet> {
        let recv = self.0.ok_or(io::ErrorKind::Unsupported)?;
        let mut control = Control([0; 96]);
        let mut buffer = ws::WSABUF {
            len: data.len() as u32,
            buf: data.as_mut_ptr(),
        };
        let mut msg = ws::WSAMSG {
            lpBuffers: &mut buffer,
            dwBufferCount: 1,
            Control: control.buffer(96),
            ..Default::default()
        };
        // SAFETY: WSARecvMsg synchronously initializes the address in socket2's
        // storage. All pointers are valid for this call and no overlapped I/O is used.
        let result = unsafe {
            SockAddr::try_init(|addr, len| {
                msg.name = addr.cast();
                msg.namelen = *len;
                let mut n = 0;
                check(recv(
                    socket.as_raw_socket() as _,
                    &mut msg,
                    &mut n,
                    ptr::null_mut(),
                    None,
                ))?;
                *len = msg.namelen;
                Ok(n as usize)
            })
        };
        let (len, addr) = match result {
            Err(e) if e.raw_os_error() == Some(ws::WSAEMSGSIZE) => return Ok(None),
            result => result?,
        };
        if msg.dwFlags & (ws::MSG_TRUNC | ws::MSG_CTRUNC) != 0 {
            return Ok(None);
        }
        let Some(remote) = addr.as_socket() else {
            return Ok(None);
        };
        Ok(control
            .destination(msg.Control.len as usize)
            .map(|(ip, index)| (len, remote, ip, index)))
    }

    pub(super) fn send(
        &self,
        socket: &UdpSocket,
        data: &[u8],
        endpoints: Endpoints,
    ) -> io::Result<usize> {
        let addr = SockAddr::from(endpoints.remote);
        let mut control = Control([0; 96]);
        let mut buffer = ws::WSABUF {
            len: data.len() as u32,
            buf: data.as_ptr().cast_mut(),
        };
        let msg = ws::WSAMSG {
            name: addr.as_ptr().cast_mut().cast(),
            namelen: addr.len(),
            lpBuffers: &mut buffer,
            dwBufferCount: 1,
            Control: control.source(endpoints),
            ..Default::default()
        };
        let mut n = 0;
        // SAFETY: WSASendMsg reads the address, payload and control bytes only
        // during this synchronous call. The byte count is the sole output.
        unsafe {
            check(ws::WSASendMsg(
                socket.as_raw_socket() as _,
                &msg,
                0,
                &mut n,
                ptr::null_mut(),
                None,
            ))?;
        }
        Ok(n as usize)
    }
}

// Winsock aligns CMSG records to the native pointer width. Both IN_PKTINFO
// layouts contain network-order address bytes followed by a native u32 index.
const HEADER: usize = size_of::<ws::CMSGHDR>();
const ALIGN: usize = size_of::<usize>();

#[repr(align(8))]
struct Control([u8; 96]);

impl Control {
    fn buffer(&mut self, len: usize) -> ws::WSABUF {
        ws::WSABUF {
            len: len as u32,
            buf: self.0.as_mut_ptr(),
        }
    }

    fn destination(&self, len: usize) -> Option<(IpAddr, u32)> {
        let mut bytes = self.0.get(..len)?;
        while bytes.len() >= HEADER {
            // SAFETY: The bounds check covers the entire header, which contains
            // only integers. No alignment or payload length is assumed here.
            let h = unsafe { bytes.as_ptr().cast::<ws::CMSGHDR>().read_unaligned() };
            let data = bytes.get(HEADER..h.cmsg_len)?;
            match (h.cmsg_level, h.cmsg_type) {
                (ws::IPPROTO_IP, ws::IP_PKTINFO) if data.len() == size_of::<ws::IN_PKTINFO>() => {
                    return Some((IpAddr::from(<[u8; 4]>::try_from(&data[..4]).ok()?), 0));
                }
                (ws::IPPROTO_IPV6, ws::IPV6_PKTINFO)
                    if data.len() == size_of::<ws::IN6_PKTINFO>() =>
                {
                    let ip = IpAddr::from(<[u8; 16]>::try_from(&data[..16]).ok()?);
                    return Some((ip, u32::from_ne_bytes(data[16..20].try_into().ok()?)));
                }
                _ => bytes = bytes.get(h.cmsg_len.next_multiple_of(ALIGN)..)?,
            }
        }
        None
    }

    fn source(&mut self, endpoints: Endpoints) -> ws::WSABUF {
        let data = &mut self.0[HEADER..];
        let (level, kind, size) = match endpoints.local.ip().to_canonical() {
            IpAddr::V4(ip) => {
                data[..4].copy_from_slice(&ip.octets());
                (ws::IPPROTO_IP, ws::IP_PKTINFO, size_of::<ws::IN_PKTINFO>())
            }
            IpAddr::V6(ip) => {
                data[..16].copy_from_slice(&ip.octets());
                if let std::net::SocketAddr::V6(addr) = endpoints.local {
                    data[16..20].copy_from_slice(&addr.scope_id().to_ne_bytes());
                }
                (
                    ws::IPPROTO_IPV6,
                    ws::IPV6_PKTINFO,
                    size_of::<ws::IN6_PKTINFO>(),
                )
            }
        };
        let header = ws::CMSGHDR {
            cmsg_len: HEADER + size,
            cmsg_level: level,
            cmsg_type: kind,
        };
        // SAFETY: The control buffer has room for one header and either payload.
        unsafe {
            self.0
                .as_mut_ptr()
                .cast::<ws::CMSGHDR>()
                .write_unaligned(header)
        };
        self.buffer(header.cmsg_len.next_multiple_of(ALIGN))
    }
}
