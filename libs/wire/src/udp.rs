use super::{invalid, Frame, MAX_FRAME_PAYLOAD, MESSAGE};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const MAX_UDP_PAYLOAD: usize = 65_507;
const BINARY_UDP: u16 = 19;
const LOCAL: u8 = 1;
const REMOTE: u8 = 2;

#[derive(Clone, Debug, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Endpoint {
    #[serde(rename = "IP")]
    pub ip: IpAddr,
    #[serde(rename = "Port")]
    pub port: u16,
    // Go uses interface names as well as numeric zone identifiers.
    #[serde(rename = "Zone", default)]
    pub zone: String,
}

impl Endpoint {
    /// Scope indices belong to the socket's host. A remote zone is an opaque source identity.
    pub fn from_socket(addr: SocketAddr) -> Self {
        let ip = addr.ip().to_canonical();
        let zone = match addr {
            SocketAddr::V6(v6) if ip.is_ipv6() && v6.scope_id() != 0 => v6.scope_id().to_string(),
            _ => String::new(),
        };
        Self {
            ip,
            port: addr.port(),
            zone,
        }
    }

    fn encoded_len(&self) -> usize {
        4 + if self.ip.to_canonical().is_ipv4() {
            4
        } else {
            16
        } + self.zone.len()
    }
    fn decode(input: &mut &[u8]) -> io::Result<Self> {
        let family = read_bytes::<1>(input)?[0];
        let ip = match family {
            4 => IpAddr::V4(Ipv4Addr::from(read_bytes::<4>(input)?)),
            6 => IpAddr::V6(Ipv6Addr::from(read_bytes::<16>(input)?)),
            _ => return Err(invalid("unknown address family")),
        };
        let port = u16::from_be_bytes(read_bytes(input)?);
        let zone_length = read_bytes::<1>(input)?[0] as usize;
        if family == 4 && zone_length != 0 {
            return Err(invalid("IPv4 endpoint cannot have a zone"));
        }
        let (zone, rest) = input
            .split_at_checked(zone_length)
            .ok_or_else(|| invalid("truncated zone"))?;
        let zone = std::str::from_utf8(zone)
            .map_err(|_| invalid("zone must be UTF-8"))?
            .to_owned();
        *input = rest;
        Ok(Self { ip, port, zone })
    }

    fn encode(&self, out: &mut Vec<u8>) -> io::Result<()> {
        // Match net.IP.To4() when Go canonicalises a mapped IPv6 address.
        let ip = self.ip.to_canonical();
        let zone_length = u8::try_from(self.zone.len()).map_err(|_| invalid("zone too long"))?;
        match ip {
            IpAddr::V4(ip) => {
                if zone_length != 0 {
                    return Err(invalid("IPv4 endpoint cannot have a zone"));
                }
                out.push(4);
                out.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                out.push(6);
                out.extend_from_slice(&ip.octets());
            }
        }
        out.extend_from_slice(&self.port.to_be_bytes());
        out.push(zone_length);
        out.extend_from_slice(self.zone.as_bytes());
        Ok(())
    }
}

fn read_bytes<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// One negotiated binary-v1 packet with both forwarding address and boundaries.
#[derive(Debug, PartialEq, Eq)]
pub struct Datagram {
    pub local: Option<Endpoint>,
    pub remote: Endpoint,
    pub content: Vec<u8>,
}

impl Datagram {
    pub fn from_json(body: &Value) -> Result<Self> {
        let mut remote: Endpoint = serde_json::from_value(body["r"].clone())?;
        remote.ip = remote.ip.to_canonical();
        Ok(Self {
            local: serde_json::from_value(body["l"].clone())?,
            remote,
            content: match body.get("c") {
                Some(value) => STANDARD.decode(value.as_str().context("invalid UDP content")?)?,
                None => Vec::new(),
            },
        })
    }

    pub fn to_json(&self) -> Value {
        let mut body = json!({"r":self.remote, "c":STANDARD.encode(&self.content)});
        if let Some(local) = &self.local {
            body["l"] = json!(local);
        }
        body
    }

    pub fn fits_binary_frame(&self) -> bool {
        let header =
            5 + self.remote.encoded_len() + self.local.as_ref().map_or(0, Endpoint::encoded_len);
        self.content.len() <= MAX_UDP_PAYLOAD && header + self.content.len() <= MAX_FRAME_PAYLOAD
    }
    pub fn from_frame(frame: &Frame) -> io::Result<Self> {
        if frame.kind != MESSAGE || frame.payload.len() > MAX_FRAME_PAYLOAD {
            return Err(invalid("expected a bounded message frame"));
        }
        let mut input = frame.payload.as_slice();
        if u16::from_be_bytes(read_bytes(&mut input)?) != BINARY_UDP {
            return Err(invalid("expected binary-v1 UDP message"));
        }
        let flags = read_bytes::<1>(&mut input)?[0];
        if flags & REMOTE == 0 || flags & !(LOCAL | REMOTE) != 0 {
            return Err(invalid("invalid UDP endpoint flags"));
        }
        let local = if flags & LOCAL != 0 {
            Some(Endpoint::decode(&mut input)?)
        } else {
            None
        };
        let remote = Endpoint::decode(&mut input)?;
        let length = u16::from_be_bytes(read_bytes(&mut input)?) as usize;
        if length > MAX_UDP_PAYLOAD || length != input.len() {
            return Err(invalid("invalid UDP payload length"));
        }
        Ok(Self {
            local,
            remote,
            content: input.to_vec(),
        })
    }

    pub fn to_frame(&self) -> io::Result<Frame> {
        if self.content.len() > MAX_UDP_PAYLOAD {
            return Err(invalid("UDP payload exceeds limit"));
        }
        let mut payload = Vec::with_capacity(self.content.len() + 32);
        payload.extend_from_slice(&BINARY_UDP.to_be_bytes());
        payload.push(if self.local.is_some() {
            LOCAL | REMOTE
        } else {
            REMOTE
        });
        if let Some(local) = &self.local {
            local.encode(&mut payload)?;
        }
        self.remote.encode(&mut payload)?;
        payload.extend_from_slice(&(self.content.len() as u16).to_be_bytes());
        if payload.len() + self.content.len() > MAX_FRAME_PAYLOAD {
            return Err(invalid("encoded UDP packet exceeds frame limit"));
        }
        payload.extend_from_slice(&self.content);
        Ok(Frame {
            kind: MESSAGE,
            payload,
        })
    }
}
