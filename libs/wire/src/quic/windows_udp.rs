//! Winsock fallback used by both gateway and peer QUIC connections.
use quinn::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Runtime, UdpPoller,
};
use std::{
    fmt,
    future::Future,
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{io::ReadBuf, net::UdpSocket};

pub(super) fn wrap(
    udp: UdpSocket,
    runtime: &quinn::TokioRuntime,
) -> io::Result<Arc<dyn AsyncUdpSocket>> {
    let sock = udp.into_std()?;
    match runtime.wrap_udp_socket(sock.try_clone()?) {
        Ok(socket) => Ok(socket),
        // WSAENOPROTOOPT / WSAEOPNOTSUPP, or a missing WSARecvMsg extension.
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                || matches!(error.raw_os_error(), Some(10042 | 10045)) =>
        {
            Ok(Arc::new(Datagrams(UdpSocket::from_std(sock)?)))
        }
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
struct Datagrams(UdpSocket);

impl AsyncUdpSocket for Datagrams {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable {
            socket: self,
            wait: None,
        })
    }

    fn try_send(&self, packet: &Transmit<'_>) -> io::Result<()> {
        let sent = self.0.try_send_to(packet.contents, packet.destination)?;
        if sent != packet.contents.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        buffers: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut buf = ReadBuf::new(&mut buffers[0]);
        let addr = std::task::ready!(self.0.poll_recv_from(cx, &mut buf))?;
        let len = buf.filled().len();
        meta[0] = RecvMeta {
            addr,
            len,
            stride: len,
            ecn: None,
            dst_ip: None,
        };
        Poll::Ready(Ok(1))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

struct Writable {
    socket: Arc<Datagrams>,
    wait: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl fmt::Debug for Writable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Writable")
    }
}

impl UdpPoller for Writable {
    fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let state = &mut *self;
        let pending = state.wait.get_or_insert_with(|| {
            let socket = state.socket.clone();
            Box::pin(async move { socket.0.writable().await })
        });
        let result = pending.as_mut().poll(cx);
        if result.is_ready() {
            state.wait = None;
        }
        result
    }
}
