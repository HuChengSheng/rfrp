//! Choose the negotiated UDP envelope without base64 conversion on binary paths.
use super::{read_frame, Format};
use crate::{udp_v1, v1, Datagram, MAX_FRAME_PAYLOAD, MAX_UDP_PAYLOAD, MESSAGE};
use anyhow::{bail, Result};
use futures::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use serde_json::Value;

pub enum UdpMessage {
    Packet(Datagram),
    Ping(Value),
}

impl Format {
    pub fn udp_limit(self) -> usize {
        match self {
            Self::V1 => udp_v1::MAX_PACKET_SIZE,
            Self::V2Json | Self::V2Binary => MAX_UDP_PAYLOAD,
        }
    }

    pub async fn receive_udp(self, io: &mut (impl AsyncRead + Unpin)) -> Result<UdpMessage> {
        let (kind, body) = if self == Self::V2Binary {
            let frame = read_frame(io).await?;
            if frame.kind == MESSAGE && frame.payload.starts_with(&19u16.to_be_bytes()) {
                return Ok(UdpMessage::Packet(Datagram::from_frame(&frame)?));
            }
            self.decode(frame)?
        } else {
            self.receive(io).await?
        };
        match kind {
            b'u' => Ok(UdpMessage::Packet(Datagram::from_json(&body)?)),
            b'h' => Ok(UdpMessage::Ping(body)),
            _ => bail!("unexpected UDP work message"),
        }
    }

    /// An oversized packet is discarded before any bytes are written, keeping this stream usable.
    pub async fn send_udp(
        self,
        io: &mut (impl AsyncWrite + Unpin),
        message: UdpMessage,
    ) -> Result<()> {
        let packet = match message {
            UdpMessage::Ping(body) => return self.send(io, b'h', body).await,
            UdpMessage::Packet(packet) => packet,
        };
        if packet.content.len() > self.udp_limit() {
            return Ok(());
        }
        if self == Self::V2Binary {
            if !packet.fits_binary_frame() {
                return Ok(());
            }
            let frame = packet.to_frame()?;
            io.write_all(&frame.header()?).await?;
            io.write_all(&frame.payload).await?;
        } else {
            let bytes = serde_json::to_vec(&packet.to_json())?;
            if self == Self::V1 {
                if bytes.len() > v1::FRAME_LIMIT {
                    return Ok(());
                }
                let mut header = [0; 9];
                header[0] = b'u';
                header[1..].copy_from_slice(&(bytes.len() as u64).to_be_bytes());
                io.write_all(&header).await?;
            } else {
                if bytes.len() + 2 > MAX_FRAME_PAYLOAD {
                    return Ok(());
                }
                let mut header = [0; 10];
                header[..2].copy_from_slice(&MESSAGE.to_be_bytes());
                header[4..8].copy_from_slice(&((bytes.len() + 2) as u32).to_be_bytes());
                header[8..].copy_from_slice(&13u16.to_be_bytes());
                io.write_all(&header).await?;
            }
            io.write_all(&bytes).await?;
        }
        io.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Endpoint;
    use futures::io::Cursor;

    fn sample(size: usize) -> Datagram {
        let remote = Endpoint {
            ip: "fe80::1".parse().unwrap(),
            port: 4242,
            zone: "eth0".into(),
        };
        Datagram {
            local: Some(remote.clone()),
            remote,
            content: vec![0xff; size],
        }
    }

    #[tokio::test]
    async fn binary_size_includes_optional_addresses_and_zones() {
        // Two IPv6 endpoints with four-byte zone names use 24 bytes each.
        let exact = MAX_FRAME_PAYLOAD - 5 - 2 * 24;
        let mut wire = Cursor::new(Vec::new());
        Format::V2Binary
            .send_udp(&mut wire, UdpMessage::Packet(sample(exact + 1)))
            .await
            .unwrap();
        assert!(wire.get_ref().is_empty());
        Format::V2Binary
            .send_udp(&mut wire, UdpMessage::Packet(sample(exact)))
            .await
            .unwrap();
        assert_eq!(wire.get_ref().len(), MAX_FRAME_PAYLOAD + 8);
        wire.set_position(0);
        let UdpMessage::Packet(packet) = Format::V2Binary.receive_udp(&mut wire).await.unwrap()
        else {
            panic!("expected packet")
        };
        assert_eq!(packet, sample(exact));
    }

    #[tokio::test]
    async fn json_destination_drops_only_the_unrepresentable_datagram() {
        for format in [Format::V1, Format::V2Json] {
            let mut wire = Cursor::new(Vec::new());
            format
                .send_udp(&mut wire, UdpMessage::Packet(sample(MAX_UDP_PAYLOAD)))
                .await
                .unwrap();
            assert!(wire.get_ref().is_empty());
            for size in [0, 7400] {
                format
                    .send_udp(&mut wire, UdpMessage::Packet(sample(size)))
                    .await
                    .unwrap();
            }
            wire.set_position(0);
            for size in [0, 7400] {
                let UdpMessage::Packet(packet) = format.receive_udp(&mut wire).await.unwrap()
                else {
                    panic!("expected packet")
                };
                assert_eq!(packet, sample(size));
            }
        }
    }
}
