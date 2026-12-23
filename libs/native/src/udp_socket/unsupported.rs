use super::{io, Endpoints, IpAddr, Packet, UdpSocket};

// Other targets use Tokio's normal UDP operations, with a warning on wildcard binds.
pub(super) enum PacketInfo {}

impl PacketInfo {
    pub(super) fn enable(_: &UdpSocket, _: IpAddr) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn recv(&self, _: &UdpSocket, _: &mut [u8]) -> io::Result<Packet> {
        match *self {}
    }

    pub(super) fn send(&self, _: &UdpSocket, _: &[u8], _: Endpoints) -> io::Result<usize> {
        match *self {}
    }
}
