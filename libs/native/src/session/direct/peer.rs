//! The authorized gateway introduces two fresh, single-flow identities.
//! Both peers verify the exact opposite certificate and negotiated socket.
use anyhow::{ensure, Context, Result};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    Connection, Endpoint,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{
    self,
    pki_types::{CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
};

const NAME: &str = "direct.rfrp.invalid";
const ALPN: &[u8] = b"rfrp/ptcp/1";

pub(super) type Stream = tokio::io::Join<quinn::RecvStream, quinn::SendStream>;

pub(super) struct Transport {
    _endpoint: Endpoint,
    conn: Connection,
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.conn.close(0u8.into(), b"private flow closed");
    }
}

pub(super) struct Identity {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl Identity {
    pub(super) fn new() -> Result<Self> {
        let mut params = rcgen::CertificateParams::new(vec![NAME.to_owned()])?;
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::minutes(5);
        params.not_after = now + time::Duration::minutes(5);
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?.der().clone();
        Ok(Self {
            cert,
            key: rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        })
    }

    pub(super) fn der(&self) -> Vec<u8> {
        self.cert.as_ref().to_vec()
    }

    pub(super) async fn connect(
        &self,
        socket: tokio::net::UdpSocket,
        addr: SocketAddr,
        expected: Vec<u8>,
        provider: bool,
    ) -> Result<(Stream, Transport)> {
        ensure!(super::lan::usable_peer(addr), "invalid direct peer");
        let mut roots = rustls::RootCertStore::empty();
        let cert = CertificateDer::from(expected);
        roots.add(cert.clone())?;
        let mut options = quinn::TransportConfig::default();
        options
            .max_concurrent_uni_streams(0u32.into())
            .max_concurrent_bidi_streams(u32::from(provider).into())
            .datagram_receive_buffer_size(None)
            .keep_alive_interval(Some(Duration::from_secs(5)))
            .max_idle_timeout(Some(Duration::from_secs(20).try_into()?));
        let options = Arc::new(options);
        let (endpoint, conn) = if provider {
            let verifier = WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
            let mut tls =
                rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(vec![self.cert.clone()], self.key.clone_key())?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            tls.send_tls13_tickets = 0;
            tls.max_early_data_size = 0;
            let mut server =
                quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
            server.transport_config(options).migration(false);
            // Open the outbound UDP mapping before the visitor's QUIC Initial.
            // A single byte cannot be mistaken for a valid QUIC packet.
            socket.send_to(&[0], addr).await?;
            let endpoint = Endpoint::new(
                Default::default(),
                Some(server),
                socket.into_std()?,
                Arc::new(quinn::TokioRuntime),
            )?;
            let incoming = loop {
                let incoming = endpoint.accept().await.context("direct endpoint closed")?;
                if incoming.remote_address() == addr {
                    break incoming;
                }
                incoming.ignore();
            };
            let conn = incoming.await?;
            (endpoint, conn)
        } else {
            let mut tls =
                rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                    .with_root_certificates(roots)
                    .with_client_auth_cert(vec![self.cert.clone()], self.key.clone_key())?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            tls.enable_early_data = false;
            let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
            client.transport_config(options);
            let endpoint = Endpoint::new(
                Default::default(),
                None,
                socket.into_std()?,
                Arc::new(quinn::TokioRuntime),
            )?;
            let conn = endpoint.connect_with(client, addr, NAME)?.await?;
            (endpoint, conn)
        };
        let chain = conn
            .peer_identity()
            .and_then(|value| value.downcast::<Vec<CertificateDer<'static>>>().ok())
            .context("missing direct peer identity")?;
        ensure!(
            conn.remote_address() == addr && chain.as_slice() == [cert],
            "direct peer identity mismatch"
        );
        // Confirm both sides can actually exchange data before requesting commit.
        let (send, recv) = if provider {
            conn.accept_bi().await?
        } else {
            conn.open_bi().await?
        };
        let mut stream = tokio::io::join(recv, send);
        if provider {
            ensure!(stream.read_u8().await? == 1, "direct visitor probe failed");
            stream.write_u8(2).await?;
        } else {
            stream.write_u8(1).await?;
            ensure!(stream.read_u8().await? == 2, "direct provider probe failed");
        }
        Ok((
            stream,
            Transport {
                _endpoint: endpoint,
                conn,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{net::UdpSocket, time::timeout};

    #[tokio::test]
    async fn substitution_of_either_peer_certificate_cannot_commit() -> Result<()> {
        for substitute_provider in [false, true] {
            let left = UdpSocket::bind("127.0.0.1:0").await?;
            let right = UdpSocket::bind("127.0.0.1:0").await?;
            let (a, b) = (left.local_addr()?, right.local_addr()?);
            let (provider, visitor, other) = (Identity::new()?, Identity::new()?, Identity::new()?);
            let (server, client) = if substitute_provider {
                (other.der(), visitor.der())
            } else {
                (provider.der(), other.der())
            };
            let result = timeout(Duration::from_secs(3), async {
                tokio::try_join!(
                    provider.connect(left, b, client, true),
                    visitor.connect(right, a, server, false)
                )
            })
            .await?;
            assert!(result.is_err());
        }
        Ok(())
    }
}
