use super::{endpoint, peer_transport, Arc};
use super::{timeout, Context, Options, Result, SocketAddr, UdpSocket, ALPN, HANDSHAKE_TIMEOUT};
pub(super) use quinn::Connection;
use tokio_rustls::rustls;

pub(super) fn close_cause(conn: &Connection, error: Option<&anyhow::Error>) -> &'static str {
    match conn.close_reason() {
        Some(quinn::ConnectionError::TimedOut) => "quic_idle_timeout",
        _ if error.is_some() => "quic_error",
        _ => "quic_closed",
    }
}

pub(super) fn revoke(conn: Connection) {
    conn.close(0u8.into(), b"XTCP route withdrawn");
}

pub(super) async fn accept_peer(
    udp: UdpSocket,
    peer: SocketAddr,
    options: Options,
    seconds: Option<u32>,
) -> Result<quinn::Connection> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let pk = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], pk.into())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    server.migration(false);
    server.transport_config(peer_transport(options, seconds)?);
    let endpoint = endpoint(udp, Some(server))?;
    let conn = timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            let incoming = endpoint.accept().await.context("XTCP endpoint closed")?;
            if incoming.remote_address() == peer {
                return Ok::<_, anyhow::Error>(incoming.await?);
            }
            incoming.ignore();
        }
    })
    .await
    .context("XTCP QUIC peer did not connect")??;
    endpoint.set_server_config(None);
    Ok(conn)
}

pub(super) async fn peer_stream(
    conn: &mut quinn::Connection,
) -> Result<Option<tokio::io::Join<quinn::RecvStream, quinn::SendStream>>> {
    match conn.accept_bi().await {
        Ok((send, recv)) => Ok(Some(tokio::io::join(recv, send))),
        Err(
            quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed,
        ) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
