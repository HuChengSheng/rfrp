//! Ownership of public mapping sockets, shared by both gateway modes.
//! Address selection, authentication and publication stay with the caller.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_stream::Stream;

/// A successful bind owns the actual socket, including while publication
/// is pending. No second bind or process-wide registry is needed.
#[must_use = "dropping a binding closes its socket"]
#[derive(Debug)]
pub struct Bound<S, G = ()> {
    // Rust drops fields in declaration order. Always close the socket before
    // the policy guard announces that its port is available again.
    socket: S,
    address: SocketAddr,
    _guard: G,
}

impl Bound<TcpListener> {
    pub async fn tcp(ip: IpAddr, port: u16) -> io::Result<Self> {
        let socket = TcpListener::bind((ip, port)).await?;
        Ok(Self { address: socket.local_addr()?, socket, _guard: () })
    }
}

impl Bound<UdpSocket> {
    pub async fn udp(ip: IpAddr, port: u16) -> io::Result<Self> {
        let socket = UdpSocket::bind((ip, port)).await?;
        Ok(Self { address: socket.local_addr()?, socket, _guard: () })
    }
}

impl<S> Bound<S> {
    /// Attach policy bookkeeping to the assigned port exactly once. The
    /// closure runs synchronously after bind, including for ephemeral ports.
    pub fn with_guard<G>(self, claim: impl FnOnce(u16) -> G) -> Bound<S, G> {
        Bound { _guard: claim(self.port()), address: self.address, socket: self.socket }
    }
}

impl<S, G> Bound<S, G> {
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    pub fn socket(&self) -> &S {
        &self.socket
    }
}

// Native sessions multiplex many listeners in a StreamMap. Keep the owner
// intact through insertion, removal and grant changes, and retain the peer
// address reported by accept even if the client immediately disconnects.
impl<G> Stream for Bound<TcpListener, G> {
    type Item = io::Result<(TcpStream, SocketAddr)>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.socket.poll_accept(cx).map(Some)
    }
}
