//! FRP v0.72.0 compatibility codecs, including v1 control messages and v2 frames.

use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};

mod udp;
pub mod v1;
pub mod session;
pub mod bandwidth;
pub mod http_policy;
pub mod work_v1;
pub mod udp_v1;
pub mod websocket;
pub mod quic;
pub mod kcp;
pub mod mux_keepalive;
pub mod virtual_link;
pub mod xtcp;
pub use rfrp_http::headers as http_headers;
pub use udp::{Datagram, Endpoint, MAX_UDP_PAYLOAD};

pub const V2_MAGIC: &[u8; 7] = b"FRP\0\x02\r\n";
pub const CLIENT_HELLO: u16 = 1;
pub const SERVER_HELLO: u16 = 2;
pub const MESSAGE: u16 = 16;
pub const MAX_FRAME_PAYLOAD: usize = 64 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Preserve the exact payload bytes. The hello transcript includes the received
/// JSON (including whitespace and field ordering).
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn read(reader: &mut impl Read) -> io::Result<Self> {
        let mut header = [0; 8];
        reader.read_exact(&mut header)?;
        let (kind, length) = Self::header_fields(header)?;
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload)?;
        Ok(Self { kind, payload })
    }

    fn header_fields(header: [u8; 8]) -> io::Result<(u16, usize)> {
        let kind = u16::from_be_bytes([header[0], header[1]]);
        if header[2..4] != [0, 0] {
            return Err(invalid("unsupported frame flags"));
        }
        let length = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        if length > MAX_FRAME_PAYLOAD as u32 {
            return Err(invalid("frame exceeds payload limit"));
        }
        Ok((kind, length as usize))
    }

    fn header(&self) -> io::Result<[u8; 8]> {
        if self.payload.len() > MAX_FRAME_PAYLOAD {
            return Err(invalid("frame exceeds payload limit"));
        }
        let mut header = [0; 8];
        header[..2].copy_from_slice(&self.kind.to_be_bytes());
        header[4..].copy_from_slice(&(self.payload.len() as u32).to_be_bytes());
        Ok(header)
    }

    pub fn write(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(&self.header()?)?;
        writer.write_all(&self.payload)
    }
}

/// Calculate the transcript digest that the v2 control channel uses as input.
/// Supply exactly the two JSON payloads, excluding magic and frame headers.
pub fn hello_transcript(client_hello: &[u8], server_hello: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"frp wire v2 crypto transcript");
    for (label, payload) in [
        (b"client hello", client_hello),
        (b"server hello", server_hello),
    ] {
        digest.update([0]);
        digest.update(label);
        digest.update([0]);
        digest.update((payload.len() as u64).to_be_bytes());
        digest.update(payload);
    }
    digest.finalize().into()
}
