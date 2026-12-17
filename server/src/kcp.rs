//! Demultiplex frp KCP connections on the gateway's shared UDP listener.
use crate::{config::Config, handle_stream, session::Services};
use anyhow::Result;
use frp_wire::kcp::{self, MTU};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, Semaphore},
    task::JoinSet,
};
use tokio_rustls::TlsAcceptor;

const MAX_PEERS: usize = 2048;

struct Peer {
    conv: u32,
    generation: u64,
    packets: mpsc::Sender<Vec<u8>>,
}

pub async fn serve(
    udp: UdpSocket,
    tls: TlsAcceptor,
    cfg: Arc<Config>,
    services: Services,
    handshakes: Arc<Semaphore>,
    sessions: Arc<Semaphore>,
) -> Result<()> {
    let local = udp.local_addr()?;
    let socket = Arc::new(udp);
    let mut peers: HashMap<SocketAddr, Peer> = HashMap::new();
    let mut drivers = JoinSet::new();
    let mut connections = JoinSet::new();
    let mut generation = 0u64;
    let mut buf = [0; MTU + 1];
    loop {
        tokio::select! {
            Some(exit) = drivers.join_next(), if !drivers.is_empty() => {
                let (addr, id) = exit?;
                if peers.get(&addr).is_some_and(|entry| entry.generation == id) { peers.remove(&addr); }
            }
            Some(exit) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = exit? { cfg.log.warn(format_args!("frp KCP connection ended: {error:#}")); }
            }
            received = socket.recv_from(&mut buf) => {
                let (size, addr) = received?;
                if !(8..=MTU).contains(&size) { continue; }
                let wire = &buf[..size];
                let header = kcp::data_header(wire);
                if let Some(peer) = peers.get(&addr) {
                    if header.is_some_and(|(conv, _)| conv == peer.conv)
                        || wire[4..6] == 0xf2u16.to_le_bytes() {
                        // Overload is packet loss: let FEC and KCP retransmission handle it.
                        let _ = peer.packets.try_send(wire.to_vec());
                        continue;
                    }
                }
                let Some((conv, true)) = header else { continue };
                if drivers.len() >= MAX_PEERS { continue; }
                let Ok(permit) = handshakes.clone().try_acquire_owned() else { continue };
                let (packets, input) = mpsc::channel(256);
                packets.try_send(wire.to_vec())?;
                let (stream, driver) = kcp::accepted_transport(socket.clone(), addr, conv, input, cfg.tcp_mux());
                generation = generation.wrapping_add(1);
                let id = generation;
                peers.insert(addr, Peer { conv, generation: id, packets });
                let log = cfg.log.clone();
                drivers.spawn(async move {
                    if let Err(error) = driver.await { log.warn(format_args!("KCP transport ended: {error:#}")); }
                    (addr, id)
                });
                connections.spawn(handle_stream(stream, (addr, local), tls.clone(), cfg.clone(), services.clone(),
                                                permit, sessions.clone(), crate::transport::Protocol::Kcp));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frp_wire::session::{client_login, Format};
    use serde_json::json;
    use std::{net::Ipv4Addr, time::Duration};
    use tokio::{io::AsyncWriteExt, time::timeout};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test]
    async fn incomplete_kcp_handshake_does_not_block_another_login() {
        let local = (Ipv4Addr::LOCALHOST, 0);
        let cfg: Config = serde_json::from_value(json!({
            "transport":{"tcpMux":false,"tls":{"force":false}}
        })).unwrap();
        let tls = cfg.acceptor().unwrap().0;
        let socket = UdpSocket::bind(local).await.unwrap();
        let addr = socket.local_addr().unwrap();
        let slots = Arc::new(Semaphore::new(2));
        let server = tokio::spawn(serve(socket,tls,Arc::new(cfg),Services::default(),
            slots.clone(),Arc::new(Semaphore::new(1))));
        let mut idle = kcp::connect(UdpSocket::bind(local).await.unwrap(),addr,21,
                                    kcp::Profile::IndependentDial).await.unwrap();
        idle.write_all(&[0x17]).await.unwrap();
        timeout(Duration::from_secs(2), async {
            while slots.available_permits() == 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        let mut client = kcp::connect(UdpSocket::bind(local).await.unwrap(),addr,22,
                                      kcp::Profile::IndependentDial).await.unwrap().compat();
        let mut login = json!({"run_id":"second","client_id":"office"});
        frp_wire::v1::sign_token_message(&mut login,b"").unwrap();
        let (_, reply) = timeout(Duration::from_secs(3),
            client_login(&mut client, Format::V2Binary, json!({}), login)).await.unwrap().unwrap();
        assert_eq!(reply["run_id"], "second");
        assert_eq!(slots.available_permits(),1);
        server.abort();
        let _ = server.await;
    }
}
