//! JSON representation used by frp v0.72.0 for v1 UDP work streams.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr, SocketAddrV6};

pub fn default_packet_size() -> usize {
    1500
}
// Reserve room in golib's 10 KiB v1 frame for Base64 and both socket addresses.
pub const MAX_PACKET_SIZE: usize = 7400;

pub fn receive_buffer(limit: usize) -> Vec<u8> {
    // Winsock reports WSAEMSGSIZE rather than the truncated length. Read the
    // entire datagram there so a single oversized packet cannot end the flow.
    vec![0; if cfg!(windows) { 65536 } else { limit + 1 }]
}

pub fn encode(peer: SocketAddr, data: &[u8]) -> Value {
    json!({"c":STANDARD.encode(data),"r":crate::Endpoint::from_socket(peer)})
}

pub fn decode(packet: &Value) -> Result<(SocketAddr, Vec<u8>)> {
    let datagram = crate::Datagram::from_json(packet)?;
    let remote = datagram.remote;
    ensure!(remote.port != 0, "invalid UDP peer port");
    let peer = match (remote.ip, remote.zone.as_str()) {
        (ip, "") => SocketAddr::new(ip, remote.port),
        (IpAddr::V6(ip), zone) => SocketAddr::V6(SocketAddrV6::new(
            ip,
            remote.port,
            0,
            zone.parse()
                .context("named UDP zone requires its original socket address")?,
        )),
        (IpAddr::V4(_), _) => anyhow::bail!("IPv4 endpoint cannot have a zone"),
    };
    ensure!(
        datagram.content.len() <= MAX_PACKET_SIZE,
        "oversized UDP datagram"
    );
    Ok((peer, datagram.content))
}
