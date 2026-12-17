//! frp control, work and Visitor connections are native QUIC bidirectional streams.
use crate::{
    config::Config,
    session,
    transport::{Inbound, Stream},
    TIMEOUT,
};
use anyhow::{Context, Result};
use frp_wire::{quic, websocket::BoxedIo};
use std::{net::SocketAddr, sync::Arc};
use tokio::{
    net::UdpSocket,
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tokio_util::compat::TokioAsyncReadCompatExt;

pub async fn bind(cfg: &Config, tls: &TlsAcceptor) -> Result<quinn::Endpoint> {
    let mut crypto = (**tls.config()).clone();
    crypto.alpn_protocols = vec![quic::ALPN.to_vec()];
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?,
    ));
    server.transport_config(cfg.quic().transport()?);
    let udp = UdpSocket::bind((cfg.bind_addr, cfg.quic_bind_port))
        .await
        .context("bind quicBindPort")?;
    quic::endpoint(udp, Some(server))
}

pub async fn serve(
    endpoint: quinn::Endpoint,
    cfg: Arc<Config>,
    services: session::Services,
    handshakes: Arc<Semaphore>,
    sessions: Arc<Semaphore>,
) -> Result<()> {
    let port = endpoint.local_addr()?.port();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = done? { cfg.log.warn(format_args!("frp QUIC session ended: {error:#}")); }
            }
            incoming = endpoint.accept() => {
                let incoming = incoming.context("QUIC endpoint closed")?;
                let Ok(handshake) = handshakes.clone().try_acquire_owned() else { incoming.refuse(); continue };
                let cfg = cfg.clone();
                let services = services.clone();
                let sessions = sessions.clone();
                tasks.spawn(async move {
                    let conn = timeout(TIMEOUT, incoming).await.context("QUIC handshake timed out")??;
                    let local = SocketAddr::new(conn.local_ip().unwrap_or(cfg.bind_addr), port);
                    let streams = futures::stream::try_unfold(&conn, |conn| async move {
                        let (send, recv) = conn.accept_bi().await?;
                        let io: BoxedIo = Box::new(tokio::io::join(recv, send));
                        let item = Inbound { stream: Stream::Right(io.compat()), first: None,
                            addresses: (conn.remote_address(), local) };
                        Ok(Some((item, conn)))
                    });
                    let ingress = crate::transport::Ingress::quic(&conn);
                    let result = session::multiplexed(streams, &cfg, services, ingress, handshake, sessions).await;
                    conn.close(0u8.into(), b"control session closed");
                    result
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{net::Ipv4Addr, time::Duration};

    #[tokio::test]
    async fn quic_pending_login_releases_session_slot_on_third_stream() {
        const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
        use tokio_rustls::rustls;
        let cfg: Config = serde_json::from_value(json!({"bindAddr":"127.0.0.1"})).unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let server = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into()).unwrap();
        let endpoint = bind(&cfg,&TlsAcceptor::from(Arc::new(server))).await.unwrap();
        let addr = endpoint.local_addr().unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let listener = tokio::spawn(serve(endpoint,Arc::new(cfg),session::Services::default(),
            Arc::new(Semaphore::new(1)), slots.clone()));
        let mut tls = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
        tls.alpn_protocols = vec![frp_wire::quic::ALPN.to_vec()];
        let client = quinn::ClientConfig::new(Arc::new(quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap()));
        let peer = frp_wire::quic::endpoint(UdpSocket::bind((LOCAL,0)).await.unwrap(), None).unwrap();
        let conn = peer.connect_with(client, addr, "localhost").unwrap().await.unwrap();
        let mut streams = Vec::new();
        for _ in 0..2 {
            let (mut tx,rx) = conn.open_bi().await.unwrap();
            tx.write_all(b"o").await.unwrap();
            streams.push((tx,rx));
        }
        assert!(timeout(Duration::from_millis(100),conn.closed()).await.is_err());
        assert_eq!(slots.available_permits(),0);
        let (mut third,_rx) = conn.open_bi().await.unwrap();
        third.write_all(b"o").await.unwrap();
        timeout(Duration::from_secs(2),conn.closed()).await.unwrap();
        let _permit = timeout(Duration::from_secs(1), slots.acquire()).await.unwrap().unwrap();
        listener.abort();
        let _ = listener.await;
    }
}
